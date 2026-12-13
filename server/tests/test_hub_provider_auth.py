import asyncio
import base64
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import AsyncMock, patch

import agent_server as server
from codex_app_server import CodexAppServerClient
import hub_provider_auth as auth
from tests.test_codex_app_server import FakeProcess, FakeProcessFactory, wait_until
from title_generation import _cursor_auth_file, cursor_profile


def codex_token(subject="first", expiry=None):
    claims = {"sub": subject, "exp": time.time() + 3600 if expiry is None else expiry,
              "https://api.openai.com/auth": {"chatgpt_account_id": "workspace"}}
    return "header." + base64.urlsafe_b64encode(json.dumps(claims).encode()).decode().rstrip("=") + ".sig"


class RelayTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.install = Path(temp.name)
        proof = self.install / ".hub-provider-proof"
        proof.write_text("d" * 64)
        proof.chmod(0o600)
        self.path = auth.socket_path(self.install)
        self.addCleanup(shutil.rmtree, self.path.parent, True)
        self.proc = await asyncio.create_subprocess_exec(
            sys.executable, "-I", auth.__file__, str(self.install),
            env={"AGENTSDOCK_AGENT_TOKEN": "ordinary-http-token"}, stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL)
        self.addAsyncCleanup(self.stop_relay)

    async def stop_relay(self):
        self.proc.stdin.close()
        await asyncio.wait_for(self.proc.wait(), 3)

    async def test_proof_required_before_issuing_a_grant(self):
        issue = AsyncMock()
        with self.assertRaises(auth.HubLoginError):
            await auth.forward_requests(self.proc, "ordinary-http-token", issue)
        issue.assert_not_awaited()

    async def test_concurrent_clients_receive_only_their_own_grants_and_sanitized_errors(self):
        async def issue(backend, previous, refresh):
            if previous == "unavailable":
                raise RuntimeError("sensitive upstream diagnostics")
            return {"accessToken": backend, "chatgptAccountId": "workspace"}

        forward = asyncio.create_task(auth.forward_requests(self.proc, "d" * 64, issue))
        try:
            await wait_until(lambda: self.path.is_socket())
            self.assertEqual(self.path.parent.stat().st_mode & 0o777, 0o700)
            results = await asyncio.gather(*(asyncio.to_thread(auth.request, self.install, provider)
                                              for provider in ("codex", "cursor", "codex", "cursor")))
            self.assertEqual(results, [{"accessToken": "codex", "chatgptAccountId": "workspace"},
                                       {"accessToken": "cursor"}] * 2)
            with self.assertRaisesRegex(auth.HubLoginError, "^Hub provider login is unavailable"):
                await asyncio.to_thread(auth.request, self.install, "codex", "unavailable", True)
        finally:
            self.proc.stdin.close()
            await asyncio.wait_for(forward, 3)
        self.assertFalse(self.path.exists())


class StaleRelayTests(unittest.IsolatedAsyncioTestCase):
    """A relay whose connection died without a close must end, or its lock stops the hub's next relay.

    Reproduced 2026-11-26 over ssh with a frozen sshd session. Here the test plays the hub on the relay's
    stdin and stdout, and a hub that does not answer stands for the dead connection.
    """

    async def asyncSetUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.install = Path(temp.name)
        proof = self.install / ".hub-provider-proof"
        proof.write_text("d" * 64)
        proof.chmod(0o600)
        self.path = auth.socket_path(self.install)
        self.addCleanup(shutil.rmtree, self.path.parent, True)

    async def start_relay(self, answer_seconds=None, probe_answer_seconds=None):
        # -I as in production: it ignores PYTHONPATH, hence the sys.path line. The relay is its own process,
        # so its wait for an answer is shortened there.
        program = ["import sys", "sys.path.insert(0, sys.argv[2])", "import hub_provider_auth as auth"]
        if answer_seconds is not None:
            program.append(f"auth.ANSWER_SECONDS = {answer_seconds}")
        if probe_answer_seconds is not None:
            program.append(f"auth.PROBE_ANSWER_SECONDS = {probe_answer_seconds}")
        program.append("auth.remote_relay(sys.argv[1])")
        proc = await asyncio.create_subprocess_exec(
            sys.executable, "-I", "-c", "\n".join(program), str(self.install), str(Path(auth.__file__).parent),
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL)
        self.addAsyncCleanup(self.end_relay, proc)
        return proc

    async def end_relay(self, proc):
        proc.stdin.close()
        await asyncio.wait_for(proc.wait(), 3)

    async def proof_after_challenge(self, proc):
        proc.stdin.write(b"c" * 64 + b"\n")
        await proc.stdin.drain()
        return await asyncio.wait_for(proc.stdout.readline(), 5)

    async def test_a_relay_ends_when_the_hub_does_not_answer_a_login_request(self):
        stale = await self.start_relay(answer_seconds=0.3)
        await self.proof_after_challenge(stale)
        await wait_until(lambda: self.path.is_socket(), 5)
        request = asyncio.create_task(asyncio.to_thread(auth.request, self.install, "codex"))
        self.assertEqual(json.loads(await asyncio.wait_for(stale.stdout.readline(), 5)), ["codex", "", False])
        with self.assertRaises(auth.HubLoginError):
            await request
        self.assertEqual(await asyncio.wait_for(stale.wait(), 5), 0)
        self.assertFalse(self.path.exists())

    async def test_a_relay_that_finds_the_lock_held_makes_a_stale_holder_end(self):
        stale = await self.start_relay(answer_seconds=0.3)
        await self.proof_after_challenge(stale)
        await wait_until(lambda: self.path.is_socket(), 5)
        blocked = await self.start_relay()
        self.assertEqual(await asyncio.wait_for(blocked.wait(), 5), 1)
        self.assertEqual(await asyncio.wait_for(stale.stdout.readline(), 5), auth.PROBE)
        # The hub does not answer: the holder ends, and the next relay gets the lock and proves itself.
        self.assertEqual(await asyncio.wait_for(stale.wait(), 5), 0)
        proof = await self.proof_after_challenge(await self.start_relay())
        self.assertEqual(len(proof), 65, "64 hex digits and a newline")

    async def test_a_holder_whose_hub_answers_the_probe_keeps_serving(self):
        holder = await self.start_relay(answer_seconds=5)
        issue = AsyncMock(return_value={"accessToken": "token"})
        forward = asyncio.create_task(auth.forward_requests(holder, "d" * 64, issue))
        try:
            await wait_until(lambda: self.path.is_socket(), 5)
            blocked = await self.start_relay()
            self.assertEqual(await asyncio.wait_for(blocked.wait(), 5), 1)
            # The holder takes the probe first. Unanswered, it would end 5 s later and this request would fail.
            self.assertEqual(await asyncio.to_thread(auth.request, self.install, "cursor"), {"accessToken": "token"})
            issue.assert_awaited_once_with("cursor", "", False)
        finally:
            forward.cancel()
            await asyncio.gather(forward, return_exceptions=True)

    async def test_probe_uses_shorter_probe_timeout_instead_of_full_answer_seconds(self):
        stale = await self.start_relay(answer_seconds=120, probe_answer_seconds=0.2)
        await self.proof_after_challenge(stale)
        await wait_until(lambda: self.path.is_socket(), 5)
        blocked = await self.start_relay()
        self.assertEqual(await asyncio.wait_for(blocked.wait(), 5), 1)
        self.assertEqual(await asyncio.wait_for(stale.stdout.readline(), 5), auth.PROBE)
        started = time.monotonic()
        self.assertEqual(await asyncio.wait_for(stale.wait(), 3), 0)
        self.assertLess(time.monotonic() - started, 2.0)
        proof = await self.proof_after_challenge(await self.start_relay())
        self.assertEqual(len(proof), 65)


