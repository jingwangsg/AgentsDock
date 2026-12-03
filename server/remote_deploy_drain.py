"""Stop a bootstrap-managed SSH server before its source is replaced: once its work has finished, or while
it runs when the user confirmed that."""
from contextlib import ExitStack
import errno
import fcntl
import json
import os
from pathlib import Path
import platform
import signal
import socket
import subprocess
import sys
import time
import uuid

from execution_http import request_json
from server_instances import exclusive_lock

# How long a deploy nobody confirmed waits for running work. A goal or a background task can run for hours:
# without a limit it holds the deploy, and in Update & redeploy all every later server and the hub restart.
IDLE_WAIT_SECONDS = 600
# How long the signaled server may take to exit. A confirmed deploy signals a server with running turns and open
# streams, which may use its whole graceful shutdown budget in agent_server.py: uvicorn's window, every bounded
# lifespan phase and the margin of its restart watchdog, DEFAULT_UVICORN_GRACEFUL_SHUTDOWN_SECONDS (20) +
# SERVER_SHUTDOWN_PHASE_COUNT (20) * SERVER_SHUTDOWN_PHASE_TIMEOUT_SECONDS (5) + 5 = 125 s.
# Past this wait the deploy ends the process with SIGKILL and goes on, as the server's own restart does after
# that budget (force_kill_managed_server_after_deadline); a signal from outside does not arm that watchdog. A
# deploy that failed here instead would leave the install with a server that is exiting and none started after it.
# The process is the one verified before SIGTERM: the owner of the state lock, on Linux signaled through its pidfd
# when the Python runtime and kernel provide pidfd_open/pidfd_send_signal.
# What a killed server leaves, the start that follows handles: turns without a terminal event are closed as
# interrupted (recover_abandoned_turns_after_start), and a Codex app-server left running in its own session is
# reaped (sweep_orphaned_provider_children). Session list writes its shutdown had not flushed yet are lost.
STOP_WAIT_SECONDS = 130
# How long the state lock may stay held after that SIGKILL before the deploy fails. The kernel releases it as
# the process goes: 10 ms measured for a 400 MB server with its state on a local disk (2026-11-29). 20 s is room
# for a loaded host and for a state directory on network storage (Lustre, NFS), where the release goes through
# the storage's lock service and was not measured. The lock is looked at every 0.1 s, so the usual case costs none of it.
KILL_WAIT_SECONDS = 20


def state_locked(lock_path):
    """The serving process holds this lock through startup and shutdown, even with its port closed."""
    try:
        handle = lock_path.open("r+b")
    except FileNotFoundError:
        return False
    with handle:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        return False


def state_owner(lock_path):
    if sys.platform == "darwin":
        found = subprocess.run(
            ["/usr/sbin/lsof", "-nP", "-t", "--", str(lock_path)], capture_output=True, text=True, check=False, timeout=5,
        )
        # lsof exits 1 without any output when no process has the file open: no owner, not a failed lookup
        # (a server that exited since the last look at the lock). A lookup that failed prints its reason.
        if found.returncode and (found.returncode != 1 or found.stdout.strip() or found.stderr.strip()):
            found.check_returncode()
        owners = found.stdout.split()
    else:
        # A shared install may have the same port in several network namespaces.
        # Restrict the PID lookup to AgentsServer processes with this exact inode open.
        pids = subprocess.run(["pgrep", "-u", str(os.getuid()), "-f", r"agent_server[.]py serve"],
                              capture_output=True, text=True, check=False, timeout=5).stdout.split()
        owners = []
        for candidate in pids:
            try:
                if any(fd.exists() and fd.samefile(lock_path) for fd in Path(f"/proc/{int(candidate)}/fd").iterdir()):
                    owners.append(candidate)
            except FileNotFoundError:
                continue
    if len(owners) != 1 or int(owners[0]) <= 1:
        raise RuntimeError("Could not identify the process holding this installation's state lock.")
    return int(owners[0])


def busy(snapshot):
    blockers = snapshot["capabilities"]["server_restart"]["blocker_snapshot"]
    # This cutover signals only one process, so tmux/systemd cgroup membership is irrelevant.
    counts = [blockers[name] for name in ("active_count", "provider_background_count", "restart_blocking_queued_count",
                                          "server_maintenance_count", "mutation_count", "deleting_session_count")]
    counts.append(snapshot["claude_stop_fence_count"])
    if any(type(count) is not int or count < 0 for count in counts) or type(blockers["codex_goals_reconfiguring"]) is not bool:
        raise RuntimeError("The running server could not verify its work counts.")
    return any(counts) or blockers["codex_goals_reconfiguring"] or blockers.get("snapshot_degraded")


def restore_status(status, journal):
    from update_runner import atomic_json, server_update_status_lock

    with server_update_status_lock(status):
        if journal.exists():
            saved = json.loads(journal.read_bytes())
            current = json.loads(status.read_bytes()) if status.exists() else {}
            if current.get("update_id") == saved["owner"]:
                if saved["previous"] is None:
                    status.unlink()
                else:
                    atomic_json(status, saved["previous"])
            journal.unlink()


def require_free_port(port):
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=5):
            raise RuntimeError("The port is occupied by a process outside this installation.")
    except ConnectionRefusedError:
        pass


