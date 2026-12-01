"""remote_bootstrap.sh env file, run against a stubbed host in a temporary directory."""
import os
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "remote_bootstrap.sh"


class RemoteBootstrapEnvTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory(prefix="bootstrap-env-")
        self.root = Path(self.temporary.name)
        self.home = self.root / "home"
        self.shared = self.root / "shared"
        # The env file puts $HOME/.local/bin before the system PATH, so stubs there win in start.sh too.
        bin_dir = self.home / ".local" / "bin"
        for path in (self.shared / ".codex", bin_dir):
            path.mkdir(parents=True)
        # claude, node, tmux and uv present; curl answers health, so start.sh finds a server running.
        for name in ("claude", "node", "tmux", "curl", "uv"):
            stub = bin_dir / name
            stub.write_text("#!/bin/sh\nexit 0\n")
            stub.chmod(0o755)
        self.path = f"{bin_dir}{os.pathsep}/usr/bin{os.pathsep}/bin"

    def tearDown(self) -> None:
        self.temporary.cleanup()

    def bootstrap(self, home_dir: Path, install_parent: Path | None = None) -> str:
        install = (install_parent or home_dir) / ".agentsdock-server-test"
        (install / "server" / ".venv" / "bin").mkdir(parents=True, exist_ok=True)
        (install / "server" / "agent_server.py").touch()
        python = install / "server" / ".venv" / "bin" / "python"
        if not python.exists():
            python.symlink_to(sys.executable)
        with tarfile.open(install / "upload.tgz", "w:gz") as tar:
            tar.add(install / "server" / "agent_server.py", arcname="agent_server.py")
            for name in ("remote_deploy_drain.py", "server_instances.py", "execution_http.py"):
                tar.add(SCRIPT.parent / name, arcname=name)
        subprocess.run(["bash", str(SCRIPT), str(install), "59871", str(home_dir)], check=True, capture_output=True,
                       env={"HOME": str(self.home), "PATH": self.path, "AGENTSDOCK_HUB_PROOF": "d" * 64})
        return (install / "env").read_text()

    def test_the_setup_prints_a_line_each_minute_during_a_silent_step(self) -> None:
        # 2026-11-13: a deploy into an NFS home ended at the hub's limit of 180 s without a line, during the
        # Claude Code install, which prints nothing.
        started = time.monotonic()
        self.bootstrap(self.shared)
        # load-bearing: as shipped, the sleep still running at the end must not keep the run's pipe open for its minute.
        self.assertLess(time.monotonic() - started, 30)

        # Here a minute lasts 0.3 s and uv sync 1 s.
        (self.home / ".local" / "bin" / "uv").write_text("#!/bin/sh\nsleep 1\n")
        args = ["bash", "-s", "--", str(self.shared / ".agentsdock-server-test"), "59871", str(self.shared)]
        env = {"HOME": str(self.home), "PATH": self.path, "AGENTSDOCK_HUB_PROOF": "d" * 64}
        script = SCRIPT.read_bytes().replace(b"sleep 60 ", b"sleep 0.3 ")
        lines = subprocess.run(args, input=script, check=True, capture_output=True, env=env).stdout.decode().splitlines()
        sync = lines.index("[AgentsDock setup] Preparing the Python runtime (uv sync)")
        self.assertEqual(lines[sync + 1:sync + 3], ["[AgentsDock setup] Setup is still running (1 min)", "[AgentsDock setup] Setup is still running (2 min)"])
        # The lines end with the setup: nothing follows the result line.
        self.assertTrue(lines[-1].startswith("AGENTSDOCK_SETUP_RESULT="))
        # A setup that outlasts the hour of lines (here two) still succeeds.
        subprocess.run(args, input=script.replace(b"seq 1 60", b"seq 1 2"), check=True, capture_output=True, env=env)

    def test_a_shared_home_keeps_codex_sqlite_state_in_the_install(self) -> None:
        # Two machines mounting one home cannot both open Codex's WAL-mode SQLite state.
        env = self.bootstrap(self.shared)
        expected = f"export CODEX_SQLITE_HOME={self.shared}/.agentsdock-server-test/codex-state\n"
        self.assertIn(expected, env)
        # An install set up before this line gets it on the next deploy, once.
        env_path = self.shared / ".agentsdock-server-test" / "env"
        env_path.write_text(env.replace(expected, ""))
        self.assertEqual(self.bootstrap(self.shared).count("CODEX_SQLITE_HOME"), 1)
        self.assertEqual(self.bootstrap(self.shared).count("CODEX_SQLITE_HOME"), 1)

    def test_a_shared_home_seeds_the_install_state_from_its_databases_once(self) -> None:
        import sqlite3
        legacy = self.shared / ".codex"
        with sqlite3.connect(legacy / "state_5.sqlite") as db:
            db.execute("create table threads (id text)"); db.execute("insert into threads values ('t1')")
        (legacy / "logs_2.sqlite").write_bytes(b"")
        self.bootstrap(self.shared)
        state = self.shared / ".agentsdock-server-test" / "codex-state"
        with sqlite3.connect(f"file:{state / 'state_5.sqlite'}?mode=ro", uri=True) as db:
            self.assertEqual(db.execute("select id from threads").fetchall(), [("t1",)])
        self.assertFalse((state / "logs_2.sqlite").exists())
        # An install whose state exists (backfilled or seeded) is left alone.
        (state / "state_5.sqlite").write_bytes(b"kept")
        self.bootstrap(self.shared)
        self.assertEqual((state / "state_5.sqlite").read_bytes(), b"kept")

    def test_an_existing_install_follows_the_home_this_deploy_chose(self) -> None:
        # Deployed while the shared home held no login yet, the install ran with the machine's own ~.
        env = self.bootstrap(self.home, install_parent=self.shared)
        self.assertIn(f"export HOME={self.home}\n", env)
        # start.sh's health check then runs with the shared home's PATH, where the stubs must be too.
        (self.shared / ".local").mkdir()
        (self.shared / ".local" / "bin").symlink_to(self.home / ".local" / "bin")
        env = self.bootstrap(self.shared)
        self.assertIn(f"export HOME={self.shared}\n", env)
        self.assertIn(f"export AGENTSDOCK_AGENT_CWD={self.shared}\n", env)
        self.assertIn(f"export PATH={self.shared}/.local/bin:{self.shared}/.local/bin:", env)
        self.assertNotIn(f"{self.home}/.local/bin", env)
        self.assertIn("CODEX_SQLITE_HOME", env)
        # The move never goes back to the machine's own ~, even on a deploy that offers it.
        self.assertIn(f"export HOME={self.shared}\n", self.bootstrap(self.home, install_parent=self.shared))
        # A working directory the user chose is not the old home and stays.
        env_path = self.shared / ".agentsdock-server-test" / "env"
        env_path.write_text(env.replace(f"HOME={self.shared}\n", f"HOME={self.home}\n", 1).replace(f"AGENTSDOCK_AGENT_CWD={self.shared}", "AGENTSDOCK_AGENT_CWD=/work"))
        env = self.bootstrap(self.shared)
        self.assertIn(f"export HOME={self.shared}\n", env)
        self.assertIn("export AGENTSDOCK_AGENT_CWD=/work\n", env)

    def test_the_machines_own_home_leaves_codex_state_where_codex_puts_it(self) -> None:
        self.assertNotIn("CODEX_SQLITE_HOME", self.bootstrap(self.home))
        self.assertFalse((self.home / ".agentsdock-server-test" / "codex-state").exists())

    def test_the_hubs_confirmation_reaches_the_drain_as_its_force_argument(self) -> None:
        self.bootstrap(self.home)
        install = self.home / ".agentsdock-server-test"
        # In place of remote_deploy_drain.py: records the arguments the bootstrap gives it.
        drain = self.root / "remote_deploy_drain.py"
        drain.write_text("import sys\nopen(sys.argv[0] + '.argv', 'w').write(' '.join(sys.argv[1:]))\n")
        for prelude, arguments in ((b"", "59871 59871"), (b"AGENTSDOCK_DEPLOY_FORCE=1\n", "59871 59871 force")):
            with tarfile.open(install / "upload.tgz", "w:gz") as tar:
                tar.add(install / "server" / "agent_server.py", arcname="agent_server.py")
                tar.add(drain, arcname="remote_deploy_drain.py")
            # As the hub sends it: the prelude at the head of the script on stdin.
            subprocess.run(["bash", "-s", "--", str(install), "59871", str(self.home)], input=prelude + SCRIPT.read_bytes(),
                           check=True, capture_output=True,
                           env={"HOME": str(self.home), "PATH": self.path, "AGENTSDOCK_HUB_PROOF": "d" * 64})
            self.assertEqual((install / "server" / "remote_deploy_drain.py.argv").read_text(), arguments)

    def test_a_failed_drain_ends_the_bootstrap_before_the_source_is_replaced_or_a_server_started(self) -> None:
        self.bootstrap(self.home)
        install = self.home / ".agentsdock-server-test"
        (install / "server" / "agent_server.py").write_text("# the running source\n")
        # In place of remote_deploy_drain.py: fails as it does before it signals a server (work that did not finish,
        # a changed owner) and for a process that even SIGKILL did not end.
        drain = self.root / "remote_deploy_drain.py"
        drain.write_text("raise SystemExit('The server process could not be stopped; leaving its installation in place.')\n")
        new_source = self.root / "agent_server.py"
        new_source.write_text("# the uploaded source\n")
        with tarfile.open(install / "upload.tgz", "w:gz") as tar:
            tar.add(new_source, arcname="agent_server.py")
            tar.add(drain, arcname="remote_deploy_drain.py")
        (install / "start.sh").write_text("#!/bin/sh\ntouch started\n")
        run = subprocess.run(["bash", str(SCRIPT), str(install), "59871", str(self.home)], capture_output=True, text=True,
                             env={"HOME": str(self.home), "PATH": self.path, "AGENTSDOCK_HUB_PROOF": "d" * 64})
        self.assertNotEqual(run.returncode, 0)
        self.assertIn("The server process could not be stopped", run.stderr)
        self.assertNotIn("Starting AgentsServer", run.stdout)
        # The install is as it was: the running source in place, the upload unpacked beside it, no server started.
        self.assertEqual((install / "server" / "agent_server.py").read_text(), "# the running source\n")
        self.assertEqual((install / "server.new" / "agent_server.py").read_text(), "# the uploaded source\n")
        self.assertFalse((install / "started").exists())

    def test_start_sh_waits_180s_exits_early_on_crash_and_stops_timed_out_server(self) -> None:
        # 2026-11-28: a cold NFS start took 75 s; start.sh timed out at 60 s and left the
        # still-booting server running with a token the hub never learned.
        self.bootstrap(self.home)
        install = self.home / ".agentsdock-server-test"
        start_sh = install / "start.sh"
        start_text = start_sh.read_text()
        self.assertIn("START_WAIT_SECONDS=180", start_text)

        # Drop the bootstrap stubs so start.sh exercises real curl and tmux in an isolated server.
        for name in ("curl", "tmux"):
            (self.home / ".local" / "bin" / name).unlink()

        def free_port() -> int:
            with socket.socket() as sock:
                sock.bind(("127.0.0.1", 0))
                return sock.getsockname()[1]

        port = free_port()
        token = "a" * 64
        tmux_dir = Path(self.enterContext(tempfile.TemporaryDirectory(dir="/tmp", prefix="ad-tmux-")))
        real_path = os.pathsep.join(p for p in ("/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin") if os.path.isdir(p))
        run_env = {"HOME": str(self.home), "PATH": real_path, "TMUX_TMPDIR": str(tmux_dir)}
        agent_script = install / "server" / "agent_server.py"
        log_file = install / "logs" / "server.log"
        launched_pid_file = self.root / "launched.pid"
        pids_to_kill: list[int] = []

        def write_env(target_port: int, path_value: str) -> None:
            (install / "env").write_text(
                f"export AGENTSDOCK_AGENT_TOKEN={token}\n"
                f"export AGENTSDOCK_STATE_DIR={install}/state\n"
                f"export AGENTSDOCK_AGENT_BIND=127.0.0.1\n"
                f"export AGENTSDOCK_AGENT_PORT={target_port}\n"
                f"export HOME={self.home}\n"
                f"export PATH={path_value}\n"
            )

        def cleanup_processes() -> None:
            for pid_path in (install / "server.pid", launched_pid_file):
                if pid_path.exists():
                    try:
                        pids_to_kill.append(int(pid_path.read_text().strip()))
                    except ValueError:
                        pass
            for pid in set(pids_to_kill):
                try:
                    os.kill(pid, 15)
                except OSError:
                    pass
            if shutil.which("tmux", path=real_path):
                subprocess.run(["tmux", "kill-server"], env=run_env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        self.addCleanup(cleanup_processes)
        write_env(port, real_path)

        # 1. Immediate crash with output fails fast instead of waiting 180 s.
        agent_script.write_text("import sys\nprint('boom: missing dependency', file=sys.stderr)\nsys.exit(1)\n")
        started = time.monotonic()
        proc = subprocess.run(["bash", str(start_sh)], capture_output=True, text=True, env=run_env, timeout=30)
        self.assertNotEqual(proc.returncode, 0)
        self.assertLess(time.monotonic() - started, 10)
        self.assertIn("error: AgentsServer exited before becoming healthy.", proc.stderr)
        self.assertIn("Server log tail:", proc.stderr)
        self.assertIn("boom: missing dependency", proc.stderr)
        self.assertLess(
            proc.stderr.index("error: AgentsServer exited before becoming healthy."),
            proc.stderr.index("boom: missing dependency"),
        )
        self.assertFalse((install / "server.pid").exists())

        # 2. Silent crash with empty server.log still prints a self-contained error line.
        log_file.write_text("")
        agent_script.write_text("import sys\nsys.exit(1)\n")
        started = time.monotonic()
        proc = subprocess.run(["bash", str(start_sh)], capture_output=True, text=True, env=run_env, timeout=30)
        self.assertNotEqual(proc.returncode, 0)
        self.assertLess(time.monotonic() - started, 10)
        self.assertIn("error: AgentsServer exited before becoming healthy (no server log output).", proc.stderr)

        # 3. Timeout kills the still-booting server so it cannot come up later with an unreported token,
        #    and prints an `error:` headline even when a prior run left lines in server.log.
        agent_script.write_text(
            f"import os, time\nopen({str(launched_pid_file)!r}, 'w').write(str(os.getpid()))\ntime.sleep(60)\n"
        )
        short_start = install / "start-short.sh"
        short_start.write_text(start_text.replace("START_WAIT_SECONDS=180", "START_WAIT_SECONDS=2", 1))
        short_start.chmod(0o700)
        log_file.write_text("2026-11-28 22:10:28,614 [INFO] uvicorn.error: Finished server process [54865]\n")
        proc = subprocess.run(["bash", str(short_start)], capture_output=True, text=True, env=run_env, timeout=30)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("error: AgentsServer did not become healthy within 2s.", proc.stderr)
        self.assertIn("Finished server process [54865]", proc.stderr)
        self.assertLess(
            proc.stderr.index("error: AgentsServer did not become healthy within 2s."),
            proc.stderr.index("Finished server process [54865]"),
        )
        self.assertTrue(launched_pid_file.exists())
        launched_pid = int(launched_pid_file.read_text().strip())
        with self.assertRaises(ProcessLookupError):
            os.kill(launched_pid, 0)
        self.assertFalse((install / "server.pid").exists())

        log_file.write_text("")
        launched_pid_file.unlink()
        proc = subprocess.run(["bash", str(short_start)], capture_output=True, text=True, env=run_env, timeout=30)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("error: AgentsServer did not become healthy within 2s (no server log output).", proc.stderr)
        self.assertFalse((install / "server.pid").exists())

        # 4. Terminating start.sh mid-wait (deploy cancel / SSH drop) also stops the booting server.
        launched_pid_file.unlink()
        waiting = subprocess.Popen(["bash", str(start_sh)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=run_env)
        deadline = time.monotonic() + 10
        while not launched_pid_file.exists() and time.monotonic() < deadline:
            time.sleep(0.05)
        self.assertTrue(launched_pid_file.exists())
        waiting.terminate()
        waiting.wait(timeout=10)
        interrupted_pid = int(launched_pid_file.read_text().strip())
        with self.assertRaises(ProcessLookupError):
            os.kill(interrupted_pid, 0)
        self.assertFalse((install / "server.pid").exists())

        # 5. A slow start that finishes before the deadline succeeds.
        agent_script.write_text(
            "import http.server, os, time\n"
            "time.sleep(1.5)\n"
            "token = os.environ['AGENTSDOCK_AGENT_TOKEN']\n"
            "port = int(os.environ['AGENTSDOCK_AGENT_PORT'])\n"
            "class H(http.server.BaseHTTPRequestHandler):\n"
            "    def do_GET(self):\n"
            "        ok = self.path == '/api/health' and self.headers.get('Authorization') == f'Bearer {token}'\n"
            "        self.send_response(200 if ok else 401); self.end_headers(); self.wfile.write(b'{\"ok\":true}')\n"
            "    def log_message(self, *args): pass\n"
            "http.server.HTTPServer(('127.0.0.1', port), H).serve_forever()\n"
        )
        proc = subprocess.run(["bash", str(start_sh)], capture_output=True, text=True, env=run_env, timeout=30)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn(f"AgentsServer started on port {port}", proc.stdout)
        if (install / "server.pid").exists():
            pids_to_kill.append(int((install / "server.pid").read_text().strip()))

        # 6. Without tmux (isolated PATH without tmux), a launcher failing before server.pid still exits early.
        no_tmux_bin = self.root / "no-tmux-bin"
        no_tmux_bin.mkdir()
        for tool in ("bash", "cat", "chmod", "curl", "dirname", "id", "nohup", "rm", "sleep", "tail"):
            found = shutil.which(tool, path=real_path)
            if found:
                (no_tmux_bin / tool).symlink_to(found)
        failing_setsid = no_tmux_bin / "setsid"
        failing_setsid.write_text("#!/bin/sh\nexit 1\n")
        failing_setsid.chmod(0o755)
        write_env(free_port(), str(no_tmux_bin))
        log_file.write_text("")
        started = time.monotonic()
        proc = subprocess.run(
            ["bash", str(start_sh)], capture_output=True, text=True,
            env={"HOME": str(self.home), "PATH": str(no_tmux_bin), "TMUX_TMPDIR": str(tmux_dir)}, timeout=30,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertLess(time.monotonic() - started, 10)
        self.assertIn("AgentsServer exited before becoming healthy", proc.stderr)

    def test_concurrent_bootstraps_sharing_home_do_not_clobber_local_node(self) -> None:
        import hashlib

        # Remove stub node so remote_bootstrap.sh must install Node.js into shared/.local/node.
        (self.home / ".local" / "bin" / "node").unlink()
        bin_dir = self.home / ".local" / "bin"
        fixture_dir = self.root / "node-fixture"
        (fixture_dir / "node-v22.0.0-linux-x64" / "bin").mkdir(parents=True)
        fake_node = fixture_dir / "node-v22.0.0-linux-x64" / "bin" / "node"
        fake_node.write_text("#!/bin/sh\necho v22.0.0-test\n")
        fake_node.chmod(0o755)
        tarball = fixture_dir / "node-v22.0.0-linux-x64.tar.gz"
        with tarfile.open(tarball, "w:gz") as tar:
            tar.add(fixture_dir / "node-v22.0.0-linux-x64", arcname="node-v22.0.0-linux-x64")
        digest = hashlib.sha256(tarball.read_bytes()).hexdigest()
        shasums = fixture_dir / "SHASUMS256.txt"
        shasums.write_text(f"{digest}  node-v22.0.0-linux-x64.tar.gz\n")
        download_log = self.root / "node-downloads.log"

        # Stub uname, sha256sum, and curl so the real Node.js install path runs identically on macOS and Linux.
        (bin_dir / "uname").write_text("#!/bin/sh\nif [ \"$1\" = \"-m\" ]; then echo x86_64; else /usr/bin/uname \"$@\"; fi\n")
        (bin_dir / "uname").chmod(0o755)
        (bin_dir / "sha256sum").write_text(
            f"#!{sys.executable}\nimport hashlib, sys\nfor p in sys.argv[1:]:\n    print(hashlib.sha256(open(p,'rb').read()).hexdigest(), p)\n"
        )
        (bin_dir / "sha256sum").chmod(0o755)
        (bin_dir / "curl").write_text(
            "#!/bin/sh\n"
            "out=''\n"
            "url=''\n"
            "while [ \"$#\" -gt 0 ]; do\n"
            "  case \"$1\" in\n"
            "    -o) out=\"$2\"; shift 2 ;;\n"
            "    -m|-H) shift 2 ;;\n"
            "    -*) shift ;;\n"
            "    *) url=\"$1\"; shift ;;\n"
            "  esac\n"
            "done\n"
            "case \"$url\" in\n"
            f"  *SHASUMS256.txt) cat '{shasums}' ;;\n"
            "  *node-v22.0.0-linux-x64.tar.gz)\n"
            f"    printf 'download\\n' >> '{download_log}'\n"
            "    sleep 0.5\n"
            f"    cp '{tarball}' \"$out\" ;;\n"
            "  *) exit 0 ;;\n"
            "esac\n"
        )
        (bin_dir / "curl").chmod(0o755)

        def prepare_install(name: str) -> Path:
            install = self.root / name
            (install / "server" / ".venv" / "bin").mkdir(parents=True, exist_ok=True)
            (install / "server" / "agent_server.py").touch()
            python = install / "server" / ".venv" / "bin" / "python"
            python.symlink_to(sys.executable)
            with tarfile.open(install / "upload.tgz", "w:gz") as tar:
                tar.add(install / "server" / "agent_server.py", arcname="agent_server.py")
                for mod in ("remote_deploy_drain.py", "server_instances.py", "execution_http.py"):
                    tar.add(SCRIPT.parent / mod, arcname=mod)
            return install

        install_a = prepare_install("install-a")
        install_b = prepare_install("install-b")
        env = {"HOME": str(self.home), "PATH": self.path, "AGENTSDOCK_HUB_PROOF": "d" * 64}
        # Strip /opt/homebrew/bin and /usr/local/bin from line 12 so the host's own node does not bypass the install path.
        script = SCRIPT.read_text().replace("/opt/homebrew/bin:/usr/local/bin:", "")
        proc_a = subprocess.Popen(
            ["bash", "-s", "--", str(install_a), "59872", str(self.shared)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env,
        )
        proc_b = subprocess.Popen(
            ["bash", "-s", "--", str(install_b), "59873", str(self.shared)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env,
        )
        assert proc_a.stdin is not None and proc_b.stdin is not None
        proc_a.stdin.write(script)
        proc_a.stdin.close()
        proc_b.stdin.write(script)
        proc_b.stdin.close()
        out_a, err_a = proc_a.communicate(timeout=30)
        out_b, err_b = proc_b.communicate(timeout=30)
        self.assertEqual(proc_a.returncode, 0, out_a + err_a)
        self.assertEqual(proc_b.returncode, 0, out_b + err_b)

        # Only one installer downloaded/unpacked; the waiter saw the completed install after acquiring the lock.
        self.assertEqual(download_log.read_text().splitlines(), ["download"])
        node_bin = self.shared / ".local" / "bin" / "node"
        self.assertTrue(node_bin.is_symlink())
        self.assertEqual(subprocess.run([str(node_bin)], check=True, capture_output=True, text=True).stdout.strip(), "v22.0.0-test")
        # No lock or temp staging leftovers remain.
        self.assertFalse((self.shared / ".local" / ".node-install.lock").exists())
        self.assertEqual(list((self.shared / ".local").glob(".node-stage.*")), [])
        self.assertEqual(list((self.shared / ".local" / "bin").glob(".node.tmp.*")), [])

        # Stale lock left by a dead PID on the same host is reclaimed cleanly.
        shutil.rmtree(self.shared / ".local" / "node")
        node_bin.unlink()
        stale_lock = self.shared / ".local" / ".node-install.lock"
        stale_lock.mkdir()
        (stale_lock / "owner").write_text(f"{socket.gethostname()}\n999999\n")
        install_c = prepare_install("install-c")
        proc_c = subprocess.run(
            ["bash", "-s", "--", str(install_c), "59874", str(self.shared)],
            input=script, capture_output=True, text=True, env=env, timeout=30,
        )
        self.assertEqual(proc_c.returncode, 0, proc_c.stdout + proc_c.stderr)
        self.assertTrue(node_bin.is_symlink())
        self.assertFalse(stale_lock.exists())

        # A provably alive same-host holder older than 10 minutes must NOT be stolen.
        shutil.rmtree(self.shared / ".local" / "node")
        node_bin.unlink()
        live_lock = self.shared / ".local" / ".node-install.lock"
        live_lock.mkdir()
        owner_file = live_lock / "owner"
        holder = subprocess.Popen(["sleep", "2"])
        try:
            owner_file.write_text(f"{socket.gethostname()}\n{holder.pid}\n")
            old_ts = time.time() - 900
            os.utime(live_lock, (old_ts, old_ts))
            install_d = prepare_install("install-d")
            proc_d = subprocess.Popen(
                ["bash", "-s", "--", str(install_d), "59875", str(self.shared)],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env,
            )
            assert proc_d.stdin is not None
            proc_d.stdin.write(script)
            proc_d.stdin.close()
            time.sleep(0.8)
            # While holder is still alive, lock owner must remain unchanged (not stolen).
            self.assertEqual(owner_file.read_text(), f"{socket.gethostname()}\n{holder.pid}\n")
            holder.wait(timeout=5)
            out_d, err_d = proc_d.communicate(timeout=30)
            self.assertEqual(proc_d.returncode, 0, out_d + err_d)
            self.assertTrue(node_bin.is_symlink())
            self.assertFalse(live_lock.exists())
        finally:
            if holder.poll() is None:
                holder.kill()
                holder.wait()

        # Best-effort Node.js install failure (unwritable .local) must NOT abort server deployment.
        shutil.rmtree(self.shared / ".local" / "node")
        node_bin.unlink()
        local_dir = self.shared / ".local"
        local_dir.chmod(0o555)
        try:
            install_e = prepare_install("install-e")
            proc_e = subprocess.run(
                ["bash", "-s", "--", str(install_e), "59876", str(self.shared)],
                input=script, capture_output=True, text=True, env=env, timeout=30,
            )
            self.assertEqual(proc_e.returncode, 0, proc_e.stdout + proc_e.stderr)
            self.assertIn("Node.js install failed; Canvas stays unavailable", proc_e.stdout)
        finally:
            local_dir.chmod(0o755)

    def test_warns_when_claude_or_cursor_hook_script_is_missing(self) -> None:
        import json

        install = self.shared / ".agentsdock-server-test"
        (install / "server" / ".venv" / "bin").mkdir(parents=True, exist_ok=True)
        (install / "server" / "agent_server.py").touch()
        python = install / "server" / ".venv" / "bin" / "python"
        python.symlink_to(sys.executable)
        with tarfile.open(install / "upload.tgz", "w:gz") as tar:
            tar.add(install / "server" / "agent_server.py", arcname="agent_server.py")
            for name in ("remote_deploy_drain.py", "server_instances.py", "execution_http.py"):
                tar.add(SCRIPT.parent / name, arcname=name)

        def run_bootstrap() -> str:
            res = subprocess.run(
                ["bash", str(SCRIPT), str(install), "59877", str(self.shared)],
                check=True, capture_output=True, text=True,
                env={"HOME": str(self.home), "PATH": self.path, "AGENTSDOCK_HUB_PROOF": "d" * 64},
            )
            return res.stdout

        claude_dir = self.shared / ".claude"
        claude_dir.mkdir(parents=True)
        settings_path = claude_dir / "settings.json"
        missing_hook = claude_dir / "hooks" / "tool_blocker.py"
        settings_path.write_text(json.dumps({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Bash",
                    "hooks": [
                        {"type": "command", "command": "python3 $HOME/.claude/hooks/tool_blocker.py"},
                        {"type": "command", "command": "f=\"${CLAUDE_CONFIG_DIR:-$HOME/.claude}/hooks/guarded.py\"; if [ -f \"$f\" ]; then exec python3 \"$f\"; fi"},
                    ],
                }],
                "Notification": [{
                    "matcher": "",
                    "hooks": [
                        {"type": "command", "command": "printf '\\a'"},
                        {"type": "command", "command": "python3 -c 'print(1)'"},
                        {"type": "command", "command": "cat >> $HOME/.claude/hook.log"},
                    ],
                }],
            },
        }))

        cursor_dir = self.shared / ".cursor"
        cursor_dir.mkdir(parents=True)
        (cursor_dir / "hooks.json").write_text(json.dumps({
            "hooks": {
                "beforeShellExecution": [
                    {"command": "bash ~/.cursor/hooks/missing_cursor_hook.sh"},
                ],
            },
        }))

        out = run_bootstrap()
        self.assertIn(f"Warning: {settings_path} references missing hook script {missing_hook}", out)
        self.assertIn(f"Warning: {settings_path} references missing hook script {claude_dir / 'hooks' / 'guarded.py'}", out)
        self.assertIn(f"Warning: {cursor_dir / 'hooks.json'} references missing hook script {cursor_dir / 'hooks' / 'missing_cursor_hook.sh'}", out)
        self.assertNotIn("hook.log", out)
        self.assertNotIn("printf", out)

        # A broken symlink is also flagged as missing.
        (claude_dir / "hooks").mkdir(parents=True)
        missing_hook.symlink_to(self.root / "dangling-target.py")
        out_broken = run_bootstrap()
        self.assertIn(f"Warning: {settings_path} references missing hook script {missing_hook}", out_broken)

        # Once all referenced scripts exist, no hook warnings are emitted.
        missing_hook.unlink()
        missing_hook.write_text("import sys; sys.exit(0)\n")
        (claude_dir / "hooks" / "guarded.py").write_text("import sys; sys.exit(0)\n")
        (cursor_dir / "hooks").mkdir(parents=True)
        (cursor_dir / "hooks" / "missing_cursor_hook.sh").write_text("#!/bin/sh\nexit 0\n")
        out_clean = run_bootstrap()
        self.assertNotIn("references missing hook script", out_clean)

        # Malformed settings.json never aborts deployment.
        settings_path.write_text("{not valid json")
        out_bad = run_bootstrap()
        self.assertNotIn("references missing hook script", out_bad)


if __name__ == "__main__":
    unittest.main()
