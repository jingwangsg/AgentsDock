"""Update & redeploy all's hub restart: launchd ownership proof and the detached kickstart.

The functions are compiled out of agent_server.py's AST because importing that module builds the whole app.
"""
from __future__ import annotations

import ast
import asyncio
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest import mock

SOURCE = (Path(__file__).resolve().parents[1] / "agent_server.py")
FUNCTIONS = {"macos_launchd_owns_current_process", "restart_hub_process"}


class HubRestartUnknown(RuntimeError):
    pass


def load(environ: dict[str, str], launchctl_stdout: str | None, launchctl_timeouts: int = 0, popen_error: OSError | None = None):
    """The two functions over a scripted launchctl: its `print` times out `launchctl_timeouts` times, then answers."""
    tree = ast.parse(SOURCE.read_text(encoding="utf-8"), filename=str(SOURCE))
    selected = [node for node in tree.body if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name in FUNCTIONS]
    assert len(selected) == len(FUNCTIONS)
    spawned: list[dict] = []
    probes: list[list[str]] = []

    class TimeoutExpired(Exception):
        pass

    def run(argv, **_kwargs):
        probes.append(argv)
        if len(probes) <= launchctl_timeouts:
            raise TimeoutExpired()
        return SimpleNamespace(returncode=0 if launchctl_stdout is not None else 113, stdout=launchctl_stdout or "")

    def popen(argv, **kwargs):
        if popen_error is not None:
            raise popen_error
        spawned.append({"argv": argv, **kwargs})

    namespace = {
        "sys": SimpleNamespace(platform="darwin"), "os": SimpleNamespace(environ=environ, getuid=lambda: 501, getpid=lambda: 4242),
        "Path": lambda _path: SimpleNamespace(is_file=lambda: True), "re": __import__("re"),
        "asyncio": asyncio,
        "subprocess": SimpleNamespace(run=run, Popen=popen, TimeoutExpired=TimeoutExpired, SubprocessError=OSError, DEVNULL=-3),
        "server_instances": SimpleNamespace(launchd_label=lambda name: f"official.{name}"), "SERVER_INSTANCE_NAME": "default",
        "remote_servers": SimpleNamespace(HubRestartUnknown=HubRestartUnknown), "HUB_LAUNCHD_LABEL": None,
        "logger": SimpleNamespace(warning=mock.Mock()),
    }
    exec(compile(ast.Module(body=selected, type_ignores=[]), str(SOURCE), "exec"), namespace)
    return namespace, spawned, probes


NOT_LAUNCHD = "This server is not run by launchd, so it cannot restart itself; restart it by hand."


class HubRestartTests(unittest.TestCase):
    def test_the_label_launchd_gave_the_process_is_proven_by_its_pid(self) -> None:
        ns, spawned, probes = load({"XPC_SERVICE_NAME": "com.example.hub"}, "\tpid = 4242\n")
        # Asked only whether it can: yes, and launchd is not asked for anything yet.
        self.assertIsNone(asyncio.run(ns["restart_hub_process"](kick=False)))
        self.assertEqual(spawned, [])
        self.assertEqual(probes[0][:2] + probes[0][-1:], ["/bin/launchctl", "print", "gui/501/com.example.hub"])

    def test_another_pid_or_no_label_means_no_restart(self) -> None:
        for environ, stdout in (({"XPC_SERVICE_NAME": "com.example.hub"}, "\tpid = 1\n"), ({}, "\tpid = 4242\n"),
                                ({"XPC_SERVICE_NAME": "com.example.hub"}, None)):
            for kick in (False, True):
                ns, spawned, _ = load(environ, stdout)
                self.assertEqual(asyncio.run(ns["restart_hub_process"](kick=kick)), NOT_LAUNCHD)
                self.assertEqual(spawned, [])

    def test_a_launchctl_that_does_not_answer_is_asked_again_and_is_not_read_as_no_launchd(self) -> None:
        # Timed out once: the second answer counts.
        ns, spawned, probes = load({"XPC_SERVICE_NAME": "com.example.hub"}, "\tpid = 4242\n", launchctl_timeouts=1)
        self.assertIsNone(asyncio.run(ns["restart_hub_process"]()))
        self.assertEqual((len(probes), len(spawned)), (2, 1))
        ns, _, probes = load({"XPC_SERVICE_NAME": "com.example.hub"}, "\tpid = 1\n", launchctl_timeouts=1)
        self.assertEqual(asyncio.run(ns["restart_hub_process"](kick=False)), NOT_LAUNCHD)
        # Timed out twice: neither "restarting" nor "this hub cannot restart itself", and nothing is started.
        for kick in (False, True):
            ns, spawned, probes = load({"XPC_SERVICE_NAME": "com.example.hub"}, "\tpid = 4242\n", launchctl_timeouts=2)
            with self.assertRaisesRegex(HubRestartUnknown, "launchctl did not say whether launchd runs this server \\(asked twice\\), so the hub was not restarted."):
                asyncio.run(ns["restart_hub_process"](kick=kick))
            self.assertEqual((len(probes), spawned), (2, []))

    def test_a_restart_after_the_question_does_not_ask_launchctl_again(self) -> None:
        # The caller asks, answers its client, and restarts 5 s later: a launchctl that answers no more by then
        # (it would time out twice) must not turn the answer it gave into a restart that never comes.
        ns, spawned, probes = load({"XPC_SERVICE_NAME": "com.example.hub"}, "\tpid = 4242\n", launchctl_timeouts=0)
        self.assertIsNone(asyncio.run(ns["restart_hub_process"](kick=False)))
        asked = len(probes)
        ns["subprocess"].run = lambda *_args, **_kwargs: self.fail("launchctl was asked again")
        self.assertIsNone(asyncio.run(ns["restart_hub_process"]()))
        self.assertEqual((len(probes), [call["argv"] for call in spawned]), (asked, [["/bin/launchctl", "kickstart", "-k", "gui/501/com.example.hub"]]))
        # A label that was never proven is not restarted: a child process inherits XPC_SERVICE_NAME from a launchd job.
        ns, spawned, probes = load({"XPC_SERVICE_NAME": "com.example.other"}, "\tpid = 1\n")
        self.assertEqual(asyncio.run(ns["restart_hub_process"]()), NOT_LAUNCHD)
        self.assertEqual((len(probes), spawned), (1, []))
        # launchctl cannot be started for the restart itself: the error is the caller's to report.
        ns, spawned, _ = load({"XPC_SERVICE_NAME": "com.example.hub"}, "\tpid = 4242\n", popen_error=OSError("Resource temporarily unavailable"))
        self.assertIsNone(asyncio.run(ns["restart_hub_process"](kick=False)))
        with self.assertRaisesRegex(OSError, "Resource temporarily unavailable"):
            asyncio.run(ns["restart_hub_process"]())

    def test_restart_kickstarts_the_owning_job_at_once_from_a_session_of_its_own(self) -> None:
        ns, spawned, _ = load({"XPC_SERVICE_NAME": "com.example.hub"}, "\tpid = 4242\n")
        self.assertIsNone(asyncio.run(ns["restart_hub_process"]()))
        self.assertEqual(len(spawned), 1)
        # No delay of its own: the caller has waited, and could still call the restart off until now.
        self.assertEqual(spawned[0]["argv"], ["/bin/launchctl", "kickstart", "-k", "gui/501/com.example.hub"])
        self.assertTrue(spawned[0]["start_new_session"])


if __name__ == "__main__":
    unittest.main()
