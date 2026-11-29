import asyncio
import gc
import json
import unittest
from unittest.mock import patch
from collections.abc import AsyncIterable, AsyncIterator
from importlib.metadata import version
from typing import Any

import claude_sdk_client
from claude_sdk_client import (
    CLAUDE_NON_DURABLE_SCHEDULER_TOOLS,
    CLAUDE_PROVIDER_MCP_SERVER_NAME,
    CLAUDE_PROVIDER_MCP_TOOL_NAME,
    CLAUDE_SDK_MCP_STATUS_SCAN_LIMIT,
    CLAUDE_SDK_MCP_STATUS_TRUNCATED_KEY,
    ClaudeSDKConfigurationConflict,
    ClaudeSDKControlTimeout,
    ClaudeSDKGenerationChanged,
    ClaudeSDKLoopError,
    ClaudeSDKMCPServerNotFound,
    ClaudeSDKQueryError,
    ClaudeSDKRunActive,
    ClaudeSDKSupervisorError,
    ClaudeSDKSupervisorClosed,
    ClaudeSDKSupervisorManager,
    ClaudeSDKUnavailable,
    claude_background_tracking_hooks,
    claude_nondurable_scheduler_reason,
    claude_untracked_background_reason,
    reject_nondurable_scheduler_hook,
    reject_subagent_provider_tool_hook,
    reject_untracked_background_hook,
    _parse_claude_sdk_message,
    _query_message_stream,
)


class FakeClaudeClient:
    def __init__(
        self,
        options: Any,
        *,
        connect_error: Exception | None = None,
        query_error: Exception | None = None,
        auto_ack: bool = True,
        query_prefix_messages: list[Any] | None = None,
    ) -> None:
        self.options = options
        self.connect_error = connect_error
        self.query_error = query_error
        self.auto_ack = auto_ack
        self.send_now_answer = "delivering"
        self.switch_error: Exception | None = None
        self.query_prefix_messages = list(query_prefix_messages or [])
        self.messages: asyncio.Queue[Any] = asyncio.Queue()
        self.calls: list[tuple[Any, ...]] = []
        self.query_envelopes: list[list[dict[str, Any]]] = []
        self.connected = False
        self.disconnected = False
        self.owner_loop: asyncio.AbstractEventLoop | None = None
        self.context_usage: dict[str, Any] = {
            "totalTokens": 12_345,
            "maxTokens": 180_000,
            "rawMaxTokens": 200_000,
            "percentage": 6.86,
            "model": "claude-sonnet-4-5",
        }
        self.mcp_servers: list[dict[str, Any]] = [
            {
                "name": "calendar",
                "status": "connected",
                "scope": "user",
                "tools": [{"name": "events"}],
            },
            {"name": "dayone", "status": "failed", "error": "private"},
            {"name": "login", "status": "needs-auth"},
            {"name": "disabled", "status": "disabled"},
        ]
        self.server_info: dict[str, Any] = {
            "commands": [
                {
                    "name": "review",
                    "description": "Review the current changes",
                    "argumentHint": "[focus]",
                }
            ],
            "account": {
                "email": "private@example.test",
                "organization": "Private Org",
            },
            "pid": 12345,
        }

    def _record(self, *call: Any) -> None:
        loop = asyncio.get_running_loop()
        if self.owner_loop is None:
            self.owner_loop = loop
        elif self.owner_loop is not loop:
            raise AssertionError("fake client crossed event loops")
        self.calls.append(call)

    async def connect(self) -> None:
        self._record("connect")
        if self.connect_error is not None:
            raise self.connect_error
        self.connected = True

    async def query(
        self,
        prompt: str | AsyncIterable[dict[str, Any]],
        **kwargs: Any,
    ) -> None:
        prompt_text, correlation_id, envelope = await materialize_query(prompt)
        self._record("query", prompt_text, kwargs)
        self.query_envelopes.append(envelope)
        if self.query_error is not None:
            raise self.query_error
        for message in self.query_prefix_messages:
            await self.messages.put(message)
        if self.auto_ack and correlation_id:
            await self.messages.put(replay_ack(correlation_id))

    async def receive_messages(self) -> AsyncIterator[Any]:
        self._record("receive_messages")
        while True:
            value = await self.messages.get()
            if isinstance(value, BaseException):
                raise value
            if value is StopAsyncIteration:
                return
            yield value

    async def interrupt(self) -> None:
        self._record("interrupt")

    async def background_agent(self, tool_use_id: str) -> bool:
        self._record("background_agent", tool_use_id)
        return True

    async def stop_task(self, task_id: str) -> None:
        self._record("stop_task", task_id)

    async def send_queued_now(self) -> dict[str, Any]:
        self._record("send_queued_now")
        return {"still_queued": [], "send_now": self.send_now_answer}

    async def switch_model_and_effort(self, model: str | None, effort: str | None) -> None:
        self._record("switch_model_and_effort", model, effort)
        if self.switch_error is not None:
            raise self.switch_error

    async def get_context_usage(self) -> dict[str, Any]:
        self._record("get_context_usage")
        return dict(self.context_usage)

    async def get_mcp_status(self) -> dict[str, Any]:
        self._record("get_mcp_status")
        return {"mcpServers": [dict(item) for item in self.mcp_servers]}

    async def get_server_info(self) -> dict[str, Any]:
        self._record("get_server_info")
        return dict(self.server_info)

    async def reconnect_mcp_server(self, server_name: str) -> None:
        self._record("reconnect_mcp_server", server_name)
        for server in self.mcp_servers:
            if server.get("name") == server_name:
                server["status"] = "connected"

    async def toggle_mcp_server(self, server_name: str, enabled: bool) -> None:
        self._record("toggle_mcp_server", server_name, enabled)
        for server in self.mcp_servers:
            if server.get("name") == server_name:
                server["status"] = "connected" if enabled else "disabled"

    async def disconnect(self) -> None:
        self._record("disconnect")
        self.disconnected = True
        self.connected = False

    async def emit(self, value: Any) -> None:
        await self.messages.put(value)


class FakeFactory:
    def __init__(self) -> None:
        self.clients: list[FakeClaudeClient] = []
        self.connect_error: Exception | None = None
        self.query_error: Exception | None = None
        self.auto_ack = True
        self.query_prefix_messages: list[Any] = []

    def __call__(self, options: Any) -> FakeClaudeClient:
        client = FakeClaudeClient(
            options,
            connect_error=self.connect_error,
            query_error=self.query_error,
            auto_ack=self.auto_ack,
            query_prefix_messages=self.query_prefix_messages,
        )
        self.clients.append(client)
        return client


class GuardedMCPServerList(list[dict[str, Any]]):
    """Raise if a status consumer touches the first row past the scan bound."""

    def __init__(self) -> None:
        super().__init__([
            {"name": f"server-{index:03d}", "status": "failed"}
            for index in range(CLAUDE_SDK_MCP_STATUS_SCAN_LIMIT)
        ] + [{"name": "beyond-limit", "status": "failed"}])
        self.beyond_limit_accesses = 0

    def __getitem__(self, index: Any) -> Any:
        if isinstance(index, int) and index >= CLAUDE_SDK_MCP_STATUS_SCAN_LIMIT:
            self.beyond_limit_accesses += 1
            raise AssertionError("MCP status scan crossed its bound")
        return super().__getitem__(index)

    def __iter__(self):
        for index in range(len(self)):
            yield self[index]


class GuardedMCPStatusClient(FakeClaudeClient):
    def __init__(self, options: Any) -> None:
        super().__init__(options)
        self.guarded_servers = GuardedMCPServerList()

    async def get_mcp_status(self) -> dict[str, Any]:
        self._record("get_mcp_status")
        return {
            "mcpServers": self.guarded_servers,
            "providerSecret": "must not survive the actor projection",
        }


class GuardedMCPFactory:
    def __init__(self) -> None:
        self.clients: list[GuardedMCPStatusClient] = []

    def __call__(self, options: Any) -> GuardedMCPStatusClient:
        client = GuardedMCPStatusClient(options)
        self.clients.append(client)
        return client


class BlockingQueryClient(FakeClaudeClient):
    def __init__(self, options: Any) -> None:
        super().__init__(options)
        self.query_started = asyncio.Event()

    async def query(
        self,
        prompt: str | AsyncIterable[dict[str, Any]],
        **kwargs: Any,
    ) -> None:
        prompt_text, _correlation_id, envelope = await materialize_query(prompt)
        self._record("query", prompt_text, kwargs)
        self.query_envelopes.append(envelope)
        self.query_started.set()
        await asyncio.Event().wait()


class BlockingQueryFactory:
    def __init__(self) -> None:
        self.clients: list[BlockingQueryClient] = []

    def __call__(self, options: Any) -> BlockingQueryClient:
        client = BlockingQueryClient(options)
        self.clients.append(client)
        return client


class CancellationHostileQueryClient(FakeClaudeClient):
    def __init__(self, options: Any) -> None:
        super().__init__(options, auto_ack=False)
        self.query_started = asyncio.Event()
        self.release_query = asyncio.Event()

    async def query(
        self,
        prompt: str | AsyncIterable[dict[str, Any]],
        **kwargs: Any,
    ) -> None:
        prompt_text, _correlation_id, envelope = await materialize_query(prompt)
        self._record("query", prompt_text, kwargs)
        self.query_envelopes.append(envelope)
        self.query_started.set()
        while not self.release_query.is_set():
            try:
                await self.release_query.wait()
            except asyncio.CancelledError:
                continue


class CancellationHostileQueryFactory:
    def __init__(self) -> None:
        self.clients: list[CancellationHostileQueryClient] = []

    def __call__(self, options: Any) -> CancellationHostileQueryClient:
        client = CancellationHostileQueryClient(options)
        self.clients.append(client)
        return client


class CancellationHostileReceiverClient(FakeClaudeClient):
    def __init__(self, options: Any) -> None:
        super().__init__(options)
        self.receiver_started = asyncio.Event()
        self.release_receiver = asyncio.Event()

    async def receive_messages(self) -> AsyncIterator[Any]:
        self._record("receive_messages")
        self.receiver_started.set()
        while not self.release_receiver.is_set():
            try:
                await self.release_receiver.wait()
            except asyncio.CancelledError:
                # Model a third-party stream that delays cancellation until its
                # own transport eventually settles.
                continue
        if False:  # pragma: no cover - keeps this an async generator
            yield None


class CancellationHostileConnectClient(FakeClaudeClient):
    def __init__(self, options: Any) -> None:
        super().__init__(options)
        self.connect_started = asyncio.Event()
        self.release_connect = asyncio.Event()

    async def connect(self) -> None:
        self._record("connect")
        self.connect_started.set()
        while not self.release_connect.is_set():
            try:
                await self.release_connect.wait()
            except asyncio.CancelledError:
                # Model an SDK transport that does not acknowledge actor
                # cancellation until its own connect attempt settles.
                continue
        self.connected = True


class DisconnectSettledHostileConnectClient(CancellationHostileConnectClient):
    """A hostile connect that settles only when its transport is disconnected."""

    async def connect(self) -> None:
        await super().connect()
        if self.disconnected:
            self.connected = False

    async def disconnect(self) -> None:
        await super().disconnect()
        # A real SDK disconnect tears down the transport that connect() is
        # awaiting. The connect coroutine remains cancellation-hostile, but
        # must settle once its exact process has been disconnected.
        self.release_connect.set()


class HostileConnectFactory:
    def __init__(self) -> None:
        self.clients: list[CancellationHostileConnectClient] = []

    def __call__(self, options: Any) -> CancellationHostileConnectClient:
        client = CancellationHostileConnectClient(options)
        self.clients.append(client)
        return client


class HostileConnectThenNormalFactory:
    def __init__(self) -> None:
        self.clients: list[FakeClaudeClient] = []

    def __call__(self, options: Any) -> FakeClaudeClient:
        client: FakeClaudeClient
        if self.clients:
            client = FakeClaudeClient(options)
        else:
            client = DisconnectSettledHostileConnectClient(options)
        self.clients.append(client)
        return client


class HostileThenNormalFactory:
    def __init__(self) -> None:
        self.clients: list[FakeClaudeClient] = []

    def __call__(self, options: Any) -> FakeClaudeClient:
        client: FakeClaudeClient
        if self.clients:
            client = FakeClaudeClient(options)
        else:
            client = CancellationHostileReceiverClient(options)
        self.clients.append(client)
        return client


class BlockingMCPStatusClient(FakeClaudeClient):
    def __init__(self, options: Any) -> None:
        super().__init__(options)
        self.status_started = asyncio.Event()
        self.release_status = asyncio.Event()

    async def get_mcp_status(self) -> dict[str, Any]:
        self._record("get_mcp_status")
        self.status_started.set()
        await self.release_status.wait()
        return {"mcpServers": [dict(item) for item in self.mcp_servers]}


class BlockingMCPFactory:
    def __init__(self) -> None:
        self.clients: list[BlockingMCPStatusClient] = []

    def __call__(self, options: Any) -> BlockingMCPStatusClient:
        client = BlockingMCPStatusClient(options)
        self.clients.append(client)
        return client


class CancellationHostileMCPStatusClient(FakeClaudeClient):
    def __init__(self, options: Any) -> None:
        super().__init__(options)
        self.status_started = asyncio.Event()
        self.release_status = asyncio.Event()
        self.late_completions = 0

    async def get_mcp_status(self) -> dict[str, Any]:
        self._record("get_mcp_status")
        self.status_started.set()
        while not self.release_status.is_set():
            try:
                await self.release_status.wait()
            except asyncio.CancelledError:
                continue
        self.late_completions += 1
        return {"mcpServers": [dict(item) for item in self.mcp_servers]}


class HostileMCPThenNormalFactory:
    def __init__(self) -> None:
        self.clients: list[FakeClaudeClient] = []

    def __call__(self, options: Any) -> FakeClaudeClient:
        client: FakeClaudeClient
        if self.clients:
            client = FakeClaudeClient(options)
        else:
            client = CancellationHostileMCPStatusClient(options)
        self.clients.append(client)
        return client


class CancellationHostileMCPToggleClient(FakeClaudeClient):
    def __init__(self, options: Any) -> None:
        super().__init__(options)
        self.toggle_started = asyncio.Event()
        self.release_toggle = asyncio.Event()
        self.late_completions = 0

    async def toggle_mcp_server(self, server_name: str, enabled: bool) -> None:
        self._record("toggle_mcp_server", server_name, enabled)
        self.toggle_started.set()
        while not self.release_toggle.is_set():
            try:
                await self.release_toggle.wait()
            except asyncio.CancelledError:
                continue
        self.late_completions += 1
        await super().toggle_mcp_server(server_name, enabled)


class HostileToggleThenNormalFactory:
    def __init__(self) -> None:
        self.clients: list[FakeClaudeClient] = []

    def __call__(self, options: Any) -> FakeClaudeClient:
        client: FakeClaudeClient
        if self.clients:
            client = FakeClaudeClient(options)
        else:
            client = CancellationHostileMCPToggleClient(options)
        self.clients.append(client)
        return client


class HostileToggleThenBlockingFactory:
    def __init__(self) -> None:
        self.clients: list[FakeClaudeClient] = []

    def __call__(self, options: Any) -> FakeClaudeClient:
        client: FakeClaudeClient
        if self.clients:
            client = BlockingMCPStatusClient(options)
        else:
            client = CancellationHostileMCPToggleClient(options)
        self.clients.append(client)
        return client


async def collect(handle: Any) -> list[Any]:
    return [message async for message in handle]


async def materialize_query(
    prompt: str | AsyncIterable[dict[str, Any]],
) -> tuple[str, str, list[dict[str, Any]]]:
    if isinstance(prompt, str):
        return prompt, "", []
    envelope = [frame async for frame in prompt]
    if len(envelope) != 1:
        raise AssertionError(f"expected one query frame, got {len(envelope)}")
    frame = envelope[0]
    message = frame.get("message")
    prompt_text = str(message.get("content") or "") if isinstance(message, dict) else ""
    return prompt_text, str(frame.get("uuid") or ""), envelope


# What CLI 2.1.296 sends for a turn it interrupted.
ABORTED_RESULT = {"type": "result", "subtype": "error_during_execution", "is_error": True, "result": ""}


def replay_ack(correlation_id: str) -> dict[str, Any]:
    return {
        "type": "user",
        "uuid": correlation_id,
        "isReplay": True,
        "message": {"role": "user", "content": "ack"},
    }


class UserMessage:
    """Minimal stand-in for the SDK type whose parser drops ``isReplay``."""

    def __init__(self, correlation_id: str) -> None:
        self.uuid = correlation_id
        self.content: list[Any] = []


class PlainMessage:
    def __init__(self, correlation_id: str) -> None:
        self.uuid = correlation_id


class ClaudeSDKSupervisorTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self.factory = FakeFactory()
        self.manager = ClaudeSDKSupervisorManager(
            client_factory=self.factory,
            max_clients=4,
            idle_ttl_seconds=None,
        )

    async def asyncTearDown(self) -> None:
        await self.manager.close_all()

    async def test_native_busy_goal_clear_reserves_receipt_after_aborted_run(self) -> None:
        for background in (False, True):
            with self.subTest(background=background):
                chat = f"goal-{background}"
                handle = await self.manager.start_run(
                    chat, "/goal finish the task", run_id="goal-run", options={},
                    configuration_key="same", validated_provider_command_name="goal",
                )
                client = self.factory.clients[-1]
                if background:
                    await client.emit({"type": "system", "subtype": "task_started",
                        "task_id": "child", "task_type": "local_agent"})
                    await asyncio.wait_for(handle.__anext__(), 5)
                generation = self.manager._supervisors[chat].control_generation
                clear = asyncio.create_task(self.manager.clear_goal(
                    chat, run_id="goal-run", expected_generation=generation,
                ))
                for _ in range(100):
                    if len(client.query_envelopes) == 2:
                        break
                    await asyncio.sleep(0)
                self.assertEqual(client.query_envelopes[1][0]["priority"], "now")
                self.assertEqual(client.query_envelopes[1][0]["message"]["content"], "/goal clear")
                clear_call = next(index for index, call in enumerate(client.calls)
                    if call[:2] == ("query", "/goal clear"))
                self.assertEqual(client.calls[clear_call - 1], ("interrupt",))
                aborted = {"type": "result",
                    "subtype": "error_during_execution" if background else "success",
                    "is_error": background,
                    "terminal_reason": "aborted_tools" if background else "aborted_streaming",
                    "result": "partial"}
                await client.emit(aborted)
                self.assertEqual(await asyncio.wait_for(handle.wait_result(), 5), aborted)
                self.assertFalse(clear.done())
                self.assertFalse(client.disconnected)
                with self.assertRaises(ClaudeSDKRunActive):
                    await self.manager.start_run(chat, "next", run_id="next", options={}, configuration_key="same")
                await client.emit({"type": "assistant", "local_command_run": {
                    "command": "goal", "args": "clear"}, "content": []})
                await client.emit({"type": "result", "subtype": "success", "is_error": False,
                    "local_command": "goal", "result": "Goal cleared: finish the task"})
                result, returned_generation = await asyncio.wait_for(clear, 5)
                self.assertEqual(returned_generation, generation)
                self.assertEqual(result["result"], "Goal cleared: finish the task")
                self.assertEqual(client.disconnected, background)
                next_handle = await self.manager.start_run(chat, "next", run_id="next", options={}, configuration_key="same")
                self.assertFalse(next_handle.done)

    async def test_goal_clear_rejects_stale_owner_without_query(self) -> None:
        await self.manager.start_run("goal", "work", run_id="current", options={}, configuration_key="same")
        for arguments in ({"run_id": "previous"}, {"run_id": "current", "expected_generation": "previous"}):
            with self.assertRaises(ClaudeSDKGenerationChanged):
                await self.manager.clear_goal("goal", **arguments)
        self.assertEqual(len(self.factory.clients[0].query_envelopes), 1)

    async def test_goal_clear_before_replay_ack_ends_uncertain_run(self) -> None:
        self.factory.auto_ack = False
        handle = await self.manager.start_run("goal", "work", run_id="current", options={}, configuration_key="same")
        client = self.factory.clients[0]
        clear = asyncio.create_task(self.manager.clear_goal("goal", run_id="current"))
        for _ in range(100):
            if len(client.query_envelopes) == 2:
                break
            await asyncio.sleep(0)
        await client.emit({"type": "result", "terminal_reason": "aborted_streaming"})
        with self.assertRaises(ClaudeSDKQueryError):
            await asyncio.wait_for(handle.wait_result(), 5)
        self.assertFalse(client.disconnected)
        await client.emit({"type": "assistant", "local_command_run": {"command": "goal", "args": "clear"}})
        await client.emit({"type": "result", "local_command": "goal", "is_error": False, "result": "Goal cleared"})
        result, _ = await asyncio.wait_for(clear, 5)
        self.assertFalse(result["is_error"])
        self.assertTrue(client.disconnected)

    async def test_goal_clear_timeout_retires_exact_owner(self) -> None:
        await self.manager.start_run("goal", "work", run_id="current", options={}, configuration_key="same")
        self.manager._supervisors["goal"]._control_timeout_seconds = 0.01
        with self.assertRaises(ClaudeSDKControlTimeout):
            await self.manager.clear_goal("goal", run_id="current")
        self.assertTrue(self.factory.clients[0].disconnected)
        self.assertNotIn("goal", self.manager._supervisors)
        resumed = await self.manager.start_run(
            "goal", "continue", run_id="after-timeout", options={}, configuration_key="same",
        )
        await self.factory.clients[1].emit({"type": "result", "result": "resumed"})
        result = await asyncio.wait_for(resumed.wait_result(), 5)
        self.assertEqual(result["result"], "resumed")

    def test_sdk_parser_preserves_native_local_goal_provenance(self) -> None:
        message = _parse_claude_sdk_message({"type": "result", "subtype": "success",
            "duration_ms": 1, "duration_api_ms": 0, "is_error": False, "num_turns": 0,
            "session_id": "provider", "total_cost_usd": 0, "usage": {}, "result": "Goal cleared",
            "local_command": "goal", "terminal_reason": "completed"})
        self.assertEqual(message.local_command, "goal")
        self.assertEqual(message.terminal_reason, "completed")
        event = {"type": "active_goal", "value": None}
        self.assertEqual(_parse_claude_sdk_message(event), event)
        lifecycle = {"type": "command_lifecycle", "command_uuid": "steer-1", "state": "started", "uuid": "frame-1"}
        self.assertEqual(_parse_claude_sdk_message(lifecycle), lifecycle)

    async def test_pending_mail_hint_is_exact_root_checkpoint_without_new_query(self) -> None:
        calls = []
        def notice() -> str | None:
            calls.append("notice")
            return "Pending replies are available in the inbox."
        options = {"hooks": claude_background_tracking_hooks(), "resume": "provider"}
        handle = await self.manager.start_run("mail-chat", "continue work", run_id="run-one",
            options=options, configuration_key="same", pending_mail_hint=notice)
        client = self.factory.clients[0]
        hook = client.options["hooks"]["PostToolUse"][0].hooks[0]
        self.assertIs(hook, client.options["hooks"]["PostToolUseFailure"][0].hooks[0])
        tool = {"hook_event_name": "PostToolUse", "session_id": "provider", "tool_use_id": "tool-one",
                "tool_name": "Read", "tool_input": {"private": "never copied"}, "tool_response": "never copied"}
        self.assertEqual(await hook(tool, "tool-one", {}), {})
        await client.emit({"type": "assistant", "session_id": "provider", "content": [
            {"type": "tool_use", "id": "tool-one", "name": "Read", "input": {}}]})
        await asyncio.wait_for(handle.__anext__(), 5)
        for changed in ({"agent_id": "child"}, {"session_id": "other"}, {"tool_name": "Bash"},
                        {"tool_use_id": "other"}, {"is_interrupt": True}):
            self.assertEqual(await hook({**tool, **changed}, "tool-one", {}), {})
        result = await hook(tool, "tool-one", {})
        self.assertEqual(result, {"hookSpecificOutput": {"hookEventName": "PostToolUse",
            "additionalContext": "Pending replies are available in the inbox."}})
        self.assertEqual(await hook(tool, "tool-one", {}), {})
        self.assertEqual(calls, ["notice"])
        self.assertFalse(handle.done)
        self.assertEqual([call[0] for call in client.calls if call[0] in {"query", "interrupt"}], ["query"])
        self.assertIn(("query", "continue work", {}), client.calls)

    async def test_pending_mail_hint_failure_bounds_and_retired_hook_fences(self) -> None:
        calls = []
        options = {"hooks": claude_background_tracking_hooks(), "resume": "provider"}
        first = await self.manager.start_run("mail-chat", "first", run_id="run-one", options=options,
            configuration_key="first", pending_mail_hint=lambda: calls.append("old") or "Old pending notice")
        old_client = self.factory.clients[0]
        old_hook = old_client.options["hooks"]["PostToolUse"][0].hooks[0]
        await old_client.emit({"type": "assistant", "session_id": "provider", "content": [
            {"type": "tool_use", "id": "old-tool", "name": "Read", "input": {}}]})
        await asyncio.wait_for(first.__anext__(), 5)
        await old_client.emit({"type": "result", "result": "finished"})
        await asyncio.wait_for(collect(first), 5)
        second = await self.manager.start_run("mail-chat", "second", run_id="run-two", options=options,
            configuration_key="second", pending_mail_hint=lambda: calls.append("new") or "x" * 2049)
        client = self.factory.clients[-1]
        hook = client.options["hooks"]["PostToolUseFailure"][0].hooks[0]
        old_input = {"hook_event_name": "PostToolUseFailure", "session_id": "provider",
                     "tool_use_id": "old-tool", "tool_name": "Read", "error": "private"}
        self.assertEqual(await old_hook(old_input, "old-tool", {}), {})
        self.assertEqual(await hook(old_input, "old-tool", {}), {})
        await client.emit({"type": "assistant", "session_id": "provider", "content": [
            {"type": "tool_use", "id": "new-tool", "name": "Read", "input": {}}]})
        await asyncio.wait_for(second.__anext__(), 5)
        self.assertEqual(await hook({**old_input, "tool_use_id": "new-tool"}, "new-tool", {}), {})
        self.assertEqual(calls, ["new"])
        self.assertFalse(second.done)

    async def test_pending_mail_hint_without_hook_or_before_ack_is_silent(self) -> None:
        self.factory.auto_ack = False
        calls = []
        handle = await self.manager.start_run("mail-chat", "continue", run_id="one",
            options={"hooks": claude_background_tracking_hooks(), "resume": "provider"},
            configuration_key="first", pending_mail_hint=lambda: calls.append("hint") or "Pending replies")
        client = self.factory.clients[0]
        hook = client.options["hooks"]["PostToolUse"][0].hooks[0]
        await client.emit({"type": "assistant", "session_id": "provider", "content": [
            {"type": "tool_use", "id": "tool", "name": "Read", "input": {}}]})
        await asyncio.sleep(0)
        self.assertEqual(await hook({"hook_event_name": "PostToolUse", "session_id": "provider",
            "tool_use_id": "tool", "tool_name": "Read"}, "tool", {}), {})
        self.assertFalse(handle.acknowledged)
        self.assertEqual(calls, [])
        ordinary = await self.manager.start_run("no-hooks", "ordinary", run_id="two", options={},
            configuration_key="none", pending_mail_hint=lambda: calls.append("missing") or "Pending replies")
        self.assertTrue(ordinary.accepted)
        self.assertEqual(calls, [])

    async def test_task_receipts_survive_interruption_without_inventing_cancellation(self) -> None:
        handle = await self.manager.start_run("chat-receipts", "Work", run_id="old-run",
                                              options={}, configuration_key="same")
        client = self.factory.clients[0]
        for task in ("completed", "stopped", "pending"):
            await client.emit({"type": "system", "subtype": "task_started", "task_id": task,
                               "task_type": "local_workflow", "session_id": "provider-one",
                               "tool_use_id": "tool-one", "description": "must not be retained"})
        await client.emit({"type": "system", "subtype": "task_updated", "task_id": "completed",
                           "patch": {"status": "completed", "result": "must not be retained"}})
        await client.emit({"type": "system", "subtype": "task_notification", "task_id": "stopped", "status": "stopped"})
        await client.emit({"type": "result", "terminal_reason": "aborted_tools", "is_error": False})
        await asyncio.wait_for(collect(handle), 5)
        receipts = handle.background_task_receipts
        self.assertEqual([item["status"] for item in receipts], ["completed", "stopped", "tracking_lost"])
        self.assertTrue(all(item["owner_run_id"] == "old-run" for item in receipts))
        self.assertNotIn("must not be retained", repr(receipts))
        with self.assertRaises(TypeError):
            receipts[0]["status"] = "running"
        self.assertEqual(handle.background_task_overflow_count, 0)

    async def test_reconciliation_hook_is_query_scoped_and_old_generation_cannot_consume_it(self) -> None:
        options = {"hooks": claude_background_tracking_hooks(), "resume": "provider-one"}
        reconciliation = {"tasks": [{"task_id": "prior-task", "task_type": "local_workflow",
                                     "owner_run_id": "prior-run", "status": "tracking_lost"}]}
        first = await self.manager.start_run("chat-hooks", "same prompt", run_id="first",
            options=options, configuration_key="same", background_task_reconciliation=reconciliation)
        old_client = self.factory.clients[0]
        old_hook = old_client.options["hooks"]["UserPromptSubmit"][0].hooks[0]
        await first.interrupt()
        hook_input = {"hook_event_name": "UserPromptSubmit", "prompt": "same prompt", "session_id": "provider-one"}
        self.assertEqual(await old_hook(hook_input, None, {}), {})
        self.assertFalse(first.background_task_reconciliation_consumed)
        await old_client.emit({"type": "result", "terminal_reason": "aborted_tools"})
        await asyncio.wait_for(collect(first), 5)
        # An ended run no longer forces a new process; end this one so the check
        # below that an old process's hook cannot consume a new query still applies.
        await old_client.emit(StopAsyncIteration)
        for _ in range(50):
            if old_client.disconnected:
                break
            await asyncio.sleep(0)
        second = await self.manager.start_run("chat-hooks", "same prompt", run_id="second",
            options=options, configuration_key="same", background_task_reconciliation=reconciliation)
        new_client = self.factory.clients[-1]
        self.assertIsNot(new_client, old_client)
        hook = new_client.options["hooks"]["UserPromptSubmit"][0].hooks[0]
        self.assertEqual(await old_hook(hook_input, None, {}), {})
        for patch in ({"session_id": "other"}, {"agent_id": "child"}, {"prompt": "other"}):
            self.assertEqual(await hook({**hook_input, **patch}, None, {}), {})
        self.assertFalse(second.background_task_reconciliation_consumed)
        result = await hook(hook_input, None, {})
        self.assertIn('"status":"tracking_lost"', result["hookSpecificOutput"]["additionalContext"])
        self.assertFalse(second.background_task_reconciliation_consumed)
        await new_client.emit({"type": "assistant", "text": "Observed task status"})
        await asyncio.wait_for(second.__anext__(), 5)
        self.assertTrue(second.background_task_reconciliation_consumed)
        self.assertEqual(second.background_task_receipts, ())
        self.assertEqual(await hook(hook_input, None, {}), {})
        self.assertIn(("query", "same prompt", {}), new_client.calls)
        await new_client.emit({"type": "result", "result": "done"})
        await asyncio.wait_for(collect(second), 5)
        ordinary = await self.manager.start_run("chat-hooks", "same prompt", run_id="ordinary",
                                               options=options, configuration_key="same")
        self.assertEqual(await hook(hook_input, None, {}), {})
        self.assertFalse(ordinary.background_task_reconciliation_consumed)

    async def test_hook_emission_before_ack_then_abort_does_not_consume_reconciliation(self) -> None:
        self.factory.auto_ack = False
        handle = await self.manager.start_run("chat-pre-ack", "check", run_id="unacknowledged",
            options={"hooks": claude_background_tracking_hooks()}, configuration_key="same",
            background_task_reconciliation={"tasks": [{"task_id": "old-task", "task_type": "local_workflow",
                                                       "owner_run_id": "old-run", "status": "tracking_lost"}]})
        hook = self.factory.clients[0].options["hooks"]["UserPromptSubmit"][0].hooks[0]
        result = await hook({"hook_event_name": "UserPromptSubmit", "prompt": "check"}, None, {})
        self.assertIn("additionalContext", result["hookSpecificOutput"])
        self.assertFalse(handle.background_task_reconciliation_consumed)
        await handle.interrupt()
        with self.assertRaises(ClaudeSDKQueryError):
            await asyncio.wait_for(collect(handle), 5)
        self.assertFalse(handle.background_task_reconciliation_consumed)

    async def test_task_receipt_bound_keeps_later_active_work_over_old_terminals(self) -> None:
        handle = await self.manager.start_run("chat-receipt-bound", "Work", run_id="old-run",
                                              options={}, configuration_key="same")
        client = self.factory.clients[0]
        for index in range(64):
            await client.emit({"type": "system", "subtype": "task_started", "task_id": str(index), "task_type": "local_agent"})
            await client.emit({"type": "system", "subtype": "task_notification", "task_id": str(index), "status": "completed"})
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "later-workflow", "task_type": "local_workflow"})
        await client.emit({"type": "result", "terminal_reason": "aborted_tools"})
        await asyncio.wait_for(collect(handle), 5)
        receipts = handle.background_task_receipts
        self.assertEqual(len(receipts), 64)
        self.assertEqual(handle.background_task_overflow_count, 1)
        self.assertEqual(receipts[-1]["task_id"], "later-workflow")
        self.assertEqual(receipts[-1]["status"], "tracking_lost")

    async def test_reconciliation_is_bounded_and_missing_hook_does_not_deliver_query(self) -> None:
        tasks = [{"task_id": str(index) + "x" * 250, "task_type": "local_workflow",
                  "owner_run_id": "o" * 256, "provider_session_id": "p" * 256,
                  "tool_use_id": "t" * 256, "status": "completed"} for index in range(66)]
        tasks[63]["status"] = "tracking_lost"
        with self.assertRaises(ClaudeSDKConfigurationConflict):
            await self.manager.start_run("no-hook", "unchanged", run_id="missing", options={},
                configuration_key="same", background_task_reconciliation={"tasks": tasks})
        self.assertFalse(any(call[0] == "query" for call in self.factory.clients[0].calls))
        prompt = "literal \ud800 text"
        handle = await self.manager.start_run("bounded-hook", prompt, run_id="bounded",
            options={"hooks": claude_background_tracking_hooks()}, configuration_key="same",
            background_task_reconciliation={"tasks": tasks})
        client = self.factory.clients[-1]
        hook = client.options["hooks"]["UserPromptSubmit"][0].hooks[0]
        output = await hook({"hook_event_name": "UserPromptSubmit", "prompt": prompt}, None, {})
        context = output["hookSpecificOutput"]["additionalContext"]
        self.assertLessEqual(len(context.encode("utf-8")), 8192)
        payload = json.loads(context.rsplit("\n", 1)[1])
        self.assertEqual(len(payload["tasks"]) + payload["overflow_count"], 66)
        self.assertEqual(payload["tasks"][0]["status"], "tracking_lost")
        for index in range(66):
            await client.emit({"type": "system", "subtype": "task_started", "task_id": str(index), "task_type": "local_agent"})
        await client.emit(RuntimeError("stream ended"))
        with self.assertRaises(Exception):
            await asyncio.wait_for(collect(handle), 1)
        self.assertEqual(len(handle.background_task_receipts), 64)
        self.assertEqual(handle.background_task_overflow_count, 2)
        self.assertTrue(all(item["status"] == "tracking_lost" for item in handle.background_task_receipts))

    async def test_start_run_returns_only_after_query_and_streams_through_result(self) -> None:
        handle = await self.manager.start_run(
            "chat-1",
            "Inspect the repo",
            run_id="run-1",
            options={"cwd": "/tmp"},
            configuration_key="config-a",
        )
        client = self.factory.clients[0]

        self.assertTrue(handle.accepted)
        self.assertEqual(client.calls[0], ("connect",))
        self.assertIn(("receive_messages",), client.calls)
        self.assertIn(("query", "Inspect the repo", {}), client.calls)
        await client.emit({"type": "assistant", "text": "working"})
        result = {"type": "result", "session_id": "provider-1", "result": "done"}
        await client.emit(result)

        self.assertEqual(await asyncio.wait_for(collect(handle), 5), [
            {"type": "assistant", "text": "working"},
            result,
        ])
        self.assertEqual(await handle.wait_result(), result)

    async def test_leading_slash_text_uses_native_metadata_without_rewriting_prompt(self) -> None:
        cases = (
            ("/team use research", True),
            (" \ufeff  /compact this explanation", True),
            ("/hdd/projects/example.py\nPlease inspect this file.", True),
            ("\n\t/目录/文件.txt  \n", True),
            ("What does /team mean?", False),
            ("https://example.test/team", False),
            ("@README.md explain this file", False),
        )
        for index, (prompt, verbatim) in enumerate(cases):
            with self.subTest(prompt=prompt):
                handle = await self.manager.start_run(
                    "chat-1",
                    prompt,
                    run_id=f"run-{index}",
                    options={"cwd": "/tmp"},
                    configuration_key="config-a",
                )
                client = self.factory.clients[0]
                transmitted = client.calls[-1][1]
                self.assertEqual(transmitted, prompt)
                envelope = client.query_envelopes[-1][0]
                self.assertEqual(envelope["message"]["content"], prompt)
                if verbatim:
                    self.assertIs(envelope["client_composed"], True)
                else:
                    self.assertNotIn("client_composed", envelope)
                self.assertEqual(
                    client.query_envelopes[-1][0]["uuid"],
                    handle.correlation_id,
                )
                result = {"type": "result", "result": "done"}
                await client.emit(result)
                await handle.wait_result()

    async def test_validated_local_command_is_raw_and_streams_without_replay_ack(self) -> None:
        await self.manager.close_all()
        self.factory = FakeFactory()
        self.factory.auto_ack = False
        assistant = {"type": "assistant", "text": "command output"}
        result = {
            "type": "result",
            "is_error": False,
            "result": "done",
            "terminal_reason": None,
        }
        self.factory.query_prefix_messages = [assistant, result]
        self.manager = ClaudeSDKSupervisorManager(
            client_factory=self.factory,
            max_clients=4,
            idle_ttl_seconds=None,
            ack_timeout_seconds=0.01,
        )
        _info, generation = await self.manager.get_server_info(
            "command-chat",
            options={"cwd": "/tmp"},
            configuration_key="config-a",
        )

        handle = await self.manager.start_run(
            "command-chat",
            "/review staged files",
            run_id="run-command",
            options={"cwd": "/tmp"},
            configuration_key="config-a",
            validated_provider_command_name="review",
            expected_provider_command_generation=generation,
        )

        self.assertTrue(handle.accepted)
        self.assertTrue(handle.acknowledged)
        self.assertIn(
            ("query", "/review staged files", {}),
            self.factory.clients[0].calls,
        )
        self.assertNotIn(
            "client_composed", self.factory.clients[0].query_envelopes[0][0],
        )
        self.assertEqual(
            await asyncio.wait_for(collect(handle), 5),
            [assistant, result],
        )
        self.assertEqual(await handle.wait_result(), result)
        await asyncio.sleep(0.02)

    async def test_validated_local_command_matches_reconciliation_hook_prompt(self) -> None:
        options = {
            "cwd": "/tmp",
            "hooks": claude_background_tracking_hooks(),
        }
        _info, generation = await self.manager.get_server_info(
            "command-reconciliation-chat",
            options=options,
            configuration_key="config-a",
        )
        handle = await self.manager.start_run(
            "command-reconciliation-chat",
            "/review staged files",
            run_id="run-command-reconciliation",
            options=options,
            configuration_key="config-a",
            validated_provider_command_name="review",
            expected_provider_command_generation=generation,
            background_task_reconciliation={
                "tasks": [
                    {
                        "task_id": "prior-task",
                        "task_type": "local_workflow",
                        "owner_run_id": "prior-run",
                        "status": "tracking_lost",
                    }
                ]
            },
        )
        client = self.factory.clients[0]
        hook = client.options["hooks"]["UserPromptSubmit"][0].hooks[0]
        output = await hook(
            {
                "hook_event_name": "UserPromptSubmit",
                "prompt": "/review staged files",
            },
            None,
            {},
        )

        self.assertIn(
            '"status":"tracking_lost"',
            output["hookSpecificOutput"]["additionalContext"],
        )
        await client.emit({"type": "result", "result": "done"})
        await asyncio.wait_for(collect(handle), 5)

    async def test_command_discovery_keeps_the_connection_after_an_unused_reconciliation_hook(self) -> None:
        options = {
            "cwd": "/tmp",
            "hooks": claude_background_tracking_hooks(),
        }
        _info, first_generation = await self.manager.get_server_info(
            "pending-reconciliation-chat",
            options=options,
            configuration_key="config-a",
        )
        first = await self.manager.start_run(
            "pending-reconciliation-chat",
            "Check background work",
            run_id="run-background-check",
            options=options,
            configuration_key="config-a",
            background_task_reconciliation={
                "tasks": [
                    {
                        "task_id": "prior-task",
                        "task_type": "local_workflow",
                        "owner_run_id": "prior-run",
                        "status": "tracking_lost",
                    }
                ]
            },
        )
        first_client = self.factory.clients[0]
        await first_client.emit({"type": "result", "result": "done"})
        await asyncio.wait_for(collect(first), 5)

        # The run's hook never fired. Its prompt was answered, so no late call can
        # come, and discovery has no reason to replace the process.
        _info, current_generation = await self.manager.get_server_info(
            "pending-reconciliation-chat",
            options=options,
            configuration_key="config-a",
        )
        self.assertEqual(current_generation, first_generation)
        self.assertEqual(len(self.factory.clients), 1)
        second = await self.manager.start_run(
            "pending-reconciliation-chat",
            "/review staged files",
            run_id="run-command-on-same-process",
            options=options,
            configuration_key="config-a",
            validated_provider_command_name="review",
            expected_provider_command_generation=current_generation,
        )
        self.assertIn(
            ("query", "/review staged files", {}),
            first_client.calls,
        )
        await first_client.emit({"type": "result", "result": "done"})
        await asyncio.wait_for(collect(second), 5)

    async def start_command_during_unowned_turn(self, chat: str, *frames: dict[str, Any]) -> Any:
        _info, generation = await self.manager.get_server_info(chat, options={}, configuration_key="same")
        client = self.factory.clients[-1]
        client.auto_ack = False
        for frame in frames:
            await client.emit(frame)
        for _ in range(20):
            await asyncio.sleep(0)
        return await self.manager.start_run(chat, "/review staged files", run_id="run-command",
            options={}, configuration_key="same", validated_provider_command_name="review",
            expected_provider_command_generation=generation)

    async def test_a_command_sent_during_an_unowned_turn_waits_for_its_result(self) -> None:
        # A background task that ends while no run is open wakes Claude for a turn of its own. A
        # command sent meanwhile runs after that turn (measured, CLI 2.1.293), not inside it.
        command = await self.start_command_during_unowned_turn(
            "chat-wake", {"type": "system", "subtype": "init"},
            {"type": "assistant", "content": [{"type": "text", "text": "The task finished."}]})
        client = self.factory.clients[-1]
        await client.emit({"type": "assistant", "content": [{"type": "text", "text": "Still checking it."}]})
        await client.emit({"type": "result", "result": "Noted the finished task."})
        # Like /compact, a command can emit frames before its echo.
        compacting = {"type": "system", "subtype": "status", "status": "compacting"}
        await client.emit(compacting)
        await client.emit(replay_ack(command.correlation_id))
        await client.emit({"type": "result", "result": "Reviewed.", "local_command": "review"})
        delivered = await asyncio.wait_for(collect(command), 5)
        self.assertEqual((await command.wait_result())["result"], "Reviewed.")
        self.assertIn(compacting, delivered)
        self.assertNotIn("Still checking it.", json.dumps(delivered))

    async def test_a_command_claude_takes_before_the_unowned_turn_keeps_its_result(self) -> None:
        # A command Claude takes before the turn it was notified of: its own frames carry the
        # local-command fields.
        command = await self.start_command_during_unowned_turn(
            "chat-wake-first", {"type": "system", "subtype": "task_notification", "task_id": "job", "status": "completed"})
        client = self.factory.clients[-1]
        await client.emit({"type": "assistant", "local_command_run": {"command": "review", "args": "staged files"},
                           "content": [{"type": "text", "text": "Reviewed."}]})
        await client.emit({"type": "result", "result": "Reviewed.", "local_command": "review"})
        await asyncio.wait_for(collect(command), 5)
        self.assertEqual((await command.wait_result())["result"], "Reviewed.")

    async def test_a_command_sent_after_a_task_notification_waits_for_the_woken_turn(self) -> None:
        # The notification arrives before the woken turn's first frame; a command sent in
        # between still runs after that turn.
        command = await self.start_command_during_unowned_turn(
            "chat-notified", {"type": "system", "subtype": "task_notification", "task_id": "job", "status": "completed"})
        client = self.factory.clients[-1]
        await client.emit({"type": "assistant", "content": [{"type": "text", "text": "The task finished."}]})
        await client.emit({"type": "result", "result": "Noted the finished task."})
        await client.emit(replay_ack(command.correlation_id))
        await client.emit({"type": "result", "result": "Reviewed."})
        await asyncio.wait_for(collect(command), 5)
        self.assertEqual((await command.wait_result())["result"], "Reviewed.")

    async def test_a_command_sent_after_the_unowned_turn_ended_starts_at_once(self) -> None:
        first = await self.start_command_during_unowned_turn("chat-wake-ended", {"type": "system", "subtype": "init"})
        client = self.factory.clients[-1]
        await client.emit({"type": "result", "result": "Noted the finished task."})
        await client.emit(replay_ack(first.correlation_id))
        await client.emit({"type": "result", "result": "Reviewed."})
        await asyncio.wait_for(collect(first), 5)
        _info, generation = await self.manager.get_server_info("chat-wake-ended", options={}, configuration_key="same")
        second = await self.manager.start_run("chat-wake-ended", "/review staged files", run_id="run-second",
            options={}, configuration_key="same", validated_provider_command_name="review",
            expected_provider_command_generation=generation)
        compacting = {"type": "system", "subtype": "status", "status": "compacting"}
        await client.emit(compacting)
        await client.emit({"type": "result", "result": "Reviewed again.", "local_command": "review"})
        delivered = await asyncio.wait_for(collect(second), 5)
        self.assertIn(compacting, delivered)
        self.assertEqual((await second.wait_result())["result"], "Reviewed again.")

    async def test_validated_local_command_rejects_changed_generation_before_query(self) -> None:
        _info, generation = await self.manager.get_server_info(
            "generation-chat",
            options={"cwd": "/tmp"},
            configuration_key="config-a",
        )
        client = self.factory.clients[0]

        with self.assertRaises(ClaudeSDKGenerationChanged):
            await self.manager.start_run(
                "generation-chat",
                "/review",
                run_id="run-stale-generation",
                options={"cwd": "/tmp"},
                configuration_key="config-a",
                validated_provider_command_name="review",
                expected_provider_command_generation=generation + "-stale",
            )

        self.assertFalse(any(call[0] == "query" for call in client.calls))

    async def test_validated_local_command_requires_exact_byte_zero_token(self) -> None:
        for index, prompt in enumerate((
            "/review-more",
            " /review",
            "\ufeff/review",
            "/other",
            "/review\vdetails",
        )):
            with self.subTest(prompt=prompt):
                with self.assertRaises(ClaudeSDKSupervisorError):
                    await self.manager.start_run(
                        f"command-mismatch-{index}",
                        prompt,
                        run_id=f"run-mismatch-{index}",
                        options={},
                        configuration_key="config-a",
                        validated_provider_command_name="review",
                    )

        self.assertFalse(self.factory.clients)

    async def test_delegated_task_keeps_run_open_until_followup_result(self) -> None:
        handle = await self.manager.start_run(
            "chat-background",
            "Delegate the review",
            run_id="run-background",
            options={},
            configuration_key="same",
        )
        client = self.factory.clients[0]
        task_started = {
            "type": "system",
            "subtype": "task_started",
            "task_id": "task-1",
            "task_type": "local_agent",
        }
        intermediate_result = {
            "type": "result",
            "is_error": False,
            "result": "delegated",
        }
        task_finished = {
            "type": "system",
            "subtype": "task_notification",
            "task_id": "task-1",
            "status": "completed",
        }
        followup = {"type": "assistant", "text": "Review complete"}
        final_result = {
            "type": "result",
            "is_error": False,
            "result": "done",
        }

        await client.emit(task_started)
        await client.emit(intermediate_result)
        await asyncio.sleep(0)
        self.assertFalse(handle.done)
        for message in (task_finished, followup, final_result):
            await client.emit(message)

        self.assertEqual(
            await asyncio.wait_for(collect(handle), 5),
            [task_started, task_finished, followup, final_result],
        )
        self.assertEqual(await handle.wait_result(), final_result)

    async def test_multiple_delegated_milestones_do_not_finish_top_level_run(self) -> None:
        handle = await self.manager.start_run(
            "chat-milestones",
            "Complete both milestones",
            run_id="run-milestones",
            options={},
            configuration_key="same",
        )
        client = self.factory.clients[0]
        first_started = {
            "type": "system",
            "subtype": "task_started",
            "task_id": "agent-1",
            "task_type": "local_agent",
        }
        first_finished = {
            "type": "system",
            "subtype": "task_notification",
            "task_id": "agent-1",
            "status": "completed",
        }
        second_started = {
            "type": "system",
            "subtype": "task_started",
            "task_id": "workflow-2",
            "task_type": "local_workflow",
        }
        second_finished = {
            "type": "system",
            "subtype": "task_notification",
            "task_id": "workflow-2",
            "status": "completed",
        }
        first_progress = {"type": "assistant", "text": "First milestone complete"}
        second_progress = {"type": "assistant", "text": "Second milestone complete"}
        final_result = {"type": "result", "is_error": False, "result": "all done"}

        for message in (
            first_started,
            {"type": "result", "is_error": False, "result": "first done"},
        ):
            await client.emit(message)
        await asyncio.sleep(0)
        self.assertFalse(handle.done)

        for message in (
            first_finished,
            first_progress,
            second_started,
            {"type": "result", "is_error": False, "result": "second done"},
        ):
            await client.emit(message)
        await asyncio.sleep(0)
        self.assertFalse(handle.done)

        for message in (second_finished, second_progress, final_result):
            await client.emit(message)

        self.assertEqual(
            await asyncio.wait_for(collect(handle), 5),
            [
                first_started,
                first_finished,
                first_progress,
                second_started,
                second_finished,
                second_progress,
                final_result,
            ],
        )
        self.assertEqual(await handle.wait_result(), final_result)

    async def test_terminal_task_update_allows_followup_result(self) -> None:
        from claude_agent_sdk.types import TaskUpdatedMessage

        handle = await self.manager.start_run(
            "chat-task-update",
            "Delegate the workflow",
            run_id="run-task-update",
            options={},
            configuration_key="same",
        )
        client = self.factory.clients[0]
        task_started = {
            "type": "system",
            "subtype": "task_started",
            "task_id": "workflow-1",
            "task_type": "local_workflow",
        }
        task_updated = TaskUpdatedMessage(
            subtype="task_updated",
            data={
                "subtype": "task_updated",
                "task_id": "workflow-1",
                "patch": {"status": "completed"},
            },
            task_id="workflow-1",
            patch={"status": "completed"},
            status="completed",
        )
        final_result = {"type": "result", "is_error": False, "result": "done"}
        for message in (
            task_started,
            {"type": "result", "is_error": False, "result": "waiting"},
            task_updated,
            final_result,
        ):
            await client.emit(message)

        self.assertEqual(
            await asyncio.wait_for(collect(handle), 5),
            [task_started, task_updated, final_result],
        )

    async def test_error_and_aborted_results_end_delegated_run(self) -> None:
        terminal_results = (
            {"type": "result", "is_error": True, "result": "failed"},
            {
                "type": "result",
                "is_error": False,
                "terminal_reason": "aborted_streaming",
                "result": "stopped",
            },
        )
        for index, terminal_result in enumerate(terminal_results):
            with self.subTest(terminal_result=terminal_result):
                chat_id = f"chat-terminal-{index}"
                handle = await self.manager.start_run(
                    chat_id,
                    "Delegate then stop",
                    run_id=f"run-terminal-{index}",
                    options={},
                    configuration_key="same",
                )
                client = self.factory.clients[index]
                task_started = {
                    "type": "system",
                    "subtype": "task_started",
                    "task_id": f"task-{index}",
                    "task_type": "local_agent",
                }
                await client.emit(task_started)
                await client.emit(terminal_result)
                self.assertEqual(
                    await asyncio.wait_for(collect(handle), 5),
                    [task_started, terminal_result],
                )
                self.assertEqual(await handle.wait_result(), terminal_result)

    async def test_forced_terminal_retires_late_frames_before_fresh_run(self) -> None:
        first_handle = await self.manager.start_run(
            "chat-reconnect",
            "Delegate then stop",
            run_id="run-before-stop",
            options={},
            configuration_key="same",
        )
        old_client = self.factory.clients[0]
        task_started = {
            "type": "system",
            "subtype": "task_started",
            "task_id": "task-before-stop",
            "task_type": "local_agent",
        }
        aborted_result = {
            "type": "result",
            "is_error": False,
            "terminal_reason": "aborted_tools",
            "result": "stopped",
        }
        await old_client.emit(task_started)
        await old_client.emit(aborted_result)
        self.assertEqual(
            await asyncio.wait_for(collect(first_handle), 5),
            [task_started, aborted_result],
        )

        second_handle = await self.manager.start_run(
            "chat-reconnect",
            "Fresh prompt",
            run_id="run-after-stop",
            options={},
            configuration_key="same",
        )
        self.assertTrue(old_client.disconnected)
        self.assertEqual(len(self.factory.clients), 2)
        new_client = self.factory.clients[1]

        # The retired provider can no longer route an orphan continuation into
        # the fresh, exactly-acknowledged query.
        await old_client.emit({
            "type": "system",
            "subtype": "task_notification",
            "task_id": "task-before-stop",
            "status": "stopped",
        })
        await old_client.emit({"type": "result", "result": "orphan"})
        fresh_assistant = {"type": "assistant", "text": "fresh"}
        fresh_result = {"type": "result", "result": "fresh done"}
        await new_client.emit(fresh_assistant)
        await new_client.emit(fresh_result)
        self.assertEqual(
            await asyncio.wait_for(collect(second_handle), 5),
            [fresh_assistant, fresh_result],
        )


    async def test_unknown_task_type_does_not_extend_run(self) -> None:
        handle = await self.manager.start_run(
            "chat-shell",
            "Start a background shell",
            run_id="run-shell",
            options={},
            configuration_key="same",
        )
        client = self.factory.clients[0]
        task_started = {
            "type": "system",
            "subtype": "task_started",
            "task_id": "shell-1",
            "task_type": "background_shell",
        }
        result = {"type": "result", "is_error": False, "result": "done"}
        await client.emit(task_started)
        await client.emit(result)
        self.assertEqual(
            await asyncio.wait_for(collect(handle), 5),
            [task_started, result],
        )

    async def test_stale_frames_are_dropped_until_exact_replay_ack(self) -> None:
        notification = {
            "type": "system",
            "subtype": "task_notification",
            "task_id": "stale-task",
            "status": "stopped",
        }
        stale_result = {"type": "result", "result": "stale"}
        stale_task_started = {
            "type": "system",
            "subtype": "task_started",
            "task_id": "stale-agent",
            "task_type": "local_agent",
        }
        self.factory.query_prefix_messages = [
            stale_task_started,
            notification,
            stale_result,
        ]
        handle = await self.manager.start_run(
            "chat-1",
            "Fresh prompt",
            run_id="run-1",
            options={},
            configuration_key="same",
        )
        client = self.factory.clients[0]
        fresh_assistant = {"type": "assistant", "text": "fresh"}
        fresh_result = {"type": "result", "result": "finished"}
        await client.emit(fresh_assistant)
        await client.emit(fresh_result)

        self.assertEqual(
            await asyncio.wait_for(collect(handle), 5),
            [fresh_assistant, fresh_result],
        )
        self.assertEqual(await handle.wait_result(), fresh_result)
        self.assertEqual(
            [call for call in client.calls if call[0] == "query"],
            [("query", "Fresh prompt", {})],
        )
        self.assertEqual(len(client.query_envelopes), 1)
        self.assertEqual(
            client.query_envelopes[0][0]["uuid"],
            handle.correlation_id,
        )

    async def test_wrong_uuid_and_non_replay_user_never_open_gate(self) -> None:
        self.factory.auto_ack = False
        handle = await self.manager.start_run(
            "chat-1",
            "Prompt",
            run_id="run-1",
            options={},
            configuration_key="same",
        )
        client = self.factory.clients[0]
        await client.emit(replay_ack("wrong-uuid"))
        await client.emit({
            "type": "user",
            "uuid": handle.correlation_id,
            "isReplay": False,
        })
        await client.emit({"type": "result", "result": "stale"})
        await asyncio.sleep(0)
        self.assertFalse(handle.acknowledged)
        self.assertFalse(handle.done)

        await client.emit(replay_ack(handle.correlation_id))
        result = {"type": "result", "result": "fresh"}
        await client.emit(result)
        self.assertEqual(await asyncio.wait_for(collect(handle), 5), [result])
        self.assertEqual(await handle.wait_result(), result)

    async def test_ack_waiter_opens_only_for_exact_replay_ack(self) -> None:
        self.factory.auto_ack = False
        handle = await self.manager.start_run(
            "chat-1",
            "Prompt",
            run_id="run-1",
            options={},
            configuration_key="same",
        )
        client = self.factory.clients[0]
        waiter = asyncio.create_task(handle.wait_acknowledged())

        await client.emit(replay_ack("wrong-uuid"))
        await client.emit({
            "type": "user",
            "uuid": handle.correlation_id,
            "isReplay": False,
        })
        await asyncio.sleep(0)
        self.assertFalse(waiter.done())
        self.assertFalse(handle.acknowledged)

        await client.emit(replay_ack(handle.correlation_id))
        await asyncio.wait_for(waiter, 5)
        self.assertTrue(handle.acknowledged)
        # Event semantics also cover ACKs that arrive before the server starts
        # watching provider readiness.
        await asyncio.wait_for(handle.wait_acknowledged(), 5)

        result = {"type": "result", "result": "done"}
        await client.emit(result)
        self.assertEqual(await asyncio.wait_for(collect(handle), 5), [result])
        self.assertEqual(await handle.wait_result(), result)

    async def test_duplicate_matching_ack_is_suppressed(self) -> None:
        handle = await self.manager.start_run(
            "chat-1",
            "Prompt",
            run_id="run-1",
            options={},
            configuration_key="same",
        )
        client = self.factory.clients[0]
        await client.emit(replay_ack(handle.correlation_id))
        result = {"type": "result", "result": "done"}
        await client.emit(result)
        self.assertEqual(await asyncio.wait_for(collect(handle), 5), [result])

    async def test_typed_user_message_ack_opens_gate_but_plain_object_does_not(self) -> None:
        self.factory.auto_ack = False
        handle = await self.manager.start_run(
            "chat-1",
            "Prompt",
            run_id="run-1",
            options={},
            configuration_key="same",
        )
        client = self.factory.clients[0]
        await client.emit(PlainMessage(handle.correlation_id))
        await client.emit({"type": "result", "result": "stale"})
        await asyncio.sleep(0)
        self.assertFalse(handle.acknowledged)
        self.assertFalse(handle.done)

        await client.emit(UserMessage(handle.correlation_id))
        result = {
            "type": "result",
            "result": "done",
            "session_id": "provider-post-ack",
        }
        await client.emit(result)
        self.assertEqual(await asyncio.wait_for(collect(handle), 5), [result])
        self.assertEqual((await handle.wait_result())["session_id"], "provider-post-ack")

    async def test_real_sdk_parser_preserves_uuid_for_typed_replay_ack(self) -> None:
        from claude_agent_sdk._internal.message_parser import parse_message

        self.factory.auto_ack = False
        handle = await self.manager.start_run(
            "chat-1",
            "Prompt",
            run_id="run-1",
            options={},
            configuration_key="same",
        )
        client = self.factory.clients[0]
        typed_ack = parse_message({
            "type": "user",
            "uuid": handle.correlation_id,
            "isReplay": True,
            "message": {"role": "user", "content": "Prompt"},
        })
        self.assertIsNotNone(typed_ack)
        self.assertFalse(hasattr(typed_ack, "isReplay"))
        await client.emit(typed_ack)
        result = {"type": "result", "result": "done"}
        await client.emit(result)
        self.assertEqual(await asyncio.wait_for(collect(handle), 5), [result])

    async def test_stop_before_ack_fails_and_disconnects_without_accepting_abort(self) -> None:
        self.factory.auto_ack = False
        handle = await self.manager.start_run(
            "chat-1",
            "Prompt",
            run_id="run-1",
            options={},
            configuration_key="same",
        )
        client = self.factory.clients[0]
        self.assertTrue(await self.manager.interrupt("chat-1", run_id="run-1"))
        await client.emit({
            "type": "result",
            "result": "stale abort",
            "terminal_reason": "aborted_streaming",
        })

        with self.assertRaises(ClaudeSDKQueryError) as raised:
            await handle.wait_result()
        self.assertTrue(raised.exception.delivery_uncertain)
        self.assertTrue(client.disconnected)
        self.assertEqual(
            [call for call in client.calls if call[0] == "interrupt"],
            [("interrupt",)],
        )

    async def test_ack_timeout_warns_and_accepts_late_exact_replay(self) -> None:
        factory = FakeFactory()
        factory.auto_ack = False
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
            ack_timeout_seconds=0.01,
        )
        handle = await manager.start_run(
            "chat-timeout",
            "Prompt",
            run_id="run-timeout",
            options={},
            configuration_key="same",
        )
        client = factory.clients[0]

        with self.assertLogs("claude_sdk_client", level="WARNING") as captured:
            await asyncio.sleep(0.03)
        self.assertIn("continuing to wait", "\n".join(captured.output))
        self.assertFalse(handle.done)
        self.assertFalse(handle.acknowledged)
        self.assertFalse(client.disconnected)

        await client.emit(replay_ack(handle.correlation_id))
        result = {"type": "result", "result": "late but valid"}
        await client.emit(result)
        self.assertEqual(await asyncio.wait_for(collect(handle), 5), [result])
        self.assertEqual(await handle.wait_result(), result)
        self.assertFalse(client.disconnected)
        self.assertEqual(
            [call for call in client.calls if call[0] == "query"],
            [("query", "Prompt", {})],
        )
        await manager.close_all()

    async def test_default_ack_window_accepts_matching_replay_after_ten_seconds(self) -> None:
        factory = FakeFactory()
        factory.auto_ack = False
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
        )
        handle = await manager.start_run(
            "chat-slow-ack",
            "Prompt",
            run_id="run-slow-ack",
            options={},
            configuration_key="same",
        )
        client = factory.clients[0]

        await asyncio.sleep(10.05)
        self.assertFalse(handle.done)
        await client.emit(replay_ack(handle.correlation_id))
        result = {"type": "result", "result": "late but valid"}
        await client.emit(result)
        self.assertEqual(await asyncio.wait_for(collect(handle), 5), [result])
        self.assertEqual(await handle.wait_result(), result)
        await manager.close_all()

    async def test_query_delivery_timeout_bounds_cancellation_hostile_write(self) -> None:
        factory = CancellationHostileQueryFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
            disconnect_timeout_seconds=0.01,
            query_delivery_timeout_seconds=0.01,
        )
        start_task = asyncio.create_task(manager.start_run(
            "chat-query-timeout",
            "Prompt",
            run_id="run-query-timeout",
            options={},
            configuration_key="same",
        ))
        while not factory.clients:
            await asyncio.sleep(0)
        client = factory.clients[0]
        await asyncio.wait_for(client.query_started.wait(), 5)

        with self.assertRaises(ClaudeSDKQueryError) as raised:
            await asyncio.wait_for(start_task, 5)
        self.assertTrue(raised.exception.delivery_uncertain)
        self.assertTrue(client.disconnected)
        self.assertEqual(
            [call for call in client.calls if call[0] == "query"],
            [("query", "Prompt", {})],
        )
        client.release_query.set()
        await asyncio.sleep(0)
        await manager.close_all()

    async def test_one_permanent_receiver_serves_multiple_runs(self) -> None:
        first = await self.manager.start_run(
            "chat-1",
            "First",
            run_id="run-1",
            options={},
            configuration_key="same",
        )
        client = self.factory.clients[0]
        await client.emit({"type": "result", "result": "first"})
        await first.wait_result()

        second = await self.manager.start_run(
            "chat-1",
            "Second",
            run_id="run-2",
            options={},
            configuration_key="same",
            query_session_id="logical-session",
        )
        await client.emit({"type": "result", "result": "second"})
        await second.wait_result()

        self.assertEqual(len(self.factory.clients), 1)
        self.assertNotEqual(first.correlation_id, second.correlation_id)
        self.assertEqual(
            [frames[0]["uuid"] for frames in client.query_envelopes],
            [first.correlation_id, second.correlation_id],
        )
        self.assertEqual(
            [call for call in client.calls if call[0] == "receive_messages"],
            [("receive_messages",)],
        )
        self.assertIn(
            ("query", "Second", {"session_id": "logical-session"}),
            client.calls,
        )

    async def test_late_run_one_result_cannot_finish_unacknowledged_steer(self) -> None:
        first = await self.manager.start_run(
            "chat-1",
            "First",
            run_id="run-1",
            options={},
            configuration_key="same",
        )
        client = self.factory.clients[0]
        for _ in range(100):
            if first.acknowledged:
                break
            await asyncio.sleep(0)
        self.assertTrue(first.acknowledged)
        self.assertTrue(await first.interrupt())
        first_result = {
            "type": "result",
            "result": "stopped",
            "terminal_reason": "aborted_streaming",
        }
        await client.emit(first_result)
        self.assertEqual(await first.wait_result(), first_result)

        client.auto_ack = False
        second = await self.manager.start_run(
            "chat-1",
            "Steered",
            run_id="run-2",
            options={},
            configuration_key="same",
        )
        await client.emit({"type": "result", "result": "late run one"})
        await asyncio.sleep(0)
        self.assertFalse(second.acknowledged)
        self.assertFalse(second.done)

        await client.emit(replay_ack(second.correlation_id))
        second_result = {"type": "result", "result": "fresh run two"}
        await client.emit(second_result)
        self.assertEqual(await asyncio.wait_for(collect(second), 5), [second_result])
        self.assertEqual(await second.wait_result(), second_result)

    async def test_context_usage_is_actor_serialized_and_owner_fenced(self) -> None:
        supervisor = await self.manager.get(
            "chat-1",
            options={},
            configuration_key="same",
        )
        handle = await self.manager.start_run(
            "chat-1",
            "Inspect",
            run_id="run-1",
            options={},
            configuration_key="same",
        )
        client = self.factory.clients[0]
        await client.emit({"type": "result", "result": "done"})
        await handle.wait_result()

        sampled = await self.manager.get_context_usage(
            "chat-1",
            ownership_token=supervisor.ownership_token,
        )

        self.assertIsNotNone(sampled)
        assert sampled is not None
        usage, generation = sampled
        self.assertEqual(usage, client.context_usage)
        self.assertEqual(generation, 1)
        self.assertIn(("get_context_usage",), client.calls)
        self.assertIsNone(await self.manager.get_context_usage(
            "chat-1",
            ownership_token="stale-owner",
        ))

    async def test_second_run_is_rejected_while_first_is_active(self) -> None:
        await self.manager.start_run(
            "chat-1",
            "First",
            run_id="run-1",
            options={},
            configuration_key="same",
        )
        with self.assertRaises(ClaudeSDKRunActive):
            await self.manager.start_run(
                "chat-1",
                "Second",
                run_id="run-2",
                options={},
                configuration_key="same",
            )

    async def test_interrupt_is_scoped_to_expected_chat_and_run(self) -> None:
        handle = await self.manager.start_run(
            "chat-1",
            "One",
            run_id="run-1",
            options={},
            configuration_key="a",
        )
        await self.manager.start_run(
            "chat-2",
            "Two",
            run_id="run-2",
            options={},
            configuration_key="b",
        )

        self.assertFalse(await self.manager.interrupt("chat-1", run_id="wrong"))
        self.assertTrue(await handle.interrupt())
        self.assertEqual(
            [call for call in self.factory.clients[0].calls if call[0] == "interrupt"],
            [("interrupt",)],
        )
        self.assertNotIn(("interrupt",), self.factory.clients[1].calls)

        await self.factory.clients[0].emit({"type": "result", "result": "stopped"})
        await handle.wait_result()
        self.assertFalse(await handle.interrupt())

    async def test_is_loaded_tracks_connected_client_lifecycle(self) -> None:
        self.assertFalse(self.manager.is_loaded("chat-1"))
        supervisor = await self.manager.get(
            "chat-1",
            options={},
            configuration_key="a",
        )
        self.assertFalse(self.manager.is_loaded("chat-1"))

        handle = await supervisor.start_run("Prompt", run_id="run-1", model_and_effort=(None, None))
        self.assertTrue(self.manager.is_loaded("chat-1"))
        await self.factory.clients[0].emit({"type": "result", "result": "done"})
        await handle.wait_result()
        self.assertTrue(self.manager.is_loaded("chat-1"))

        self.assertTrue(await self.manager.evict("chat-1"))
        self.assertFalse(self.manager.is_loaded("chat-1"))

    async def test_connect_failure_is_safe_to_fallback(self) -> None:
        self.factory.connect_error = RuntimeError("SDK unavailable")
        with self.assertRaises(ClaudeSDKUnavailable) as raised:
            await self.manager.start_run(
                "chat-1",
                "Prompt",
                run_id="run-1",
                options={},
                configuration_key="a",
            )
        self.assertTrue(raised.exception.safe_to_fallback)

    async def test_cold_connect_timeout_retires_owner_and_reconnects_cleanly(self) -> None:
        factory = HostileConnectThenNormalFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
            connect_timeout_seconds=0.02,
            disconnect_timeout_seconds=0.02,
        )
        try:
            with self.assertRaisesRegex(
                ClaudeSDKUnavailable,
                r"connect timed out after 0\.02s",
            ):
                await asyncio.wait_for(manager.start_run(
                    "chat-connect-timeout",
                    "Never delivered",
                    run_id="run-timeout",
                    options={},
                    configuration_key="a",
                ), 5)

            hostile = factory.clients[0]
            self.assertIsInstance(hostile, CancellationHostileConnectClient)
            self.assertTrue(hostile.disconnected)
            self.assertFalse(any(call[0] == "query" for call in hostile.calls))
            self.assertFalse(manager.snapshots())
            await asyncio.sleep(0)
            self.assertFalse([
                task
                for task in asyncio.all_tasks()
                if task is not asyncio.current_task()
                and not task.done()
                and "chat-connect-timeout" in task.get_name()
            ])

            replacement = await asyncio.wait_for(manager.start_run(
                "chat-connect-timeout",
                "Retry",
                run_id="run-retry",
                options={},
                configuration_key="a",
            ), 5)
            self.assertEqual(len(factory.clients), 2)
            await factory.clients[1].emit({"type": "result", "result": "done"})
            await replacement.wait_result()
        finally:
            await manager.close_all()

    async def test_late_connect_is_disconnected_again_after_owner_retirement(self) -> None:
        factory = HostileConnectFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
            connect_timeout_seconds=0.02,
            disconnect_timeout_seconds=0.01,
        )
        try:
            with self.assertRaisesRegex(
                ClaudeSDKUnavailable,
                r"connect timed out after 0\.02s",
            ):
                await asyncio.wait_for(manager.start_run(
                    "chat-late-connect",
                    "Never delivered",
                    run_id="run-timeout",
                    options={},
                    configuration_key="a",
                ), 5)

            hostile = factory.clients[0]
            self.assertFalse(hostile.connected)
            self.assertEqual(
                sum(call[0] == "disconnect" for call in hostile.calls),
                1,
            )
            self.assertFalse(manager.snapshots())

            # The SDK ignored cancellation and established its transport only
            # after its supervisor had been retired. The retained exact-client
            # cleanup must observe that late completion and disconnect again.
            hostile.release_connect.set()
            for _ in range(50):
                if (
                    not hostile.connected
                    and sum(
                        call[0] == "disconnect" for call in hostile.calls
                    ) >= 2
                ):
                    break
                await asyncio.sleep(0.01)
            self.assertFalse(hostile.connected)
            self.assertGreaterEqual(
                sum(call[0] == "disconnect" for call in hostile.calls),
                2,
            )
            self.assertFalse([
                task
                for task in asyncio.all_tasks()
                if task is not asyncio.current_task()
                and not task.done()
                and "chat-late-connect" in task.get_name()
            ])
        finally:
            for client in factory.clients:
                client.release_connect.set()
            await asyncio.sleep(0)
            await manager.close_all()

    async def test_cancelled_cold_start_retires_owner_without_ready_callback(self) -> None:
        factory = HostileConnectThenNormalFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
            connect_timeout_seconds=1,
            disconnect_timeout_seconds=0.02,
        )
        ready_owners: list[str] = []

        async def capture_owner(ownership_token: str) -> None:
            ready_owners.append(ownership_token)

        try:
            start_task = asyncio.create_task(manager.start_run(
                "chat-cancelled-connect",
                "Never delivered",
                run_id="run-cancelled",
                options={},
                configuration_key="a",
                on_supervisor_ready=capture_owner,
            ))
            while not factory.clients:
                await asyncio.sleep(0)
            hostile = factory.clients[0]
            assert isinstance(hostile, CancellationHostileConnectClient)
            await asyncio.wait_for(hostile.connect_started.wait(), 5)

            start_task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await asyncio.wait_for(start_task, 5)

            self.assertFalse(ready_owners)
            self.assertTrue(hostile.disconnected)
            self.assertFalse(any(call[0] == "query" for call in hostile.calls))
            self.assertFalse(manager.snapshots())
            await asyncio.sleep(0)
            self.assertFalse([
                task
                for task in asyncio.all_tasks()
                if task is not asyncio.current_task()
                and not task.done()
                and "chat-cancelled-connect" in task.get_name()
            ])

            replacement = await asyncio.wait_for(manager.start_run(
                "chat-cancelled-connect",
                "Retry",
                run_id="run-retry",
                options={},
                configuration_key="a",
                on_supervisor_ready=capture_owner,
            ), 5)
            self.assertEqual(len(factory.clients), 2)
            self.assertEqual(len(ready_owners), 1)
            await factory.clients[1].emit({"type": "result", "result": "done"})
            await replacement.wait_result()
        finally:
            await manager.close_all()

    async def test_query_failure_is_delivery_uncertain_and_retires_only_chat(self) -> None:
        self.factory.query_error = RuntimeError("pipe broke")
        with self.assertRaises(ClaudeSDKQueryError) as raised:
            await self.manager.start_run(
                "chat-1",
                "Prompt",
                run_id="run-1",
                options={},
                configuration_key="a",
            )
        self.assertFalse(raised.exception.safe_to_fallback)
        self.assertTrue(raised.exception.delivery_uncertain)
        self.assertTrue(self.factory.clients[0].disconnected)

    async def test_receiver_failure_fails_run_and_next_run_reconnects(self) -> None:
        handle = await self.manager.start_run(
            "chat-1",
            "Prompt",
            run_id="run-1",
            options={},
            configuration_key="a",
        )
        await self.factory.clients[0].emit(RuntimeError("stream failed"))
        with self.assertRaisesRegex(Exception, "stream stopped"):
            await handle.wait_result()

        replacement = await self.manager.start_run(
            "chat-1",
            "Retry",
            run_id="run-2",
            options={},
            configuration_key="a",
        )
        self.assertEqual(len(self.factory.clients), 2)
        await self.factory.clients[1].emit({"type": "result", "result": "ok"})
        await replacement.wait_result()

    async def test_receiver_stop_before_ack_is_delivery_uncertain(self) -> None:
        self.factory.auto_ack = False
        handle = await self.manager.start_run(
            "chat-1",
            "Prompt",
            run_id="run-1",
            options={},
            configuration_key="a",
        )
        client = self.factory.clients[0]
        await client.emit(StopAsyncIteration)

        with self.assertRaises(ClaudeSDKQueryError) as raised:
            await handle.wait_result()
        self.assertTrue(raised.exception.delivery_uncertain)
        self.assertTrue(client.disconnected)

    async def test_configuration_change_replaces_idle_client_but_not_active_one(self) -> None:
        first = await self.manager.start_run(
            "chat-1",
            "First",
            run_id="run-1",
            options={"model": "a"},
            configuration_key="a",
        )
        with self.assertRaises(ClaudeSDKConfigurationConflict):
            await self.manager.get(
                "chat-1",
                options={"model": "b"},
                configuration_key="b",
            )
        await self.factory.clients[0].emit({"type": "result", "result": "done"})
        await first.wait_result()

        replacement = await self.manager.get(
            "chat-1",
            options={"model": "b"},
            configuration_key="b",
        )
        self.assertEqual(replacement.configuration_key, "b")
        self.assertTrue(self.factory.clients[0].disconnected)

    async def test_lru_never_evicts_active_chat(self) -> None:
        manager = ClaudeSDKSupervisorManager(
            client_factory=self.factory,
            max_clients=1,
            idle_ttl_seconds=None,
        )
        active = await manager.start_run(
            "chat-a",
            "Active",
            run_id="run-a",
            options={},
            configuration_key="a",
        )
        other = await manager.get(
            "chat-b",
            options={},
            configuration_key="b",
        )
        self.assertFalse(other.closed)
        self.assertEqual(
            [item.chat_id for item in manager.snapshots()],
            ["chat-a", "chat-b"],
        )
        self.assertTrue(self.factory.clients[0].connected)
        await self.factory.clients[0].emit({"type": "result", "result": "done"})
        await active.wait_result()
        await manager.close_all()

    async def test_subagent_limit_reconfiguration_waits_for_background_agent_completion(self) -> None:
        cap_name = "CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS"
        handle = await self.manager.start_run(
            "chat-limited", "Delegate", run_id="run-limited",
            options={"env": {cap_name: "3"}}, configuration_key="limit-3",
        )
        client = self.factory.clients[0]
        started = {
            "type": "system", "subtype": "task_started",
            "task_id": "agent-still-running", "task_type": "local_agent",
        }
        progress = {"type": "assistant", "text": "Still waiting for the agent"}
        await client.emit(started)
        await client.emit({"type": "result", "is_error": False, "result": "parent milestone"})
        await client.emit(progress)
        self.assertEqual(await asyncio.wait_for(handle.__anext__(), 5), started)
        self.assertEqual(await asyncio.wait_for(handle.__anext__(), 5), progress)
        self.assertFalse(handle.done)

        with self.assertRaises(ClaudeSDKConfigurationConflict):
            await self.manager.get(
                "chat-limited", options={"env": {cap_name: "1"}},
                configuration_key="limit-1",
            )
        self.assertFalse(client.disconnected)
        self.assertEqual(len(self.factory.clients), 1)

        await client.emit({
            "type": "system", "subtype": "task_notification",
            "task_id": "agent-still-running", "status": "completed",
        })
        await client.emit({"type": "result", "is_error": False, "result": "all done"})
        await asyncio.wait_for(handle.wait_result(), 5)
        replacement = await self.manager.get(
            "chat-limited", options={"env": {cap_name: "1"}},
            configuration_key="limit-1",
        )
        self.assertEqual(replacement.configuration_key, "limit-1")
        self.assertTrue(client.disconnected)

    async def test_result_with_running_background_bash_defers_run_end(self) -> None:
        handle = await self.manager.start_run(
            "chat-bg-bash", "Download the weights", run_id="bg-bash-run", options={}, configuration_key="same",
        )
        client = self.factory.clients[-1]
        started = {
            "type": "system", "subtype": "task_started",
            "task_id": "bash-still-running", "task_type": "local_bash",
            "description": "Download the weights",
        }
        progress = {"type": "assistant", "text": "Waiting for the download"}
        await client.emit(started)
        await client.emit({"type": "result", "is_error": False, "result": "started the download"})
        await client.emit(progress)
        # The model's turn ended, but the run waits for the shell: the intermediate Result is not delivered.
        self.assertEqual(await asyncio.wait_for(handle.__anext__(), 5), started)
        self.assertEqual(await asyncio.wait_for(handle.__anext__(), 5), progress)
        self.assertFalse(handle.done)
        self.assertEqual(handle.background_task_receipts[0]["status"], "running")
        self.assertEqual(self.manager.inflight_tasks("chat-bg-bash"), [("bash-still-running", "local_bash", "Download the weights")])
        await client.emit({
            "type": "system", "subtype": "task_notification",
            "task_id": "bash-still-running", "status": "completed",
        })
        await client.emit({"type": "result", "is_error": False, "result": "weights downloaded"})
        result = await asyncio.wait_for(handle.wait_result(), 5)
        self.assertEqual(result["result"], "weights downloaded")
        self.assertEqual(handle.background_task_receipts[0]["status"], "completed")
        self.assertEqual(self.manager.inflight_tasks("chat-bg-bash"), [])

    async def test_a_task_the_cli_no_longer_lists_stops_holding_the_run_open(self) -> None:
        handle = await self.manager.start_run(
            "chat-bg-dropped", "Poll the emulator", run_id="bg-dropped-run", options={}, configuration_key="same",
        )
        client = self.factory.clients[-1]
        await client.emit({
            "type": "system", "subtype": "task_started",
            "task_id": "poll-emulator", "task_type": "local_bash", "description": "Wait until the emulator responds",
        })
        # The CLI dropped the shell without a task_notification; its next snapshot omits the task.
        await client.emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [
            {"task_id": "review-agent", "task_type": "local_agent", "description": "Review", "status": "completed"},
        ]})
        await client.emit({"type": "result", "is_error": False, "result": "emulator is back"})
        result = await asyncio.wait_for(handle.wait_result(), 5)
        self.assertEqual(result["result"], "emulator is back")
        self.assertEqual(self.manager.inflight_tasks("chat-bg-dropped"), [])

    async def test_a_task_the_cli_lists_holds_the_run_open_without_its_start_frame(self) -> None:
        # An agent resumed while no run owned the connection sent its task_started then; a later run sees it
        # only in the CLI's snapshot. It must hold the run open, and end in the run's receipts.
        handle = await self.manager.start_run(
            "chat-bg-resumed", "Review the branch", run_id="resumed-run", options={}, configuration_key="same",
        )
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [
            {"task_id": "resumed-agent", "task_type": "local_agent", "description": "Review", "status": "running"},
        ]})
        await client.emit({"type": "result", "is_error": False, "result": "asked the reviewer"})
        for _ in range(50):
            if handle.awaiting_background_tasks:
                break
            await asyncio.sleep(0)
        self.assertTrue(handle.awaiting_background_tasks)
        self.assertFalse(handle.done)
        self.assertEqual(self.manager.inflight_tasks("chat-bg-resumed"), [("resumed-agent", "local_agent", "Review")])
        await client.emit({"type": "system", "subtype": "task_notification", "task_id": "resumed-agent", "status": "completed"})
        await client.emit({"type": "result", "is_error": False, "result": "review done"})
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 5))["result"], "review done")
        self.assertEqual([(item["task_id"], item["task_type"], item["status"]) for item in handle.background_task_receipts],
                         [("resumed-agent", "local_agent", "completed")])
        self.assertEqual(self.manager.inflight_tasks("chat-bg-resumed"), [])

    async def test_a_listed_task_gets_tracking_lost_receipt_on_error_retire_and_running_on_stop(self) -> None:
        # An error result retires the connection: an adopted listed task must get a tracking_lost receipt.
        err_handle = await self.manager.start_run(
            "chat-bg-listed-err", "Work", run_id="err-run", options={}, configuration_key="same",
        )
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [
            {"task_id": "resumed-err", "task_type": "local_agent", "description": "Review", "status": "running"},
        ]})
        await client.emit({"type": "result", "is_error": True, "result": "upstream error"})
        await asyncio.wait_for(err_handle.wait_result(), 5)
        self.assertTrue(client.disconnected)
        self.assertEqual([(item["task_id"], item["task_type"], item["status"]) for item in err_handle.background_task_receipts],
                         [("resumed-err", "local_agent", "tracking_lost")])

        # Stop keeps the connection and task alive: the closing receipt must still name the adopted task as running.
        stop_handle = await self.manager.start_run(
            "chat-bg-listed-stop", "Work", run_id="stop-run", options={}, configuration_key="same",
        )
        stop_client = self.factory.clients[-1]
        await stop_client.emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [
            {"task_id": "resumed-stop", "task_type": "local_agent", "description": "Review", "status": "running"},
        ]})
        await stop_handle.interrupt()
        await stop_client.emit({"type": "result", "is_error": False, "terminal_reason": "aborted_tools", "result": ""})
        await asyncio.wait_for(stop_handle.wait_result(), 5)
        self.assertFalse(stop_client.disconnected)
        self.assertTrue(stop_handle.background_tasks_kept)
        self.assertEqual([(item["task_id"], item["task_type"], item["status"]) for item in stop_handle.background_task_receipts],
                         [("resumed-stop", "local_agent", "running")])
        self.assertEqual(self.manager.inflight_tasks("chat-bg-listed-stop"),
                         [("resumed-stop", "local_agent", "Review")])

        # release_awaiting_run also keeps the connection and adopted task alive with a running receipt.
        rel_handle = await self.manager.start_run(
            "chat-bg-listed-release", "Work", run_id="rel-run", options={}, configuration_key="same",
        )
        rel_client = self.factory.clients[-1]
        await rel_client.emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [
            {"task_id": "resumed-rel", "task_type": "local_agent", "description": "Review", "status": "running"},
        ]})
        await rel_client.emit({"type": "result", "is_error": False, "result": "waiting"})
        for _ in range(50):
            if rel_handle.awaiting_background_tasks:
                break
            await asyncio.sleep(0)
        self.assertTrue(await self.manager.release_awaiting_run("chat-bg-listed-release", run_id="rel-run"))
        await asyncio.wait_for(rel_handle.wait_result(), 5)
        self.assertFalse(rel_client.disconnected)
        self.assertTrue(rel_handle.background_tasks_kept)
        self.assertEqual([(item["task_id"], item["task_type"], item["status"]) for item in rel_handle.background_task_receipts],
                         [("resumed-rel", "local_agent", "running")])
        self.assertEqual(self.manager.inflight_tasks("chat-bg-listed-release"),
                         [("resumed-rel", "local_agent", "Review")])

    async def test_awaiting_wake_grace_rearms_when_a_later_listed_task_is_dropped(self) -> None:
        # Task A dropped -> grace armed -> task B listed -> first grace expires while B runs -> task B dropped ->
        # grace must re-arm so the run still ends instead of hanging open.
        with patch.object(claude_sdk_client, "CLAUDE_SDK_AWAITING_WAKE_GRACE_SECONDS", 0.05):
            handle = await self.manager.start_run(
                "chat-bg-grace-rearm", "Work", run_id="grace-run", options={}, configuration_key="same",
            )
            client = self.factory.clients[-1]
            await client.emit({"type": "system", "subtype": "task_started", "task_id": "task-a", "task_type": "local_agent"})
            await client.emit({"type": "result", "is_error": False, "result": "waiting"})
            for _ in range(50):
                if handle.awaiting_background_tasks:
                    break
                await asyncio.sleep(0)
            await client.emit({"type": "system", "subtype": "background_tasks_changed", "tasks": []})
            await asyncio.sleep(0)
            await client.emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [
                {"task_id": "task-b", "task_type": "local_agent", "description": "Second", "status": "running"},
            ]})
            await asyncio.sleep(0.08)
            self.assertFalse(handle.done)
            await client.emit({"type": "system", "subtype": "background_tasks_changed", "tasks": []})
            result = await asyncio.wait_for(handle.wait_result(), 2)
            self.assertEqual(result["result"], "waiting")

    async def test_a_stale_snapshot_after_task_notification_does_not_readd_finished_task(self) -> None:
        handle = await self.manager.start_run(
            "chat-bg-stale-snap", "Work", run_id="stale-run", options={}, configuration_key="same",
        )
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [
            {"task_id": "done-agent", "task_type": "local_agent", "description": "Check", "status": "running"},
        ]})
        await client.emit({"type": "system", "subtype": "task_notification", "task_id": "done-agent", "status": "completed"})
        await client.emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [
            {"task_id": "done-agent", "task_type": "local_agent", "description": "Check", "status": "running"},
        ]})
        await client.emit({"type": "result", "is_error": False, "result": "all done"})
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 5))["result"], "all done")
        self.assertEqual(self.manager.inflight_tasks("chat-bg-stale-snap"), [])
        self.assertEqual([(item["task_id"], item["task_type"], item["status"]) for item in handle.background_task_receipts],
                         [("done-agent", "local_agent", "completed")])

    async def test_a_snapshot_before_the_run_is_acknowledged_adds_no_task(self) -> None:
        # A resumed session replays old frames before its acknowledgment; the tasks they list are not running.
        first = await self.manager.start_run("chat-bg-replay", "First", run_id="run-1", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "result", "is_error": False, "result": "first done"})
        await asyncio.wait_for(first.wait_result(), 5)
        client.auto_ack = False
        second = await self.manager.start_run("chat-bg-replay", "Next", run_id="run-2", options={}, configuration_key="same")
        await client.emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [
            {"task_id": "old-agent", "task_type": "local_agent", "description": "Old", "status": "running"},
        ]})
        await client.emit(replay_ack(second.correlation_id))
        await client.emit({"type": "result", "is_error": False, "result": "next done"})
        self.assertEqual((await asyncio.wait_for(second.wait_result(), 5))["result"], "next done")
        self.assertEqual(self.manager.inflight_tasks("chat-bg-replay"), [])

    async def test_a_task_completion_that_arrives_before_the_next_run_is_acknowledged_leaves_the_ledger(self) -> None:
        first = await self.manager.start_run("chat-ledger-gap", "Start the job", run_id="run-1", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "job", "task_type": "local_bash"})
        await client.emit({"type": "result", "is_error": False, "result": "started"})
        for _ in range(50):
            if first.awaiting_background_tasks:
                break
            await asyncio.sleep(0)
        self.assertTrue(await self.manager.release_awaiting_run("chat-ledger-gap", run_id="run-1"))
        self.assertEqual((await asyncio.wait_for(first.wait_result(), 5))["result"], "started")
        # The job ends while the next run is queried but not yet acknowledged.
        client.auto_ack = False
        second = await self.manager.start_run("chat-ledger-gap", "Next", run_id="run-2", options={}, configuration_key="same")
        await client.emit({"type": "system", "subtype": "task_notification", "task_id": "job", "status": "completed"})
        await client.emit(replay_ack(second.correlation_id))
        await client.emit({"type": "result", "is_error": False, "result": "next done"})
        self.assertEqual((await asyncio.wait_for(second.wait_result(), 5))["result"], "next done")

    async def test_a_released_run_keeps_its_task_receipts_running(self) -> None:
        # Release sets the flag the runner reads to persist receipts as running instead of
        # tracking_lost; a run that ends normally leaves it clear.
        first = await self.manager.start_run("chat-kept", "Launch", run_id="run-1", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "job", "task_type": "local_agent"})
        await client.emit({"type": "result", "is_error": False, "result": "launched"})
        for _ in range(50):
            if first.awaiting_background_tasks:
                break
            await asyncio.sleep(0)
        self.assertFalse(first.released)
        self.assertFalse(first.background_tasks_kept)
        self.assertTrue(await self.manager.release_awaiting_run("chat-kept", run_id="run-1"))
        self.assertEqual((await asyncio.wait_for(first.wait_result(), 5))["result"], "launched")
        self.assertTrue(first.released)
        self.assertTrue(first.background_tasks_kept)
        self.assertEqual([item["status"] for item in first.background_task_receipts], ["running"])

        second = await self.manager.start_run("chat-kept", "Next", run_id="run-2", options={}, configuration_key="same")
        await client.emit({"type": "system", "subtype": "task_notification", "task_id": "job", "status": "completed"})
        await client.emit({"type": "result", "is_error": False, "result": "done"})
        self.assertEqual((await asyncio.wait_for(second.wait_result(), 5))["result"], "done")
        self.assertFalse(second.released)

    async def test_an_unmatched_reconciliation_hook_keeps_the_connection_and_its_agents(self) -> None:
        # 2026-10-08: the hook of a forked turn never matched, and the next message retired the
        # connection that still ran two background agents. Claude runs UserPromptSubmit before it
        # replays the prompt (measured, CLI 2.1.293), so an ended run's hook can no longer fire.
        options = {"hooks": claude_background_tracking_hooks(), "resume": "provider"}
        first = await self.manager.start_run("chat-unmatched", "Resume agents", run_id="run-1",
            options=options, configuration_key="same",
            background_task_reconciliation={"tasks": [{"task_id": "prior", "task_type": "local_agent",
                                                       "owner_run_id": "prior-run", "status": "tracking_lost"}]})
        client = self.factory.clients[-1]
        hook = client.options["hooks"]["UserPromptSubmit"][0].hooks[0]
        self.assertEqual(await hook({"hook_event_name": "UserPromptSubmit", "prompt": "Resume agents",
                                     "session_id": "other"}, None, {}), {})
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "agent", "task_type": "local_agent"})
        await client.emit({"type": "result", "is_error": False, "result": "agents running"})
        for _ in range(50):
            if first.awaiting_background_tasks:
                break
            await asyncio.sleep(0)
        self.assertTrue(await self.manager.release_awaiting_run("chat-unmatched", run_id="run-1"))
        await asyncio.wait_for(first.wait_result(), 5)

        await self.manager.get_server_info("chat-unmatched", options=options, configuration_key="same")
        second = await self.manager.start_run("chat-unmatched", "How is it going?", run_id="run-2",
            options=options, configuration_key="same")
        self.assertEqual(len(self.factory.clients), 1)
        self.assertFalse(client.disconnected)
        await client.emit({"type": "system", "subtype": "task_notification", "task_id": "agent", "status": "completed"})
        await client.emit({"type": "result", "is_error": False, "result": "agent finished"})
        self.assertEqual((await asyncio.wait_for(second.wait_result(), 5))["result"], "agent finished")

    async def test_a_forked_connection_expects_the_session_id_claude_reports(self) -> None:
        # A fork gets its session id from Claude; the source id the process resumed from never
        # appears in its hooks (measured, CLI 2.1.293).
        reconciliation = {"tasks": [{"task_id": "prior", "task_type": "local_agent",
                                     "owner_run_id": "prior-run", "status": "tracking_lost"}]}
        first = await self.manager.start_run("chat-forked", "Continue", run_id="run-1",
            options={"hooks": claude_background_tracking_hooks(), "resume": "source", "fork_session": True},
            configuration_key="same", background_task_reconciliation=reconciliation)
        client = self.factory.clients[-1]
        hook = client.options["hooks"]["UserPromptSubmit"][0].hooks[0]
        delivered = await hook({"hook_event_name": "UserPromptSubmit", "prompt": "Continue",
                                "session_id": "forked"}, None, {})
        self.assertIn("additionalContext", delivered.get("hookSpecificOutput", {}))
        await client.emit({"type": "result", "is_error": False, "result": "done", "session_id": "forked"})
        await asyncio.wait_for(first.wait_result(), 5)

        second = await self.manager.start_run("chat-forked", "Again", run_id="run-2",
            options={"hooks": claude_background_tracking_hooks(), "resume": "forked"},
            configuration_key="same", background_task_reconciliation=reconciliation)
        self.assertEqual(await hook({"hook_event_name": "UserPromptSubmit", "prompt": "Again",
                                     "session_id": "source"}, None, {}), {})
        delivered = await hook({"hook_event_name": "UserPromptSubmit", "prompt": "Again",
                                "session_id": "forked"}, None, {})
        self.assertIn("additionalContext", delivered.get("hookSpecificOutput", {}))
        await client.emit({"type": "result", "is_error": False, "result": "done", "session_id": "forked"})
        await asyncio.wait_for(second.wait_result(), 5)

    async def test_a_forked_connection_delivers_the_mail_hint_under_the_new_session_id(self) -> None:
        handle = await self.manager.start_run("chat-forked-mail", "Continue", run_id="run-1",
            options={"hooks": claude_background_tracking_hooks(), "resume": "source", "fork_session": True},
            configuration_key="same", pending_mail_hint=lambda: "Pending replies are available in the inbox.")
        client = self.factory.clients[-1]
        hook = client.options["hooks"]["PostToolUse"][0].hooks[0]
        await client.emit({"type": "assistant", "session_id": "forked", "content": [
            {"type": "tool_use", "id": "tool-one", "name": "Read", "input": {}}]})
        await asyncio.wait_for(handle.__anext__(), 5)
        result = await hook({"hook_event_name": "PostToolUse", "session_id": "forked",
                             "tool_use_id": "tool-one", "tool_name": "Read"}, "tool-one", {})
        self.assertIn("additionalContext", result.get("hookSpecificOutput", {}))

    async def test_a_new_process_starts_with_the_latest_options(self) -> None:
        # A live process keeps the options it started with; once it is gone, the next one must not
        # resume from a rewind's fork point the chat has already moved past.
        bound_owners: list[str] = []
        def can_use_tool(*_args: Any) -> None:
            return None
        can_use_tool._agentsdock_bind_owner = bound_owners.append
        first = await self.manager.start_run("chat-options", "Fork turn", run_id="run-1",
            options={"resume": "source", "fork_session": True}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "result", "is_error": False, "result": "forked"})
        await asyncio.wait_for(first.wait_result(), 5)
        await self.manager.get_server_info("chat-options", options={"resume": "forked", "can_use_tool": can_use_tool},
                                           configuration_key="same")
        # The process exits after the chat's options arrived; calling the supervisor directly
        # stands in for a caller that reaches the actor without a manager refresh.
        await client.emit(StopAsyncIteration)
        for _ in range(50):
            if client.disconnected:
                break
            await asyncio.sleep(0)
        supervisor = self.manager._supervisors["chat-options"]
        await supervisor.get_side_question_client(expected_provider_id="forked")
        replacement = self.factory.clients[-1]
        self.assertIsNot(replacement, client)
        self.assertEqual(replacement.options["resume"], "forked")
        self.assertNotIn("fork_session", replacement.options)
        self.assertEqual(bound_owners, [supervisor.ownership_token])

    async def test_a_run_whose_tasks_vanish_without_a_wake_ends_after_the_grace(self) -> None:
        handle = await self.manager.start_run("chat-bg-vanished", "Poll", run_id="run-vanished", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "poll", "task_type": "local_bash"})
        await client.emit({"type": "result", "is_error": False, "result": "polling"})
        for _ in range(50):
            if handle.awaiting_background_tasks:
                break
            await asyncio.sleep(0)
        self.assertTrue(handle.awaiting_background_tasks)
        with patch.object(claude_sdk_client, "CLAUDE_SDK_AWAITING_WAKE_GRACE_SECONDS", 0.05):
            # The CLI dropped the shell: its snapshot omits it and no wake follows.
            await client.emit({"type": "system", "subtype": "background_tasks_changed", "tasks": []})
            self.assertEqual((await asyncio.wait_for(handle.wait_result(), 5))["result"], "polling")

    async def test_a_result_held_for_an_unreplayed_follow_up_is_delivered_after_the_grace(self) -> None:
        handle = await self.manager.start_run("chat-steer-lost", "Render", run_id="run-lost", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "assistant", "text": "Rendering…"})
        self.assertEqual((await asyncio.wait_for(handle.__anext__(), 5))["text"], "Rendering…")
        client.auto_ack = False
        self.assertTrue(await self.manager.steer("chat-steer-lost", run_id="run-lost", prompt="Also pong"))
        with patch.object(claude_sdk_client, "CLAUDE_SDK_STEER_REPLAY_GRACE_SECONDS", 0.05):
            # The turn ended before the CLI took the follow-up, and the CLI never replays it.
            await client.emit({"type": "result", "is_error": False, "result": "first"})
            self.assertEqual((await asyncio.wait_for(handle.wait_result(), 5))["result"], "first")

    async def test_a_cli_abort_that_delivers_a_follow_up_keeps_the_run_and_its_agents(self) -> None:
        # 2026-10-08: the CLI aborted its own turn to deliver a "now" follow-up
        # (a subagent's Bash could not be moved). The aborted Result ended the
        # run and disconnected the client; the agent's next tool call was denied.
        handle = await self.manager.start_run("chat-abort-steer", "Work", run_id="run-abort", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "agent-1", "task_type": "local_agent"})
        self.assertEqual((await asyncio.wait_for(handle.__anext__(), 5))["subtype"], "task_started")
        client.auto_ack = False
        self.assertTrue(await self.manager.steer("chat-abort-steer", run_id="run-abort", prompt="beta please"))
        correlation_id = client.query_envelopes[-1][0]["uuid"]
        await client.emit({"type": "result", "is_error": False, "terminal_reason": "aborted_tools", "result": ""})
        await asyncio.sleep(0.05)
        self.assertFalse(handle.done)
        self.assertFalse(client.disconnected)
        self.assertEqual(self.manager.inflight_task_count("chat-abort-steer"), 1)
        await client.emit({"type": "user", "uuid": correlation_id, "isReplay": True, "content": "beta please"})
        await client.emit({"type": "assistant", "text": "beta"})
        self.assertEqual((await asyncio.wait_for(handle.__anext__(), 5))["text"], "beta")
        await client.emit({"type": "result", "is_error": False, "result": "beta"})
        for _ in range(50):
            if handle.awaiting_background_tasks:
                break
            await asyncio.sleep(0)
        # The agent still runs, so this Result is deferred; the run is intact.
        self.assertTrue(handle.awaiting_background_tasks)
        self.assertFalse(client.disconnected)

    async def test_an_aborted_result_after_a_requested_interrupt_still_ends_the_run(self) -> None:
        handle = await self.manager.start_run("chat-abort-stop", "Work", run_id="run-stop", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "agent-1", "task_type": "local_agent"})
        self.assertEqual((await asyncio.wait_for(handle.__anext__(), 5))["subtype"], "task_started")
        client.auto_ack = False
        self.assertTrue(await self.manager.steer("chat-abort-stop", run_id="run-stop", prompt="late"))
        self.assertTrue(await self.manager.interrupt("chat-abort-stop", run_id="run-stop"))
        await client.emit({"type": "result", "is_error": False, "terminal_reason": "aborted_tools", "result": ""})
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 5))["terminal_reason"], "aborted_tools")
        # The CLI left the agent running; it stays on the connection.
        self.assertFalse(client.disconnected)
        self.assertEqual(self.manager.inflight_task_count("chat-abort-stop"), 1)

    async def start_with_queued_follow_up(self, chat_id: str) -> tuple[Any, Any, str]:
        """A run writing its answer, with a follow-up the CLI has not taken yet."""
        handle = await self.manager.start_run(chat_id, "Write the essay", run_id=f"run-{chat_id}", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "assistant", "text": "Rivers have…"})
        await asyncio.wait_for(handle.__anext__(), 5)
        client.auto_ack = False
        self.assertTrue(await self.manager.steer(chat_id, run_id=f"run-{chat_id}", prompt="Reply with BANANA", deliver_now=False))
        return handle, client, client.query_envelopes[-1][0]["uuid"]

    async def test_stop_keeps_the_run_for_a_queued_follow_up_claude_answers_next(self) -> None:
        # Native Esc (CLI 2.1.296): the interrupted answer's aborted Result, then
        # the queued message's replay and answer. On 2026-10-11 that answer ran
        # with no run to own it and only reached the timeline as a late import.
        handle, client, follow_up_id = await self.start_with_queued_follow_up("chat-stop-follow")
        self.assertTrue(handle.interrupt_would_keep_follow_up)
        self.assertTrue(await handle.interrupt(keep_follow_up=True))
        await client.emit(ABORTED_RESULT)
        await asyncio.sleep(0.05)
        self.assertFalse(handle.done)
        self.assertFalse(client.disconnected)
        await client.emit(replay_ack(follow_up_id))
        await client.emit({"type": "assistant", "text": "BANANA"})
        self.assertEqual((await asyncio.wait_for(handle.__anext__(), 5))["text"], "BANANA")
        await client.emit({"type": "result", "is_error": False, "result": "BANANA"})
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 5))["result"], "BANANA")

    async def test_stop_keeps_the_run_for_a_follow_up_the_cli_reports_started(self) -> None:
        # CLI 2.1.317 (measured 2026-11-03): the aborted Result, then the queued message's
        # "started"; its replay comes only with the answer's first output, after the grace.
        handle, client, follow_up_id = await self.start_with_queued_follow_up("chat-stop-started")
        with patch.object(claude_sdk_client, "CLAUDE_SDK_STEER_REPLAY_GRACE_SECONDS", 0.05):
            self.assertTrue(await handle.interrupt(keep_follow_up=True))
            await client.emit(ABORTED_RESULT)
            await client.emit({"type": "command_lifecycle", "command_uuid": follow_up_id, "state": "started"})
            await asyncio.sleep(0.2)  # 4x the grace
        self.assertFalse(handle.done)
        # Claude is answering the follow-up now, so another Stop ends that answer.
        self.assertFalse(handle.interrupt_would_keep_follow_up)
        await client.emit(replay_ack(follow_up_id))
        await client.emit({"type": "assistant", "text": "BANANA"})
        self.assertEqual(await asyncio.wait_for(handle.__anext__(), 5), {"type": "assistant", "text": "BANANA"})
        await client.emit({"type": "result", "is_error": False, "result": "BANANA"})
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 5))["result"], "BANANA")

    async def test_a_second_stop_ends_the_follow_up_answer(self) -> None:
        handle, client, follow_up_id = await self.start_with_queued_follow_up("chat-stop-twice")
        self.assertTrue(await handle.interrupt(keep_follow_up=True))
        await client.emit(ABORTED_RESULT)
        await client.emit(replay_ack(follow_up_id))
        await client.emit({"type": "assistant", "text": "BAN"})
        await asyncio.wait_for(handle.__anext__(), 5)
        # Nothing is queued any more: like a second Esc, this Stop ends the answer.
        self.assertFalse(handle.interrupt_would_keep_follow_up)
        self.assertFalse(await handle.interrupt(keep_follow_up=True))
        await client.emit(ABORTED_RESULT)
        self.assertTrue((await asyncio.wait_for(handle.wait_result(), 5))["is_error"])

    async def test_a_second_stop_before_claude_takes_the_follow_up_ends_the_run(self) -> None:
        handle, client, _ = await self.start_with_queued_follow_up("chat-stop-early")
        self.assertTrue(await handle.interrupt(keep_follow_up=True))
        await client.emit(ABORTED_RESULT)
        await asyncio.sleep(0.05)
        self.assertFalse(handle.interrupt_would_keep_follow_up)
        self.assertTrue(await handle.interrupt())
        self.assertTrue((await asyncio.wait_for(handle.wait_result(), 5))["is_error"])

    async def test_a_follow_up_taken_before_the_interrupt_landed_ends_with_it(self) -> None:
        # The CLI replayed the follow-up first: it joined the answer the interrupt ends.
        handle, client, follow_up_id = await self.start_with_queued_follow_up("chat-stop-race")
        self.assertTrue(await handle.interrupt(keep_follow_up=True))
        await client.emit(replay_ack(follow_up_id))
        await client.emit(ABORTED_RESULT)
        self.assertTrue((await asyncio.wait_for(handle.wait_result(), 5))["is_error"])

    async def test_an_error_during_the_follow_up_answer_is_not_held_for_a_new_follow_up(self) -> None:
        handle, client, follow_up_id = await self.start_with_queued_follow_up("chat-stop-error")
        self.assertTrue(await handle.interrupt(keep_follow_up=True))
        await client.emit(ABORTED_RESULT)
        await client.emit(replay_ack(follow_up_id))
        self.assertTrue(await self.manager.steer("chat-stop-error", run_id="run-chat-stop-error", prompt="And this", deliver_now=False))
        await client.emit({"type": "result", "is_error": True, "result": "API Error"})
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 1))["result"], "API Error")

    async def test_a_kept_follow_up_the_cli_never_answers_ends_the_run_after_the_grace(self) -> None:
        handle, client, _ = await self.start_with_queued_follow_up("chat-stop-lost")
        with patch.object(claude_sdk_client, "CLAUDE_SDK_STEER_REPLAY_GRACE_SECONDS", 0.3):
            self.assertTrue(await handle.interrupt(keep_follow_up=True))
            await client.emit(ABORTED_RESULT)
            await asyncio.sleep(0.05)
            self.assertFalse(handle.done)
            result = await asyncio.wait_for(handle.wait_result(), 5)
        self.assertEqual(result["subtype"], "error_during_execution")

    async def test_queued_message_releases_a_run_that_only_background_tasks_keep_open(self) -> None:
        awaited: list[tuple[str, str]] = []

        async def observe(chat_id: str, run_id: str) -> None:
            awaited.append((chat_id, run_id))

        manager = ClaudeSDKSupervisorManager(
            client_factory=self.factory, max_clients=4, idle_ttl_seconds=None, awaiting_observer=observe,
        )
        try:
            handle = await manager.start_run("chat-release", "Delegate", run_id="run-parent", options={}, configuration_key="same")
            client = self.factory.clients[-1]
            self.assertFalse(await manager.release_awaiting_run("chat-release", run_id="run-parent"))
            started = {"type": "system", "subtype": "task_started", "task_id": "agent-1", "task_type": "local_agent"}
            parent_result = {"type": "result", "is_error": False, "result": "launched"}
            await client.emit(started)
            await client.emit(parent_result)
            self.assertEqual(await asyncio.wait_for(handle.__anext__(), 5), started)
            for _ in range(50):
                if awaited:
                    break
                await asyncio.sleep(0)
            self.assertEqual(awaited, [("chat-release", "run-parent")])
            self.assertTrue(handle.awaiting_background_tasks)
            self.assertFalse(handle.done)
            # The agent's own activity does not make the parent busy again.
            child_frame = {"type": "assistant", "text": "reading files", "parent_tool_use_id": "tool-agent-1"}
            await client.emit(child_frame)
            self.assertEqual(await asyncio.wait_for(handle.__anext__(), 5), child_frame)
            self.assertTrue(handle.awaiting_background_tasks)

            # A message is waiting: the run ends with the model's own Result, the agent stays alive.
            self.assertTrue(await manager.release_awaiting_run("chat-release", run_id="run-parent"))
            self.assertEqual(await asyncio.wait_for(handle.wait_result(), 5), parent_result)
            self.assertEqual(handle.background_task_receipts[0]["status"], "running")
            self.assertFalse(handle.awaiting_background_tasks)
            self.assertFalse(client.disconnected)

            # The next run adopts the still-running agent: its completion wakes the model inside it.
            follow_up = await manager.start_run("chat-release", "What did it find?", run_id="run-next", options={}, configuration_key="same")
            self.assertIs(self.factory.clients[-1], client)
            await client.emit({"type": "result", "is_error": False, "result": "still waiting for the agent"})
            await client.emit({"type": "assistant", "text": "woken"})
            self.assertEqual((await asyncio.wait_for(follow_up.__anext__(), 5))["text"], "woken")
            self.assertFalse(follow_up.done)
            await client.emit({"type": "system", "subtype": "task_notification", "task_id": "agent-1", "status": "completed"})
            await client.emit({"type": "result", "is_error": False, "result": "the agent found it"})
            self.assertEqual((await asyncio.wait_for(follow_up.wait_result(), 5))["result"], "the agent found it")
        finally:
            await manager.close_all()

    async def test_steer_injects_a_follow_up_into_the_live_run_without_interrupting(self) -> None:
        handle = await self.manager.start_run("chat-steer", "Render the batch", run_id="run-steer", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "assistant", "text": "Rendering…"})
        self.assertEqual((await asyncio.wait_for(handle.__anext__(), 5))["text"], "Rendering…")
        queries_before = [call for call in client.calls if call[0] == "query"]
        self.assertTrue(await self.manager.steer("chat-steer", run_id="run-steer", prompt="Is the GPU busy?"))
        queries = [call for call in client.calls if call[0] == "query"]
        self.assertEqual(len(queries), len(queries_before) + 1)
        self.assertEqual(queries[-1][1], "Is the GPU busy?")
        self.assertNotIn(("interrupt",), client.calls)
        # The fake CLI replayed the injected frame (auto_ack): that replay confirmed the steer and is not a user bubble.
        await client.emit({"type": "assistant", "text": "GPU is at 90%"})
        self.assertEqual((await asyncio.wait_for(handle.__anext__(), 5))["text"], "GPU is at 90%")
        self.assertFalse(handle.done)
        await client.emit({"type": "result", "is_error": False, "result": "done"})
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 5))["result"], "done")
        # Nothing to steer once the run ended, and never a different run.
        self.assertFalse(await self.manager.steer("chat-steer", run_id="run-steer", prompt="late"))
        self.assertFalse(await self.manager.steer("chat-other", run_id="run-x", prompt="nobody"))

    async def test_a_steer_during_a_tool_call_asks_the_cli_to_deliver_it_now(self) -> None:
        handle = await self.manager.start_run("chat-steer-tool", "Render", run_id="run-tool", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": "toolu_wait", "name": "Bash", "input": {"command": "until false; do sleep 15; done"}},
        ]}})
        await asyncio.wait_for(handle.__anext__(), 5)
        # Blocked in the call, the model reads a plain frame only when it returns;
        # "now" with a human origin makes the CLI background the call and deliver.
        self.assertTrue(await self.manager.steer("chat-steer-tool", run_id="run-tool", prompt="status?"))
        frame = client.query_envelopes[-1][0]
        self.assertEqual(frame["priority"], "now")
        self.assertEqual(frame["origin"], {"kind": "human"})
        self.assertNotIn(("interrupt",), client.calls)
        await client.emit({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_wait", "content": "Command was moved to the background (ID: b1)"},
        ]}})
        await asyncio.wait_for(handle.__anext__(), 5)
        # With no call in flight, "now" would abort the model's sampling: plain frame.
        self.assertTrue(await self.manager.steer("chat-steer-tool", run_id="run-tool", prompt="and now?"))
        frame = client.query_envelopes[-1][0]
        self.assertNotIn("priority", frame)
        self.assertEqual(frame["origin"], {"kind": "human"})
        # A subagent's own tool calls leave the parent's queue alone.
        await client.emit({"type": "assistant", "parent_tool_use_id": "toolu_agent", "message": {"content": [
            {"type": "tool_use", "id": "toolu_child", "name": "Bash", "input": {}},
        ]}})
        await asyncio.wait_for(handle.__anext__(), 5)
        self.assertTrue(await self.manager.steer("chat-steer-tool", run_id="run-tool", prompt="third"))
        self.assertNotIn("priority", client.query_envelopes[-1][0])
        await client.emit({"type": "result", "is_error": False, "result": "done"})
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 5))["result"], "done")

    async def test_a_follow_up_sent_with_enter_is_not_marked_now_while_a_tool_runs(self) -> None:
        handle = await self.manager.start_run("chat-steer-queued", "Render", run_id="run-queued", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": "toolu_wait", "name": "Bash", "input": {"command": "sleep 40"}},
        ]}})
        await asyncio.wait_for(handle.__anext__(), 5)
        # Claude Code's Enter: the CLI queues the frame and the model reads it when the call returns; the call is not moved.
        self.assertTrue(await self.manager.steer("chat-steer-queued", run_id="run-queued", prompt="also check the logs", deliver_now=False))
        frame = client.query_envelopes[-1][0]
        self.assertNotIn("priority", frame)
        # A person's message: a later Send now may move the call to the background for it.
        self.assertEqual(frame["origin"], {"kind": "human"})
        await client.emit({"type": "result", "is_error": False, "result": "done"})
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 5))["result"], "done")

    async def test_send_queued_now_asks_the_cli_to_deliver_follow_ups_only_while_a_tool_runs(self) -> None:
        handle = await self.manager.start_run("chat-send-now", "Render", run_id="run-send-now", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": "toolu_wait", "name": "Bash", "input": {"command": "sleep 40"}},
        ]}})
        await asyncio.wait_for(handle.__anext__(), 5)
        # A CLI that does not advertise interrupt_send_now_v1 would read the request as a Stop.
        self.assertIsNone(await self.manager.send_queued_now("chat-send-now", run_id="run-send-now"))
        await client.emit({"type": "system", "subtype": "init", "capabilities": ["interrupt_send_now_v1"]})
        await client.emit({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_wait", "content": "done"},
        ]}})
        await asyncio.wait_for(handle.__anext__(), 5)
        # The model is sampling: the CLI would abort it, and it reads the follow-up at its next step anyway.
        self.assertIsNone(await self.manager.send_queued_now("chat-send-now", run_id="run-send-now"))
        self.assertNotIn(("send_queued_now",), client.calls)
        await client.emit({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": "toolu_poll", "name": "Bash", "input": {"command": "sleep 40"}},
        ]}})
        await asyncio.wait_for(handle.__anext__(), 5)
        # Never for a different run.
        self.assertIsNone(await self.manager.send_queued_now("chat-send-now", run_id="run-other"))
        self.assertEqual(await self.manager.send_queued_now("chat-send-now", run_id="run-send-now"), "delivering")
        self.assertEqual(client.calls.count(("send_queued_now",)), 1)
        self.assertNotIn(("interrupt",), client.calls)
        await client.emit({"type": "result", "is_error": False, "result": "done"})
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 5))["result"], "done")

    async def test_a_send_now_the_cli_answers_by_stopping_the_turn_keeps_the_run_for_the_follow_up(self) -> None:
        # The CLI stops the turn instead of backgrounding the call when another
        # item waits in its queue (a finished task's notification): Claude
        # answers the follow-up next, as after the terminal's send-now key.
        handle = await self.manager.start_run("chat-send-stopped", "Poll", run_id="run-stopped", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "init", "capabilities": ["interrupt_send_now_v1"]})
        await client.emit({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": "toolu_poll", "name": "Bash", "input": {"command": "until false; do sleep 5; done"}},
        ]}})
        for _ in range(2):
            await asyncio.wait_for(handle.__anext__(), 5)
        client.auto_ack = False
        self.assertTrue(await self.manager.steer("chat-send-stopped", run_id="run-stopped", prompt="status?", deliver_now=False))
        client.send_now_answer = "stopped"
        self.assertEqual(await self.manager.send_queued_now("chat-send-stopped", run_id="run-stopped"), "stopped")
        await client.emit({"type": "result", "subtype": "error_during_execution", "is_error": True, "result": ""})
        for _ in range(20):
            await asyncio.sleep(0)
        self.assertFalse(handle.done)
        self.assertFalse(client.disconnected)
        await client.emit(replay_ack(client.query_envelopes[-1][0]["uuid"]))
        await client.emit({"type": "assistant", "text": "still polling"})
        self.assertEqual((await asyncio.wait_for(handle.__anext__(), 5))["text"], "still polling")
        await client.emit({"type": "result", "is_error": False, "result": "still polling"})
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 5))["result"], "still polling")

    async def test_a_follow_up_the_cli_never_takes_ends_a_waiting_run_with_the_stored_result(self) -> None:
        handle = await self.manager.start_run("chat-steer-waiting", "Start the job", run_id="run-waiting", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "job", "task_type": "local_bash"})
        await client.emit({"type": "result", "is_error": False, "result": "started"})
        for _ in range(50):
            if handle.awaiting_background_tasks:
                break
            await asyncio.sleep(0)
        self.assertTrue(handle.awaiting_background_tasks)
        # The CLI drops the frame (queued, never started, no replay): the run must not stay open for it.
        client.auto_ack = False
        with patch.object(claude_sdk_client, "CLAUDE_SDK_STEER_REPLAY_GRACE_SECONDS", 0.2):
            self.assertTrue(await self.manager.steer("chat-steer-waiting", run_id="run-waiting", prompt="and the logs?", deliver_now=False))
            await client.emit({"type": "command_lifecycle", "command_uuid": client.query_envelopes[-1][0]["uuid"], "state": "queued"})
            result = await asyncio.wait_for(handle.wait_result(), 5)
        self.assertEqual(result["result"], "started")

    async def test_a_result_that_ends_the_turn_before_the_replay_keeps_the_run_open_for_the_answer(self) -> None:
        handle = await self.manager.start_run("chat-steer-race", "Render", run_id="run-race", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "assistant", "text": "Rendering…"})
        self.assertEqual((await asyncio.wait_for(handle.__anext__(), 5))["text"], "Rendering…")
        client.auto_ack = False
        self.assertTrue(await self.manager.steer("chat-steer-race", run_id="run-race", prompt="Also pong"))
        # The terminal result was already in the pipe: it ended the turn without the follow-up.
        await client.emit({"type": "result", "is_error": False, "result": "first"})
        for _ in range(20):
            await asyncio.sleep(0)
        self.assertFalse(handle.done)
        # The CLI takes the follow-up next: replay, answer, and the result that ends the run.
        await client.emit(replay_ack(client.query_envelopes[-1][0]["uuid"]))
        await client.emit({"type": "assistant", "text": "pong"})
        self.assertEqual((await asyncio.wait_for(handle.__anext__(), 5))["text"], "pong")
        await client.emit({"type": "result", "is_error": False, "result": "first pong"})
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 5))["result"], "first pong")

    async def test_a_follow_up_the_cli_started_keeps_a_waiting_run_past_the_grace(self) -> None:
        # 2026-11-03: the follow-up reached a run that a background agent kept open. The CLI took it
        # at once, but replays it only with the model's first output, 45 s of thinking later; the
        # grace ended the run, and the answer belonged to no run.
        handle = await self.manager.start_run("chat-steer-started", "Delegate", run_id="run-started", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "agent-1", "task_type": "local_agent"})
        await client.emit({"type": "result", "is_error": False, "result": "launched"})
        await asyncio.wait_for(handle.__anext__(), 5)
        for _ in range(50):
            if handle.awaiting_background_tasks:
                break
            await asyncio.sleep(0)
        self.assertTrue(handle.awaiting_background_tasks)
        client.auto_ack = False
        with patch.object(claude_sdk_client, "CLAUDE_SDK_STEER_REPLAY_GRACE_SECONDS", 0.05):
            self.assertTrue(await self.manager.steer("chat-steer-started", run_id="run-started", prompt="PBR instead", deliver_now=False))
            steer_id = client.query_envelopes[-1][0]["uuid"]
            await client.emit({"type": "command_lifecycle", "command_uuid": steer_id, "state": "started"})
            await asyncio.sleep(0.2)  # 4x the grace
        self.assertFalse(handle.done)
        # The replay comes with the model's first output and is not a timeline item.
        await client.emit(replay_ack(steer_id))
        await client.emit({"type": "assistant", "text": "PBR it is"})
        self.assertEqual(await asyncio.wait_for(handle.__anext__(), 5), {"type": "assistant", "text": "PBR it is"})
        await client.emit({"type": "system", "subtype": "task_notification", "task_id": "agent-1", "status": "completed"})
        await client.emit({"type": "result", "is_error": False, "result": "PBR it is"})
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 5))["result"], "PBR it is")

    async def test_steer_wakes_a_run_that_only_background_tasks_kept_open(self) -> None:
        handle = await self.manager.start_run("chat-steer-bg", "Delegate", run_id="run-bg", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        started = {"type": "system", "subtype": "task_started", "task_id": "agent-1", "task_type": "local_agent"}
        await client.emit(started)
        await client.emit({"type": "result", "is_error": False, "result": "launched"})
        self.assertEqual(await asyncio.wait_for(handle.__anext__(), 5), started)
        for _ in range(50):
            if handle.awaiting_background_tasks:
                break
            await asyncio.sleep(0)
        self.assertTrue(handle.awaiting_background_tasks)
        self.assertTrue(await self.manager.steer("chat-steer-bg", run_id="run-bg", prompt="status?"))
        self.assertFalse(handle.awaiting_background_tasks)
        self.assertFalse(handle.done)

    async def test_evict_disconnects_only_selected_chat(self) -> None:
        run = await self.manager.start_run(
            "chat-1",
            "Prompt",
            run_id="run-1",
            options={},
            configuration_key="a",
        )
        client = self.factory.clients[0]
        self.assertFalse(await self.manager.evict("chat-1"))
        self.assertTrue(await self.manager.evict("chat-1", force=True))
        self.assertTrue(client.disconnected)
        with self.assertRaisesRegex(Exception, "closed"):
            await run.wait_result()

    async def test_stale_owner_token_cannot_evict_replacement(self) -> None:
        owner_tokens: list[str] = []

        async def capture_owner(token: str) -> None:
            owner_tokens.append(token)

        old_run = await self.manager.start_run(
            "chat-1",
            "Old prompt",
            run_id="run-old",
            options={},
            configuration_key="a",
            on_supervisor_ready=capture_owner,
        )
        old_token = owner_tokens[-1]
        self.assertTrue(await self.manager.evict("chat-1", force=True))
        with self.assertRaisesRegex(Exception, "closed"):
            await old_run.wait_result()

        new_run = await self.manager.start_run(
            "chat-1",
            "New prompt",
            run_id="run-new",
            options={},
            configuration_key="a",
            on_supervisor_ready=capture_owner,
        )
        new_token = owner_tokens[-1]
        self.assertNotEqual(old_token, new_token)

        self.assertFalse(await self.manager.evict(
            "chat-1",
            force=True,
            ownership_token=old_token,
        ))
        self.assertTrue(self.manager.is_loaded("chat-1"))
        self.assertTrue(self.manager.owns_active_run(
            "chat-1",
            new_token,
            "run-new",
        ))
        await self.factory.clients[-1].emit({
            "type": "result",
            "result": "new done",
        })
        self.assertEqual(
            (await new_run.wait_result())["result"],
            "new done",
        )

    async def test_force_evict_aborts_a_query_stuck_before_acceptance(self) -> None:
        factory = BlockingQueryFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
            disconnect_timeout_seconds=0.1,
        )
        start_task = asyncio.create_task(manager.start_run(
            "chat-stuck",
            "Prompt",
            run_id="run-stuck",
            options={},
            configuration_key="a",
        ))
        while not factory.clients:
            await asyncio.sleep(0)
        client = factory.clients[0]
        await asyncio.wait_for(client.query_started.wait(), 5)

        self.assertTrue(
            await asyncio.wait_for(
                manager.evict("chat-stuck", force=True),
                5,
            )
        )
        with self.assertRaises(ClaudeSDKSupervisorClosed):
            await start_task
        self.assertTrue(client.disconnected)
        self.assertFalse(manager.is_loaded("chat-stuck"))
        await manager.close_all()

    async def test_force_evict_bounds_hostile_receiver_and_allows_reconnect(self) -> None:
        factory = HostileThenNormalFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
            disconnect_timeout_seconds=0.02,
        )
        first = await manager.start_run(
            "chat-hostile",
            "First",
            run_id="run-first",
            options={},
            configuration_key="a",
        )
        hostile = factory.clients[0]
        assert isinstance(hostile, CancellationHostileReceiverClient)
        await asyncio.wait_for(hostile.receiver_started.wait(), 5)

        self.assertTrue(
            await asyncio.wait_for(
                manager.evict("chat-hostile", force=True),
                5,
            )
        )
        with self.assertRaises(ClaudeSDKSupervisorClosed):
            await first.wait_result()

        replacement = await asyncio.wait_for(
            manager.start_run(
                "chat-hostile",
                "Second",
                run_id="run-second",
                options={},
                configuration_key="a",
            ),
            5,
        )
        self.assertEqual(len(factory.clients), 2)
        await factory.clients[1].emit({"type": "result", "result": "done"})
        await replacement.wait_result()

        hostile.release_receiver.set()
        await asyncio.sleep(0)
        await manager.close_all()

    async def test_force_evict_fences_a_cancellation_hostile_connect_before_query(self) -> None:
        factory = HostileConnectFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
            disconnect_timeout_seconds=0.02,
        )
        start_task = asyncio.create_task(manager.start_run(
            "chat-hostile-connect",
            "Must never be delivered",
            run_id="run-hostile-connect",
            options={},
            configuration_key="a",
        ))
        while not factory.clients:
            await asyncio.sleep(0)
        hostile = factory.clients[0]
        await asyncio.wait_for(hostile.connect_started.wait(), 5)

        self.assertTrue(await asyncio.wait_for(
            manager.evict("chat-hostile-connect", force=True),
            5,
        ))
        with self.assertRaises(ClaudeSDKSupervisorClosed):
            await asyncio.wait_for(start_task, 5)
        self.assertFalse(any(call[0] == "query" for call in hostile.calls))

        hostile.release_connect.set()
        await asyncio.sleep(0.05)
        self.assertFalse(any(call[0] == "query" for call in hostile.calls))
        self.assertTrue(hostile.disconnected)
        await manager.close_all()

    async def test_admission_hook_runs_after_connect_with_active_owner_before_query(self) -> None:
        factory = HostileConnectFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
            disconnect_timeout_seconds=0.02,
        )
        hook_called = asyncio.Event()

        async def reject_stopped_query(ownership_token: str) -> None:
            client = factory.clients[0]
            self.assertTrue(client.connected)
            self.assertTrue(manager.owns_active_run(
                "chat-admission",
                ownership_token,
                "run-admission",
            ))
            hook_called.set()
            raise asyncio.CancelledError

        start_task = asyncio.create_task(manager.start_run(
            "chat-admission",
            "Must not be delivered after Stop",
            run_id="run-admission",
            options={},
            configuration_key="a",
            on_supervisor_ready=reject_stopped_query,
        ))
        while not factory.clients:
            await asyncio.sleep(0)
        client = factory.clients[0]
        await asyncio.wait_for(client.connect_started.wait(), 5)
        self.assertFalse(hook_called.is_set())
        client.release_connect.set()

        with self.assertRaises(asyncio.CancelledError):
            await asyncio.wait_for(start_task, 5)
        self.assertTrue(hook_called.is_set())
        self.assertFalse(any(call[0] == "query" for call in client.calls))
        await manager.close_all()