def stop_when_idle(port, state, token, new_port, force=False):
    """force: the user confirmed that running work stops. Only the wait for it is skipped; the admission
    fence and the checks on the signaled process stay."""
    state = state.resolve()
    state_lock = state / ".server-process.lock"
    status = state / "admin/server-update.json"
    journal = status.with_name(".remote-deploy-previous.json")
    with exclusive_lock(state / ".remote-deploy.lock"), ExitStack() as resources:
        if journal.exists():
            restore_status(status, journal)
        if port != new_port:
            require_free_port(new_port)
        if not state_locked(state_lock):
            require_free_port(port)
            return
        pid = state_owner(state_lock)

        from update_runner import atomic_json, server_update_status_lock, utc_now

        # load-bearing: uv's standalone Linux CPython builds (python-build-standalone) are compiled
        # without SYS_pidfd_open/SYS_pidfd_send_signal, and older kernels or seccomp policies can
        # refuse pidfd_open with ENOSYS/EPERM. Use pidfd when available; otherwise fall back to the
        # verified state_owner check + os.kill path used on macOS.
        pidfd = None
        pidfd_open = getattr(os, "pidfd_open", None)
        pidfd_send_signal = getattr(signal, "pidfd_send_signal", None)
        if sys.platform.startswith("linux") and pidfd_open is not None and pidfd_send_signal is not None:
            try:
                pidfd = pidfd_open(pid)
            except OSError as exc:
                if exc.errno not in (errno.ENOSYS, errno.EPERM):
                    raise
        if pidfd is not None:
            resources.callback(os.close, pidfd)

        def check_owner():
            if state_owner(state_lock) != pid:
                raise RuntimeError("The server owning this installation changed during deployment.")

        def signal_server(signum):
            check_owner()
            if pidfd is None:
                os.kill(pid, signum)
            else:
                try:
                    pidfd_send_signal(pidfd, signum)
                except OSError as exc:
                    if exc.errno != errno.ENOSYS:
                        raise
                    os.kill(pid, signum)

        def health():
            snapshot = request_json(f"http://127.0.0.1:{port}/api/health", token, expected_pid=pid,
                                    platform=platform.system(), verify_owner=check_owner, timeout=20)
            if snapshot.get("ok") is not True or Path(snapshot["state_dir"]).resolve() != state:
                raise RuntimeError("The responding server does not own this installation.")
            return snapshot

        snapshot = health()
        instance = snapshot["server_instance_id"]
        if not instance:
            raise RuntimeError("The responding server has no instance identity.")
        owner = "remote-deploy-" + uuid.uuid4().hex
        deadline = time.monotonic() + IDLE_WAIT_SECONDS
        while True:
            if snapshot["server_instance_id"] != instance:
                raise RuntimeError("The server instance changed during deployment.")
            if force or not busy(snapshot):
                # Wait for active runs before closing admission: an existing turn may itself need
                # authenticated server mutations to finish. A second snapshot covers admission races.
                try:
                    with server_update_status_lock(status):
                        previous = json.loads(status.read_bytes()) if status.exists() else None
                        if (previous or {}).get("phase", "idle") not in {
                            "idle", "current", "complete", "failed", "available", "unavailable", "cancelled",
                        } or (previous or {}).get("_activation_recovery") or (previous or {}).get("_execution_handoff"):
                            raise RuntimeError("Another update owns the running server.")
                        atomic_json(journal, {"owner": owner, "previous": previous})
                        atomic_json(status, {"phase": "starting", "update_id": owner, "updated_at": utc_now()})
                    fenced = health()
                    if (fenced["server_instance_id"] != instance or fenced["server_update"]["phase"] != "starting"
                            or fenced["server_update"]["update_id"] != owner):
                        raise RuntimeError("The running server did not acknowledge the deployment fence.")
                    if force or not busy(fenced):
                        # The incumbent can reconcile an abandoned update after its startup grace.
                        # Recheck ownership under its writer lock before signaling the verified process.
                        with server_update_status_lock(status):
                            current = json.loads(status.read_bytes())
                            if current.get("phase") != "starting" or current.get("update_id") != owner:
                                raise RuntimeError("The deployment lost its admission fence.")
                            signal_server(signal.SIGTERM)
                        for _ in range(STOP_WAIT_SECONDS):
                            if not state_locked(state_lock):
                                return
                            time.sleep(1)
                        if not state_locked(state_lock):  # it exited during the last second
                            return
                        try:
                            signal_server(signal.SIGKILL)
                        except (RuntimeError, ProcessLookupError):
                            if state_locked(state_lock):
                                raise
                            return  # it exited by itself between the last look and the signal
                        ended_by = time.monotonic() + KILL_WAIT_SECONDS
                        # The lock is looked at after every pause, the last one included, before the deploy fails.
                        while state_locked(state_lock):
                            if time.monotonic() >= ended_by:
                                raise RuntimeError("The server process could not be stopped; leaving its installation in place.")
                            time.sleep(0.1)
                        print(f"[AgentsDock setup] The server did not stop within {STOP_WAIT_SECONDS} s and was ended", flush=True)
                        return
                finally:
                    restore_status(status, journal)
            if time.monotonic() >= deadline:
                # SystemExit prints only this line: the hub reports a failed deploy's last output line as its error.
                raise SystemExit(f"Running work did not finish within {IDLE_WAIT_SECONDS // 60} minutes; "
                                 "this server was not redeployed.")
            print("[AgentsDock setup] Waiting for running work before redeploy", flush=True)
            time.sleep(5)
            snapshot = health()


if __name__ == "__main__":
    def interrupted(_signum, _frame):
        raise SystemExit(1)

    signal.signal(signal.SIGHUP, interrupted)
    signal.signal(signal.SIGTERM, interrupted)
    stop_when_idle(int(sys.argv[1]), Path(os.environ.get("AGENTSDOCK_STATE_DIR") or "state"),
                   os.environ.get("AGENTSDOCK_AGENT_TOKEN", ""), int(sys.argv[2]), force=sys.argv[3:] == ["force"])
