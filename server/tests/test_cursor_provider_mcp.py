"""Cursor native config, narrow MCP permission, IPC bounds and run revocation."""
import asyncio
from contextlib import ExitStack
import json
from pathlib import Path
import subprocess
import sys
from types import SimpleNamespace
import unittest
import tempfile
import os
from unittest.mock import AsyncMock, patch

from cursor_provider_mcp import (
    CursorToolBroker, CursorRuntimeProfile, MCP_NAME, MCP_ALLOW, ENV_PORT, ENV_SECRET,
    MAX_MESSAGE, MAIL_HINT_MAX_BYTES, PLUGIN_NAME, permission_snapshot, config_root, read_config,
)


class ProfileTests(unittest.TestCase):
    def test_permissions_preserve_allow_scope_and_all_denies(self):
        base = {"permissions": {"allow": ["Shell(ls)"], "deny": ["Mcp(*:*)", "Shell(rm)"]}, "notifications": False}
        project = {"permissions": {"allow": ["Read(src/**)"], "deny": ["Write(.env)"]}}
        result = permission_snapshot(base, [project])
        self.assertEqual(result["permissions"]["allow"], ["Read(src/**)", MCP_ALLOW])
        self.assertEqual(result["permissions"]["deny"], ["Mcp(*:*)", "Shell(rm)", "Write(.env)"])
        self.assertFalse(result["notifications"])
        self.assertEqual(base["permissions"]["allow"], ["Shell(ls)"])
        self.assertEqual(permission_snapshot({}, [])["permissions"]["allow"], ["Shell(ls)", MCP_ALLOW])

    def test_malformed_permissions_fail_closed(self):
        for value in (None, "all", {"allow": "*"}, {"deny": [1]}, {"unknown": []}):
            with self.subTest(value=value), self.assertRaises(ValueError):
                permission_snapshot({"permissions": value}, [])

    def test_profile_never_mutates_native_files_and_removes_temporary_permission(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            config = home / ".cursor"
            config.mkdir(parents=True)
            original = '{"permissions":{"allow":["Shell(ls)"],"deny":["Shell(rm)"]}}'
            (config / "cli-config.json").write_text(original)
            (config / "mcp.json").write_text('{"mcpServers":{}}')
            ((config / "projects").resolve()).mkdir()
            cwd = root / "workspace"
            (cwd / ".cursor").mkdir(parents=True)
            (cwd / ".cursor/cli.json").write_text('{"permissions":{"deny":["Mcp(*:danger)"]}}')
            env = {"HOME": str(home), "PATH": os.defpath, ENV_PORT: "1", ENV_SECRET: "synthetic"}
            profile = CursorRuntimeProfile(env, str(cwd))
            try:
                injected, flags = profile.prepare()
                overlay = Path(injected["CURSOR_CONFIG_DIR"])
                history = overlay / "chats" / "first-session"
                history.parent.mkdir(exist_ok=True)
                history.write_text("remember this turn")
                permissions = json.loads((overlay / "cli-config.json").read_text())["permissions"]
                self.assertIn(MCP_ALLOW, permissions["allow"])
                self.assertEqual(permissions["deny"], ["Shell(rm)", "Mcp(*:danger)"])
                self.assertEqual((config / "cli-config.json").read_text(), original)
                self.assertEqual((overlay / "projects").resolve(), (config / "projects").resolve())
                self.assertEqual(set(injected), {"CURSOR_CONFIG_DIR"})
                self.assertEqual(flags[0], "--disable-project-configs")
                self.assertNotIn("--force", flags)
                self.assertNotIn("--approve-mcps", flags)
                self.assertEqual((overlay / "cli-config.json").stat().st_mode & 0o777, 0o600)
                plugin_dir = Path(flags[flags.index("--plugin-dir") + 1])
                self.assertFalse((plugin_dir / "hooks" / "hooks.json").exists())
            finally:
                profile.close()
            self.assertFalse(overlay.exists())
            self.assertEqual((config / "chats/first-session").read_text(), "remember this turn")
            self.assertEqual((config / "cli-config.json").read_text(), original)
            self.assertTrue(((config / "projects").resolve()).is_dir())

    def test_profile_mail_hook_registers_private_plugin_hooks_without_secret(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            config = home / ".cursor"
            config.mkdir(parents=True)
            cwd = root / "workspace"
            cwd.mkdir()
            env = {"HOME": str(home), "PATH": os.defpath, ENV_PORT: "1", ENV_SECRET: "super-secret-value"}
            profile = CursorRuntimeProfile(env, str(cwd), mail_hook=True)
            try:
                _injected, flags = profile.prepare()
                plugin_dir = Path(flags[flags.index("--plugin-dir") + 1])
                hooks_file = plugin_dir / "hooks" / "hooks.json"
                self.assertTrue(hooks_file.is_file())
                self.assertEqual(hooks_file.stat().st_mode & 0o777, 0o600)
                raw = hooks_file.read_text(encoding="utf-8")
                self.assertNotIn("super-secret-value", raw)
                parsed = json.loads(raw)
                self.assertEqual(parsed["version"], 1)
                self.assertEqual(set(parsed["hooks"]), {"postToolUse", "postToolUseFailure"})
                for event_name in ("postToolUse", "postToolUseFailure"):
                    entries = parsed["hooks"][event_name]
                    self.assertEqual(len(entries), 1)
                    self.assertIn("--mail-hook", entries[0]["command"])
                self.assertFalse((config / "hooks.json").exists())
            finally:
                profile.close()
            self.assertFalse(hooks_file.exists())

    @unittest.skipUnless(hasattr(os, "mkfifo"), "requires a native FIFO")
    def test_repository_fifo_is_rejected_without_blocking(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "cli.json"
            os.mkfifo(path)
            with self.assertRaises(ValueError):
                read_config(path)

    def test_config_roots_preserve_native_override(self):
        self.assertEqual(config_root({"HOME": "/home/test"}), Path("/home/test/.cursor").resolve())
        self.assertEqual(config_root({"HOME": "/home/test", "XDG_CONFIG_HOME": "/tmp/cfg"}), Path("/tmp/cfg/cursor").resolve())
        self.assertEqual(config_root({"CURSOR_CONFIG_DIR": "/tmp/private"}), Path("/tmp/private").resolve())


class BrokerTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.executor = AsyncMock(return_value=('accepted: message-id', False))
        self.broker = CursorToolBroker({"name": "run"}, self.executor)
        self.env = await self.broker.start()
        self.addAsyncCleanup(self.broker.close)

    async def send(self, request):
        reader, writer = await asyncio.open_connection("127.0.0.1", int(self.env[ENV_PORT]))
        writer.write((json.dumps(request) + "\n").encode())
        await writer.drain()
        result = await asyncio.wait_for(reader.readline(), 2)
        writer.close()
        await writer.wait_closed()
        return json.loads(result)

    async def test_wrong_instance_secret_never_executes(self):
        result = await self.send({"secret": "different-server", "method": "call", "key": "k", "arguments": {}})
        self.assertIn("error", result)
        self.executor.assert_not_awaited()
        self.assertNotIn("different-server", json.dumps(result))

    async def test_exact_broker_passes_arguments_and_call_identity(self):
        args = {"helper": "chats", "arguments": ["inbox"]}
        result = await self.send({"secret": self.env[ENV_SECRET], "method": "call", "key": "stable", "arguments": args})
        self.executor.assert_awaited_once_with(args, "stable")
        self.assertFalse(result["result"]["isError"])

    async def test_expired_run_failure_not_reported_as_delivery(self):
        self.executor.side_effect = RuntimeError("sensitive internal value")
        result = await self.send({"secret": self.env[ENV_SECRET], "method": "call", "key": "k", "arguments": {}})
        self.assertIn("error", result)
        self.assertNotIn("sensitive", json.dumps(result))

    async def test_close_cancels_pending_call_and_revokes_endpoint(self):
        started = asyncio.Event()
        cancelled = asyncio.Event()
        async def pending(*_):
            started.set()
            try:
                await asyncio.Event().wait()
            finally:
                cancelled.set()
        self.executor.side_effect = pending
        reader, writer = await asyncio.open_connection("127.0.0.1", int(self.env[ENV_PORT]))
        writer.write((json.dumps({"secret": self.env[ENV_SECRET], "method": "call", "key": "k", "arguments": {}}) + "\n").encode())
        await writer.drain()
        await asyncio.wait_for(started.wait(), 2)
        await self.broker.close()
        self.assertTrue(cancelled.is_set())
        self.assertEqual(await reader.read(), b"")
        writer.close()
        await writer.wait_closed()
        with self.assertRaises(OSError):
            await asyncio.open_connection("127.0.0.1", int(self.env[ENV_PORT]))

    async def test_mail_hint_ipc_and_cli_hook_fail_open(self):
        received = []

        async def mail_hint(hook_input):
            received.append(hook_input)
            if hook_input.get("oversized"):
                return "x" * (MAIL_HINT_MAX_BYTES + 1)
            if hook_input.get("empty"):
                return None
            return "Unread agent mail is available."

        broker = CursorToolBroker({"name": "run"}, self.executor, mail_hint=mail_hint)
        env = await broker.start()
        self.addAsyncCleanup(broker.close)
        script = str(Path(__file__).resolve().parents[1] / "cursor_provider_mcp.py")
        hook_env = {**os.environ, **env}
        payload = {"hook_event_name": "postToolUse", "conversation_id": "conv-1", "tool_name": "Shell"}
        proc = await asyncio.to_thread(
            subprocess.run,
            [sys.executable, script, "--mail-hook"],
            input=json.dumps(payload),
            capture_output=True,
            text=True,
            env=hook_env,
            timeout=10,
        )
        self.assertEqual(proc.returncode, 0)
        self.assertEqual(json.loads(proc.stdout), {"additional_context": "Unread agent mail is available."})
        self.assertEqual(received, [payload])

        for extra in ({"empty": True}, {"oversized": True}):
            proc = await asyncio.to_thread(
                subprocess.run,
                [sys.executable, script, "--mail-hook"],
                input=json.dumps({**payload, **extra}),
                capture_output=True,
                text=True,
                env=hook_env,
                timeout=10,
            )
            self.assertEqual(proc.returncode, 0)
            self.assertEqual(json.loads(proc.stdout), {})

        # Invalid stdin or closed broker must fail open with {} and exit 0.
        await broker.close()
        for raw_in in ("not-json", json.dumps(payload)):
            proc = await asyncio.to_thread(
                subprocess.run,
                [sys.executable, script, "--mail-hook"],
                input=raw_in,
                capture_output=True,
                text=True,
                env=hook_env,
                timeout=10,
            )
            self.assertEqual(proc.returncode, 0)
            self.assertEqual(json.loads(proc.stdout), {})


class CursorOwnerTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        import agent_server as server
        self.server = server
        self.stack = ExitStack()
        self.addCleanup(self.stack.close)
        self.ready = asyncio.Event()
        self.ready.set()
        self.active = {"run_id": "run_test", "backend": "cursor", "transport": "exec",
                       "proc": SimpleNamespace(returncode=None), "provider_turn_ready": True,
                       "provider_tools_ready": self.ready, "cursor_mcp_owner_token": "owner"}
        state = {"ACTIVE": {"chat": self.active}, "CURRENT_TURNS": {"chat": {"run_id": "run_test"}},
                 "BUSY_SESSIONS": {"chat"}, "STOPPED_RUNS": set(), "DELETING_SESSIONS": set(),
                 "DELETED_SESSION_TOMBSTONES": set(), "STORE": SimpleNamespace(sessions={"chat": {}}),
                 "ACTIVE_LOCK": asyncio.Lock(), "CROSS_CHAT_CAPABILITY_LOCK": asyncio.Lock(),
                 "CROSS_CHAT_CAPABILITIES": {"token": {"source_session_id": "chat", "source_run_id": "run_test",
                   "authority_path": str(server.CROSS_CHAT_AUTHORITY_ROOT / ('run_test-' + '0' * 32 + '.json')),
                   "provider_runtime_env": {}}}}
        for name, value in state.items():
            self.stack.enter_context(patch.object(server, name, value))

    async def snapshot(self, **kwargs):
        return await self.server.provider_tool_capability_snapshot("chat", "run_test", backend="cursor", cursor_owner_token=kwargs.get("owner", "owner"))

    async def test_live_owner_and_capability_both_required(self):
        await self.snapshot()
        self.server.CROSS_CHAT_CAPABILITIES.clear()
        with self.assertRaises(self.server.ProviderToolError):
            await self.snapshot()

    async def test_stopped_replaced_exited_or_foreign_owner_rejected(self):
        for key, value in (("stop_requested", True), ("run_id", "run_other"),
                           ("transport", "acp"), ("cursor_mcp_owner_token", "other"),
                           ("proc", SimpleNamespace(returncode=0)), ("provider_turn_ready", False)):
            original = self.active.get(key)
            self.active[key] = value
            with self.subTest(key=key), self.assertRaises(self.server.ProviderToolError):
                await self.snapshot()
            self.active[key] = original
        with self.assertRaises(self.server.ProviderToolError):
            await self.snapshot(owner="stale-run")
        self.server.STOPPED_RUNS.add("run_test")
        with self.assertRaises(self.server.ProviderToolError):
            await self.snapshot()

    async def test_ambiguous_capability_and_other_chat_denied(self):
        self.server.CROSS_CHAT_CAPABILITIES["second"] = dict(self.server.CROSS_CHAT_CAPABILITIES["token"])
        with self.assertRaises(self.server.ProviderToolError):
            await self.snapshot()
        self.server.CROSS_CHAT_CAPABILITIES.pop("second")
        self.server.CURRENT_TURNS["chat"]["run_id"] = "run_successor"
        with self.assertRaises(self.server.ProviderToolError):
            await self.snapshot()


class CursorMailHintHookTests(unittest.IsolatedAsyncioTestCase):
    async def test_run_cursor_mail_hook_enforces_owner_and_parent_fence(self):
        import agent_server as server

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            (home / ".cursor").mkdir(parents=True)
            cwd = root / "workspace"
            cwd.mkdir()
            ready = asyncio.Event()
            ready.set()
            active: dict = {}
            state = {
                "ACTIVE": {"chat": active},
                "CURRENT_TURNS": {"chat": {"run_id": "run_cursor_mail"}},
                "BUSY_SESSIONS": {"chat"},
                "STOPPED_RUNS": set(),
                "DELETING_SESSIONS": set(),
                "DELETED_SESSION_TOMBSTONES": set(),
                "CHAT_MAILBOX_PENDING": {"chat"},
                "STORE": SimpleNamespace(sessions={"chat": {"cwd": str(cwd)}}),
                "ACTIVE_LOCK": asyncio.Lock(),
                "CROSS_CHAT_CAPABILITY_LOCK": asyncio.Lock(),
                "CROSS_CHAT_CAPABILITIES": {
                    "tok": {
                        "source_session_id": "chat",
                        "source_run_id": "run_cursor_mail",
                        "authority_path": str(server.CROSS_CHAT_AUTHORITY_ROOT / ("run_cursor_mail-" + "0" * 32 + ".json")),
                        "provider_runtime_env": {},
                    }
                },
            }

            async def call_hook(tool_env: dict[str, str], payload: dict) -> dict:
                reader, writer = await asyncio.open_connection("127.0.0.1", int(tool_env[ENV_PORT]))
                writer.write((json.dumps({
                    "secret": tool_env[ENV_SECRET],
                    "method": "mail_hint",
                    "hook_input": payload,
                }) + "\n").encode())
                await writer.drain()
                line = await asyncio.wait_for(reader.readline(), 2)
                writer.close()
                await writer.wait_closed()
                return json.loads(line)["result"]

            async def fake_run_cursor_process(session_id, run_id, prompt, selected, manifest_path, **_kwargs):
                active.update({
                    "run_id": run_id,
                    "backend": server.BACKEND_CURSOR,
                    "transport": "exec",
                    "proc": SimpleNamespace(returncode=None),
                    "provider_turn_ready": True,
                    "provider_tools_ready": ready,
                    "provider_session_id": "cursor-conv-parent",
                    "cursor_mcp_owner_token": selected["_cursor_mcp_owner_token"],
                })
                tool_env = selected["_cursor_tool_env"]
                flags = selected["_cursor_tool_flags"]
                plugin_dir = Path(flags[flags.index("--plugin-dir") + 1])
                self.assertTrue((plugin_dir / "hooks" / "hooks.json").is_file())

                # Subagents, interrupts, wrong hook events, and foreign/missing conversations must not steal the hint.
                for rejected in (
                    {"hook_event_name": "preToolUse", "conversation_id": "cursor-conv-parent"},
                    {"hook_event_name": "postToolUseFailure", "conversation_id": "cursor-conv-parent", "is_interrupt": True},
                    {"hook_event_name": "postToolUse", "conversation_id": "cursor-conv-parent", "agent_id": "sub-1"},
                    {"hook_event_name": "postToolUse", "conversation_id": "cursor-conv-parent", "parent_tool_use_id": "tu-1"},
                    {"hook_event_name": "postToolUse", "conversation_id": "cursor-conv-parent", "parent_tool_call_id": "tc-1"},
                    {"hook_event_name": "postToolUse", "conversation_id": "cursor-conv-child"},
                    {"hook_event_name": "postToolUse", "conversation_id": "cursor-conv-parent", "session_id": "other"},
                    {"hook_event_name": "postToolUse"},
                ):
                    with self.subTest(rejected=rejected):
                        self.assertEqual(await call_hook(tool_env, rejected), {})
                        self.assertFalse(active.get("chat_mailbox_hint_sent"))

                # Valid parent postToolUse consumes the unread batch hint once.
                first = await call_hook(tool_env, {
                    "hook_event_name": "postToolUse",
                    "conversation_id": "cursor-conv-parent",
                    "session_id": "cursor-conv-parent",
                    "tool_name": "Shell",
                })
                self.assertIn("Unread agent mail is available", first.get("additional_context", ""))
                self.assertTrue(active.get("chat_mailbox_hint_sent"))

                # Second hook in the same unread wave returns empty (no spam).
                self.assertEqual(await call_hook(tool_env, {
                    "hook_event_name": "postToolUse",
                    "conversation_id": "cursor-conv-parent",
                }), {})

                # After reading clears the hint flag and a new message arrives, postToolUseFailure also delivers.
                active.pop("chat_mailbox_hint_sent", None)
                second = await call_hook(tool_env, {
                    "hook_event_name": "postToolUseFailure",
                    "conversation_id": "cursor-conv-parent",
                    "is_interrupt": False,
                })
                self.assertIn("Unread agent mail is available", second.get("additional_context", ""))

                # Stopped run must not deliver even after flag reset.
                active.pop("chat_mailbox_hint_sent", None)
                active["stop_requested"] = True
                self.assertEqual(await call_hook(tool_env, {
                    "hook_event_name": "postToolUse",
                    "conversation_id": "cursor-conv-parent",
                }), {})

            with ExitStack() as stack:
                for name, value in state.items():
                    stack.enter_context(patch.object(server, name, value))
                stack.enter_context(patch.object(server, "agent_runner_env", return_value={"HOME": str(home), "PATH": os.defpath}))
                stack.enter_context(patch.object(server, "chat_mailbox_pairs", return_value={"pair-1"}))
                stack.enter_context(patch.object(server, "run_cursor_process", side_effect=fake_run_cursor_process))
                await server.run_cursor("chat", "run_cursor_mail", "hello", {"cwd": str(cwd)}, root / "manifest.json")


if __name__ == "__main__":
    unittest.main()
