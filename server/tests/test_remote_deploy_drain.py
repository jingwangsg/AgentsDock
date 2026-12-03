"""Exercise the SSH deploy's OS process identity, real health transport and on-disk admission fence."""
import contextlib
import errno
import io
import json
import os
from pathlib import Path
import re
import select
import signal
import socket
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
import remote_deploy_drain  # noqa: E402

# Mirror the old bootstrap launcher and its state lock. Commands on other PIDs may match it too.
INCUMBENT = """
import fcntl, json, signal, sys, time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
state = Path.cwd()
lock = (state / ".server-process.lock").open("w")
fcntl.flock(lock, fcntl.LOCK_EX)
status = state / "admin/server-update.json"
class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def do_GET(self):
        if self.headers.get("Authorization") != "Bearer test-token":
            self.send_error(401)
            return
        update = json.loads(status.read_bytes()) if status.exists() else {}
        if update.get("phase") == "starting":
            (state / "fenced").touch()
            while (state / "hold-response").exists():
                time.sleep(0.02)
        counts = dict.fromkeys(("active_count", "provider_background_count", "restart_blocking_queued_count",
                                "server_maintenance_count", "mutation_count", "deleting_session_count"), 0)
        counts.update(codex_goals_reconfiguring=False, provider_background_count=int((state / "busy").exists()))
        data = {"ok": True, "state_dir": str(state), "server_instance_id": "incumbent",
                "claude_stop_fence_count": 0, "server_update": update,
                "capabilities": {"server_restart": {"blocker_snapshot": counts}}}
        if (state / "no-work-counts").exists():
            del data["claude_stop_fence_count"], data["capabilities"]
        data = json.dumps(data).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
def stop(*args):
    (state / ("interrupted" if (state / "busy").exists() else "stopped")).touch()
    if (state / "ignore-stop").exists():
        return
    if (state / "slow-stop").exists():
        time.sleep(float((state / "slow-stop").read_text()))
    sys.exit(0)
signal.signal(signal.SIGTERM, stop)
server = HTTPServer(("127.0.0.1", 0), Handler)
print(server.server_port, flush=True)
server.serve_forever()
"""


class RemoteDeployDrainTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.state = Path(temp.name).resolve()
        (self.state / "admin").mkdir()
        self.status = self.state / "admin/server-update.json"
        self.previous = {"phase": "available", "target_version": "2.0", "attempt_history": [{"update_id": "old"}]}
        self.status.write_text(json.dumps(self.previous))
        script = self.state / "agent_server.py"
        script.write_text(INCUMBENT)
        self.server = subprocess.Popen([sys.executable, script, "serve"], cwd=self.state, stdout=subprocess.PIPE,
                                       stderr=subprocess.DEVNULL, text=True)
        self.addCleanup(self.cleanup_process, self.server)
        self.port = self.server.stdout.readline().strip()

    @staticmethod
    def cleanup_process(process):
        if process.poll() is None:
            process.kill()
        process.communicate(timeout=10)

    def deploy(self, token="test-token", new_port=None, force=False):
        child = subprocess.Popen([sys.executable, ROOT / "remote_deploy_drain.py", self.port, str(new_port or self.port),
                                  *(["force"] if force else [])],
                                 env={**os.environ, "AGENTSDOCK_STATE_DIR": str(self.state),
                                      "AGENTSDOCK_AGENT_TOKEN": token},
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(self.cleanup_process, child)
        return child

    def test_busy_work_finishes_before_stop(self):
        busy = self.state / "busy"
        busy.touch()
        child = self.deploy()
        self.assertTrue(select.select([child.stdout], [], [], 25)[0], "No deploy progress")
        self.assertIn("Waiting for running work", child.stdout.readline())
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)
        self.assertIsNone(self.server.poll())
        busy.unlink()
        _, stderr = child.communicate(timeout=35)
        self.assertEqual(child.returncode, 0, stderr)
        self.assertTrue((self.state / "stopped").is_file())
        self.assertFalse((self.state / "interrupted").exists())
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)

    def test_a_confirmed_deploy_stops_busy_work_without_waiting(self):
        (self.state / "busy").touch()
        child = self.deploy(force=True)
        stdout, stderr = child.communicate(timeout=25)
        self.assertEqual(child.returncode, 0, stderr)
        self.assertNotIn("Waiting for running work", stdout)
        # Admission was closed before the signal, and the signal reached the server while its work ran.
        self.assertTrue((self.state / "fenced").is_file())
        self.assertTrue((self.state / "interrupted").is_file())
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)

    def test_a_confirmed_deploy_stops_a_server_that_reports_no_work_counts(self):
        # As a server from before the counts were part of its health: a confirmed deploy does not read them.
        (self.state / "no-work-counts").touch()
        child = self.deploy(force=True)
        _, stderr = child.communicate(timeout=25)
        self.assertEqual(child.returncode, 0, stderr)
        self.assertTrue((self.state / "stopped").is_file())
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)

    def test_the_wait_for_the_stopping_server_covers_its_graceful_shutdown_budget(self):
        # A confirmed deploy signals a server with running turns and open streams, which may use all of its own
        # budget to stop: uvicorn's window, every bounded lifespan phase, and the margin of its restart watchdog.
        source = (ROOT / "agent_server.py").read_text()
        uvicorn, phases, phase = (float(re.search(rf"^{name} = ([0-9.]+)$", source, re.MULTILINE).group(1)) for name in (
            "DEFAULT_UVICORN_GRACEFUL_SHUTDOWN_SECONDS", "SERVER_SHUTDOWN_PHASE_COUNT", "SERVER_SHUTDOWN_PHASE_TIMEOUT_SECONDS"))
        self.assertGreaterEqual(remote_deploy_drain.STOP_WAIT_SECONDS, uvicorn + phases * phase + 5)

    def stop_in_process(self, force=False):
        """Run the deploy's stop in this process, with the patched waits; returns what it printed."""
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            remote_deploy_drain.stop_when_idle(int(self.port), self.state, "test-token", int(self.port), force=force)
        return output.getvalue()

    def test_a_server_that_outlasts_the_stop_wait_is_ended_and_the_deploy_goes_on(self):
        # The server takes the signal and does not exit, as one wedged in its shutdown.
        (self.state / "ignore-stop").touch()
        with mock.patch.object(remote_deploy_drain, "STOP_WAIT_SECONDS", 2):
            output = self.stop_in_process()
        # It had the signal and the whole wait first; then that process, and only it, was killed.
        self.assertTrue((self.state / "stopped").is_file())
        self.assertEqual(self.server.wait(timeout=10), -signal.SIGKILL)
        self.assertIn("[AgentsDock setup] The server did not stop within 2 s and was ended", output)
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)

    def test_a_busy_server_that_outlasts_the_stop_wait_is_ended_by_a_confirmed_deploy(self):
        (self.state / "busy").touch()
        (self.state / "ignore-stop").touch()
        with mock.patch.object(remote_deploy_drain, "STOP_WAIT_SECONDS", 2):
            output = self.stop_in_process(force=True)
        self.assertTrue((self.state / "interrupted").is_file())
        self.assertEqual(self.server.wait(timeout=10), -signal.SIGKILL)
        self.assertIn("did not stop within 2 s and was ended", output)
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)

    def test_only_the_verified_process_is_ended(self):
        (self.state / "ignore-stop").touch()
        owner = remote_deploy_drain.state_owner
        # Once the server has the signal, another process owns the installation's state lock.
        changed = lambda lock: self.server.pid + 1 if (self.state / "stopped").exists() else owner(lock)
        with mock.patch.object(remote_deploy_drain, "STOP_WAIT_SECONDS", 2), \
                mock.patch.object(remote_deploy_drain, "state_owner", changed), self.assertRaises(RuntimeError) as failed:
            self.stop_in_process()
        self.assertIn("changed during deployment", str(failed.exception))
        self.assertIsNone(self.server.poll())
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)

    def test_a_process_that_cannot_be_ended_fails_the_deploy(self):
        (self.state / "ignore-stop").touch()
        kill, pidfd_signal = os.kill, getattr(signal, "pidfd_send_signal", None)
        # SIGKILL has no effect here, as on a process stuck in the kernel.
        with mock.patch.object(remote_deploy_drain, "STOP_WAIT_SECONDS", 1), mock.patch.object(remote_deploy_drain, "KILL_WAIT_SECONDS", 1), \
                mock.patch.object(os, "kill", lambda pid, signum: signum == signal.SIGKILL or kill(pid, signum)), \
                mock.patch.object(signal, "pidfd_send_signal", lambda fd, signum: signum == signal.SIGKILL or pidfd_signal(fd, signum), create=True), \
                self.assertRaises(RuntimeError) as failed:
            self.stop_in_process()
        self.assertIn("could not be stopped", str(failed.exception))
        self.assertIsNone(self.server.poll())
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)

    def test_a_server_that_exits_in_the_last_second_of_the_wait_is_not_ended(self):
        # The last look inside the wait finds the lock held; the server exits during the second that follows.
        (self.state / "slow-stop").write_text("0.4")
        with mock.patch.object(remote_deploy_drain, "STOP_WAIT_SECONDS", 1):
            output = self.stop_in_process()
        self.assertEqual(self.server.wait(timeout=10), 0)
        self.assertNotIn("was ended", output)
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)

    def test_a_server_that_exits_between_the_last_look_and_the_kill_lets_the_deploy_go_on(self):
        (self.state / "ignore-stop").touch()
        owner = remote_deploy_drain.state_owner

        def exits_first(lock):
            # After the wait every look found the lock held; the process is gone when its owner is checked for the kill.
            if (self.state / "stopped").exists():
                self.server.kill()
                self.server.wait(timeout=10)
            return owner(lock)

        with mock.patch.object(remote_deploy_drain, "STOP_WAIT_SECONDS", 1), mock.patch.object(remote_deploy_drain, "state_owner", exits_first):
            output = self.stop_in_process()
        # Nothing was left to end, and the lock is free: the deploy goes on.
        self.assertNotIn("was ended", output)
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)

    def test_a_state_lock_nobody_holds_has_no_owner_on_macos(self):
        # lsof exits 1 without output when no process has the file open: no owner, not a failed lookup.
        def lsof(returncode, stdout="", stderr=""):
            def run(command, check=False, **options):
                if check and returncode:
                    raise subprocess.CalledProcessError(returncode, command, stdout, stderr)
                return subprocess.CompletedProcess(command, returncode, stdout, stderr)
            return mock.patch.object(remote_deploy_drain.subprocess, "run", run)

        lock = self.state / ".server-process.lock"
        with mock.patch.object(remote_deploy_drain.sys, "platform", "darwin"):
            with lsof(1), self.assertRaises(RuntimeError) as none:
                remote_deploy_drain.state_owner(lock)
            self.assertIn("Could not identify the process", str(none.exception))
            with lsof(0, "4242\n"):
                self.assertEqual(remote_deploy_drain.state_owner(lock), 4242)
            # A lookup that failed is still an error: a message from lsof, or another exit status.
            for failed in (lsof(1, stderr="lsof: status error on the lock: No such file or directory\n"), lsof(2)):
                with failed, self.assertRaises(subprocess.CalledProcessError):
                    remote_deploy_drain.state_owner(lock)

    def test_a_server_that_stops_within_the_wait_is_not_ended(self):
        (self.state / "slow-stop").write_text("2")
        with mock.patch.object(remote_deploy_drain, "STOP_WAIT_SECONDS", 8):
            output = self.stop_in_process()
        # Its own exit status, not a signal's.
        self.assertEqual(self.server.wait(timeout=10), 0)
        self.assertNotIn("was ended", output)
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)

    def test_work_that_does_not_finish_ends_an_unconfirmed_deploy(self):
        (self.state / "busy").touch()
        output = io.StringIO()
        with mock.patch.object(remote_deploy_drain, "IDLE_WAIT_SECONDS", 0), contextlib.redirect_stdout(output), \
                self.assertRaises(SystemExit) as ended:
            remote_deploy_drain.stop_when_idle(int(self.port), self.state, "test-token", int(self.port))
        # A message, not a status code: the hub shows the deploy's last output line as its error.
        self.assertIn("this server was not redeployed", str(ended.exception.code))
        self.assertIsNone(self.server.poll())
        self.assertFalse((self.state / "fenced").exists())
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)

    def test_rejected_auth_preserves_server_and_status(self):
        child = self.deploy(token="wrong")
        child.communicate(timeout=25)
        self.assertNotEqual(child.returncode, 0)
        self.assertIsNone(self.server.poll())
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)
        self.assertFalse((self.state / "fenced").exists())

    def test_crashed_deploy_recovers_only_its_own_status(self):
        (self.state / "hold-response").touch()
        child = self.deploy()
        deadline = time.monotonic() + 25
        while not (self.state / "fenced").exists():
            self.assertIsNone(child.poll())
            self.assertLess(time.monotonic(), deadline, "No deployment fence")
            time.sleep(0.02)
        child.kill()
        child.communicate(timeout=10)
        self.assertIsNone(self.server.poll())

        # Recovery must run before authentication, even if the retry itself cannot proceed.
        (self.state / "hold-response").unlink()
        retry = self.deploy(token="wrong")
        retry.communicate(timeout=25)
        self.assertNotEqual(retry.returncode, 0)
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)
        self.assertFalse(self.status.with_name(".remote-deploy-previous.json").exists())

    def test_occupied_new_port_preserves_both_services(self):
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            listener.listen()
            child = self.deploy(new_port=listener.getsockname()[1])
            _, stderr = child.communicate(timeout=25)
            self.assertNotEqual(child.returncode, 0)
            self.assertIn("outside this installation", stderr)
            with listener.accept()[0] as client:
                self.assertEqual(client.recv(100), b"")  # No credential was sent to this listener.
        self.assertIsNone(self.server.poll())
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)

    def test_lost_fence_preserves_its_new_owner(self):
        hold = self.state / "hold-response"
        hold.touch()
        child = self.deploy()
        deadline = time.monotonic() + 25
        while not (self.state / "fenced").exists():
            self.assertIsNone(child.poll())
            self.assertLess(time.monotonic(), deadline, "No deployment fence")
            time.sleep(0.02)
        other = {"phase": "starting", "update_id": "signed-update"}
        self.status.write_text(json.dumps(other))
        hold.unlink()
        child.communicate(timeout=25)
        self.assertNotEqual(child.returncode, 0)
        self.assertIsNone(self.server.poll())
        self.assertEqual(json.loads(self.status.read_bytes()), other)

    def test_concurrent_signed_update_retains_its_receipt(self):
        other = {"phase": "downloading", "update_id": "signed-update"}
        self.status.write_text(json.dumps(other))
        child = self.deploy()
        child.communicate(timeout=25)
        self.assertNotEqual(child.returncode, 0)
        self.assertIsNone(self.server.poll())
        self.assertEqual(json.loads(self.status.read_bytes()), other)

    def test_linux_without_pidfd_open_falls_back_to_verified_os_kill(self):
        # Standalone Linux CPython builds (such as uv's) omit os.pidfd_open / signal.pidfd_send_signal.
        (self.state / "ignore-stop").touch()
        os_without_pidfd = SimpleNamespace(**{k: v for k, v in vars(os).items() if k != "pidfd_open"})
        signal_without_pidfd = SimpleNamespace(**{k: v for k, v in vars(signal).items() if k != "pidfd_send_signal"})
        with mock.patch.object(remote_deploy_drain.sys, "platform", "linux"), \
                mock.patch.object(remote_deploy_drain, "state_owner", return_value=self.server.pid), \
                mock.patch.object(remote_deploy_drain, "os", os_without_pidfd), \
                mock.patch.object(remote_deploy_drain, "signal", signal_without_pidfd), \
                mock.patch.object(remote_deploy_drain, "STOP_WAIT_SECONDS", 1):
            output = self.stop_in_process()
        self.assertTrue((self.state / "stopped").is_file())
        self.assertEqual(self.server.wait(timeout=10), -signal.SIGKILL)
        self.assertIn("did not stop within 1 s and was ended", output)
        self.assertEqual(json.loads(self.status.read_bytes()), self.previous)

    def test_linux_pidfd_enosys_falls_back_and_working_pidfd_is_used_and_closed(self):
        # ENOSYS from older kernels or seccomp falls back cleanly to os.kill.
        with mock.patch.object(remote_deploy_drain.sys, "platform", "linux"), \
                mock.patch.object(remote_deploy_drain, "state_owner", return_value=self.server.pid), \
                mock.patch.object(remote_deploy_drain.os, "pidfd_open", side_effect=OSError(errno.ENOSYS, "not implemented"), create=True), \
                mock.patch.object(remote_deploy_drain.signal, "pidfd_send_signal", mock.Mock(), create=True):
            self.stop_in_process()
        self.assertEqual(self.server.wait(timeout=10), 0)

    def test_linux_with_working_pidfd_signals_through_pidfd_and_closes_it(self):
        opened, sent, closed = [], [], []
        real_kill = os.kill
        real_close = os.close

        def fake_pidfd_open(pid):
            opened.append(pid)
            return 987654

        def fake_pidfd_send(fd, signum):
            sent.append((fd, signum))
            real_kill(self.server.pid, signum)

        def fake_close(fd):
            if fd == 987654:
                closed.append(fd)
                return
            real_close(fd)

        with mock.patch.object(remote_deploy_drain.sys, "platform", "linux"), \
                mock.patch.object(remote_deploy_drain, "state_owner", return_value=self.server.pid), \
                mock.patch.object(remote_deploy_drain.os, "pidfd_open", side_effect=fake_pidfd_open, create=True), \
                mock.patch.object(remote_deploy_drain.signal, "pidfd_send_signal", side_effect=fake_pidfd_send, create=True), \
                mock.patch.object(remote_deploy_drain.os, "close", side_effect=fake_close):
            self.stop_in_process()
        self.assertEqual(self.server.wait(timeout=10), 0)
        self.assertEqual(opened, [self.server.pid])
        self.assertEqual(sent, [(987654, signal.SIGTERM)])
        self.assertEqual(closed, [987654])


if __name__ == "__main__":
    unittest.main()
