import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path


class CursorProcessGuardTests(unittest.TestCase):
    def test_guard_terminates_cursor_group_when_signalled(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            pid_file = root / "child.pid"
            child = root / "child.py"
            child.write_text(
                "import os, pathlib, time\n"
                f"pathlib.Path({str(pid_file)!r}).write_text(str(os.getpid()))\n"
                "time.sleep(60)\n",
                encoding="utf-8",
            )
            guard_script = (Path(__file__).resolve().parents[1] / "cursor_process_guard.py")
            guard = subprocess.Popen([
                sys.executable,
                str(guard_script),
                "--parent-pid",
                str(os.getpid()),
                "--",
                sys.executable,
                str(child),
            ])
            try:
                deadline = time.monotonic() + 3
                while not pid_file.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(pid_file.exists())
                child_pid = int(pid_file.read_text())
                guard.terminate()
                self.assertEqual(guard.wait(timeout=3), 143)
                with self.assertRaises(ProcessLookupError):
                    os.kill(child_pid, 0)
            finally:
                if guard.poll() is None:
                    guard.kill()
                    guard.wait(timeout=3)

    def test_guard_force_kills_a_child_that_ignores_termination(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            pid_file = root / "stubborn-child.pid"
            child = root / "stubborn-child.py"
            child.write_text(
                "import os, pathlib, signal, time\n"
                "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                f"pathlib.Path({str(pid_file)!r}).write_text(str(os.getpid()))\n"
                "time.sleep(60)\n",
                encoding="utf-8",
            )
            guard_script = (Path(__file__).resolve().parents[1] / "cursor_process_guard.py")
            guard = subprocess.Popen([
                sys.executable,
                str(guard_script),
                "--parent-pid",
                str(os.getpid()),
                "--",
                sys.executable,
                str(child),
            ])
            child_pid = None
            try:
                deadline = time.monotonic() + 3
                while not pid_file.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(pid_file.exists())
                child_pid = int(pid_file.read_text())
                guard.terminate()
                self.assertEqual(guard.wait(timeout=3), 143)
                deadline = time.monotonic() + 1
                while time.monotonic() < deadline:
                    try:
                        os.kill(child_pid, 0)
                    except ProcessLookupError:
                        break
                    time.sleep(0.02)
                else:
                    self.fail("stubborn Cursor child survived guard teardown")
            finally:
                if guard.poll() is None:
                    guard.kill()
                    guard.wait(timeout=3)
                if child_pid is not None:
                    try:
                        os.kill(child_pid, 9)
                    except ProcessLookupError:
                        pass

    @unittest.skipUnless(os.name == "posix", "Cursor process guard is POSIX-only")
    def test_guard_kills_a_detached_descendant_that_ignores_termination(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            pid_file = root / "detached-descendant.pid"
            descendant = root / "detached-descendant.py"
            descendant.write_text(
                "import os, pathlib, signal, time\n"
                "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                f"pathlib.Path({str(pid_file)!r}).write_text(str(os.getpid()))\n"
                "time.sleep(60)\n",
                encoding="utf-8",
            )
            child = root / "child-with-detached-descendant.py"
            child.write_text(
                "import subprocess, sys, time\n"
                f"subprocess.Popen([sys.executable, {str(descendant)!r}], "
                "start_new_session=True)\n"
                "time.sleep(60)\n",
                encoding="utf-8",
            )
            guard_script = (Path(__file__).resolve().parents[1] / "cursor_process_guard.py")
            guard = subprocess.Popen([
                sys.executable,
                str(guard_script),
                "--parent-pid",
                str(os.getpid()),
                "--",
                sys.executable,
                str(child),
            ])
            descendant_pid = None
            try:
                deadline = time.monotonic() + 3
                while not pid_file.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(pid_file.exists())
                descendant_pid = int(pid_file.read_text())

                guard.terminate()
                self.assertEqual(guard.wait(timeout=3), 143)
                deadline = time.monotonic() + 1
                while time.monotonic() < deadline:
                    try:
                        os.kill(descendant_pid, 0)
                    except ProcessLookupError:
                        break
                    time.sleep(0.02)
                else:
                    self.fail("detached Cursor descendant survived guard teardown")
            finally:
                if guard.poll() is None:
                    guard.kill()
                    guard.wait(timeout=3)
                if descendant_pid is not None:
                    try:
                        os.kill(descendant_pid, 9)
                    except ProcessLookupError:
                        pass

    @unittest.skipUnless(os.name == "posix", "Cursor process guard is POSIX-only")
    def test_guard_cleans_same_group_child_after_leader_exits_normally(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            pid_file = root / "same-group-child.pid"
            descendant = root / "same-group-child.py"
            descendant.write_text(
                "import os, pathlib, signal, time\n"
                "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                f"pathlib.Path({str(pid_file)!r}).write_text(str(os.getpid()))\n"
                "time.sleep(60)\n",
                encoding="utf-8",
            )
            leader = root / "normal-leader.py"
            leader.write_text(
                "import pathlib, subprocess, sys, time\n"
                f"pid_file = pathlib.Path({str(pid_file)!r})\n"
                f"subprocess.Popen([sys.executable, {str(descendant)!r}])\n"
                "deadline = time.monotonic() + 3\n"
                "while not pid_file.exists() and time.monotonic() < deadline:\n"
                "    time.sleep(0.02)\n",
                encoding="utf-8",
            )
            guard_script = (Path(__file__).resolve().parents[1] / "cursor_process_guard.py")
            guard = subprocess.Popen([
                sys.executable,
                str(guard_script),
                "--parent-pid",
                str(os.getpid()),
                "--",
                sys.executable,
                str(leader),
            ])
            descendant_pid = None
            try:
                deadline = time.monotonic() + 3
                while not pid_file.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(pid_file.exists())
                descendant_pid = int(pid_file.read_text())
                self.assertEqual(guard.wait(timeout=3), 0)
                with self.assertRaises(ProcessLookupError):
                    os.kill(descendant_pid, 0)
            finally:
                if guard.poll() is None:
                    guard.kill()
                    guard.wait(timeout=3)
                if descendant_pid is not None:
                    try:
                        os.kill(descendant_pid, 9)
                    except ProcessLookupError:
                        pass

    @unittest.skipUnless(os.name == "posix", "Cursor process guard is POSIX-only")
    def test_guard_cleans_detached_child_after_leader_exits_normally(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            pid_file = root / "normal-detached-child.pid"
            descendant = root / "normal-detached-child.py"
            descendant.write_text(
                "import os, pathlib, signal, time\n"
                "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                f"pathlib.Path({str(pid_file)!r}).write_text(str(os.getpid()))\n"
                "time.sleep(60)\n",
                encoding="utf-8",
            )
            leader = root / "normal-detached-leader.py"
            leader.write_text(
                "import subprocess, sys, time\n"
                f"subprocess.Popen([sys.executable, {str(descendant)!r}], "
                "start_new_session=True)\n"
                "time.sleep(0.3)\n",
                encoding="utf-8",
            )
            guard_script = (Path(__file__).resolve().parents[1] / "cursor_process_guard.py")
            guard = subprocess.Popen([
                sys.executable,
                str(guard_script),
                "--parent-pid",
                str(os.getpid()),
                "--",
                sys.executable,
                str(leader),
            ])
            descendant_pid = None
            try:
                deadline = time.monotonic() + 3
                while not pid_file.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(pid_file.exists())
                descendant_pid = int(pid_file.read_text())
                self.assertEqual(guard.wait(timeout=3), 0)
                with self.assertRaises(ProcessLookupError):
                    os.kill(descendant_pid, 0)
            finally:
                if guard.poll() is None:
                    guard.kill()
                    guard.wait(timeout=3)
                if descendant_pid is not None:
                    try:
                        os.kill(descendant_pid, 9)
                    except ProcessLookupError:
                        pass

    def test_guard_rejects_invalid_invocation(self) -> None:
        guard_script = (Path(__file__).resolve().parents[1] / "cursor_process_guard.py")
        result = subprocess.run(
            [sys.executable, str(guard_script), "--bad"],
            check=False,
        )
        self.assertEqual(result.returncode, 64)

    def test_guard_does_not_spawn_after_parent_is_already_gone(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            marker = Path(directory) / "spawned"
            guard_script = (Path(__file__).resolve().parents[1] / "cursor_process_guard.py")
            result = subprocess.run(
                [
                    sys.executable,
                    str(guard_script),
                    "--parent-pid",
                    "2147483647",
                    "--",
                    sys.executable,
                    "-c",
                    f"from pathlib import Path; Path({str(marker)!r}).touch()",
                ],
                check=False,
                timeout=3,
            )
            self.assertEqual(result.returncode, 143)
            self.assertFalse(marker.exists())

    def test_standalone_deploy_includes_the_guard(self) -> None:
        deploy = (Path(__file__).resolve().parents[1] / "deploy.sh").read_text(encoding="utf-8")
        self.assertGreaterEqual(deploy.count("cursor_process_guard.py"), 2)
        self.assertIn("cursor_process_guard, secure_peer_delivery", deploy)

    def test_guard_delivers_sigint_before_sigterm_only_when_graceful_interrupt_enabled(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            guard_script = (Path(__file__).resolve().parents[1] / "cursor_process_guard.py")
            # 1. With --graceful-interrupt (Cursor opt-in), child receives SIGINT first and flushes.
            ready_int = root / "ready-int"
            sig_log_int = root / "sig-int"
            child_int = root / "sigint-flush-child.py"
            child_int.write_text(
                "import pathlib, signal, sys, time\n"
                "def on_sig(sig, _frame):\n"
                f"    pathlib.Path({str(sig_log_int)!r}).write_text(signal.Signals(sig).name)\n"
                "    sys.exit(128 + sig)\n"
                "signal.signal(signal.SIGINT, on_sig)\n"
                "signal.signal(signal.SIGTERM, on_sig)\n"
                f"pathlib.Path({str(ready_int)!r}).write_text('ready')\n"
                "while True:\n"
                "    time.sleep(0.05)\n",
                encoding="utf-8",
            )
            guard = subprocess.Popen([
                sys.executable,
                str(guard_script),
                "--parent-pid",
                str(os.getpid()),
                "--graceful-interrupt",
                "--",
                sys.executable,
                str(child_int),
            ])
            try:
                deadline = time.monotonic() + 3
                while not ready_int.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(ready_int.exists())
                guard.terminate()
                self.assertEqual(guard.wait(timeout=3), 143)
                self.assertEqual(sig_log_int.read_text(encoding="utf-8"), "SIGINT")
            finally:
                if guard.poll() is None:
                    guard.kill()
                    guard.wait(timeout=3)

            # 2. Without --graceful-interrupt (default for OpenCode/Gemini), child receives SIGTERM directly.
            ready_term = root / "ready-term"
            sig_log_term = root / "sig-term"
            child_term = root / "sigterm-default-child.py"
            child_term.write_text(
                "import pathlib, signal, sys, time\n"
                "def on_sig(sig, _frame):\n"
                f"    pathlib.Path({str(sig_log_term)!r}).write_text(signal.Signals(sig).name)\n"
                "    sys.exit(128 + sig)\n"
                "signal.signal(signal.SIGINT, on_sig)\n"
                "signal.signal(signal.SIGTERM, on_sig)\n"
                f"pathlib.Path({str(ready_term)!r}).write_text('ready')\n"
                "while True:\n"
                "    time.sleep(0.05)\n",
                encoding="utf-8",
            )
            guard_default = subprocess.Popen([
                sys.executable,
                str(guard_script),
                "--parent-pid",
                str(os.getpid()),
                "--",
                sys.executable,
                str(child_term),
            ])
            try:
                deadline = time.monotonic() + 3
                while not ready_term.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(ready_term.exists())
                guard_default.terminate()
                self.assertEqual(guard_default.wait(timeout=3), 143)
                self.assertEqual(sig_log_term.read_text(encoding="utf-8"), "SIGTERM")
            finally:
                if guard_default.poll() is None:
                    guard_default.kill()
                    guard_default.wait(timeout=3)

    @unittest.skipUnless(os.name == "posix", "Cursor process guard is POSIX-only")
    def test_guard_falls_back_to_sigkill_when_child_ignores_sigint_and_sigterm(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            ready = root / "ready"
            descendant_pid_file = root / "descendant.pid"
            descendant = root / "detached-descendant.py"
            descendant.write_text(
                "import os, pathlib, signal, time\n"
                "signal.signal(signal.SIGINT, signal.SIG_IGN)\n"
                "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                f"pathlib.Path({str(descendant_pid_file)!r}).write_text(str(os.getpid()))\n"
                "time.sleep(60)\n",
                encoding="utf-8",
            )
            child = root / "ignore-both-child.py"
            child.write_text(
                "import pathlib, signal, subprocess, sys, time\n"
                "signal.signal(signal.SIGINT, signal.SIG_IGN)\n"
                "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                f"subprocess.Popen([sys.executable, {str(descendant)!r}], start_new_session=True)\n"
                f"pathlib.Path({str(ready)!r}).write_text('ready')\n"
                "time.sleep(60)\n",
                encoding="utf-8",
            )
            guard_script = (Path(__file__).resolve().parents[1] / "cursor_process_guard.py")
            guard = subprocess.Popen([
                sys.executable,
                str(guard_script),
                "--parent-pid",
                str(os.getpid()),
                "--graceful-interrupt",
                "--",
                sys.executable,
                str(child),
            ])
            descendant_pid = None
            try:
                deadline = time.monotonic() + 3
                while (not ready.exists() or not descendant_pid_file.exists()) and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(ready.exists())
                self.assertTrue(descendant_pid_file.exists())
                descendant_pid = int(descendant_pid_file.read_text(encoding="utf-8"))
                guard.terminate()
                self.assertEqual(guard.wait(timeout=4), 143)
                reap_deadline = time.monotonic() + 1
                while time.monotonic() < reap_deadline:
                    try:
                        os.kill(descendant_pid, 0)
                    except ProcessLookupError:
                        break
                    time.sleep(0.02)
                else:
                    self.fail("detached descendant survived SIGINT+SIGTERM+SIGKILL fallback")
            finally:
                if guard.poll() is None:
                    guard.kill()
                    guard.wait(timeout=3)
                if descendant_pid is not None:
                    try:
                        os.kill(descendant_pid, 9)
                    except ProcessLookupError:
                        pass

    @unittest.skipUnless(os.name == "posix", "Cursor process guard is POSIX-only")
    def test_empty_pre_term_snapshot_still_cleans_remaining_descendants(self) -> None:
        from unittest.mock import patch
        sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
        try:
            import cursor_process_guard
        finally:
            sys.path.pop(0)

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            pid_file = root / "detached.pid"
            descendant = root / "detached.py"
            descendant.write_text(
                "import os, pathlib, time\n"
                f"pathlib.Path({str(pid_file)!r}).write_text(str(os.getpid()))\n"
                "time.sleep(60)\n",
                encoding="utf-8",
            )
            leader = root / "leader.py"
            leader.write_text(
                "import pathlib, subprocess, sys, time\n"
                f"pid_file = pathlib.Path({str(pid_file)!r})\n"
                f"subprocess.Popen([sys.executable, {str(descendant)!r}], start_new_session=True)\n"
                "deadline = time.monotonic() + 3\n"
                "while not pid_file.exists() and time.monotonic() < deadline:\n"
                "    time.sleep(0.02)\n",
                encoding="utf-8",
            )
            child = subprocess.Popen([sys.executable, str(leader)], start_new_session=True)
            descendant_pid = None
            try:
                deadline = time.monotonic() + 3
                while not pid_file.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(pid_file.exists())
                descendant_pid = int(pid_file.read_text(encoding="utf-8"))
                snap = cursor_process_guard._process_snapshot()
                self.assertIn(descendant_pid, snap)
                tracked = (snap[descendant_pid],)
                child.wait(timeout=3)
                # Simulate a transient empty pre_term_snapshot (call 2) after child already exited;
                # _terminate_child_group must NOT fast-return and must still kill the tracked descendant.
                real_snapshot = cursor_process_guard._process_snapshot
                calls = {"n": 0}

                def flaky_snapshot() -> dict[int, cursor_process_guard._ProcessIdentity]:
                    calls["n"] += 1
                    if calls["n"] == 2:
                        return {}
                    return real_snapshot()

                with patch.object(cursor_process_guard, "_process_snapshot", side_effect=flaky_snapshot):
                    cursor_process_guard._terminate_child_group(child, child.pid, tracked)

                reap_deadline = time.monotonic() + 1
                while time.monotonic() < reap_deadline:
                    try:
                        os.kill(descendant_pid, 0)
                    except ProcessLookupError:
                        break
                    time.sleep(0.02)
                else:
                    self.fail("detached descendant survived empty pre_term_snapshot")
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=3)
                if descendant_pid is not None:
                    try:
                        os.kill(descendant_pid, 9)
                    except ProcessLookupError:
                        pass


if __name__ == "__main__":
    unittest.main()