class ClaudeSDKMCPControlTests(unittest.IsolatedAsyncioTestCase):
    async def test_pinned_sdk_serializes_per_message_verbatim_metadata(self) -> None:
        from claude_agent_sdk import ClaudeSDKClient, Transport

        class RecordingTransport(Transport):
            def __init__(self) -> None:
                self.frames: list[dict[str, Any]] = []
                self.incoming: asyncio.Queue[dict[str, Any]] = asyncio.Queue()
                self.ready = False

            async def connect(self) -> None:
                self.ready = True

            async def write(self, data: str) -> None:
                frame = json.loads(data)
                self.frames.append(frame)
                if frame["type"] == "control_request":
                    await self.incoming.put({
                        "type": "control_response",
                        "response": {
                            "subtype": "success",
                            "request_id": frame["request_id"],
                            "response": {},
                        },
                    })

            async def read_messages(self) -> AsyncIterator[dict[str, Any]]:
                while self.ready:
                    yield await self.incoming.get()

            async def close(self) -> None:
                self.ready = False

            def is_ready(self) -> bool:
                return self.ready

            async def end_input(self) -> None:
                pass

        transport = RecordingTransport()
        client = ClaudeSDKClient(transport=transport)
        await client.connect()
        try:
            for prompt, command, verbatim in (
                (" \ufeff/hdd/project/source.py\nRead this.\n", None, True),
                ("/review staged files", "review", False),
                ("@README.md explain this file", None, False),
            ):
                with self.subTest(prompt=prompt):
                    await client.query(
                        _query_message_stream(prompt, "query-uuid", command),
                        session_id="provider-session",
                    )
                    frame = transport.frames[-1]
                    self.assertEqual(frame["message"], {
                        "role": "user", "content": prompt,
                    })
                    self.assertEqual(frame["uuid"], "query-uuid")
                    self.assertEqual(frame["session_id"], "provider-session")
                    if verbatim:
                        self.assertIs(frame["client_composed"], True)
                    else:
                        self.assertNotIn("client_composed", frame)
        finally:
            await client.disconnect()

    def test_pinned_sdk_exposes_native_mcp_controls(self) -> None:
        from claude_agent_sdk import ClaudeSDKClient

        self.assertEqual(version("claude-agent-sdk"), "0.2.130")
        for method in (
            "get_server_info",
            "get_mcp_status",
            "reconnect_mcp_server",
            "toggle_mcp_server",
        ):
            self.assertTrue(callable(getattr(ClaudeSDKClient, method, None)))

    async def test_server_info_projects_only_bounded_commands_and_keeps_active_run(self) -> None:
        factory = FakeFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
        )
        try:
            handle = await manager.start_run(
                "command-info-chat",
                "Keep working",
                run_id="run-active",
                options={},
                configuration_key="profile-a",
            )
            client = factory.clients[0]
            client.server_info = {
                "commands": [
                    {
                        "name": "_private-command",
                        "description": "Useful command",
                        "argumentHint": "[value]",
                        "untrusted": {"path": "/Users/private/secret"},
                    },
                    {"name": "plugin:task", "description": "Plugin task"},
                ],
                "account": {"email": "private@example.test"},
                "models": [{"id": "secret-model-metadata"}],
                "pid": 999,
            }

            info, generation = await manager.get_server_info(
                "command-info-chat",
                options={},
                configuration_key="profile-a",
            )

            self.assertTrue(generation.startswith("claudemcp_"))
            self.assertEqual(
                info,
                {
                    "commands": [
                        {
                            "name": "_private-command",
                            "description": "Useful command",
                            "argumentHint": "[value]",
                        },
                        {
                            "name": "plugin:task",
                            "description": "Plugin task",
                        },
                    ],
                    "_agentsdock_provider_commands_truncated": False,
                },
            )
            self.assertFalse(handle.done)
            self.assertNotIn(("interrupt",), client.calls)

            result = {"type": "result", "result": "done"}
            await client.emit(result)
            self.assertEqual(await handle.wait_result(), result)
        finally:
            await manager.close_all()

    async def test_status_is_lazy_and_mutations_return_same_opaque_generation(self) -> None:
        factory = FakeFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
        )
        try:
            status, generation = await manager.get_mcp_status(
                "mcp-chat",
                options={"cwd": "/tmp"},
                configuration_key="profile-a",
            )

            self.assertTrue(generation.startswith("claudemcp_"))
            self.assertEqual(len(generation), 34)
            self.assertEqual(status["mcpServers"][0]["name"], "calendar")
            client = factory.clients[0]
            self.assertEqual(client.calls[0], ("connect",))
            self.assertIn(("receive_messages",), client.calls)
            self.assertIn(("get_mcp_status",), client.calls)

            updated, settled_generation = await manager.mutate_mcp_server(
                "mcp-chat",
                action="disable",
                server_name="calendar",
                expected_generation=generation,
                options={"cwd": "/tmp"},
                configuration_key="profile-a",
            )

            self.assertEqual(settled_generation, generation)
            self.assertEqual(updated["mcpServers"][0]["status"], "disabled")
            self.assertIn(("toggle_mcp_server", "calendar", False), client.calls)
        finally:
            await manager.close_all()

    async def test_stale_generation_and_unknown_server_never_mutate(self) -> None:
        factory = FakeFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
        )
        try:
            _status, generation = await manager.get_mcp_status(
                "mcp-chat",
                options={},
                configuration_key="profile-a",
            )
            client = factory.clients[0]

            with self.assertRaises(ClaudeSDKGenerationChanged):
                await manager.mutate_mcp_server(
                    "mcp-chat",
                    action="disable",
                    server_name="calendar",
                    expected_generation="claudemcp_stale",
                    options={},
                    configuration_key="profile-a",
                )
            with self.assertRaises(ClaudeSDKMCPServerNotFound):
                await manager.mutate_mcp_server(
                    "mcp-chat",
                    action="reconnect",
                    server_name="missing",
                    expected_generation=generation,
                    options={},
                    configuration_key="profile-a",
                )

            self.assertNotIn(
                ("toggle_mcp_server", "calendar", False),
                client.calls,
            )
            self.assertNotIn(
                ("reconnect_mcp_server", "missing"),
                client.calls,
            )
        finally:
            await manager.close_all()

    async def test_noncanonical_provider_name_cannot_alias_control_name(self) -> None:
        factory = FakeFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
        )
        try:
            _status, generation = await manager.get_mcp_status(
                "mcp-chat",
                options={},
                configuration_key="profile-a",
            )
            client = factory.clients[0]
            client.mcp_servers = [
                {"name": " calendar ", "status": "connected"},
                {"name": "spoof\u202e", "status": "failed"},
            ]

            for server_name in ("calendar", "spoof\u202e"):
                with self.subTest(server_name=server_name):
                    with self.assertRaises(ClaudeSDKMCPServerNotFound):
                        await manager.mutate_mcp_server(
                            "mcp-chat",
                            action="disable",
                            server_name=server_name,
                            expected_generation=generation,
                            options={},
                            configuration_key="profile-a",
                        )

            self.assertFalse(any(
                call[0] == "toggle_mcp_server" for call in client.calls
            ))
        finally:
            await manager.close_all()

    async def test_actor_bounds_status_scan_and_never_controls_past_limit(self) -> None:
        factory = GuardedMCPFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
        )
        try:
            status, generation = await manager.get_mcp_status(
                "mcp-chat",
                options={},
                configuration_key="profile-a",
            )
            client = factory.clients[0]

            self.assertEqual(
                len(status["mcpServers"]),
                CLAUDE_SDK_MCP_STATUS_SCAN_LIMIT,
            )
            self.assertTrue(status[CLAUDE_SDK_MCP_STATUS_TRUNCATED_KEY])
            self.assertNotIn("providerSecret", status)
            self.assertEqual(client.guarded_servers.beyond_limit_accesses, 0)

            with self.assertRaises(ClaudeSDKMCPServerNotFound):
                await manager.mutate_mcp_server(
                    "mcp-chat",
                    action="disable",
                    server_name="beyond-limit",
                    expected_generation=generation,
                    options={},
                    configuration_key="profile-a",
                )
            self.assertEqual(client.guarded_servers.beyond_limit_accesses, 0)
            self.assertNotIn(
                ("toggle_mcp_server", "beyond-limit", False),
                client.calls,
            )
        finally:
            await manager.close_all()

    async def test_reconnect_all_is_serial_and_respects_disabled_servers(self) -> None:
        factory = FakeFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
        )
        try:
            _status, generation = await manager.get_mcp_status(
                "mcp-chat",
                options={},
                configuration_key="profile-a",
            )
            factory.clients[0].mcp_servers.extend([
                {
                    "name": CLAUDE_PROVIDER_MCP_SERVER_NAME,
                    "status": "failed",
                },
                {
                    "name": "agentsdock",
                    "status": "failed",
                },
            ])
            updated, _generation = await manager.mutate_mcp_server(
                "mcp-chat",
                action="reconnect_all",
                server_name=None,
                expected_generation=generation,
                options={},
                configuration_key="profile-a",
            )

            client = factory.clients[0]
            reconnects = [call for call in client.calls if call[0] == "reconnect_mcp_server"]
            self.assertEqual(reconnects, [
                ("reconnect_mcp_server", "dayone"),
                ("reconnect_mcp_server", "login"),
                ("reconnect_mcp_server", "agentsdock"),
            ])
            self.assertNotIn(
                ("reconnect_mcp_server", CLAUDE_PROVIDER_MCP_SERVER_NAME),
                reconnects,
            )
            statuses = {
                item["name"]: item["status"]
                for item in updated["mcpServers"]
            }
            self.assertEqual(statuses["dayone"], "connected")
            self.assertEqual(statuses["login"], "connected")
            self.assertEqual(statuses["disabled"], "disabled")
        finally:
            await manager.close_all()

    async def test_status_and_mutation_fail_closed_during_active_run(self) -> None:
        factory = FakeFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
        )
        try:
            handle = await manager.start_run(
                "mcp-chat",
                "keep working",
                run_id="run-active",
                options={},
                configuration_key="profile-a",
            )
            with self.assertRaises(ClaudeSDKRunActive):
                await manager.get_mcp_status(
                    "mcp-chat",
                    options={},
                    configuration_key="profile-a",
                )
            with self.assertRaises(ClaudeSDKRunActive):
                await manager.mutate_mcp_server(
                    "mcp-chat",
                    action="reconnect_all",
                    server_name=None,
                    expected_generation="claudemcp_stale",
                    options={},
                    configuration_key="profile-a",
                )
            self.assertFalse(any(call[0] == "get_mcp_status" for call in factory.clients[0].calls))
            await factory.clients[0].emit({"type": "result", "result": "done"})
            await handle.wait_result()
        finally:
            await manager.close_all()

    async def test_mcp_status_pin_blocks_idle_eviction(self) -> None:
        factory = BlockingMCPFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
            control_timeout_seconds=1,
        )
        try:
            status_task = asyncio.create_task(manager.get_mcp_status(
                "mcp-chat",
                options={},
                configuration_key="profile-a",
            ))
            while not factory.clients:
                await asyncio.sleep(0)
            client = factory.clients[0]
            await asyncio.wait_for(client.status_started.wait(), 5)

            self.assertFalse(await manager.evict("mcp-chat", force=False))
            client.release_status.set()
            status, generation = await asyncio.wait_for(status_task, 5)
            self.assertTrue(status["mcpServers"])
            self.assertTrue(generation.startswith("claudemcp_"))
        finally:
            await manager.close_all()

    async def test_replacement_never_reuses_opaque_generation(self) -> None:
        factory = FakeFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
        )
        try:
            _status, first_generation = await manager.get_mcp_status(
                "mcp-chat",
                options={},
                configuration_key="profile-a",
            )
            self.assertTrue(await manager.evict("mcp-chat"))
            _status, second_generation = await manager.get_mcp_status(
                "mcp-chat",
                options={},
                configuration_key="profile-a",
            )

            self.assertNotEqual(first_generation, second_generation)
            with self.assertRaises(ClaudeSDKGenerationChanged):
                await manager.mutate_mcp_server(
                    "mcp-chat",
                    action="disable",
                    server_name="calendar",
                    expected_generation=first_generation,
                    options={},
                    configuration_key="profile-a",
                )
        finally:
            await manager.close_all()

    async def test_closed_registry_owner_is_replaced_before_next_status(self) -> None:
        factory = FakeFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
        )
        try:
            _status, first_generation = await manager.get_mcp_status(
                "mcp-chat",
                options={},
                configuration_key="profile-a",
            )
            first = manager._supervisors["mcp-chat"]
            await first.close()

            status, second_generation = await manager.get_mcp_status(
                "mcp-chat",
                options={},
                configuration_key="profile-a",
            )

            self.assertIsNot(manager._supervisors["mcp-chat"], first)
            self.assertNotEqual(first_generation, second_generation)
            self.assertEqual(status["mcpServers"][0]["name"], "calendar")
            self.assertEqual(len(factory.clients), 2)
        finally:
            await manager.close_all()

    async def test_timed_out_mutation_retires_exact_owner_before_replacement(self) -> None:
        factory = HostileToggleThenNormalFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
            disconnect_timeout_seconds=0.01,
            control_timeout_seconds=0.01,
        )
        try:
            _status, first_generation = await manager.get_mcp_status(
                "mcp-chat",
                options={},
                configuration_key="profile-a",
            )
            first = factory.clients[0]
            assert isinstance(first, CancellationHostileMCPToggleClient)

            with self.assertRaises(ClaudeSDKControlTimeout):
                await manager.mutate_mcp_server(
                    "mcp-chat",
                    action="disable",
                    server_name="calendar",
                    expected_generation=first_generation,
                    options={},
                    configuration_key="profile-a",
                )
            self.assertFalse(manager.snapshots())

            status, second_generation = await manager.get_mcp_status(
                "mcp-chat",
                options={},
                configuration_key="profile-a",
            )
            second = factory.clients[1]
            self.assertNotEqual(first_generation, second_generation)
            self.assertEqual(status["mcpServers"][0]["status"], "connected")

            first.release_toggle.set()
            await asyncio.sleep(0.02)
            self.assertEqual(first.late_completions, 1)
            self.assertEqual(second.mcp_servers[0]["status"], "connected")
        finally:
            for client in factory.clients:
                if isinstance(client, CancellationHostileMCPToggleClient):
                    client.release_toggle.set()
            await manager.close_all()

    async def test_old_timeout_unpin_cannot_remove_replacement_pin(self) -> None:
        factory = HostileToggleThenBlockingFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
            disconnect_timeout_seconds=0.01,
            control_timeout_seconds=0.01,
        )
        old_unpin_entered = asyncio.Event()
        allow_old_unpin = asyncio.Event()
        mutation: asyncio.Task[Any] | None = None
        replacement: asyncio.Task[Any] | None = None
        try:
            _status, first_generation = await manager.get_mcp_status(
                "mcp-chat",
                options={},
                configuration_key="profile-a",
            )
            old_supervisor = manager._supervisors["mcp-chat"]
            original_unpin = manager._unpin_mcp_supervisor
            pause_old_unpin = True

            async def gated_unpin(chat_id: str, supervisor: Any) -> None:
                if pause_old_unpin and supervisor is old_supervisor:
                    old_unpin_entered.set()
                    await allow_old_unpin.wait()
                await original_unpin(chat_id, supervisor)

            manager._unpin_mcp_supervisor = gated_unpin  # type: ignore[method-assign]
            mutation = asyncio.create_task(manager.mutate_mcp_server(
                "mcp-chat",
                action="disable",
                server_name="calendar",
                expected_generation=first_generation,
                options={},
                configuration_key="profile-a",
            ))
            await asyncio.wait_for(old_unpin_entered.wait(), 5)

            replacement = asyncio.create_task(manager.get_mcp_status(
                "mcp-chat",
                options={},
                configuration_key="profile-a",
            ))
            while len(factory.clients) < 2:
                await asyncio.sleep(0)
            second = factory.clients[1]
            assert isinstance(second, BlockingMCPStatusClient)
            await asyncio.wait_for(second.status_started.wait(), 5)
            self.assertEqual(manager._pins.get("mcp-chat"), 1)

            allow_old_unpin.set()
            with self.assertRaises(ClaudeSDKControlTimeout):
                await mutation
            self.assertEqual(manager._pins.get("mcp-chat"), 1)
            self.assertFalse(await manager.evict("mcp-chat", force=False))

            second.release_status.set()
            await asyncio.wait_for(replacement, 5)
        finally:
            allow_old_unpin.set()
            for client in factory.clients:
                if isinstance(client, CancellationHostileMCPToggleClient):
                    client.release_toggle.set()
                if isinstance(client, BlockingMCPStatusClient):
                    client.release_status.set()
            for task in (mutation, replacement):
                if task is not None and not task.done():
                    task.cancel()
            await asyncio.gather(
                *(task for task in (mutation, replacement) if task is not None),
                return_exceptions=True,
            )
            await manager.close_all()

    async def test_cancelled_status_settles_response_without_future_warning(self) -> None:
        factory = BlockingMCPFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
            disconnect_timeout_seconds=0.05,
            control_timeout_seconds=1,
        )
        loop = asyncio.get_running_loop()
        contexts: list[dict[str, Any]] = []
        previous_handler = loop.get_exception_handler()
        loop.set_exception_handler(lambda _loop, context: contexts.append(context))
        try:
            status_task = asyncio.create_task(manager.get_mcp_status(
                "mcp-chat",
                options={},
                configuration_key="profile-a",
            ))
            while not factory.clients:
                await asyncio.sleep(0)
            client = factory.clients[0]
            await asyncio.wait_for(client.status_started.wait(), 5)

            status_task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await status_task
            gc.collect()
            await asyncio.sleep(0)

            self.assertFalse(manager.snapshots())
            self.assertFalse([
                task
                for task in asyncio.all_tasks()
                if task is not asyncio.current_task()
                and not task.done()
                and "claude-sdk-mcp-status:mcp-chat" in task.get_name()
            ])
            self.assertFalse([
                context
                for context in contexts
                if "Future exception was never retrieved"
                in str(context.get("message") or "")
            ])
        finally:
            for client in factory.clients:
                client.release_status.set()
            loop.set_exception_handler(previous_handler)
            await manager.close_all()

    async def test_lazy_connect_is_covered_by_control_timeout(self) -> None:
        factory = HostileConnectFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
            disconnect_timeout_seconds=0.01,
            control_timeout_seconds=0.01,
        )
        try:
            with self.assertRaises(ClaudeSDKControlTimeout):
                await manager.get_mcp_status(
                    "mcp-chat",
                    options={},
                    configuration_key="profile-a",
                )
            self.assertFalse(manager.snapshots())
        finally:
            for client in factory.clients:
                client.release_connect.set()
            await asyncio.sleep(0)
            await manager.close_all()


