"""Install the hub-selected Linux Rust binary into a managed SSH installation."""
import base64
import fcntl
import gzip
import hashlib
import json
import math
import os
import re
import secrets
import shlex
import shutil
import signal
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from contextlib import closing, contextmanager
from pathlib import Path


def log(message):
    print(f"[AgentsDock setup] {message}", flush=True)


def replace(path, data, mode=0o600):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as stream:
        pending = Path(stream.name)
        stream.write(data)
    try:
        pending.chmod(mode)
        pending.replace(path)
    finally:
        pending.unlink(missing_ok=True)


def request(port, token, resource="health"):
    timeout = 6 if resource == "health" else 30
    req = urllib.request.Request(f"http://127.0.0.1:{port}/api/{resource}", headers={"X-AgentsDock-Token": token})
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(req, timeout=timeout) as response:
        return json.load(response)


def unit_action(*args):
    subprocess.run(["systemctl", "--user", *args], check=True, timeout=160, stdout=subprocess.DEVNULL)


def has_systemd_user():
    if not shutil.which("systemctl"):
        return False
    try:
        return subprocess.run(
            ["systemctl", "--user", "show-environment"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=10,
        ).returncode == 0
    except OSError:
        return False


def stop_pidfile_server(directory, port, binary=None):
    """Stop a non-systemd managed AgentsServer process tracked by server.pid."""
    pid_file = directory / "server.pid"
    pid = None
    if pid_file.is_file():
        try:
            pid = int(pid_file.read_text(encoding="utf-8", errors="replace").strip())
        except ValueError:
            pid = None
    if pid is not None and pid > 1 and pid != os.getpid():
        try:
            exe = Path(f"/proc/{pid}/exe").resolve()
            expected_dir = str((directory / "rust-releases").resolve())
            if binary is not None and exe != binary.resolve() and not str(exe).startswith(expected_dir + "/"):
                pid = None
        except OSError:
            pid = None
    if pid is not None:
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            pid = None
        if pid is not None:
            for _ in range(150):
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    break
                time.sleep(0.1)
            else:
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                time.sleep(0.2)
    # Clean up stale tmux session for this port if present so start.sh can recreate cleanly.
    if shutil.which("tmux"):
        subprocess.run(
            ["tmux", "kill-session", "-t", f"agentsdock-{port}"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )


def start_non_systemd_script(directory, port):
    return f"""#!/usr/bin/env bash
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/bin:$PATH"
set -a
. "$DIR/env"
set +a
mkdir -p "$DIR/logs"
sock="${{TMUX_TMPDIR:-/tmp}}/tmux-$(id -u)/default"
if [[ -S "$sock" ]] && ! tmux -S "$sock" list-sessions >/dev/null 2>&1; then rm -f "$sock"; fi
SESSION="agentsdock-{port}"
if command -v tmux >/dev/null 2>&1; then
  tmux kill-session -t "$SESSION" >/dev/null 2>&1 || true
  if tmux new-session -d -s "$SESSION" "exec bash '$DIR/run.sh'"; then
    exit 0
  fi
fi
nohup setsid bash "$DIR/run.sh" </dev/null >> "$DIR/logs/server.log" 2>&1 &
"""


def sync_env_file(env_path, directory, port, token, claude_token, home_dir=None):
    """Ensure managed hub-auth settings and hub Claude token are present in env without clobbering user entries."""
    existing_text = env_path.read_text(encoding="utf-8", errors="replace") if env_path.is_file() else ""
    lines = existing_text.splitlines()
    if not existing_text:
        lines = [
            f"export AGENTSDOCK_AGENT_TOKEN={token}",
            f"export AGENTSDOCK_AGENT_PORT={port}",
        ]
        if home_dir:
            lines.append(f"export HOME={shlex.quote(home_dir)}")
            lines.append(f"export AGENTSDOCK_AGENT_CWD={shlex.quote(home_dir)}")
    out = []
    hub_auth_val = "1"
    for line in lines:
        if re.match(r"^\s*(?:export\s+)?AGENTS_SERVER_CONFIG_DIR\s*=", line):
            continue
        if claude_token and re.match(r"^\s*(?:export\s+)?CLAUDE_CODE_OAUTH_TOKEN\s*=", line):
            continue
        m_hub = re.match(r"^\s*(?:export\s+)?AGENTSDOCK_HUB_PROVIDER_AUTH\s*=\s*['\"]?([01])['\"]?\s*$", line)
        if m_hub:
            hub_auth_val = m_hub.group(1)
            continue
        out.append(line)
    out.append(f"export AGENTS_SERVER_CONFIG_DIR={directory}")
    out.append(f"export AGENTSDOCK_HUB_PROVIDER_AUTH={hub_auth_val}")
    if claude_token:
        out.append(f"export CLAUDE_CODE_OAUTH_TOKEN={claude_token}")
    new_text = "\n".join(out) + "\n"
    if new_text == existing_text:
        return False
    replace(env_path, new_text.encode("utf-8"), 0o600)
    return True


def retire_stale_auth_relays(directory):
    """Signal any older hub_provider_auth.py relay holding the lock for this install so the deploying hub can bind."""
    uid = os.getuid()
    me = os.getpid()
    resolved = str(directory.resolve())
    proc_root = Path("/proc")
    if not proc_root.is_dir():
        return
    for entry in proc_root.iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if pid == me:
            continue
        try:
            if entry.stat().st_uid != uid:
                continue
            argv = (entry / "cmdline").read_bytes().split(b"\0")
            args = [a.decode("utf-8", errors="replace") for a in argv if a]
            if not any(Path(a).name == "hub_provider_auth.py" for a in args):
                continue
            if args and str(Path(args[-1]).resolve()) == resolved:
                os.kill(pid, signal.SIGTERM)
        except OSError:
            continue


def json_values_equal(left, right):
    """Compare JSON values exactly, allowing 1-ULP IEEE-754 float round-trip drift between Python and serde_json."""
    if type(left) is bool or type(right) is bool:
        return type(left) is type(right) and left == right
    if left == right:
        return True
    if (
        isinstance(left, (int, float))
        and isinstance(right, (int, float))
        and (isinstance(left, float) or isinstance(right, float))
    ):
        return math.isfinite(left) and math.isfinite(right) and math.isclose(left, right, rel_tol=1e-13, abs_tol=1e-12)
    if isinstance(left, dict) and isinstance(right, dict):
        return left.keys() == right.keys() and all(json_values_equal(left[k], right[k]) for k in left)
    if isinstance(left, list) and isinstance(right, list):
        return len(left) == len(right) and all(json_values_equal(a, b) for a, b in zip(left, right))
    return False


@contextmanager
def safe_temp_dir(prefix, directory):
    """Temporary directory whose cleanup ignores transient Lustre/NFS rmtree errors on any Python 3 version."""
    path = tempfile.mkdtemp(prefix=prefix, dir=directory)
    try:
        yield path
    finally:
        shutil.rmtree(path, ignore_errors=True)


def check_import(state, port, token):
    manifest = state / "sessions.json"
    sessions = json.loads(manifest.read_bytes()) if manifest.exists() else {}
    actual = request(port, token, "sessions?summary=true")["sessions"]
    if {s["id"] for s in actual} != set(sessions):
        raise RuntimeError("Rust and legacy chat IDs differ")
    total = 0
    with closing(sqlite3.connect((state / "agentsdock_v2.sqlite3").as_uri() + "?mode=ro", uri=True)) as db:
        if db.execute("PRAGMA quick_check").fetchall() != [("ok",)]:
            raise RuntimeError("Rust SQLite integrity check failed")
        for sid in sessions:
            if not re.fullmatch(r"[A-Za-z0-9_-]{1,128}", sid):
                raise RuntimeError("Invalid session ID in the legacy inventory")
            event_file = state / "sessions" / sid / "events.jsonl"
            if not event_file.exists():
                event_file = state / "events" / f"{sid}.jsonl"
            rows = dict(db.execute("SELECT seq,json FROM events WHERE session_id=?", (sid,)))
            max_visible_seq = 0
            if event_file.exists():
                with event_file.open() as events:
                    for line in events:
                        if not line.strip():
                            continue
                        original = json.loads(line)
                        if original.get("type") != "_event_sequence_checkpoint" and isinstance(original.get("seq"), int):
                            if original["seq"] > max_visible_seq:
                                max_visible_seq = original["seq"]
                        stored = json.loads(rows.pop(original["seq"], "null"))
                        if not isinstance(stored, dict):
                            raise RuntimeError(f"Rust history missing a row in {sid} at sequence {original['seq']}")
                        # Legacy tool outputs may be objects. Rust stores those as JSON strings.
                        if isinstance(original.get("output"), (dict, list)) and isinstance(stored.get("output"), str):
                            stored["output"] = json.loads(stored["output"])
                        for key, value in original.items():
                            if value is not None and not json_values_equal(stored.get(key), value):
                                raise RuntimeError(f"Rust history mismatch in {sid} at sequence {original['seq']} ({key})")
                        total += 1
            if rows:
                raise RuntimeError(f"Unexpected additional Rust events for {sid}")
            session_row = db.execute("SELECT json FROM sessions WHERE id=?", (sid,)).fetchone()
            stored_session = json.loads(session_row[0])
            for key, value in sessions[sid].items():
                if value is None or key == "running":
                    continue
                if key == "codex_thread_status" and isinstance(value, dict):
                    value = value.get("type")
                if key not in stored_session and (value is False or value == 0):
                    continue
                # On a hot preflight snapshot of an active chat, events.jsonl may be slightly ahead
                # of sessions.json's cached latest_event_seq; Rust import advances it to max_visible_seq.
                if (
                    key == "latest_event_seq"
                    and isinstance(value, int)
                    and max_visible_seq >= value
                    and stored_session.get(key) == max_visible_seq
                ):
                    continue
                if not json_values_equal(stored_session.get(key), value):
                    raise RuntimeError(f"Rust session metadata mismatch for {sid} ({key})")
    log(f"Verified {len(sessions)} chat IDs and {total} history events")
    return set(sessions)


# Large/legacy subdirs and retired SQLite sidecars under rust-state that a throwaway
# Rust->Rust canary never needs to verify /api/health and /api/sessions.
CANARY_SKIP_TOP_DIRS = frozenset({
    "files",
    "code_diffs",
    "canvases",
    "cross-server-attachments",
    "sessions",
    "events",
    "claude-native-probe",
    "cursor-shell",
    "cross_chat_authority",
    "chat_shares",
})
CANARY_SKIP_FILE_PREFIXES = (
    "host_health.jsonl",
    "history_search.sqlite3",
    "cross_chat.sqlite3",
    "side_chats.sqlite3",
    "secure-peer-client.sqlite3",
    "agents.db",
)
PROGRESS_HEARTBEAT_SECONDS = 15.0


def _copy_with_heartbeat(source, dest, heartbeat):
    """Copy a regular file in chunks, calling heartbeat() periodically so SSH never hits idle timeout."""
    if os.path.islink(source):
        os.symlink(os.readlink(source), dest)
        return dest
    size = Path(source).stat().st_size
    if size < 8 * 1024 * 1024:
        shutil.copy2(source, dest)
        heartbeat(Path(source).name)
        return dest
    copied = 0
    with open(source, "rb") as src_f, open(dest, "wb") as dst_f:
        while True:
            chunk = src_f.read(4 * 1024 * 1024)
            if not chunk:
                break
            dst_f.write(chunk)
            copied += len(chunk)
            pct = int(copied * 100 / size) if size else 100
            heartbeat(f"{Path(source).name} ({pct}%)")
    shutil.copystat(source, dest)
    return dest


def _make_heartbeat(prefix):
    last = [time.monotonic()]

    def beat(detail):
        now = time.monotonic()
        if now - last[0] >= PROGRESS_HEARTBEAT_SECONDS:
            last[0] = now
            log(f"{prefix}: {detail}…")

    return beat


def copy_state_file(source, dest, heartbeat=None):
    src_path = Path(source)
    if src_path.suffix in (".db", ".sqlite", ".sqlite3") and src_path.stat().st_size:
        with open(source, "rb") as f:
            sqlite_file = f.read(16) == b"SQLite format 3\x00"
        if sqlite_file:
            beat = heartbeat or _make_heartbeat("Staging state")

            def _progress(_status, remaining, total):
                if total:
                    pct = int((total - remaining) * 100 / total)
                    beat(f"{src_path.name} ({pct}%)")

            with closing(sqlite3.connect(src_path.resolve().as_uri() + "?mode=ro", uri=True, timeout=30.0)) as reader:
                with closing(sqlite3.connect(dest, timeout=30.0)) as writer:
                    reader.backup(writer, pages=512, sleep=0.05, progress=_progress)
            shutil.copymode(source, dest)
            return dest
    if heartbeat is not None:
        return _copy_with_heartbeat(source, dest, heartbeat)
    return shutil.copy2(source, dest)


def _choose_canary_parent(state_dir, fallback_dir):
    """Prefer local /tmp for throwaway Rust->Rust canaries so SQLite backup/WAL never stalls on Lustre/NFS."""
    tmp_dir = Path(tempfile.gettempdir())
    try:
        if not tmp_dir.is_dir() or not os.access(tmp_dir, os.W_OK | os.X_OK):
            return fallback_dir
        needed = 512 * 1024 * 1024
        if Path(state_dir).is_dir():
            db_bytes = sum(
                entry.stat().st_size
                for entry in Path(state_dir).iterdir()
                if entry.is_file() and entry.name.startswith(("agentsdock_v2.sqlite3", "agentsdock_hub_meta.sqlite3"))
            )
            needed = max(needed, db_bytes * 2 + 256 * 1024 * 1024)
        if shutil.disk_usage(tmp_dir).free >= needed:
            return tmp_dir
    except OSError:
        pass
    return fallback_dir


def backup_rust_state(source_dir, dest_dir):
    """Snapshot mutable top-level files (SQLite DBs, WAL/SHM, JSON metadata) of stopped rust-state.

    Avoids walking tens of thousands of immutable files in files/, code_diffs/, or legacy
    sessions/ on NFS/Lustre; restore_rust_state() restores these exact files in place on rollback.
    """
    dest = Path(dest_dir)
    dest.mkdir(mode=0o700, parents=True, exist_ok=True)
    beat = _make_heartbeat("Backing up state for rollback")
    for entry in sorted(Path(source_dir).iterdir(), key=lambda p: p.name):
        try:
            st = entry.lstat()
        except OSError:
            continue
        if stat.S_ISDIR(st.st_mode) or stat.S_ISSOCK(st.st_mode) or entry.name.endswith(".sock"):
            continue
        if entry.name.startswith("host_health.jsonl"):
            continue
        _copy_with_heartbeat(entry, dest / entry.name, beat)


def restore_rust_state(backup_dir, state_dir):
    """Restore snapshotted mutable top-level files after a failed Rust->Rust cutover."""
    backup = Path(backup_dir)
    state = Path(state_dir)
    for entry in list(state.iterdir()):
        if entry.is_file() and entry.name.endswith(("-wal", "-shm")):
            entry.unlink(missing_ok=True)
    for entry in backup.iterdir():
        if entry.is_file() or entry.is_symlink():
            dest = state / entry.name
            dest.unlink(missing_ok=True)
            shutil.copy2(entry, dest, follow_symlinks=False)


def stage(binary, legacy, state, token, migrate):
    # The canary may open SQLite databases and reap orphaned providers. It must own an isolated snapshot and home.
    if legacy.is_dir():
        log("Staging isolated state snapshot for Rust canary…")
        legacy_root = os.path.abspath(os.fspath(legacy))
        beat = _make_heartbeat("Staging canary state")
        base_ignore = shutil.ignore_patterns(
            "helper.sock", "provider-children.json", "provider-children.lock", "*.sock", "*-wal", "*-shm",
        )

        def stage_ignore(directory, names):
            ignored = set(base_ignore(directory, names))
            if not migrate and os.path.abspath(os.fspath(directory)) == legacy_root:
                for name in names:
                    if name in CANARY_SKIP_TOP_DIRS or name.startswith(CANARY_SKIP_FILE_PREFIXES):
                        ignored.add(name)
            return ignored

        shutil.copytree(
            legacy,
            state,
            symlinks=True,
            copy_function=lambda s, d: copy_state_file(s, d, heartbeat=beat),
            ignore=stage_ignore,
        )
    else:
        state.mkdir(mode=0o700)
    state.chmod(0o700)
    log("Starting Rust canary verification…")
    with safe_temp_dir(".canary-", state.parent) as tmp:
        # load-bearing: AGENTSDOCK_CANARY_MODE=1 disables background daemons in new Rust builds;
        # stashing queues/ and masking jobs_state.json prevents overdue jobs/queued turns from executing
        # in staged pre-canary-mode 2.0.0-beta.1 binaries without altering SQLite jobs.json import.
        stashed_queues = Path(tmp) / "stashed-queues"
        stashed_jobs_state = Path(tmp) / "stashed-jobs_state.json"
        queues_path = state / "queues"
        jobs_state_path = state / "jobs_state.json"
        if queues_path.exists():
            queues_path.rename(stashed_queues)
        if jobs_state_path.exists():
            jobs_state_path.rename(stashed_jobs_state)
        jobs_state_path.write_text('{"jobs":[]}', encoding="utf-8")
        output = Path(tmp) / "startup.log"
        proc = None
        try:
            with output.open("wb") as log_file:
                env = {
                    "HOME": tmp,
                    "PATH": "/usr/bin:/bin",
                    "AGENTSDOCK_AGENT_TOKEN": token,
                    "AGENTSDOCK_STATE_DIR": str(state),
                    "AGENTSDOCK_CANARY_MODE": "1",
                }
                proc = subprocess.Popen([binary, "--http", "127.0.0.1:0", "--quic", "127.0.0.1:0", "--state-dir", state],
                                        cwd=tmp, env=env, stdout=log_file, stderr=subprocess.STDOUT)
            for _ in range(600):
                match = re.search(rb"http=127\.0\.0\.1:(\d+)", output.read_bytes())
                if match:
                    break
                if proc.poll() is not None:
                    raise RuntimeError("Rust canary exited before becoming ready")
                time.sleep(.1)
            else:
                raise RuntimeError("Rust canary startup timed out")
            port = int(match[1])
            health = request(port, token)
            if not health.get("ok") or not health.get("auth_required") or not health["server_version"].startswith("2."):
                raise RuntimeError("Rust canary version or authentication check failed")
            ids = check_import(state, port, token) if migrate else {s["id"] for s in request(port, token, "sessions")["sessions"]}
            return health, ids
        finally:
            if proc is not None:
                proc.terminate()
                try:
                    proc.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
            jobs_state_path.unlink(missing_ok=True)
            if stashed_jobs_state.exists():
                stashed_jobs_state.rename(jobs_state_path)
            if stashed_queues.exists():
                stashed_queues.rename(queues_path)


def install():
    os.umask(0o077)
    directory = Path(sys.argv[1]).expanduser().resolve()
    port = int(sys.argv[2])
    home_dir = sys.argv[3].strip() if len(sys.argv) > 3 and sys.argv[3].strip() else None
    if not (0 < port < 65536 and directory.is_dir() and directory.stat().st_uid == os.getuid()):
        raise RuntimeError("Invalid remote installation directory or port")
    directory.chmod(stat.S_IMODE(directory.stat().st_mode) & ~0o022)
    os.chdir(directory)
    lock = open(".rust-install.lock", "a")
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    sha = os.environ["AGENTSDOCK_RUST_SHA256"]
    proof = os.environ["AGENTSDOCK_HUB_PROOF"]
    claude_token = os.environ.get("AGENTSDOCK_CLAUDE_TOKEN", "").strip()
    relay_b64 = os.environ.get("AGENTSDOCK_HUB_AUTH_RELAY_B64", "").strip()
    claude_acct_b64 = os.environ.get("AGENTSDOCK_CLAUDE_ACCOUNT_B64", "").strip()
    if not all(re.fullmatch("[a-f0-9]{64}", v) for v in (sha, proof)):
        raise RuntimeError("Invalid release digest or hub proof")
    if relay_b64:
        relay_bytes = base64.b64decode(relay_b64.encode("ascii"))
        replace(directory / "hub_provider_auth.py", relay_bytes, 0o600)
    if claude_acct_b64:
        acct_bytes = base64.b64decode(claude_acct_b64.encode("ascii"))
        if len(acct_bytes) <= 16384:
            parsed_acct = json.loads(acct_bytes.decode("utf-8"))
            if isinstance(parsed_acct, dict):
                replace(directory / "claude-hub-account.json", acct_bytes, 0o600)
    releases = directory / "rust-releases"
    release = releases / sha
    release.mkdir(mode=0o700, parents=True, exist_ok=True)
    binary = release / "agentsdock-server-rs"
    with gzip.open("upload.tgz", "rb") as src:
        data = src.read(256 * 1024 * 1024 + 1)
    if len(data) > 256 * 1024 * 1024 or hashlib.sha256(data).hexdigest() != sha or not data.startswith(b"\x7fELF"):
        raise RuntimeError("Uploaded Linux executable failed verification")
    if not binary.exists() or hashlib.sha256(binary.read_bytes()).hexdigest() != sha:
        replace(binary, data, 0o700)
    del data
    name = "agentsdock-rust-" + hashlib.sha256(os.fsencode(directory)).hexdigest()[:12] + ".service"
    use_systemd = has_systemd_user()
    unit_path = Path.home() / ".config/systemd/user" / name
    if use_systemd:
        unit_path.parent.mkdir(parents=True, exist_ok=True)
    state = directory / "rust-state"
    legacy = directory / "state"
    was_rust = (directory / "rust-current").is_symlink()
    if was_rust != state.is_dir():
        raise RuntimeError("Incomplete Rust installation; inspect state and current release before retrying")
    env_path = directory / "env"
    had_env = env_path.is_file()
    # The existing bootstrap writes either shell exports or plain assignments.
    token = ""
    if had_env:
        for line in env_path.read_text().splitlines():
            m = re.match(r"^\s*(?:export\s+)?AGENTSDOCK_AGENT_TOKEN\s*=\s*(.*)$", line)
            if m:
                values = shlex.split(m[1], comments=True)
                token = values[0] if len(values) == 1 else ""
        if not token:
            raise RuntimeError("Existing installation has no valid server token")
    else:
        token = secrets.token_urlsafe(32)
    saved = Path(tempfile.mkdtemp(prefix="rollback-", dir=releases))
    originals = [env_path, directory / "run.sh", directory / "start.sh", directory / ".hub-provider-proof"]
    if use_systemd:
        originals.append(unit_path)
    for path in originals:
        if path.is_file():
            shutil.copy2(path, saved / path.name)
    old_link = os.readlink("rust-current") if was_rust else None
    previous = None
    if had_env:
        try:
            previous = request(port, token)
        except OSError:
            previous = None
    if previous:
        old_ids = {s["id"] for s in request(port, token, "sessions?summary=true")["sessions"]}
    elif not was_rust and (legacy / "sessions.json").is_file():
        old_ids = set(json.loads((legacy / "sessions.json").read_bytes()))
    else:
        old_ids = set()
    if previous and (previous.get("active") or previous.get("queued")) and not os.environ.get("AGENTSDOCK_DEPLOY_FORCE"):
        raise RuntimeError("Remote has running or queued turns; retry once idle")
    if was_rust and previous and Path(old_link).resolve() == release and previous["server_version"].startswith("2."):
        env_changed = sync_env_file(env_path, directory, port, token, claude_token, home_dir=home_dir)
        if env_changed:
            if use_systemd:
                unit_action("restart", name)
            else:
                stop_pidfile_server(directory, port, binary=binary)
                subprocess.run(["bash", str(directory / "start.sh")], check=True, timeout=30)
            for _ in range(160):
                try:
                    new = request(port, token)
                    if (new.get("ok") and new.get("auth_required") and new["server_version"] == previous["server_version"]
                            and new["server_identity"] == previous["server_identity"]):
                        break
                except OSError:
                    pass
                time.sleep(.25)
            else:
                raise RuntimeError("The production Rust service did not become healthy after updating env")
            log("Updated managed Rust environment and retained live state")
        else:
            log("Verified the current Rust release and retained its live state")
            new = previous
    else:
        stage_parent = _choose_canary_parent(state, directory) if was_rust else directory
        with safe_temp_dir(".rust-stage-", stage_parent) as temp:
            pre, ids = stage(binary, state if was_rust else legacy, Path(temp) / "state", token, not was_rust)
            if ids != old_ids or (previous and previous["server_identity"] != pre["server_identity"]):
                raise RuntimeError("Canary identity or sessions differ from the incumbent; no cutover performed")
        log("Rust canary passed; switching the managed service")
        stopped = False
        new_unit = False
        try:
            if was_rust:
                if use_systemd:
                    unit_action("stop", name)
                else:
                    stop_pidfile_server(directory, port)
                stopped = True
                log("Backing up rust-state before binary cutover…")
                backup_rust_state(state, saved / "rust-state")
            elif previous:
                # Uses the existing bootstrap's verified state owner, idle check, and pidfd drain.
                venv_py = directory / "server/.venv/bin/python"
                drain_py = str(venv_py) if venv_py.is_file() else sys.executable
                cmd = [drain_py, str(directory / "server/remote_deploy_drain.py"), str(port), str(port)]
                if os.environ.get("AGENTSDOCK_DEPLOY_FORCE"):
                    cmd.append("force")
                subprocess.run(cmd, env=os.environ | {"AGENTSDOCK_STATE_DIR": str(legacy), "AGENTSDOCK_AGENT_TOKEN": token}, check=True)
                stopped = True
            if not was_rust:
                # Recopy offline so turns saved between preflight and the drain are included.
                with safe_temp_dir(".rust-import-", directory) as temp:
                    fresh = Path(temp) / "state"
                    pre, ids = stage(binary, legacy, fresh, token, True)
                    if previous and pre["server_identity"] != previous["server_identity"]:
                        raise RuntimeError("Server identity changed while draining")
                    fresh.rename(state)
            sync_env_file(env_path, directory, port, token, claude_token, home_dir=home_dir)
            pending = directory / ".next-rust"
            pending.unlink(missing_ok=True)
            pending.symlink_to(release)
            pending.replace("rust-current")
            if use_systemd:
                wrapper = """#!/bin/bash
set -e
cd "$(dirname "$0")"
set -a
. ./env
set +a
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/bin:$PATH"
export AGENTSDOCK_STATE_DIR="$PWD/rust-state" AGENTS_SERVER_CONFIG_DIR="$PWD"
unset AGENTSDOCK_SSH_WORKER_DIR
echo $$ > server.pid
exec "$PWD/rust-current/agentsdock-server-rs" --state-dir "$PWD/rust-state" --http "127.0.0.1:$AGENTSDOCK_AGENT_PORT" --quic "127.0.0.1:0"
"""
                replace(directory / "run.sh", wrapper.encode(), 0o700)
                replace(directory / "start.sh", f"#!/bin/sh\nexec systemctl --user start {name}\n".encode(), 0o700)
                replace(unit_path, f"[Unit]\nDescription=AgentsDock managed Rust server\n[Service]\nExecStart=/bin/bash {directory}/run.sh\nRestart=on-failure\nUMask=0077\nTimeoutStopSec=145\n[Install]\nWantedBy=default.target\n".encode())
                unit_action("daemon-reload")
                new_unit = True
                unit_action("enable", "--now", name)
            else:
                (directory / "logs").mkdir(mode=0o700, exist_ok=True)
                wrapper = """#!/bin/bash
set -e
cd "$(dirname "$0")"
set -a
. ./env
set +a
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/bin:$PATH"
export AGENTSDOCK_STATE_DIR="$PWD/rust-state" AGENTS_SERVER_CONFIG_DIR="$PWD"
unset AGENTSDOCK_SSH_WORKER_DIR
mkdir -p "$PWD/logs"
echo $$ > "$PWD/server.pid"
exec "$PWD/rust-current/agentsdock-server-rs" --state-dir "$PWD/rust-state" --http "127.0.0.1:$AGENTSDOCK_AGENT_PORT" --quic "127.0.0.1:0" >> "$PWD/logs/server.log" 2>&1
"""
                replace(directory / "run.sh", wrapper.encode(), 0o700)
                replace(directory / "start.sh", start_non_systemd_script(directory, port).encode(), 0o700)
                new_unit = True
                subprocess.run(["bash", str(directory / "start.sh")], check=True, timeout=30)
            for _ in range(160):
                try:
                    new = request(port, token)
                    if (new.get("ok") and new.get("auth_required") and new["server_version"] == pre["server_version"]
                            and new["server_identity"] == pre["server_identity"]):
                        break
                except OSError:
                    pass
                time.sleep(.25)
            else:
                raise RuntimeError("The production Rust service did not become healthy")
            if use_systemd:
                pid = int(subprocess.check_output(["systemctl", "--user", "show", "-p", "MainPID", "--value", name], text=True))
            else:
                pid = int((directory / "server.pid").read_text(encoding="utf-8").strip())
            if pid <= 0 or Path(f"/proc/{pid}/exe").resolve() != binary:
                raise RuntimeError("Managed supervisor did not start the selected release")
            if ids != {s["id"] for s in request(port, token, "sessions?summary=true")["sessions"]}:
                raise RuntimeError("Post-cutover chat inventory differs")
        except BaseException:
            if new_unit:
                if use_systemd:
                    unit_action("stop", name)
                    if not was_rust:
                        subprocess.run(["systemctl", "--user", "disable", name], stdout=subprocess.DEVNULL)
                else:
                    stop_pidfile_server(directory, port)
            for path in originals:
                backup = saved / path.name
                if backup.is_file():
                    replace(path, backup.read_bytes(), stat.S_IMODE(backup.stat().st_mode))
                elif path.exists():
                    path.unlink()
            if stopped or not had_env:
                link = directory / "rust-current"
                link.unlink(missing_ok=True)
                if was_rust:
                    link.symlink_to(old_link)
                if state.exists():
                    if was_rust and (saved / "rust-state").is_dir():
                        restore_rust_state(saved / "rust-state", state)
                    elif not was_rust:
                        state.rename(saved / "failed-state")
                if use_systemd:
                    unit_action("daemon-reload")
                if had_env:
                    subprocess.run(["bash", str(directory / "start.sh")], check=True)
            raise
    replace(directory / ".hub-provider-proof", proof.encode())
    retire_stale_auth_relays(directory)
    (directory / "upload.tgz").unlink(missing_ok=True)
    log(f"Rust {new['server_version']} is serving port {port}")
    # The authenticated SSH worker consumes this private receipt and omits it from the public job log.
    print("AGENTSDOCK_SETUP_RESULT=" + json.dumps({"server_url": f"http://127.0.0.1:{port}", "access_token": token,
          "service": "ssh-tunnel", "server_version": new["server_version"], "remote_port": port, "install_dir": str(directory)}))


if __name__ == "__main__":
    install()
