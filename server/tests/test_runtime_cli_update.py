"""Update a server's chat CLI or install a missing or unmanaged CLI."""

import asyncio
import fcntl
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, patch

from fastapi.testclient import TestClient

import agent_server as server

HEADERS = {"X-AgentsDock-Token": "test-secret"}


class RuntimeCliUpdateTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.bin = Path(temporary.name)
        self.enterContext(patch.object(server, "AGENT_TOKEN", "test-secret"))
        self.enterContext(patch.dict(server.RUNTIME_DIAGNOSTICS, {}, clear=True))
        self.enterContext(patch.dict(server.RUNTIME_DIAGNOSTIC_GENERATIONS, {}, clear=True))
        self.refresh_codex = self.enterContext(patch.object(server, "refresh_codex_app_server_binary", AsyncMock()))
        self.client = TestClient(server.app)

    def cli(self, name, update_script):
        """A fake CLI: `--version` reports 2.0.0, `update` runs `update_script`."""
        path = self.bin / name
        path.write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "--version" ]; then echo "2.0.0"; exit 0; fi\n'
            'if [ "$1" = "update" ]; then\n' + update_script + "\nfi\n"
            "exit 0\n"
        )
        path.chmod(0o755)
        self.enterContext(patch.object(server, "CLAUDE_BIN" if name == "claude" else "CODEX_BIN", str(path)))

    def test_update_runs_the_cli_and_returns_its_output_and_refreshed_version(self):
        self.cli("claude", 'echo "Checking for updates"\necho "Successfully updated from 1.9.0 to version 2.0.0"')

        response = self.client.post("/api/admin/runtimes/claude/update", headers=HEADERS)

        self.assertEqual(response.status_code, 200)
        self.assertEqual(response.json()["output"], "Checking for updates\nSuccessfully updated from 1.9.0 to version 2.0.0")
        self.assertEqual(response.json()["diagnostic"]["version"], "2.0.0")
        self.assertEqual(server.runtime_diagnostics_snapshot()["claude"]["version"], "2.0.0")
        self.refresh_codex.assert_not_awaited()

    def test_codex_update_moves_new_turns_to_the_new_binary(self):
        self.cli("codex", 'echo "Codex is up to date"')

        response = self.client.post("/api/admin/runtimes/codex/update", headers=HEADERS)

        self.assertEqual(response.status_code, 200)
        self.refresh_codex.assert_awaited_once_with(force=True)

    def test_npm_codex_update_recovers_only_its_reported_stale_directory_and_skips_reinstall(self):
        package = self.bin / "lib/node_modules/@openai/codex"
        (package / "bin").mkdir(parents=True)
        stale = package.parent / ".codex-1234Abcd"
        (stale / "node_modules").mkdir(parents=True)
        (stale / "node_modules/.nfs-live").write_text("still open")
        other = package.parent / ".codex-unrelated"
        other.mkdir()
        calls = self.bin / "calls"
        self.cli("codex", f"""
echo update >> '{calls}'
if [ -d '{stale}' ]; then
  echo "npm error ENOTEMPTY: directory not empty, rename '{package}' -> '{stale}'" >&2
  exit 1
fi
echo 'updated'
""")
        script = package / "bin/codex.js"
        (self.bin / "codex").rename(script)
        (self.bin / "codex").symlink_to(script)
        npm = self.bin / "npm"
        npm.write_text(f"""#!/bin/sh
[ "$1" = view ] || exit 3
if [ -f '{calls}' ]; then echo 2.0.0; else echo 2.1.0; fi
""")
        npm.chmod(0o755)
        self.chats_env(self.bin)
        for _ in range(2):
            response = self.client.post("/api/admin/runtimes/codex/update", headers=HEADERS)
            self.assertEqual(response.status_code, 200, response.text)
            self.assertEqual(response.json()["diagnostic"]["version"], "2.0.0")
        self.assertEqual(calls.read_text().splitlines(), ["update", "update"])
        self.assertFalse(stale.exists())
        self.assertTrue(other.is_dir())
        backups = [d for d in package.parent.iterdir() if d.name.startswith(".agentsdock-retired-")]
        self.assertEqual([(d / stale.name / "node_modules/.nfs-live").read_text() for d in backups], ["still open"])

    def test_npm_codex_rejects_a_symlink_or_a_conflict_outside_its_package_scope(self):
        self.chats_env(self.bin)
        package = self.bin / "lib/node_modules/@openai/codex"
        (package / "bin").mkdir(parents=True)
        script = package / "bin/codex.js"
        (self.bin / "codex").symlink_to(script)
        foreign = self.bin / ".codex-abcd1234"
        foreign.mkdir()
        link = package.parent / foreign.name
        link.symlink_to(foreign)
        calls = self.bin / "calls"
        for target in (link, foreign):
            with self.subTest(target=target):
                script.write_text(f"""#!/bin/sh
echo "$1" >> '{calls}'
[ "$1" = update ] || exit 0
echo "npm error ENOTEMPTY: directory not empty, rename '{package}' -> '{target}'" >&2
exit 1
""")
                script.chmod(0o755)
                response = self.client.post("/api/admin/runtimes/codex/update", headers=HEADERS)
                self.assertEqual(response.status_code, 500)
                self.assertIn("ENOTEMPTY", response.json()["detail"])
                self.assertTrue(link.is_symlink() and foreign.is_dir())
        self.assertEqual(calls.read_text().splitlines().count("update"), 2)

    def test_a_failed_update_reports_its_exit_code_and_output(self):
        self.cli("claude", 'echo "npm ERR! EACCES: permission denied" >&2\nexit 3')

        response = self.client.post("/api/admin/runtimes/claude/update", headers=HEADERS)

        self.assertEqual(response.status_code, 500)
        self.assertEqual(response.json()["detail"], "`claude update` exited with 3: npm ERR! EACCES: permission denied")

    def test_the_tail_keeps_the_cli_output_order(self):
        self.cli("claude", 'for n in 1 2 3 4 5 6; do echo "npm WARN old dep$n" >&2; done\necho "Successfully updated"')

        response = self.client.post("/api/admin/runtimes/claude/update", headers=HEADERS)

        self.assertEqual(response.json()["output"].splitlines()[-1], "Successfully updated")

    def test_a_timeout_stops_the_cli_and_the_install_it_started(self):
        child = self.bin / "child.pid"
        self.cli("claude", f'sleep 60 &\necho $! > {child}\nsleep 60')
        self.enterContext(patch.object(server, "RUNTIME_CLI_UPDATE_TIMEOUT_SECONDS", 3))
        # macOS can hold a new executable's first run for seconds under load; run it once outside the timer.
        subprocess.run([str(self.bin / "claude"), "--version"], capture_output=True, check=True)

        started = time.monotonic()
        response = self.client.post("/api/admin/runtimes/claude/update", headers=HEADERS)

        # A surviving child keeps the output pipe open, so the response would wait for it.
        self.assertLess(time.monotonic() - started, 10)
        self.assertEqual(response.status_code, 500)
        self.assertIn("did not finish within", response.json()["detail"])
        self.assertTrue(child.exists(), (response.json(), time.monotonic() - started))
        pid = int(child.read_text())
        for _ in range(20):
            if subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True).stdout.strip() in {"", "Z"}:
                break
            time.sleep(0.1)
        else:
            self.fail(f"the update's child process {pid} is still running")

    def test_cancel_during_spawn_holds_the_home_lock_until_the_update_is_reaped(self):
        self.chats_env("/bin")
        self.cli("claude", "exec sleep 5")
        lock = self.bin / "home/.cache/agentsdock-update/cli-update.lock"
        spawned, release = threading.Event(), threading.Event()
        processes = []
        popen = subprocess.Popen

        def paused_spawn(*args, **kwargs):
            proc = popen(*args, **kwargs)
            processes.append(proc)
            spawned.set()
            release.wait(5)
            return proc

        async def cancel_during_spawn():
            task = asyncio.create_task(server.run_runtime_cli_update("claude"))
            try:
                self.assertTrue(await asyncio.to_thread(spawned.wait, 5))
                task.cancel()
                await asyncio.sleep(0)
                with lock.open("rb") as probe, self.assertRaises(BlockingIOError):
                    fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
            finally:
                release.set()
                with self.assertRaises(asyncio.CancelledError):
                    await task
            self.assertEqual(processes[0].returncode, -9)
            with lock.open("rb") as probe:
                fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)

        with patch.object(subprocess, "Popen", paused_spawn):
            asyncio.run(cancel_during_spawn())

    def chats_env(self, *directories):
        """The chats' HOME and PATH, limited to `directories`: no real CLI, curl or installer is reachable."""
        home = self.bin / "home"
        home.mkdir(exist_ok=True)
        path = ":".join([str(home / ".local" / "bin"), *map(str, directories)])
        self.enterContext(patch.object(server, "runner_env", lambda: {"HOME": str(home), "PATH": path}))
        self.enterContext(patch.object(server, "CLAUDE_BIN", "claude"))
        self.enterContext(patch.object(server, "CODEX_BIN", "codex"))
        self.enterContext(patch.object(server, "CURSOR_BIN", "cursor-agent"))
        self.enterContext(patch.object(server, "CURSOR_BIN_OVERRIDE", ""))

    def fake_curl(self, installer, *, before=""):
        """A `curl` that logs its arguments and serves `installer` (run by the pipe's shell) after `before` runs."""
        tools = Path(tempfile.mkdtemp(dir=self.bin))
        (tools / "installer.sh").write_text(installer)
        curl = tools / "curl"
        curl.write_text(f'#!/bin/sh\necho "$@" >> {tools}/curl.log\n{before}\ncat {tools}/installer.sh\n')
        curl.chmod(0o755)
        # /bin for bash and the installer's sh, mkdir and chmod; the fake curl comes first.
        self.chats_env(tools, "/bin")
        return tools

    def installer(self, name, *, into="$HOME/.local/bin"):
        """What an official installer does here: put a fake CLI reporting 2.0.0 in its releases directory, link it from
        `into` (Claude's, like the real one, leaves an existing `into/claude` in place), then print whether
        CODEX_NON_INTERACTIVE reached it."""
        releases = "$HOME/.codex/packages/standalone/releases" if name == "codex" else "$HOME/.local/share/claude/versions"
        unless_present = f'[ -e "{into}/claude" ] || ' if name == "claude" else ""
        return (
            f'mkdir -p "{releases}" "{into}"\n'
            f'cat > "{releases}/2.0.0" <<"EOF"\n'
            '#!/bin/sh\n'
            'if [ "$1" = "--version" ]; then echo "2.0.0"; fi\n'
            'EOF\n'
            f'chmod 755 "{releases}/2.0.0"\n'
            f'{unless_present}ln -sf "{releases}/2.0.0" "{into}/{name}"\n'
            'echo "non-interactive=${CODEX_NON_INTERACTIVE:-unset}"\n'
        )

    def native_binary(self, path, *, fails):
        """A native executable (no `#!`) at `path` that exits 1 if `fails`, else 0, whatever it is asked."""
        path.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(shutil.which("false" if fails else "true"), path)
        if sys.platform == "darwin":
            # macOS kills a copied system binary that still carries Apple's platform signature.
            subprocess.run(["codesign", "-f", "-s", "-", str(path)], check=True, capture_output=True)
        return path

    def hand_installed(self, name):
        """A CLI unpacked by hand from a tarball and linked from ~/.local/bin, as on the server that showed the bug;
        it exits as that CLI's `update` did there (measured: codex 1, claude 0)."""
        home = self.bin / "home"
        binary = self.native_binary(home / ".local" / "lib" / f"{name}-1.0" / "bin" / name, fails=name == "codex")
        (home / ".local" / "bin").mkdir(parents=True, exist_ok=True)
        (home / ".local" / "bin" / name).symlink_to(binary)
        return binary

    def test_a_missing_cli_is_installed_with_its_official_installer(self):
        for backend, url in (("claude", "https://claude.ai/install.sh"), ("codex", "https://chatgpt.com/codex/install.sh")):
            with self.subTest(backend):
                tools = self.fake_curl(self.installer(backend))
                self.refresh_codex.reset_mock()

                response = self.client.post(f"/api/admin/runtimes/{backend}/update", headers=HEADERS)

                self.assertEqual(response.status_code, 200, response.text)
                self.assertEqual((tools / "curl.log").read_text(), f"-fsSL {url}\n")
                self.assertEqual(response.json()["action"], "install")
                self.assertEqual(response.json()["diagnostic"]["version"], "2.0.0")
                # Codex's installer would otherwise wait on prompts.
                self.assertEqual(response.json()["output"], f"non-interactive={1 if backend == 'codex' else 'unset'}")
                self.assertEqual(self.refresh_codex.await_count, 1 if backend == "codex" else 0)
                self.assertEqual(self.client.post(f"/api/admin/runtimes/{backend}/update", headers=HEADERS).json()["action"], "update")

    def test_a_hand_installed_cli_is_replaced_by_the_official_installer(self):
        home = self.bin / "home"
        for backend in ("codex", "claude"):
            with self.subTest(backend):
                self.fake_curl(self.installer(backend))
                self.hand_installed(backend)
                self.refresh_codex.reset_mock()

                response = self.client.post(f"/api/admin/runtimes/{backend}/update", headers=HEADERS)

                self.assertEqual(response.status_code, 200, response.text)
                self.assertEqual(response.json()["action"], "install")
                self.assertEqual(response.json()["diagnostic"]["version"], "2.0.0")
                self.assertEqual(self.refresh_codex.await_count, 1 if backend == "codex" else 0)
                # Claude's old launcher, moved aside for its installer, is gone.
                self.assertEqual(list((home / ".local" / "bin").glob(".*")), [])

    def test_a_failed_update_of_an_installer_npm_or_homebrew_cli_is_not_reinstalled(self):
        # Such a failure is the CLI's own (a network error, say): the installer would hit it too, or replace a working install.
        home = self.bin / "home"
        for backend, where in (
            ("codex", ".codex/packages/standalone/releases/1.0/codex"),
            ("claude", ".local/share/claude/versions/1.0"),
            ("claude", ".npm-global/lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe"),
            ("codex", "homebrew/Caskroom/codex/1.0/codex"),
        ):
            with self.subTest(where):
                tools = self.fake_curl(self.installer(backend))
                launcher = home / ".local" / "bin" / backend
                launcher.parent.mkdir(parents=True, exist_ok=True)
                launcher.unlink(missing_ok=True)
                launcher.symlink_to(self.native_binary(home / where, fails=True))

                response = self.client.post(f"/api/admin/runtimes/{backend}/update", headers=HEADERS)

                self.assertEqual(response.status_code, 500)
                self.assertEqual(response.json()["detail"], f"`{backend} update` exited with 1.")
                self.assertFalse((tools / "curl.log").exists())

    def test_a_wrapper_script_is_updated_not_replaced(self):
        tools = self.fake_curl(self.installer("codex"))
        wrapper = self.bin / "home" / ".local" / "bin" / "codex"
        wrapper.parent.mkdir(parents=True)
        wrapper.write_text('#!/bin/sh\necho "wrapped $1"\n')
        wrapper.chmod(0o755)

        response = self.client.post("/api/admin/runtimes/codex/update", headers=HEADERS)

        self.assertEqual((response.status_code, response.json()["action"], response.json()["output"]), (200, "update", "wrapped update"))
        self.assertFalse((tools / "curl.log").exists())

    def test_a_configured_cli_is_never_replaced(self):
        tools = self.fake_curl(self.installer("codex"))
        binary = self.hand_installed("codex")
        (self.bin / "home" / ".local" / "bin" / "codex-nightly").symlink_to(binary)
        for configured in (str(binary), "codex-nightly"):
            with self.subTest(configured), patch.object(server, "CODEX_BIN", configured):
                response = self.client.post("/api/admin/runtimes/codex/update", headers=HEADERS)

                self.assertEqual(response.status_code, 500)
                self.assertEqual(response.json()["detail"], "`codex update` exited with 1.")
                self.assertFalse((tools / "curl.log").exists())

    def test_a_binary_the_server_cannot_read_is_updated_not_replaced(self):
        tools = self.fake_curl(self.installer("codex"))
        self.hand_installed("codex").chmod(0o111)

        response = self.client.post("/api/admin/runtimes/codex/update", headers=HEADERS)

        self.assertEqual(response.status_code, 500)
        self.assertEqual(response.json()["detail"], "`codex update` exited with 1.")
        self.assertFalse((tools / "curl.log").exists())

    def test_an_install_the_chats_do_not_run_is_an_error(self):
        # The installer linked its CLI from a directory later on the chats' PATH (as with CODEX_INSTALL_DIR).
        tools = self.fake_curl("")
        (tools / "installer.sh").write_text(self.installer("codex", into=str(tools)))
        self.hand_installed("codex")

        response = self.client.post("/api/admin/runtimes/codex/update", headers=HEADERS)

        self.assertEqual(response.status_code, 500)
        self.assertEqual(response.json()["detail"], (
            f"The codex installer finished, but this server's chats still run {self.bin}/home/.local/bin/codex "
            "instead of the CLI it installed: non-interactive=1"
        ))

    def test_a_failed_install_puts_the_old_claude_launcher_back(self):
        self.fake_curl(self.installer("claude"), before='echo "curl: (6) Could not resolve host: claude.ai" >&2\nexit 6')
        binary = self.hand_installed("claude")

        response = self.client.post("/api/admin/runtimes/claude/update", headers=HEADERS)

        self.assertEqual(response.status_code, 500)
        self.assertEqual(response.json()["detail"], "The claude installer exited with 6: curl: (6) Could not resolve host: claude.ai")
        launcher = self.bin / "home" / ".local" / "bin" / "claude"
        self.assertEqual(launcher.readlink(), binary)
        self.assertEqual([path.name for path in launcher.parent.iterdir()], ["claude"])

    def test_a_failed_download_fails_the_install(self):
        self.fake_curl(self.installer("claude"), before='echo "curl: (22) The requested URL returned error: 403" >&2\nexit 22')

        response = self.client.post("/api/admin/runtimes/claude/update", headers=HEADERS)

        self.assertEqual(response.status_code, 500)
        self.assertEqual(response.json()["detail"], "The claude installer exited with 22: curl: (22) The requested URL returned error: 403")

    def test_an_install_the_chats_cannot_find_is_an_error(self):
        self.fake_curl(self.installer("claude", into="$HOME/elsewhere"))

        response = self.client.post("/api/admin/runtimes/claude/update", headers=HEADERS)

        self.assertEqual(response.status_code, 500)
        self.assertTrue(response.json()["detail"].startswith(
            "The claude installer finished, but this server's chats still cannot find `claude` on their PATH: "), response.json())

    def test_an_install_holds_the_update_lock(self):
        started, go = self.bin / "started", self.bin / "go"
        self.fake_curl(self.installer("claude"), before=f": > {started}\nwhile [ ! -e {go} ]; do sleep 0.05; done")
        responses = []
        install = threading.Thread(target=lambda: responses.append(self.client.post("/api/admin/runtimes/claude/update", headers=HEADERS)))
        install.start()
        # Cleanups run last-in first-out: on a failure, release the installer before joining its thread.
        self.addCleanup(install.join)
        self.addCleanup(go.touch)
        for _ in range(200):
            if started.exists():
                break
            time.sleep(0.05)
        else:
            self.fail("the installer did not start")

        self.assertEqual(self.client.post("/api/admin/runtimes/codex/update", headers=HEADERS).status_code, 409)
        go.touch()
        install.join()
        self.assertEqual(responses[0].status_code, 200, responses[0].text)

    def test_installing_needs_curl_and_bash(self):
        tools = Path(tempfile.mkdtemp(dir=self.bin))
        self.chats_env(tools)

        response = self.client.post("/api/admin/runtimes/claude/update", headers=HEADERS)
        self.assertEqual(response.status_code, 404)
        self.assertEqual(response.json()["detail"], "The claude CLI is not installed on this server, and installing it needs curl and bash.")

        (tools / "bash").symlink_to("/bin/bash")
        response = self.client.post("/api/admin/runtimes/codex/update", headers=HEADERS)
        self.assertEqual(response.status_code, 404)
        self.assertEqual(response.json()["detail"], "The codex CLI is not installed on this server, and installing it needs curl.")

    def test_replacing_a_hand_installed_cli_needs_curl_and_bash(self):
        self.chats_env(Path(tempfile.mkdtemp(dir=self.bin)))
        self.hand_installed("codex")

        response = self.client.post("/api/admin/runtimes/codex/update", headers=HEADERS)

        self.assertEqual(response.status_code, 404)
        self.assertEqual(response.json()["detail"], (
            f"The codex CLI at {self.bin}/home/.local/bin/codex is an install `codex update` cannot manage, "
            "and installing it needs curl and bash."
        ))

    def test_a_cli_configured_as_a_missing_path_is_not_installed(self):
        tools = self.fake_curl(self.installer("claude"))
        configured = self.bin / "absent" / "claude"
        self.enterContext(patch.object(server, "CLAUDE_BIN", str(configured)))

        response = self.client.post("/api/admin/runtimes/claude/update", headers=HEADERS)

        self.assertEqual(response.status_code, 404)
        self.assertEqual(response.json()["detail"], f"The claude CLI is configured as {configured}, which does not exist on this server.")
        self.assertFalse((tools / "curl.log").exists())

    def test_install_then_update_cursor_using_its_own_launchers(self):
        tools = self.fake_curl(f"""
bin="$HOME/.local/bin"
release="$HOME/.local/share/cursor-agent/versions/2.0.0"
mkdir -p "$bin" "$release"
cat > "$release/cursor-agent" <<'EOF'
#!/bin/sh
case "$1" in
    --help) echo '{" ".join(server.CURSOR_REQUIRED_CLI_FLAGS)}' ;;
    about) echo 'About Cursor CLI' ;;
    --version) echo 2.0.0 ;;
    update) echo 'Cursor updated' ;;
esac
EOF
chmod 755 "$release/cursor-agent"
ln -s "$release/cursor-agent" "$bin/cursor-agent"
ln -s "$release/cursor-agent" "$bin/agent"
""")
        url = "/api/admin/runtimes/cursor/update"
        installed = self.client.post(url, headers=HEADERS)
        self.assertEqual(installed.status_code, 200, installed.text)
        self.assertEqual((tools / "curl.log").read_text(), "-fsSL https://cursor.com/install\n")
        self.assertEqual(installed.json()["action"], "install")
        self.assertEqual(installed.json()["diagnostic"]["version"], "2.0.0")
        updated = self.client.post(url, headers=HEADERS)
        self.assertEqual((updated.json()["action"], updated.json()["output"]), ("update", "Cursor updated"))

        # The native updater can relink both names. A user-owned sibling must survive.
        alias = self.bin / "home/.local/bin/agent"
        alias.unlink()
        alias.write_text("an unrelated launcher")
        collision = self.client.post(url, headers=HEADERS)
        self.assertEqual(collision.status_code, 409, collision.text)
        self.assertIn(str(alias), collision.json()["detail"])
        self.assertEqual(alias.read_text(), "an unrelated launcher")

    def test_cursor_can_update_an_old_identifiable_cli_but_never_an_unrelated_agent(self):
        tools = self.fake_curl("exit 1")
        agent = tools / "agent"
        for identity, expected in (("Another tool", 409), ("About Cursor CLI", 200)):
            with self.subTest(identity=identity):
                marker = self.bin / "updated"
                agent.write_text(f'#!/bin/sh\ncase "$1" in\nabout) echo "{identity}" ;;\nupdate) : > "{marker}" ;;\nesac\n')
                agent.chmod(0o755)
                response = self.client.post("/api/admin/runtimes/cursor/update", headers=HEADERS)
                self.assertEqual(response.status_code, expected, response.text)
                self.assertEqual(marker.exists(), expected == 200)
                self.assertFalse((tools / "curl.log").exists())

    def test_unknown_backend(self):
        self.assertEqual(self.client.post("/api/admin/runtimes/unknown/update", headers=HEADERS).status_code, 422)

    def test_missing_custom_cursor_launcher_does_not_install_another_binary(self):
        tools = self.fake_curl("exit 1")
        with patch.object(server, "CURSOR_BIN", "cursor-preview"):
            response = self.client.post("/api/admin/runtimes/cursor/update", headers=HEADERS)
        self.assertEqual(response.status_code, 404, response.text)
        self.assertIn("cursor-preview", response.json()["detail"])
        self.assertFalse((tools / "curl.log").exists())

    def test_requires_the_native_admin_token(self):
        self.cli("claude", "exit 0")
        for headers in ({}, {"X-AgentsDock-Token": "wrong"}, {"Authorization": "Bearer test-secret"},
                        {**HEADERS, "Origin": "https://example.com"}):
            response = self.client.post("/api/admin/runtimes/claude/update", headers=headers)
            self.assertIn(response.status_code, {401, 403}, headers)


if __name__ == "__main__":
    unittest.main()