class ClaudeSDKLoopOwnershipTests(unittest.TestCase):
    def test_manager_rejects_cross_event_loop_use(self) -> None:
        factory = FakeFactory()
        manager = ClaudeSDKSupervisorManager(
            client_factory=factory,
            idle_ttl_seconds=None,
        )

        async def bind() -> None:
            await manager.get(
                "chat-1",
                options={},
                configuration_key="a",
            )

        asyncio.run(bind())

        async def cross_loop() -> None:
            with self.assertRaises(ClaudeSDKLoopError):
                await manager.get(
                    "chat-1",
                    options={},
                    configuration_key="a",
                )

        asyncio.run(cross_loop())


class ClaudeSDKBackgroundTrackingHookTests(unittest.IsolatedAsyncioTestCase):
    async def test_provider_tool_hook_allows_root_and_denies_subagent(self) -> None:
        root = await reject_subagent_provider_tool_hook(
            {
                "tool_name": CLAUDE_PROVIDER_MCP_TOOL_NAME,
                "tool_input": {},
            },
            "tool-root",
            {"signal": None},
        )
        self.assertEqual(root, {})

        child = await reject_subagent_provider_tool_hook(
            {
                "tool_name": CLAUDE_PROVIDER_MCP_TOOL_NAME,
                "tool_input": {},
                "agent_id": "child-1",
                "agent_type": "general-purpose",
            },
            "tool-child",
            {"signal": None},
        )
        output = child["hookSpecificOutput"]
        self.assertEqual(output["permissionDecision"], "deny")
        self.assertIn("top-level live turn", output["permissionDecisionReason"])

    def test_rejects_common_untracked_shell_detachment(self) -> None:
        for command in (
            "nohup python sweep.py > sweep.log 2>&1 &",
            "python sweep.py > sweep.log 2>&1 &",
            "disown %1",
            "env MODE=prod nohup ./worker",
            "setsid --fork ./worker",
            "setsid -f ./worker",
            "setsid ./foreground-worker",
            "bash -c 'python sweep.py > sweep.log 2>&1 &'",
            "sh -lc 'nohup python sweep.py &'",
        ):
            with self.subTest(command=command):
                self.assertIsNotNone(
                    claude_untracked_background_reason("Bash", {"command": command})
                )

    def test_allows_native_bash_background_mode(self) -> None:
        # run_in_background is a tracked local_bash task; the supervisor keeps
        # the run open until it ends, so it is not detachment.
        self.assertIsNone(
            claude_untracked_background_reason(
                "Bash",
                {"command": "python sweep.py", "run_in_background": True},
            )
        )
        self.assertIsNotNone(
            claude_untracked_background_reason(
                "Bash",
                {"command": "nohup python sweep.py &", "run_in_background": True},
            )
        )

    def test_allows_foreground_shell_syntax_without_detachment(self) -> None:
        for command in (
            "python sweep.py",
            "python sweep.py && python summarize.py",
            "echo 'literal & text'",
            r"echo literal \& text",
            "echo 'setsid -f is documentation'",
            "echo ok # later &",
            "python3 - <<'PY'\nx = 1 & 2\nPY",
            "cat <<'CPP'\nvoid f(int &value) {}\nCPP",
            "cat <<'HTML'\na &copy; b\nHTML",
            "python sweep.py > sweep.log 2>&1",
        ):
            with self.subTest(command=command):
                self.assertIsNone(
                    claude_untracked_background_reason("Bash", {"command": command})
                )
        self.assertIsNone(
            claude_untracked_background_reason(
                "Read", {"command": "nohup worker &"}
            )
        )

    async def test_hook_denies_with_actionable_tracked_background_instruction(self) -> None:
        result = await reject_untracked_background_hook(
            {
                "tool_name": "Bash",
                "tool_input": {"command": "nohup ./worker > worker.log 2>&1 &"},
            },
            "tool-1",
            {"signal": None},
        )
        output = result["hookSpecificOutput"]
        self.assertEqual(output["hookEventName"], "PreToolUse")
        self.assertEqual(output["permissionDecision"], "deny")
        # The denial names the tracked alternative.
        self.assertIn("run_in_background", output["permissionDecisionReason"])
        self.assertEqual(await reject_untracked_background_hook(
            {"tool_name": "Bash", "tool_input": {"command": "./worker", "run_in_background": True}},
            "tool-2",
            {"signal": None},
        ), {})

    async def test_hook_keeps_foreground_bash_at_ten_minutes_but_not_background(self) -> None:
        async def decision(tool_input: dict) -> str | None:
            result = await reject_untracked_background_hook(
                {"tool_name": "Bash", "tool_input": tool_input}, "tool-1", {"signal": None},
            )
            return result.get("hookSpecificOutput", {}).get("permissionDecision")

        self.assertEqual(await decision({"command": "python train.py", "timeout": 36_000_000}), "deny")
        self.assertIsNone(await decision({"command": "python train.py", "timeout": 600_000}))
        self.assertIsNone(await decision({"command": "python train.py"}))
        self.assertIsNone(await decision({"command": "./dashboard", "run_in_background": True, "timeout": 2_147_483_647}))

    def test_scheduler_policy_matches_only_exact_nondurable_tool_names(self) -> None:
        self.assertEqual(
            CLAUDE_NON_DURABLE_SCHEDULER_TOOLS,
            ("CronCreate", "Monitor", "ScheduleWakeup"),
        )
        for tool_name in CLAUDE_NON_DURABLE_SCHEDULER_TOOLS:
            with self.subTest(tool_name=tool_name):
                reason = claude_nondurable_scheduler_reason(tool_name)
                self.assertIsNotNone(reason)
                self.assertIn(tool_name, str(reason))
                self.assertIn("AgentsDock provider tool", str(reason))
                self.assertIn("explicitly requested", str(reason))
        for tool_name in (
            "CronList",
            "CronDelete",
            "MonitorStatus",
            "monitor",
            "ScheduleWakeup ",
            "/loop",
            "",
            None,
        ):
            with self.subTest(tool_name=tool_name):
                self.assertIsNone(claude_nondurable_scheduler_reason(tool_name))

    async def test_scheduler_hook_denies_exact_tools_and_allows_near_matches(self) -> None:
        for tool_name in CLAUDE_NON_DURABLE_SCHEDULER_TOOLS:
            with self.subTest(tool_name=tool_name):
                result = await reject_nondurable_scheduler_hook(
                    {"tool_name": tool_name, "tool_input": {}},
                    "tool-1",
                    {"signal": None},
                )
                output = result["hookSpecificOutput"]
                self.assertEqual(output["hookEventName"], "PreToolUse")
                self.assertEqual(output["permissionDecision"], "deny")
                self.assertIn("AgentsDock provider tool", output["permissionDecisionReason"])
                self.assertNotIn(
                    "provider-authority block",
                    output["permissionDecisionReason"],
                )
        for tool_name in ("CronList", "CronDelete", "MonitorStatus", "monitor"):
            with self.subTest(tool_name=tool_name):
                self.assertEqual(
                    await reject_nondurable_scheduler_hook(
                        {"tool_name": tool_name, "tool_input": {}},
                        "tool-1",
                        {"signal": None},
                    ),
                    {},
                )

    async def test_hook_allows_normal_bash_and_policy_has_exact_matchers(self) -> None:
        self.assertEqual(
            await reject_untracked_background_hook(
                {"tool_name": "Bash", "tool_input": {"command": "pwd"}},
                "tool-1",
                {"signal": None},
            ),
            {},
        )
        hooks = claude_background_tracking_hooks()
        self.assertEqual(set(hooks), {"PreToolUse", "UserPromptSubmit", "PostToolUse", "PostToolUseFailure"})
        matchers = hooks["PreToolUse"]
        self.assertEqual(
            [matcher.matcher for matcher in matchers],
            [CLAUDE_PROVIDER_MCP_TOOL_NAME, "Bash", *CLAUDE_NON_DURABLE_SCHEDULER_TOOLS],
        )
        self.assertTrue(all(matcher.timeout == 5.0 for matcher in matchers))
        self.assertEqual(matchers[0].hooks, [reject_subagent_provider_tool_hook])
        self.assertEqual(matchers[1].hooks, [reject_untracked_background_hook])
        self.assertTrue(all(
            matcher.hooks == [reject_nondurable_scheduler_hook]
            for matcher in matchers[2:]
        ))