class DelegatedLoginTests(unittest.IsolatedAsyncioTestCase):
    async def test_hub_rejects_different_users_in_one_workspace_and_expired_refresh(self):
        old = codex_token()
        owner = auth.codex_identity(old)
        for label, replacement in (("different user", codex_token("other-user")), ("expired", codex_token(expiry=0))):
            manager = AsyncMock()
            manager.request.side_effect = [{"authMethod": "chatgpt", "authToken": token} for token in (old, replacement)]
            with self.subTest(case=label), patch.object(server, "HUB_PROVIDER_INSTALL", None), \
                    patch.object(server, "codex_app_server_manager", return_value=manager):
                with self.assertRaises(auth.HubLoginError):
                    await server.issue_hub_provider_grant("codex", owner, True)

    async def test_codex_refresh_is_scoped_to_process_login_and_thread_uses_official_provider(self):
        first = codex_token()
        second = codex_token()
        issue = AsyncMock(side_effect=[{"accessToken": token, "chatgptAccountId": "workspace"} for token in (first, second)])
        proc = FakeProcess()
        proc.responders.update({"config/read": lambda _: {"config": auth.CODEX_CONFIG},
                                "account/login/start": lambda _: {"type": "chatgptAuthTokens"},
                                "thread/resume": lambda _: {}})
        factory = FakeProcessFactory(proc)
        client = CodexAppServerClient("codex", cwd="/tmp", env_factory=lambda: {"OPENAI_BASE_URL": "bad"},
                                      external_login=issue, process_factory=factory)
        self.addAsyncCleanup(client.close)
        await client.request("thread/resume", {"threadId": "t", "modelProvider": "another"})
        self.assertNotIn("OPENAI_BASE_URL", factory.calls[0][1]["env"])
        self.assertEqual(proc.messages[-1]["params"]["modelProvider"], "openai")
        self.assertEqual(proc.messages[-1]["params"]["config"], auth.CODEX_CONFIG)
        for request_id, previous in ((100, "other-workspace"), (101, None)):
            proc.feed({"id": request_id, "method": "account/chatgptAuthTokens/refresh",
                       "params": {"reason": "unauthorized", "previousAccountId": previous}})
            await wait_until(lambda: any(msg.get("id") == request_id for msg in proc.messages))
        self.assertIn("error", proc.messages[-2])
        self.assertEqual(proc.messages[-1]["result"]["accessToken"], second)
        issue.assert_awaited_with(auth.codex_identity(first), True)

    async def test_no_token_issued_when_native_routing_or_store_differs(self):
        for key in ("chatgpt_base_url", "openai_base_url", "cli_auth_credentials_store", "model_provider"):
            proc = FakeProcess()
            proc.responders["config/read"] = lambda _: {"config": {**auth.CODEX_CONFIG, key: "override"}}
            issue = AsyncMock()
            client = CodexAppServerClient("codex", cwd="/tmp", env_factory=dict,
                                          external_login=issue, process_factory=FakeProcessFactory(proc))
            with self.subTest(key=key), self.assertRaises(auth.HubLoginError):
                await client.start()
            issue.assert_not_awaited()
            self.assertIsNotNone(proc.returncode)

    async def test_cursor_turn_and_title_keep_native_store_and_endpoint_isolated(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(auth, "request", return_value={"accessToken": "fixture"}):
            env = {"HOME": directory, "CURSOR_API_KEY": "remote", "CURSOR_API_ENDPOINT": "https://remote.invalid",
                   "CURSOR_API_BASE_URL": "https://remote.invalid", "AGENT_CLI_CREDENTIAL_STORE": "file"}
            turn = server.cursor_hub_env(env)
            _, title = cursor_profile(Path(directory), turn)
            for child in (turn, title):
                self.assertEqual(child["AGENT_CLI_CREDENTIAL_STORE"], "memory")
                self.assertEqual(child["CURSOR_AUTH_TOKEN"], "fixture")
                self.assertNotIn("CURSOR_API_KEY", child)
                self.assertNotIn("CURSOR_API_ENDPOINT", child)
                self.assertNotIn("CURSOR_API_BASE_URL", child)
            self.assertEqual(env["AGENT_CLI_CREDENTIAL_STORE"], "file")

    def test_cursor_renews_the_browser_login_without_importing_environment_credentials(self):
        with tempfile.TemporaryDirectory() as directory:
            env = {"HOME": directory, "AGENT_CLI_CREDENTIAL_STORE": "file",
                   "CURSOR_AUTH_TOKEN": "unrelated", "CURSOR_API_KEY": "unrelated"}
            path = _cursor_auth_file(Path(directory), env)
            path.parent.mkdir(parents=True)
            path.write_text(json.dumps({"accessToken": codex_token(expiry=0)}))
            renewed = codex_token()

            def renew(_cmd, *, env):
                self.assertNotIn("CURSOR_AUTH_TOKEN", env)
                self.assertNotIn("CURSOR_API_KEY", env)
                path.write_text(json.dumps({"accessToken": renewed}))

            with patch.object(server, "runner_env", return_value=env), \
                    patch.object(server, "resolve_cursor_executable", return_value="fixture-cursor"), \
                    patch.object(server, "runtime_command", side_effect=renew):
                self.assertEqual(server.hub_cursor_access_token(), renewed)


class CursorHubTokenCacheTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.install = Path(temp.name)
        proof = self.install / ".hub-provider-proof"
        proof.write_text("d" * 64)
        proof.chmod(0o600)
        self.path = auth.socket_path(self.install)
        self.addCleanup(shutil.rmtree, self.path.parent, True)
        self.addCleanup(server.CURSOR_HUB_TOKEN_CACHE.clear)
        server.CURSOR_HUB_TOKEN_CACHE.clear()

    async def start_relay(self, answer_seconds=None):
        program = ["import sys", "sys.path.insert(0, sys.argv[2])", "import hub_provider_auth as auth"]
        if answer_seconds is not None:
            program.append(f"auth.ANSWER_SECONDS = {answer_seconds}")
        program.append("auth.remote_relay(sys.argv[1])")
        proc = await asyncio.create_subprocess_exec(
            sys.executable, "-I", "-c", "\n".join(program), str(self.install), str(Path(auth.__file__).parent),
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL)
        self.addAsyncCleanup(self.end_relay, proc)
        return proc

    async def end_relay(self, proc):
        if proc.returncode is None:
            proc.stdin.close()
            await asyncio.wait_for(proc.wait(), 3)

    async def test_falls_back_to_in_memory_jwt_when_hub_disconnects_or_hangs(self):
        jwt = codex_token("cursor-user", expiry=time.time() + 3600)
        relay = await self.start_relay()
        issue = AsyncMock(return_value={"accessToken": jwt})
        forward = asyncio.create_task(auth.forward_requests(relay, "d" * 64, issue))
        try:
            await wait_until(lambda: self.path.is_socket(), 5)
            with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
                online = await asyncio.to_thread(server.cursor_hub_env, {"HOME": str(self.install)})
            self.assertEqual(online["CURSOR_AUTH_TOKEN"], jwt)
            self.assertEqual(online["AGENT_CLI_CREDENTIAL_STORE"], "memory")
        finally:
            await self.end_relay(relay)
            await asyncio.wait_for(forward, 3)

        self.assertFalse(self.path.exists())
        with self.assertRaises(auth.HubTransportError):
            await asyncio.to_thread(auth.request, self.install, "cursor")

        # Clean disconnect: socket is gone, in-memory cache keeps Cursor running.
        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
            offline = await asyncio.to_thread(server.cursor_hub_env, {"HOME": str(self.install)})
        self.assertEqual(offline["CURSOR_AUTH_TOKEN"], jwt)
        self.assertEqual(offline["AGENT_CLI_CREDENTIAL_STORE"], "memory")

        # Silent drop: relay accepts connection but hub never replies; fallback triggers after short cached timeout.
        hanging = await self.start_relay(answer_seconds=30)
        hanging.stdin.write(b"c" * 64 + b"\n")
        await hanging.stdin.drain()
        self.assertEqual(len(await asyncio.wait_for(hanging.stdout.readline(), 5)), 65)
        await wait_until(lambda: self.path.is_socket(), 5)
        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install), \
                patch.object(server, "CURSOR_HUB_CACHED_REQUEST_TIMEOUT_SECONDS", 0.25):
            started = time.monotonic()
            stalled = await asyncio.to_thread(server.cursor_hub_env, {"HOME": str(self.install)})
            elapsed = time.monotonic() - started
        self.assertEqual(stalled["CURSOR_AUTH_TOKEN"], jwt)
        self.assertLess(elapsed, 2.0)
        # No credential file is written to disk.
        self.assertEqual(sorted(p.name for p in self.install.iterdir()), [".hub-provider-proof"])

    async def test_evicts_cache_and_fails_closed_on_explicit_hub_denial(self):
        jwt = codex_token("cursor-user", expiry=time.time() + 3600)
        calls = 0

        async def issue(backend, previous, refresh):
            nonlocal calls
            calls += 1
            if calls == 1:
                return {"accessToken": jwt}
            raise RuntimeError("signed out on hub")

        relay = await self.start_relay()
        forward = asyncio.create_task(auth.forward_requests(relay, "d" * 64, issue))
        try:
            await wait_until(lambda: self.path.is_socket(), 5)
            with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
                first = await asyncio.to_thread(server.cursor_hub_env, {})
                self.assertEqual(first["CURSOR_AUTH_TOKEN"], jwt)
                with self.assertRaises(auth.HubLoginError) as ctx:
                    await asyncio.to_thread(server.cursor_hub_env, {})
                self.assertNotIsInstance(ctx.exception, auth.HubTransportError)
        finally:
            await self.end_relay(relay)
            await asyncio.wait_for(forward, 3)

        # Cache must be evicted so a subsequent disconnect also fails closed.
        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
            with self.assertRaises(auth.HubTransportError):
                await asyncio.to_thread(server.cursor_hub_env, {})

    async def test_does_not_reuse_near_expiry_cached_jwt(self):
        near_expiry = codex_token("cursor-user", expiry=time.time() + 30)
        relay = await self.start_relay()
        issue = AsyncMock(return_value={"accessToken": near_expiry})
        forward = asyncio.create_task(auth.forward_requests(relay, "d" * 64, issue))
        try:
            await wait_until(lambda: self.path.is_socket(), 5)
            with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
                first = await asyncio.to_thread(server.cursor_hub_env, {})
            self.assertEqual(first["CURSOR_AUTH_TOKEN"], near_expiry)
        finally:
            await self.end_relay(relay)
            await asyncio.wait_for(forward, 3)

        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
            with self.assertRaises(auth.HubTransportError):
                await asyncio.to_thread(server.cursor_hub_env, {})

        # A cached entry whose expiry later falls inside the safety margin is also rejected.
        cache_key = str(self.install.resolve())
        server.CURSOR_HUB_TOKEN_CACHE[cache_key] = (near_expiry, time.time() + 30)
        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
            with self.assertRaises(auth.HubTransportError):
                await asyncio.to_thread(server.cursor_hub_env, {})

    async def test_bad_socket_parent_permissions_fail_closed_without_cache_fallback(self):
        jwt = codex_token("cursor-user", expiry=time.time() + 3600)
        relay = await self.start_relay()
        issue = AsyncMock(return_value={"accessToken": jwt})
        forward = asyncio.create_task(auth.forward_requests(relay, "d" * 64, issue))
        try:
            await wait_until(lambda: self.path.is_socket(), 5)
            with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
                first = await asyncio.to_thread(server.cursor_hub_env, {})
            self.assertEqual(first["CURSOR_AUTH_TOKEN"], jwt)
        finally:
            await self.end_relay(relay)
            await asyncio.wait_for(forward, 3)

        self.path.parent.chmod(0o755)
        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
            with self.assertRaises(auth.HubLoginError) as ctx:
                await asyncio.to_thread(server.cursor_hub_env, {})
            self.assertNotIsInstance(ctx.exception, auth.HubTransportError)
        self.assertEqual(server.CURSOR_HUB_TOKEN_CACHE, {})


class HubAuthRuntimeDiagnosticTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.install = Path(temp.name)
        proof = self.install / ".hub-provider-proof"
        proof.write_text("d" * 64)
        proof.chmod(0o600)
        self.path = auth.socket_path(self.install)
        self.addCleanup(shutil.rmtree, self.path.parent, True)
        self.addCleanup(server.CURSOR_HUB_TOKEN_CACHE.clear)
        server.CURSOR_HUB_TOKEN_CACHE.clear()
        with server.RUNTIME_DIAGNOSTICS_LOCK:
            server.RUNTIME_DIAGNOSTICS.clear()
            server.RUNTIME_DIAGNOSTIC_GENERATIONS.clear()
        self.addCleanup(self._clear_diagnostics)

    def _clear_diagnostics(self):
        with server.RUNTIME_DIAGNOSTICS_LOCK:
            server.RUNTIME_DIAGNOSTICS.clear()
            server.RUNTIME_DIAGNOSTIC_GENERATIONS.clear()
        task = server.HUB_AUTH_REFRESH_STATE.pop("task", None)
        if isinstance(task, asyncio.Task) and not task.done():
            task.cancel()

    async def start_live_relay(self, issue):
        proc = await asyncio.create_subprocess_exec(
            sys.executable, "-I", auth.__file__, str(self.install),
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL,
        )
        forward = asyncio.create_task(auth.forward_requests(proc, "d" * 64, issue))

        async def stop():
            if proc.returncode is None:
                proc.stdin.close()
                await asyncio.wait_for(proc.wait(), 3)
            if not forward.done():
                forward.cancel()
            await asyncio.gather(forward, return_exceptions=True)

        self.addAsyncCleanup(stop)
        await wait_until(lambda: self.path.is_socket(), 5)
        return proc, forward, stop

    async def test_cursor_hub_auth_probe_reports_hub_unavailable_not_local_cli_auth_error(self):
        commands = []

        def fake_cmd(cmd, *, env=None, **_kwargs):
            commands.append((list(cmd), dict(env) if env else None))
            if cmd[1:] == ["--version"]:
                return subprocess.CompletedProcess(cmd, 0, "2026.12.01\n", "")
            if cmd[1:] == ["--list-models"]:
                self.assertEqual(env["CURSOR_AUTH_TOKEN"], jwt)
                return subprocess.CompletedProcess(cmd, list_models_rc, "auto - Auto\n", "sensitive-account@example.com")
            raise AssertionError(cmd)

        jwt = codex_token("cursor-user", expiry=time.time() + 3600)
        list_models_rc = 0
        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install), \
                patch.object(server, "cursor_executable_resolution", return_value=("/bin/cursor-agent", "/bin/cursor-agent", (), None)), \
                patch.object(server, "runtime_command", side_effect=fake_cmd), \
                patch.object(server, "runner_env", return_value={}):
            # 1. Relay socket absent: must report hub unavailability, never local CLI auth failure.
            offline = await asyncio.to_thread(server.probe_runtime, server.BACKEND_CURSOR)
            self.assertEqual(offline["status"], "error")
            self.assertEqual(offline["message"], auth.FAILURE)
            self.assertEqual(offline["action"], server.HUB_PROVIDER_AUTH_ACTION)
            self.assertNotIn("output was omitted", offline["message"])
            self.assertNotIn("cursor-agent status", offline["action"])
            self.assertEqual([cmd for cmd, _ in commands], [["/bin/cursor-agent", "--version"]])

            # 2. Relay online, CLI --list-models exits non-zero: must report CLI check failure without leaking stderr.
            async def issue(_backend, _previous, _refresh):
                return {"accessToken": jwt}

            await self.start_live_relay(issue)
            list_models_rc = 1
            cli_err = await asyncio.to_thread(server.probe_runtime, server.BACKEND_CURSOR)
            self.assertEqual(cli_err["status"], "error")
            self.assertIn("authentication check failed; its output was omitted", cli_err["message"])
            self.assertNotIn("sensitive-account", json.dumps(cli_err))

            # 3. Relay online, CLI --list-models succeeds: ready via hub.
            list_models_rc = 0
            ready = await asyncio.to_thread(server.probe_runtime, server.BACKEND_CURSOR)
            self.assertEqual(ready["status"], "ready")
            self.assertTrue(ready["authenticated"])
            self.assertEqual(ready["message"], "Signed in through the hub.")

    async def test_stale_hub_auth_diagnostic_invalidates_immediately_when_relay_connects_or_rotates(self):
        jwt = codex_token("hub-user", expiry=time.time() + 3600)
        probe_calls = []

        def fake_cmd(cmd, *, env=None, **_kwargs):
            probe_calls.append(list(cmd))
            if cmd[1:] == ["--version"]:
                return subprocess.CompletedProcess(cmd, 0, "2026.12.01\n", "")
            if cmd[1:] == ["--list-models"]:
                self.assertEqual(env["CURSOR_AUTH_TOKEN"], jwt)
                return subprocess.CompletedProcess(cmd, 0, "auto - Auto\n", "")
            raise AssertionError(cmd)

        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install), \
                patch.object(server, "RUNTIME_DIAGNOSTIC_TTL_SECONDS", 300.0), \
                patch.object(server, "cursor_executable_resolution", return_value=("/bin/cursor-agent", "/bin/cursor-agent", (), None)), \
                patch.object(server.shutil, "which", return_value="/bin/codex"), \
                patch.object(server, "runtime_command", side_effect=fake_cmd), \
                patch.object(server, "runner_env", return_value={}):
            # Startup probe ran BEFORE hub_provider_auth.py started -> cached error with _hub_auth_socket_sig=None.
            first_cursor = await asyncio.to_thread(server.runtime_diagnostic, server.BACKEND_CURSOR, force=True)
            first_codex = await asyncio.to_thread(server.runtime_diagnostic, server.BACKEND_CODEX, force=True)
            self.assertEqual(first_cursor["status"], "error")
            self.assertEqual(first_codex["status"], "error")
            self.assertIsNone(first_cursor["_hub_auth_socket_sig"])
            self.assertNotIn("_hub_auth_socket_sig", server.public_runtime_diagnostic(first_cursor))

            # Still offline within TTL: uses cache without re-probing.
            calls_before = len(probe_calls)
            cached_again = await asyncio.to_thread(server.runtime_diagnostic, server.BACKEND_CURSOR)
            self.assertEqual(cached_again["status"], "error")
            self.assertEqual(len(probe_calls), calls_before)

            # Now hub_provider_auth.py connects (still well inside the 300s TTL).
            async def issue(backend, _previous, _refresh):
                if backend == "codex":
                    return {"accessToken": jwt, "chatgptAccountId": "workspace"}
                return {"accessToken": jwt}

            _, _, stop_first = await self.start_live_relay(issue)

            # Turn admission (ensure_runtime_available) must immediately invalidate the stale error and succeed.
            admitted = await server.ensure_runtime_available(server.BACKEND_CURSOR)
            self.assertEqual(admitted["status"], "ready")
            self.assertEqual(admitted["_executable"], "/bin/cursor-agent")

            # Background health-driven refresh must self-heal remaining stale hub backends (codex) without manual Recheck.
            server.schedule_stale_hub_auth_diagnostic_refresh()
            await wait_until(
                lambda: (server.RUNTIME_DIAGNOSTICS.get(server.BACKEND_CODEX) or {}).get("status") == "ready",
                5,
            )
            self.assertEqual(server.runtime_diagnostics_snapshot()[server.BACKEND_CODEX]["status"], "ready")

            # Relay rotation: a failure pinned to relay #1's socket inode immediately invalidates when relay #2 binds.
            deny_codex = True

            async def issue_two(backend, _previous, _refresh):
                if backend == "codex" and deny_codex:
                    raise RuntimeError("temporarily denied")
                return {"accessToken": jwt, "chatgptAccountId": "workspace"}

            await stop_first()
            _, _, stop_second = await self.start_live_relay(issue_two)
            failed = await asyncio.to_thread(server.runtime_diagnostic, server.BACKEND_CODEX, force=True)
            self.assertEqual(failed["status"], "error")
            self.assertIsNotNone(failed["_hub_auth_socket_sig"])

            # Same socket still active -> stays cached (no probe storm).
            calls_same_sock = len(probe_calls)
            still_cached = await asyncio.to_thread(server.runtime_diagnostic, server.BACKEND_CODEX)
            self.assertEqual(still_cached["status"], "error")
            self.assertEqual(len(probe_calls), calls_same_sock)

            # New relay binds fresh socket -> immediately invalidates and recovers!
            deny_codex = False
            await stop_second()
            await self.start_live_relay(issue_two)
            recovered = await server.ensure_runtime_available(server.BACKEND_CODEX)
            self.assertEqual(recovered["status"], "ready")

    async def test_startup_runtime_probe_waits_for_hub_auth_relay_before_probing_hub_backends(self):
        jwt = codex_token("startup-user", expiry=time.time() + 3600)
        probed_order = []

        def fake_probe(backend):
            probed_order.append((backend, server.hub_auth_socket_signature() is not None))
            if backend in server.HUB_AUTH_BACKENDS and server.hub_auth_socket_signature() is None:
                return server.runtime_diagnostic_payload(
                    backend, "error", installed=True, authenticated=None,
                    message=auth.FAILURE, action=server.HUB_PROVIDER_AUTH_ACTION,
                )
            return server.runtime_diagnostic_payload(
                backend, "ready", installed=True, authenticated=True,
                executable=f"/bin/{backend}",
            )

        async def issue(backend, _previous, _refresh):
            return {"accessToken": jwt, "chatgptAccountId": "workspace"}

        claude_models_release = asyncio.Event()

        async def slow_claude_models():
            await claude_models_release.wait()

        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install), \
                patch.object(server, "HUB_AUTH_STARTUP_WAIT_SECONDS", 5.0), \
                patch.object(server, "HUB_AUTH_STARTUP_POLL_SECONDS", 0.05), \
                patch.object(server, "probe_runtime", side_effect=fake_probe), \
                patch.object(server, "discover_claude_native_models", return_value=([], "unavailable")), \
                patch.object(server, "refresh_claude_native_models", side_effect=slow_claude_models):
            startup_task = asyncio.create_task(server.startup_runtime_probe())
            # Non-hub backends (claude, opencode) must probe right away without waiting for the relay.
            await wait_until(lambda: any(b == server.BACKEND_CLAUDE for b, _ in probed_order), 3)
            self.assertFalse(any(b in server.HUB_AUTH_BACKENDS for b, _ in probed_order))

            # Hub finishes deploy and starts hub_provider_auth.py after server startup.
            # Even while Claude native model discovery is still running, hub backends must become ready.
            await self.start_live_relay(issue)
            await wait_until(
                lambda: all(
                    (server.RUNTIME_DIAGNOSTICS.get(b) or {}).get("status") == "ready"
                    for b in server.HUB_AUTH_BACKENDS
                ),
                5,
            )
            claude_models_release.set()
            await asyncio.wait_for(startup_task, 5)

        for backend in server.HUB_AUTH_BACKENDS:
            self.assertEqual(server.RUNTIME_DIAGNOSTICS[backend]["status"], "ready")
        hub_probes = [(b, sock_ready) for b, sock_ready in probed_order if b in server.HUB_AUTH_BACKENDS]
        self.assertEqual(len(hub_probes), len(server.HUB_AUTH_BACKENDS))
        self.assertTrue(all(sock_ready for _, sock_ready in hub_probes))


class GeminiHubDirectKeyCacheTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.install = Path(temp.name)
        proof = self.install / ".hub-provider-proof"
        proof.write_text("d" * 64)
        proof.chmod(0o600)
        self.path = auth.socket_path(self.install)
        self.addCleanup(shutil.rmtree, self.path.parent, True)
        self.addCleanup(server.GEMINI_HUB_DIRECT_KEY_CACHE.clear)
        self.addCleanup(server.GEMINI_HUB_RELAY_CACHE.clear)
        self.addCleanup(server.gemini_gateway.mark_direct_reachable)
        server.GEMINI_HUB_DIRECT_KEY_CACHE.clear()
        server.GEMINI_HUB_RELAY_CACHE.clear()
        server.gemini_gateway.mark_direct_reachable()

    async def start_relay(self, answer_seconds=None):
        program = ["import sys", "sys.path.insert(0, sys.argv[2])", "import hub_provider_auth as auth"]
        if answer_seconds is not None:
            program.append(f"auth.ANSWER_SECONDS = {answer_seconds}")
        program.append("auth.remote_relay(sys.argv[1])")
        proc = await asyncio.create_subprocess_exec(
            sys.executable, "-I", "-c", "\n".join(program), str(self.install), str(Path(auth.__file__).parent),
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL)
        self.addAsyncCleanup(self.end_relay, proc)
        return proc

    async def end_relay(self, proc):
        if proc.returncode is None:
            proc.stdin.close()
            await asyncio.wait_for(proc.wait(), 3)

    async def test_falls_back_to_in_memory_direct_key_when_hub_disconnects_unless_direct_in_cooldown(self):
        relay = await self.start_relay()
        issue = AsyncMock(return_value={
            "accessToken": "relay-token-1",
            "port": 44123,
            "supportsAntigravity": True,
            "directKey": "nvapi-cached-direct-key",
        })
        forward = asyncio.create_task(auth.forward_requests(relay, "d" * 64, issue))
        try:
            await wait_until(lambda: self.path.is_socket(), 5)
            with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
                online = await asyncio.to_thread(server.resolve_hub_gemini_route, require_antigravity=True)
            self.assertEqual(online["direct_key"], "nvapi-cached-direct-key")
            self.assertEqual(online["relay"], ("http://127.0.0.1:44123", "relay-token-1"))
        finally:
            await self.end_relay(relay)
            await asyncio.wait_for(forward, 3)

        self.assertFalse(self.path.exists())
        # Clean disconnect while direct is reachable: in-memory key keeps Antigravity working offline.
        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
            offline = await asyncio.to_thread(server.resolve_hub_gemini_route, require_antigravity=True)
        self.assertEqual(offline["direct_key"], "nvapi-cached-direct-key")
        self.assertIsNone(offline["relay"])

        # Silent hang on hub auth relay: short timeout triggers in-memory direct-key fallback promptly.
        hanging = await self.start_relay(answer_seconds=30)
        hanging.stdin.write(b"c" * 64 + b"\n")
        await hanging.stdin.drain()
        self.assertEqual(len(await asyncio.wait_for(hanging.stdout.readline(), 5)), 65)
        await wait_until(lambda: self.path.is_socket(), 5)
        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install), \
                patch.object(server, "GEMINI_HUB_CACHED_REQUEST_TIMEOUT_SECONDS", 0.25):
            started = time.monotonic()
            stalled = await asyncio.to_thread(server.resolve_hub_gemini_route)
            elapsed = time.monotonic() - started
        self.assertEqual(stalled["direct_key"], "nvapi-cached-direct-key")
        self.assertIsNone(stalled["relay"])
        self.assertLess(elapsed, 2.0)

        # When direct is already known unreachable (cooldown), offline hub must fail closed with HubTransportError.
        await self.end_relay(hanging)
        server.gemini_gateway.mark_direct_unreachable()
        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
            with self.assertRaises(auth.HubTransportError):
                await asyncio.to_thread(server.resolve_hub_gemini_route)

        # No credential file is written to disk.
        self.assertEqual(sorted(p.name for p in self.install.iterdir()), [".hub-provider-proof"])

    async def test_transient_hub_forward_failure_keeps_the_grant_until_an_explicit_denial(self):
        relay = await self.start_relay()
        grant = {"accessToken": "relay", "port": 44123, "supportsAntigravity": True, "directKey": "nvapi-key-1"}
        issue = AsyncMock(side_effect=[
            OSError("private forward failure"), grant, TimeoutError("private timeout"),
            auth.HubTransportError("private relay error"), auth.HubLoginError("revoked"),
        ])
        forward = asyncio.create_task(auth.forward_requests(relay, "d" * 64, issue))
        try:
            await wait_until(lambda: self.path.is_socket(), 5)
            with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
                with self.assertRaisesRegex(auth.HubTransportError, "^Hub provider login is unavailable"):
                    await asyncio.to_thread(server.resolve_hub_gemini_route)
                for _ in range(3):
                    route = await asyncio.to_thread(server.resolve_hub_gemini_route, require_antigravity=True)
                    self.assertEqual(route["direct_key"], grant["directKey"])
                    self.assertEqual(route["relay"], ("http://127.0.0.1:44123", "relay"))
                with self.assertRaises(auth.HubLoginError) as denied:
                    await asyncio.to_thread(server.resolve_hub_gemini_route)
                self.assertNotIsInstance(denied.exception, auth.HubTransportError)
                self.assertEqual(server.GEMINI_HUB_DIRECT_KEY_CACHE, {})
                self.assertEqual(server.GEMINI_HUB_RELAY_CACHE, {})
        finally:
            await self.end_relay(relay)
            await asyncio.wait_for(forward, 3)

    async def test_evicts_cached_direct_key_when_hub_omits_it_or_denies_grant(self):
        responses = iter([
            {"accessToken": "relay-1", "port": 44123, "supportsAntigravity": True, "directKey": "nvapi-key-1"},
            {"accessToken": "relay-2", "port": 44123, "supportsAntigravity": True},
            {"accessToken": "relay-3", "port": 44123, "supportsAntigravity": True, "directKey": "nvapi-key-2"},
            RuntimeError("revoked"),
        ])

        async def issue(_backend, _previous, _refresh):
            item = next(responses)
            if isinstance(item, Exception):
                raise item
            return item

        relay = await self.start_relay()
        forward = asyncio.create_task(auth.forward_requests(relay, "d" * 64, issue))
        try:
            await wait_until(lambda: self.path.is_socket(), 5)
            with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
                r1 = await asyncio.to_thread(server.resolve_hub_gemini_route)
                self.assertEqual(r1["direct_key"], "nvapi-key-1")
                # Hub omits directKey (e.g. AGENTSDOCK_HUB_GEMINI_DIRECT_AUTH=0 or key removed): cache evicted.
                r2 = await asyncio.to_thread(server.resolve_hub_gemini_route)
                self.assertEqual(r2["direct_key"], "")
                self.assertEqual(r2["relay"], ("http://127.0.0.1:44123", "relay-2"))
                self.assertEqual(server.GEMINI_HUB_DIRECT_KEY_CACHE, {})

                r3 = await asyncio.to_thread(server.resolve_hub_gemini_route)
                self.assertEqual(r3["direct_key"], "nvapi-key-2")
                # Hub denies grant: cache evicted.
                with self.assertRaises(auth.HubLoginError) as ctx:
                    await asyncio.to_thread(server.resolve_hub_gemini_route)
                self.assertNotIsInstance(ctx.exception, auth.HubTransportError)
                self.assertEqual(server.GEMINI_HUB_DIRECT_KEY_CACHE, {})
        finally:
            await self.end_relay(relay)
            await asyncio.wait_for(forward, 3)

        # After eviction, subsequent offline disconnect fails closed.
        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
            with self.assertRaises(auth.HubTransportError):
                await asyncio.to_thread(server.resolve_hub_gemini_route)

    async def test_proof_rotation_makes_older_relay_yield_lock(self):
        old_relay = await self.start_relay()
        issue_old = AsyncMock(return_value={"accessToken": "old-tok"})
        forward_old = asyncio.create_task(auth.forward_requests(old_relay, "d" * 64, issue_old))
        try:
            await wait_until(lambda: self.path.is_socket(), 5)
            # Rotate .hub-provider-proof on disk (as happens on redeploy from a new hub).
            proof = self.install / ".hub-provider-proof"
            proof.write_text("e" * 64)
            proof.chmod(0o600)
            # Trigger a PROBE via a second relay attempt -> old relay notices proof changed and exits.
            blocked = await self.start_relay()
            self.assertEqual(await asyncio.wait_for(blocked.wait(), 5), 1)
            self.assertEqual(await asyncio.wait_for(old_relay.wait(), 5), 0)
        finally:
            forward_old.cancel()
            await asyncio.gather(forward_old, return_exceptions=True)

        # Now the new hub's relay acquires the lock and authenticates with the rotated proof.
        new_relay = await self.start_relay()
        issue_new = AsyncMock(return_value={"accessToken": "new-tok"})
        forward_new = asyncio.create_task(auth.forward_requests(new_relay, "e" * 64, issue_new))
        try:
            await wait_until(lambda: self.path.is_socket(), 5)
            self.assertEqual(await asyncio.to_thread(auth.request, self.install, "cursor"), {"accessToken": "new-tok"})
        finally:
            await self.end_relay(new_relay)
            await asyncio.wait_for(forward_new, 3)

    async def test_congested_same_relay_falls_back_to_cached_relay_under_direct_cooldown_and_skips_closed_clients(self):
        # 1. Closed queued clients are skipped without forwarding zombie requests over SSH.
        gate = asyncio.Event()
        calls = []

        async def gated_issue(backend, previous, refresh):
            calls.append(backend)
            if len(calls) == 1:
                await gate.wait()
            return {
                "accessToken": f"tok-{len(calls)}",
                "port": 44123,
                "supportsAntigravity": True,
                "directKey": "nvapi-cached-direct-key",
            }

        relay = await self.start_relay()
        forward = asyncio.create_task(auth.forward_requests(relay, "d" * 64, gated_issue))
        try:
            await wait_until(lambda: self.path.is_socket(), 5)
            # First request holds remote_relay inside select waiting on hub.
            first_req = asyncio.create_task(asyncio.to_thread(auth.request, self.install, "gemini", timeout=5))
            await wait_until(lambda: len(calls) == 1, 5)

            # Queue a zombie client that writes its request and immediately closes (simulating client timeout),
            # followed by a live client that stays open.
            zombie = socket.socket(socket.AF_UNIX)
            zombie.connect(str(self.path))
            zombie.sendall(b'["cursor", "", false]\n')
            zombie.close()

            live_req = asyncio.create_task(asyncio.to_thread(auth.request, self.install, "gemini", timeout=5))
            await asyncio.sleep(0.1)
            gate.set()
            r_first = await first_req
            r_live = await live_req
            self.assertEqual(r_first["accessToken"], "tok-1")
            self.assertEqual(r_live["accessToken"], "tok-2")
            self.assertEqual(calls, ["gemini", "gemini"])
        finally:
            gate.set()
            await self.end_relay(relay)
            await asyncio.wait_for(forward, 3)

        # 2. Verify live-same-socket cached relay fallback under direct cooldown,
        # and fail-closed behavior on allow_cached_relay=False or socket death.
        block_next = False
        hold = asyncio.Event()

        async def controllable_issue(backend, previous, refresh):
            if block_next:
                await hold.wait()
            return {
                "accessToken": "relay-live-tok",
                "port": 44888,
                "supportsAntigravity": True,
                "directKey": "nvapi-live-key",
            }

        relay2 = await self.start_relay()
        forward2 = asyncio.create_task(auth.forward_requests(relay2, "d" * 64, controllable_issue))
        try:
            await wait_until(lambda: self.path.is_socket(), 5)
            with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
                r_init = await asyncio.to_thread(server.resolve_hub_gemini_route, require_antigravity=True)
                self.assertEqual(r_init["relay"], ("http://127.0.0.1:44888", "relay-live-tok"))

                # Air-gapped OCI pod: direct is unreachable, and the SAME relay stalls behind uploads.
                server.gemini_gateway.mark_direct_unreachable()
                block_next = True
                with patch.object(server, "GEMINI_HUB_CACHED_REQUEST_TIMEOUT_SECONDS", 0.25):
                    fallback = await asyncio.to_thread(server.resolve_hub_gemini_route, require_antigravity=True)
                    self.assertEqual(fallback["direct_key"], "")
                    self.assertEqual(fallback["relay"], ("http://127.0.0.1:44888", "relay-live-tok"))

                    # Explicit fresh route refresh must NOT return the cached relay.
                    with patch.object(auth, "request", side_effect=auth.HubTransportError(auth.FAILURE)):
                        with self.assertRaises(auth.HubTransportError):
                            await asyncio.to_thread(
                                server.resolve_hub_gemini_route,
                                require_antigravity=True,
                                allow_cached_relay=False,
                            )
        finally:
            hold.set()
            await self.end_relay(relay2)
            await asyncio.wait_for(forward2, 3)

        # Once the relay exits and unlinks its socket, air-gapped Gemini must fail closed.
        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
            with self.assertRaises(auth.HubTransportError):
                await asyncio.to_thread(server.resolve_hub_gemini_route, require_antigravity=True)

    async def test_gemini_grant_bounds_slow_skill_sync_and_coalesces(self):
        import remote_servers as rs

        config_dir = self.install.parent / "hub-config"
        config_dir.mkdir(mode=0o700, exist_ok=True)
        (config_dir / "gemini-inference-key").write_text("nvapi-sync-test\n", encoding="utf-8")
        (config_dir / "gemini-inference-key").chmod(0o600)

        sync_calls = 0
        release_sync = asyncio.Event()
        sync_finished = asyncio.Event()

        async def slow_skill_sync():
            nonlocal sync_calls
            sync_calls += 1
            await release_sync.wait()
            sync_finished.set()

        class FakeProc:
            def __init__(self, stdout: bytes = b""):
                self.pid = 424242
                self.returncode = 0
                self._stdout = stdout

            async def communicate(self):
                return (self._stdout, b"")

            def kill(self):
                pass

            async def wait(self):
                return 0

        async def fake_exec(*args, **kwargs):
            if "-O" in args and "forward" in args:
                return FakeProc(b"54321\n")
            return FakeProc()

        observed: list[dict] = []

        async def fake_forward(_proc, _key, issue):
            observed.append(await issue("gemini", "", False))
            observed.append(await issue("gemini", "", False))
            release_sync.set()
            await asyncio.wait_for(sync_finished.wait(), 5)
            raise asyncio.CancelledError()

        remote = rs.RemoteServer(
            id="rem123456789",
            name="oci-test",
            ssh_host="oci-test",
            install_dir=".agentsdock-server",
            remote_port=7850,
            local_port=17850,
            token="t" * 48,
            created_at="2026-12-09T00:00:00Z",
        )
        tunnel = rs.Tunnel(remote, None, on_gemini_grant=slow_skill_sync)
        started = asyncio.get_running_loop().time()
        with patch.dict(os.environ, {"AGENTS_SERVER_CONFIG_DIR": str(config_dir)}), \
                patch.object(rs.gemini_gateway, "hub_key", ""), \
                patch.object(rs.asyncio, "create_subprocess_exec", fake_exec), \
                patch.object(rs, "tell_group_killer", lambda *_a, **_kw: None), \
                patch.object(rs, "kill_process_group", lambda *_a, **_kw: None), \
                patch.object(rs.hub_provider_auth, "forward_requests", fake_forward):
            with self.assertRaises(asyncio.CancelledError):
                await tunnel._serve_provider_auth(rs.SSHRoute([], "oci-test", {}))
        elapsed = asyncio.get_running_loop().time() - started

        self.assertEqual(len(observed), 2)
        self.assertEqual(observed[0]["port"], 54321)
        self.assertEqual(observed[1]["port"], 54321)
        # First grant bounds wait at 2.5s; second grant returns immediately while the in-flight
        # sync continues in the background instead of duplicating or stacking timeouts.
        self.assertLess(elapsed, 4.5)
        self.assertEqual(sync_calls, 1)
        self.assertTrue(sync_finished.is_set())

    async def test_expired_direct_cooldown_on_airgapped_host_waits_for_rotated_relay(self):
        relay1 = await self.start_relay()
        issue1 = AsyncMock(return_value={
            "accessToken": "relay-old",
            "port": 44201,
            "supportsAntigravity": True,
            "directKey": "nvapi-airgapped-key",
        })
        forward1 = asyncio.create_task(auth.forward_requests(relay1, "d" * 64, issue1))
        try:
            await wait_until(lambda: self.path.is_socket(), 5)
            with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
                r1 = await asyncio.to_thread(server.resolve_hub_gemini_route, require_antigravity=True)
            self.assertEqual(r1["relay"], ("http://127.0.0.1:44201", "relay-old"))
        finally:
            await self.end_relay(relay1)
            await asyncio.wait_for(forward1, 3)

        # Direct failed previously and the 300s probe cooldown already expired:
        # direct_in_cooldown() is False, while direct_last_unreachable() stays True.
        server.gemini_gateway.mark_direct_unreachable(0.0)
        self.assertFalse(server.gemini_gateway.direct_in_cooldown())
        self.assertTrue(server.gemini_gateway.direct_last_unreachable())

        # Start rotated relay #2 whose first Gemini grant takes longer than the cached 4s fast-path
        # timeout (0.2s in test, grant takes 0.6s). Must wait for relay #2 instead of falling back
        # to dead direct_key-only.
        async def slow_first_grant(_backend, _previous, _refresh):
            await asyncio.sleep(0.6)
            return {
                "accessToken": "relay-rotated",
                "port": 44202,
                "supportsAntigravity": True,
                "directKey": "nvapi-airgapped-key",
            }

        relay2 = await self.start_relay()
        forward2 = asyncio.create_task(auth.forward_requests(relay2, "d" * 64, slow_first_grant))
        try:
            await wait_until(lambda: self.path.is_socket(), 5)
            with patch.object(server, "HUB_PROVIDER_INSTALL", self.install), \
                    patch.object(server, "GEMINI_HUB_CACHED_REQUEST_TIMEOUT_SECONDS", 0.2):
                r2 = await asyncio.to_thread(server.resolve_hub_gemini_route, require_antigravity=True)
            self.assertEqual(r2["relay"], ("http://127.0.0.1:44202", "relay-rotated"))
        finally:
            await self.end_relay(relay2)
            await asyncio.wait_for(forward2, 3)

        # When the relay disconnects while direct was last unreachable, fail closed with HubTransportError.
        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
            with self.assertRaises(auth.HubTransportError):
                await asyncio.to_thread(server.resolve_hub_gemini_route, require_antigravity=True)

        # Once direct succeeds again, offline direct-key fallback is re-enabled.
        server.gemini_gateway.mark_direct_reachable()
        with patch.object(server, "HUB_PROVIDER_INSTALL", self.install):
            offline = await asyncio.to_thread(server.resolve_hub_gemini_route, require_antigravity=True)
        self.assertEqual(offline["direct_key"], "nvapi-airgapped-key")
        self.assertIsNone(offline["relay"])