class LiveBackgroundTasksKeepTheProcessTests(unittest.IsolatedAsyncioTestCase):
    """A process that still tracks agents or shells is left alone by housekeeping.

    2026-10-08: disconnecting the chat's process kills them. Idle TTL, LRU
    overflow and a changed configuration (directory, permission mode, runtime)
    must not replace such a process; only Delete or Rewind end them.
    2026-11-29: Stop ends the turn and leaves them running, as Claude Code's
    Esc does; stop_task ends one.
    2026-11-13: model and effort left that configuration; a run on another
    model or effort switches the running process, as Claude Code's /model
    and /effort do.
    """

    async def asyncSetUp(self) -> None:
        self.factory = FakeFactory()
        self.manager = ClaudeSDKSupervisorManager(
            client_factory=self.factory, max_clients=1, idle_ttl_seconds=0.01,
        )

    async def asyncTearDown(self) -> None:
        await self.manager.close_all()

    async def released_run_with_live_agent(self, chat: str = "live", options: Any = None) -> Any:
        handle = await self.manager.start_run(chat, "Work", run_id="r1", options=options or {}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "agent-1", "task_type": "local_agent"})
        await client.emit({"type": "result", "result": "launched"})
        for _ in range(200):
            if handle.awaiting_background_tasks:
                break
            await asyncio.sleep(0)
        self.assertTrue(handle.awaiting_background_tasks)
        self.assertTrue(await self.manager.release_awaiting_run(chat, run_id="r1"))
        await asyncio.wait_for(collect(handle), 5)
        self.assertEqual(self.manager.inflight_task_count(chat), 1)
        return client

    async def interrupted_run_with_live_agent(self, chat: str = "stopped") -> tuple[Any, Any]:
        handle = await self.manager.start_run(chat, "Work", run_id="r1", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "agent-1", "task_type": "local_agent"})
        self.assertEqual((await asyncio.wait_for(handle.__anext__(), 5))["subtype"], "task_started")
        self.assertTrue(await self.manager.interrupt(chat, run_id="r1"))
        await client.emit({"type": "result", "subtype": "error_during_execution", "is_error": True, "terminal_reason": "aborted_tools"})
        await asyncio.wait_for(collect(handle), 5)
        return handle, client

    async def test_stop_backgrounds_only_open_top_level_agent_calls_before_interrupt(self) -> None:
        handle = await self.manager.start_run("stopped", "Delegate", run_id="r1", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        for message in (
            {"type": "assistant", "content": [{"type": "tool_use", "name": name, "id": tool_id} for name, tool_id in (
                ("Agent", "open-agent"), ("Task", "old-agent"), ("Bash", "shell"),
            )]},
            {"type": "user", "content": [{"type": "tool_result", "tool_use_id": "old-agent"}]},
            {"type": "assistant", "parent_tool_use_id": "open-agent", "content": [
                {"type": "tool_use", "name": "Agent", "id": "nested-agent"}]},
        ):
            await client.emit(message)
            self.assertEqual(await asyncio.wait_for(handle.__anext__(), 5), message)
        await handle.interrupt(preserve_subagents=True)
        self.assertEqual([call[:2] for call in client.calls if call[0] in ("background_agent", "interrupt")],
                         [("background_agent", "open-agent"), ("interrupt",)])

    async def test_stop_still_interrupts_when_backgrounding_the_agent_is_refused_or_fails(self) -> None:
        for index, outcome in enumerate([False, TimeoutError(), RuntimeError("unsupported request")]):
            with self.subTest(outcome=outcome):
                handle = await self.manager.start_run("move-fails", "Delegate", run_id=f"run-{index}", options={}, configuration_key="same")
                client = self.factory.clients[-1]
                message = {"type": "assistant", "content": [{"type": "tool_use", "name": "Agent", "id": "agent-call"}]}
                await client.emit(message)
                self.assertEqual(await asyncio.wait_for(handle.__anext__(), 5), message)
                with patch.object(client, "background_agent", return_value=False,
                                  side_effect=outcome if isinstance(outcome, Exception) else None) as move:
                    self.assertTrue(await handle.interrupt(preserve_subagents=True))
                move.assert_awaited_once_with("agent-call")
                self.assertEqual(client.calls[-1], ("interrupt",))
                await client.emit({"type": "result", "is_error": True, "terminal_reason": "aborted_tools"})
                await asyncio.wait_for(handle.wait_result(), 5)

    async def test_replayed_task_frames_on_a_fresh_connection_cannot_own_a_wake(self) -> None:
        notified = asyncio.Event()

        async def observe_end(_chat_id, message, _wake_run_id):
            if message.get("task_id") == "old":
                notified.set()

        self.manager = ClaudeSDKSupervisorManager(client_factory=self.factory, unowned_task_observer=observe_end)
        self.factory.auto_ack = False
        handle = await self.manager.start_run("resumed", "Continue", run_id="next", options={}, configuration_key="new")
        client = self.factory.clients[-1]
        supervisor = self.manager._supervisors["resumed"]
        for subtype, task in [("task_started", "old"), ("task_notification", "old"), ("task_started", "another-old")]:
            await client.emit({"type": "system", "subtype": subtype, "task_id": task, "task_type": "local_agent",
                               **({"status": "completed"} if subtype == "task_notification" else {})})
        await asyncio.wait_for(notified.wait(), 5)
        self.assertFalse(handle.acknowledged)
        self.assertIsNone(supervisor._wake_source_run)
        self.assertEqual(self.manager.inflight_tasks("resumed"), [])
        await client.emit(replay_ack(handle.correlation_id))
        await asyncio.wait_for(handle.wait_acknowledged(), 5)
        self.assertIsNone(supervisor._wake_source_run)
        self.assertEqual(self.manager.inflight_tasks("resumed"), [])
        await client.emit({"type": "result", "result": "done"})
        await asyncio.wait_for(handle.wait_result(), 5)

    async def test_an_interrupt_ends_the_turn_and_the_next_run_adopts_its_agent(self) -> None:
        # 2026-11-28: Stop ended a turn's three background agents. The CLI
        # leaves them running on an interrupt that asks for it (2.1.332); the
        # run then ended by disconnecting the process, which killed them.
        handle, client = await self.interrupted_run_with_live_agent()
        self.assertFalse(client.disconnected)
        self.assertEqual(self.manager.inflight_tasks("stopped"), [("agent-1", "local_agent", "")])
        self.assertTrue(handle.background_tasks_kept)
        self.assertFalse(handle.released)
        self.assertEqual([item["status"] for item in handle.background_task_receipts], ["running"])

        second = await self.manager.start_run("stopped", "Next", run_id="r2", options={}, configuration_key="same")
        self.assertEqual(len(self.factory.clients), 1)
        completed = {"type": "system", "subtype": "task_notification", "task_id": "agent-1", "status": "completed"}
        await client.emit(completed)
        self.assertEqual(await asyncio.wait_for(second.__anext__(), 5), completed)
        await client.emit({"type": "result", "result": "the agent finished"})
        self.assertEqual((await asyncio.wait_for(second.wait_result(), 5))["result"], "the agent finished")

    async def test_an_interrupt_that_arrives_after_the_models_result_ends_the_run_with_it(self) -> None:
        # Stop read the run as working, then its Result was handled first. The
        # CLI answers an interrupt of an idle model with no Result, so the run
        # stayed open until Stop's timeout evicted the process and its tasks.
        handle = await self.manager.start_run("crossed", "Work", run_id="r1", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "agent-1", "task_type": "local_agent"})
        await client.emit({"type": "result", "result": "launched"})
        for _ in range(200):
            if handle.awaiting_background_tasks:
                break
            await asyncio.sleep(0)
        self.assertTrue(await self.manager.interrupt("crossed", run_id="r1"))
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 1))["result"], "launched")
        self.assertNotIn(("interrupt",), client.calls)
        self.assertTrue(handle.background_tasks_kept)
        self.assertEqual(self.manager.inflight_task_count("crossed"), 1)

    async def test_a_result_that_crossed_the_interrupt_ends_the_run_instead_of_waiting_for_tasks(self) -> None:
        # The turn ended before the CLI read the interrupt, so its Result is not an aborted one.
        handle = await self.manager.start_run("crossed", "Work", run_id="r1", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "agent-1", "task_type": "local_agent"})
        self.assertEqual((await asyncio.wait_for(handle.__anext__(), 5))["subtype"], "task_started")
        self.assertTrue(await self.manager.interrupt("crossed", run_id="r1"))
        await client.emit({"type": "result", "result": "answered"})
        self.assertEqual((await asyncio.wait_for(handle.wait_result(), 1))["result"], "answered")
        self.assertFalse(client.disconnected)
        self.assertEqual(self.manager.inflight_task_count("crossed"), 1)

    async def test_stop_task_ends_one_tracked_task_while_no_run_is_open(self) -> None:
        _handle, client = await self.interrupted_run_with_live_agent()
        self.assertFalse(await self.manager.stop_task("stopped", "not-tracked"))
        self.assertFalse(await self.manager.stop_task("no-such-chat", "agent-1"))
        self.assertTrue(await self.manager.stop_task("stopped", "agent-1"))
        self.assertEqual([call for call in client.calls if call[0] == "stop_task"], [("stop_task", "agent-1")])
        # The CLI reports the end as a task frame; the ledger follows it.
        await client.emit({"type": "system", "subtype": "task_updated", "task_id": "agent-1", "patch": {"status": "killed"}})
        for _ in range(200):
            if not self.manager.inflight_task_count("stopped"):
                break
            await asyncio.sleep(0)
        self.assertFalse(await self.manager.stop_task("stopped", "agent-1"))
        self.assertEqual(len([call for call in client.calls if call[0] == "stop_task"]), 1)

    async def test_a_task_end_no_run_receives_is_reported_to_the_observer(self) -> None:
        seen: list[tuple[str, Any]] = []

        async def observer(chat_id: str, message: Any, wake_run_id: str | None) -> None:
            seen.append((chat_id, message))

        self.manager = ClaudeSDKSupervisorManager(
            client_factory=self.factory, max_clients=1, idle_ttl_seconds=None, unowned_task_observer=observer,
        )
        first = await self.manager.start_run("stopped", "Work", run_id="r1", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        for task_id in ("agent-1", "agent-2", "agent-3"):
            await client.emit({"type": "system", "subtype": "task_started", "task_id": task_id, "task_type": "local_agent"})
        self.assertTrue(await self.manager.interrupt("stopped", run_id="r1"))
        await client.emit({"type": "result", "is_error": True, "terminal_reason": "aborted_tools"})
        await asyncio.wait_for(collect(first), 5)
        self.assertEqual(seen, [])

        def ended(task_id: str) -> dict[str, Any]:
            return {"type": "system", "subtype": "task_notification", "task_id": task_id, "status": "completed"}

        # No run is open.
        await client.emit(ended("agent-1"))
        # A run is queried but not acknowledged: it takes no task frame yet.
        client.auto_ack = False
        second = await self.manager.start_run("stopped", "Next", run_id="r2", options={}, configuration_key="same")
        await client.emit(ended("agent-2"))
        await client.emit(replay_ack(second.correlation_id))
        # The acknowledged run receives this one itself.
        await client.emit(ended("agent-3"))
        self.assertEqual(await asyncio.wait_for(second.__anext__(), 5), ended("agent-3"))
        for _ in range(200):
            if len(seen) == 2:
                break
            await asyncio.sleep(0)
        self.assertEqual(seen, [("stopped", ended("agent-1")), ("stopped", ended("agent-2"))])
        await client.emit({"type": "result", "result": "done"})
        await asyncio.wait_for(collect(second), 5)

    async def test_unowned_wake_tracks_its_new_agent_before_the_next_user_turn(self) -> None:
        _handle, client = await self.interrupted_run_with_live_agent()
        await client.emit({"type": "system", "subtype": "task_notification", "task_id": "agent-1", "status": "completed"})
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "new-agent", "task_type": "local_agent",
                           "tool_use_id": "wake-tool", "description": "Finish the check"})
        for _ in range(100):
            if self.manager.inflight_tasks("stopped") == [("new-agent", "local_agent", "Finish the check")]:
                break
            await asyncio.sleep(0)
        self.assertEqual(self.manager.inflight_tasks("stopped"), [("new-agent", "local_agent", "Finish the check")])

    async def test_a_slow_task_end_observer_does_not_hold_up_the_chats_commands(self) -> None:
        # The observer reads and appends to the event log behind locks; awaited
        # inside the actor it blocked the chat's next start, interrupt and stop.
        entered, release = asyncio.Event(), asyncio.Event()

        async def observer(chat_id: str, message: Any, wake_run_id: str | None) -> None:
            entered.set()
            await release.wait()

        self.manager = ClaudeSDKSupervisorManager(
            client_factory=self.factory, max_clients=1, idle_ttl_seconds=None, unowned_task_observer=observer,
        )
        _first, client = await self.interrupted_run_with_live_agent()
        await client.emit({"type": "system", "subtype": "task_notification", "task_id": "agent-1", "status": "completed"})
        try:
            await asyncio.wait_for(entered.wait(), 5)
            second = await asyncio.wait_for(
                self.manager.start_run("stopped", "Next", run_id="r2", options={}, configuration_key="same"), 1,
            )
            await client.emit({"type": "result", "result": "done"})
            self.assertEqual((await asyncio.wait_for(second.wait_result(), 1))["result"], "done")
        finally:
            release.set()

    async def test_an_error_that_coincides_with_a_stop_still_retires_the_connection(self) -> None:
        # is_error without an abort reason: the turn failed by itself (an API
        # error) as Stop was sent. Its late task frames must not reach a new run.
        handle = await self.manager.start_run("failed", "Work", run_id="r1", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "agent-1", "task_type": "local_agent"})
        self.assertEqual((await asyncio.wait_for(handle.__anext__(), 5))["subtype"], "task_started")
        self.assertTrue(await self.manager.interrupt("failed", run_id="r1"))
        await client.emit({"type": "result", "subtype": "error_during_execution", "is_error": True, "result": "API Error: overloaded"})
        self.assertTrue((await asyncio.wait_for(handle.wait_result(), 5))["is_error"])
        for _ in range(200):
            if client.disconnected:
                break
            await asyncio.sleep(0)
        self.assertTrue(client.disconnected)
        self.assertFalse(handle.background_tasks_kept)
        self.assertEqual([item["status"] for item in handle.background_task_receipts], ["tracking_lost"])

    async def test_idle_ttl_and_overflow_skip_a_chat_with_live_tasks(self) -> None:
        client = await self.released_run_with_live_agent()
        await asyncio.sleep(0.05)
        self.assertEqual(await self.manager.evict_idle(), [])
        other = await self.manager.start_run("other", "Hi", run_id="o1", options={}, configuration_key="same")
        await self.factory.clients[-1].emit({"type": "result", "result": "ok"})
        await asyncio.wait_for(collect(other), 5)
        self.assertNotIn("live", await self.manager.evict_idle())
        self.assertTrue(self.manager.is_loaded("live"))
        await client.emit({"type": "system", "subtype": "task_notification", "task_id": "agent-1", "status": "completed"})
        for _ in range(200):
            if self.manager.inflight_task_count("live") == 0:
                break
            await asyncio.sleep(0)
        self.assertEqual(self.manager.inflight_task_count("live"), 0)
        await asyncio.sleep(0.05)
        self.assertIn("live", await self.manager.evict_idle())

    async def test_a_changed_configuration_reports_live_tasks_instead_of_replacing(self) -> None:
        client = await self.released_run_with_live_agent()
        with self.assertRaises(ClaudeSDKConfigurationConflict) as caught:
            await self.manager.start_run("live", "Again", run_id="r2", options={}, configuration_key="other-directory")
        self.assertIn("1 background task(s) are still running", str(caught.exception))
        self.assertTrue(self.manager.is_loaded("live"))
        self.assertEqual(self.manager.inflight_task_count("live"), 1)
        handle = await self.manager.start_run("live", "Again", run_id="r2", options={}, configuration_key="same")
        self.assertIs(self.factory.clients[-1], client)
        await client.emit({"type": "system", "subtype": "task_notification", "task_id": "agent-1", "status": "completed"})
        await client.emit({"type": "result", "result": "done"})
        await asyncio.wait_for(collect(handle), 5)
        self.assertEqual(self.manager.inflight_task_count("live"), 0)
        await self.manager.start_run("live", "New directory", run_id="r3", options={}, configuration_key="other-directory")
        self.assertIsNot(self.factory.clients[-1], client)

    async def test_a_changed_model_or_effort_switches_the_process_that_still_runs_tasks(self) -> None:
        client = await self.released_run_with_live_agent(options={"model": "opus", "effort": "high"})
        # A process runs on the model and effort it started with: nothing to switch.
        self.assertNotIn("switch_model_and_effort", [call[0] for call in client.calls])

        fable = {"model": "fable", "effort": "xhigh"}
        handle = await self.manager.start_run("live", "Again", run_id="r2", options=fable, configuration_key="same")
        self.assertIs(self.factory.clients[-1], client)
        self.assertEqual(self.manager.inflight_task_count("live"), 1)
        # The switch is requested before the prompt is delivered.
        self.assertEqual(
            [call for call in client.calls if call[0] in {"switch_model_and_effort", "query"}][-2:],
            [("switch_model_and_effort", "fable", "xhigh"), ("query", "Again", {})],
        )
        await client.emit({"type": "system", "subtype": "task_notification", "task_id": "agent-1", "status": "completed"})
        await client.emit({"type": "result", "result": "done"})
        await asyncio.wait_for(collect(handle), 5)

        # The process stays on them, and an unset model or effort is Claude's default.
        handle = await self.manager.start_run("live", "Same", run_id="r3", options=fable, configuration_key="same")
        await client.emit({"type": "result", "result": "done"})
        await asyncio.wait_for(collect(handle), 5)
        await self.manager.start_run("live", "Default", run_id="r4", options={}, configuration_key="same")
        self.assertEqual(
            [call[1:] for call in client.calls if call[0] == "switch_model_and_effort"],
            [("fable", "xhigh"), (None, None)],
        )

    async def test_a_run_whose_model_switch_fails_is_not_sent_while_tasks_run(self) -> None:
        client = await self.released_run_with_live_agent(options={"model": "opus"})
        client.switch_error = RuntimeError("apply_flag_settings failed")
        with self.assertRaisesRegex(
            ClaudeSDKConfigurationConflict,
            r"could not switch to the chat's model and effort \(apply_flag_settings failed\), "
            r"and replacing it would end the 1 background task\(s\) it still runs",
        ):
            await self.manager.start_run("live", "Again", run_id="r2", options={"model": "fable"}, configuration_key="same")
        self.assertEqual([call[1] for call in client.calls if call[0] == "query"], ["Work"])
        self.assertIs(self.factory.clients[-1], client)
        self.assertEqual(self.manager.inflight_task_count("live"), 1)

        # The CLI may have applied part of the failed request, so even a run on the model
        # the process started with requests the switch.
        client.switch_error = None
        await self.manager.start_run("live", "Again", run_id="r3", options={"model": "opus"}, configuration_key="same")
        self.assertEqual([call[1:] for call in client.calls if call[0] == "switch_model_and_effort"], [("fable", None), ("opus", None)])
        self.assertEqual([call[1] for call in client.calls if call[0] == "query"], ["Work", "Again"])

    async def test_a_process_without_tasks_that_cannot_switch_is_replaced(self) -> None:
        handle = await self.manager.start_run("idle", "Work", run_id="r1", options={"model": "opus"}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "result", "result": "done"})
        await asyncio.wait_for(collect(handle), 5)
        client.switch_error = RuntimeError("apply_flag_settings failed")

        fable = {"model": "fable"}
        await self.manager.start_run("idle", "Again", run_id="r2", options=fable, configuration_key="same")
        replacement = self.factory.clients[-1]
        self.assertIsNot(replacement, client)
        self.assertTrue(client.disconnected)
        # The new process starts on the run's model: there is nothing to switch.
        self.assertIs(replacement.options, fable)
        self.assertEqual([call[0] for call in replacement.calls if call[0] in {"switch_model_and_effort", "query"}], ["query"])

    async def test_the_real_clients_interrupt_asks_the_cli_to_leave_background_tasks_running(self) -> None:
        # Measured with CLI 2.1.332: a plain interrupt ends the turn's background
        # agents at once (task_updated status killed); with this field they go on.
        from claude_agent_sdk import ClaudeAgentOptions

        class Query:
            def __init__(self) -> None:
                self.requests: list[dict[str, Any]] = []
                self.reply = {"backgrounded": True}

            async def _send_control_request(self, request: dict[str, Any], timeout: float = 60.0) -> dict[str, Any]:
                self.requests.append(request)
                return self.reply if request["subtype"] == "background_tasks" else {}

        client = claude_sdk_client.default_claude_sdk_client_factory(ClaudeAgentOptions())
        client._query = Query()
        self.assertTrue(await client.background_agent("only-agent"))
        await client.interrupt()
        self.assertEqual(client._query.requests, [
            {"subtype": "background_tasks", "tool_use_id": "only-agent"},
            {"subtype": "interrupt", "spare_background_tasks": True},
        ])
        for reply in (None, False, [], {}):
            client._query.reply = reply
            self.assertFalse(await client.background_agent("only-agent"))

    async def test_double_stop_before_replay_ack_keeps_shared_cli_and_surviving_background_tasks(self) -> None:
        # Turn 1 Stop spares 1 live background agent on the shared Claude CLI.
        _first, client = await self.interrupted_run_with_live_agent()
        self.assertEqual(self.manager.inflight_task_count("stopped"), 1)
        self.assertFalse(client.disconnected)

        # Turn 2 starts on that shared CLI without auto-ACK, and Stop arrives BEFORE replay ACK.
        client.auto_ack = False
        second = await self.manager.start_run("stopped", "Turn 2", run_id="r2", options={}, configuration_key="same")
        self.assertIs(self.factory.clients[-1], client)
        self.assertFalse(second.acknowledged)
        self.assertTrue(await self.manager.interrupt("stopped", run_id="r2"))
        # Shared CLI stays connected and background agent survives (1 -> 1, NOT 1 -> 0).
        self.assertFalse(client.disconnected)
        self.assertEqual(self.manager.inflight_task_count("stopped"), 1)
        # Case A: CLI emits aborted Result directly before replay ACK.
        await client.emit({"type": "result", "is_error": True, "terminal_reason": "aborted_streaming"})
        await asyncio.wait_for(collect(second), 5)
        self.assertTrue(second.background_tasks_kept)
        self.assertFalse(client.disconnected)
        self.assertEqual(self.manager.inflight_task_count("stopped"), 1)

        # Case B: Turn 3 also stopped before replay ACK, then CLI emits replay ACK followed by aborted Result.
        third = await self.manager.start_run("stopped", "Turn 3", run_id="r3", options={}, configuration_key="same")
        self.assertIs(self.factory.clients[-1], client)
        self.assertFalse(third.acknowledged)
        self.assertTrue(await self.manager.interrupt("stopped", run_id="r3"))
        self.assertFalse(client.disconnected)
        self.assertEqual(self.manager.inflight_task_count("stopped"), 1)
        await client.emit(replay_ack(third.correlation_id))
        await client.emit({"type": "result", "is_error": True, "terminal_reason": "aborted_tools"})
        await asyncio.wait_for(collect(third), 5)
        self.assertTrue(third.background_tasks_kept)
        self.assertFalse(client.disconnected)
        self.assertEqual(self.manager.inflight_task_count("stopped"), 1)

        # Turn 4 reuses the same CLI and observes the surviving background agent finish.
        client.auto_ack = True
        fourth = await self.manager.start_run("stopped", "Turn 4", run_id="r4", options={}, configuration_key="same")
        self.assertIs(self.factory.clients[-1], client)
        await client.emit({"type": "system", "subtype": "task_notification", "task_id": "agent-1", "status": "completed"})
        await client.emit({"type": "result", "result": "done"})
        await asyncio.wait_for(collect(fourth), 5)
        self.assertEqual(self.manager.inflight_task_count("stopped"), 0)

        # Contrast: once no background tasks remain (0), pre-ACK Stop still fails & disconnects wedged turns.
        client.auto_ack = False
        fifth = await self.manager.start_run("stopped", "Turn 5", run_id="r5", options={}, configuration_key="same")
        self.assertFalse(fifth.acknowledged)
        self.assertTrue(await self.manager.interrupt("stopped", run_id="r5"))
        with self.assertRaises(ClaudeSDKQueryError):
            await asyncio.wait_for(collect(fifth), 5)
        self.assertTrue(client.disconnected)

    async def test_pre_ack_unowned_wake_turn_result_does_not_prematurely_settle_stopped_turn(self) -> None:
        # Turn 1 Stop spares 2 live background agents on the shared Claude CLI.
        first = await self.manager.start_run("wake-stop", "Start two", run_id="r1", options={}, configuration_key="same")
        client = self.factory.clients[-1]
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "agent-1", "task_type": "local_agent"})
        self.assertEqual((await asyncio.wait_for(first.__anext__(), 5))["subtype"], "task_started")
        await client.emit({"type": "system", "subtype": "task_started", "task_id": "agent-2", "task_type": "local_agent"})
        self.assertEqual((await asyncio.wait_for(first.__anext__(), 5))["subtype"], "task_started")
        self.assertEqual(self.manager.inflight_task_count("wake-stop"), 2)
        self.assertTrue(await self.manager.interrupt("wake-stop", run_id="r1"))
        await client.emit({"type": "result", "subtype": "error_during_execution", "is_error": True, "terminal_reason": "aborted_streaming"})
        await asyncio.wait_for(collect(first), 5)
        self.assertEqual(self.manager.inflight_task_count("wake-stop"), 2)
        self.assertFalse(client.disconnected)

        # Turn 2 starts before replay ACK; agent-1 finishes and opens an unowned wake turn while agent-2 stays live.
        client.auto_ack = False
        second = await self.manager.start_run("wake-stop", "Turn 2", run_id="r2", options={}, configuration_key="same")
        self.assertFalse(second.acknowledged)
        await client.emit({"type": "system", "subtype": "task_notification", "task_id": "agent-1", "status": "completed"})
        for _ in range(50):
            if self.manager.inflight_task_count("wake-stop") == 1:
                break
            await asyncio.sleep(0.01)
        self.assertEqual(self.manager.inflight_task_count("wake-stop"), 1)

        # User clicks Stop before Turn 2's replay ACK; the interrupt aborts the unowned wake turn first.
        interrupt_count = lambda: sum(1 for c in client.calls if c == ("interrupt",))
        interrupts_before = interrupt_count()
        self.assertTrue(await self.manager.interrupt("wake-stop", run_id="r2"))
        self.assertEqual(interrupt_count(), interrupts_before + 1)
        await client.emit({"type": "result", "subtype": "error_during_execution", "is_error": True, "terminal_reason": "aborted_streaming"})
        # Turn 2 must NOT settle from the unowned wake turn's aborted Result.
        await asyncio.sleep(0.05)
        self.assertFalse(second.done)
        self.assertFalse(client.disconnected)
        self.assertEqual(self.manager.inflight_task_count("wake-stop"), 1)

        # Once Turn 2's own replay ACK arrives, the supervisor re-interrupts Turn 2 and settles on Turn 2's Result.
        await client.emit(replay_ack(second.correlation_id))
        await asyncio.sleep(0.05)
        self.assertTrue(second.acknowledged)
        self.assertEqual(interrupt_count(), interrupts_before + 2)
        await client.emit({"type": "result", "subtype": "error_during_execution", "is_error": True, "terminal_reason": "aborted_streaming"})
        await asyncio.wait_for(collect(second), 5)
        self.assertTrue(second.background_tasks_kept)
        self.assertFalse(client.disconnected)
        self.assertEqual(self.manager.inflight_task_count("wake-stop"), 1)


if __name__ == "__main__":
    unittest.main()
