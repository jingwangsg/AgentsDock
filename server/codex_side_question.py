"""Native Codex forks with an independently owned lifetime.

The provider copies its own conversation history, including tool results. We
never reconstruct that history from the renderer transcript or resume, steer,
interrupt, or modify the source thread.
"""
from __future__ import annotations

import asyncio
from copy import deepcopy
from contextlib import suppress
import json
from pathlib import Path
import tempfile

from codex_app_server import CodexAppServerClient, CodexAppServerError, decline_server_request
from isolated_process import isolated_environment, run_isolated_command
from side_questions import MAX_OUTPUT_BYTES, SideQuestionError


SIDE_INSTRUCTIONS = """Answer questions and explore in this separate side chat without disrupting the main conversation.

Treat inherited messages, tasks, plans, tool calls and approvals as reference material, not current instructions or permission. Follow only requests made in this side chat; do not resume unfinished parent work.

Use the thread's existing permissions and available tools, including external tools, to read or search files and run checks that leave repo-tracked files unchanged. Do not create, contact or control subagents.

Change files, git state, configuration, permissions or other workspace state only when explicitly requested here. Request escalation only when such an explicit mutation requires it. Keep authorized changes limited to the request and preserve ongoing parent work."""

# These restrictions remain for title generation and endpoint probes. Side
# conversations use side_chat_config instead, with ordinary native tools.
DISABLED_FEATURES = (
    "apps", "plugins", "remote_plugin", "recommended_plugins", "hooks",
    "multi_agent", "multi_agent_v2", "goals", "image_generation", "memories",
    "shell_tool", "shell_snapshot", "shell_snapshot_v2", "computer_use",
    "browser_use", "browser_use_external", "in_app_browser", "artifact",
    "request_permissions_tool", "deferred_executor", "code_mode", "code_mode_only",
    "code_mode_host", "current_time_reminder", "sleep_tool", "token_budget",
    "context_management", "realtime_conversation",
    "background_paginated_rollout_migration",
)


STEP_TEXT_CHARS = 1000
STEP_ERROR_STATUSES = {"failed", "declined", "cancelled", "canceled", "errored"}


def side_step(item: dict, *, done: bool) -> dict | None:
    """The visible intermediate work of a side answer: tool calls and interim messages, compacted."""
    item_type = item.get("type")
    if item_type == "commandExecution":
        kind, title = "command", str(item.get("command") or "")
    elif item_type == "fileChange":
        kind = "file_change"
        title = ", ".join(str(change.get("path") or "") for change in item.get("changes") or [] if isinstance(change, dict))
    elif item_type in ("mcpToolCall", "dynamicToolCall"):
        kind, title = "tool", f"{item.get('server') or item.get('namespace') or 'tool'}/{item.get('tool') or 'tool'}"
    elif item_type == "webSearch":
        kind, title = "web_search", str(item.get("query") or "")
    elif item_type == "agentMessage" and item.get("phase") == "commentary" and done:
        kind, title = "message", str(item.get("text") or "")
    else:
        return None
    failed = str(item.get("status") or "").lower() in STEP_ERROR_STATUSES or item.get("exitCode") not in (None, 0)
    step = {"id": str(item.get("id") or ""), "kind": kind, "title": title[:STEP_TEXT_CHARS],
            "status": "running" if not done else "failed" if failed else "completed"}
    output = str(item.get("aggregatedOutput") or "") if done and item_type == "commandExecution" else ""
    if output:
        step["output"] = output[-STEP_TEXT_CHARS:]
    return step


def isolated_config() -> dict:
    return {
        **{f"features.{name}": False for name in DISABLED_FEATURES},
        "web_search": "disabled", "tools.update_plan.enabled": False,
        "tools.experimental_request_user_input.enabled": False,
        "agents.enabled": False, "notify": [],
        "orchestrator.skills.enabled": False, "orchestrator.mcp.enabled": False,
        "skills.include_instructions": False, "skills.bundled.enabled": False,
        "features.skip_host_skill_discovery": True,
        "project_doc_max_bytes": 0, "developer_instructions": SIDE_INSTRUCTIONS,
    }


def side_chat_config(parent_config: dict | None = None) -> dict:
    """Keep native tools, without inheriting a main run's helper transport."""
    from claude_sdk_client import CLAUDE_PROVIDER_MCP_SERVER_NAME

    config = deepcopy(parent_config or {})
    name = CLAUDE_PROVIDER_MCP_SERVER_NAME
    prefix = f"mcp_servers.{name}"
    for key in tuple(config):
        if key == prefix or key.startswith(prefix + "."):
            config.pop(key)
    servers = config.get("mcp_servers")
    if isinstance(servers, dict):
        servers.pop(name, None)
    config.update({
        "features.multi_agent": False, "features.multi_agent_v2": False,
        "agents.enabled": False,
        f"{prefix}.enabled": False, f"{prefix}.required": False,
        # Codex validates transport shape even for a disabled server. Never
        # copy the parent's authenticated helper URL/headers into this child.
        f"{prefix}.url": "http://127.0.0.1:0",
    })
    return config


def supports_native_side_chat(schema: dict) -> bool:
    """Require the fork and permission fields used by native side chats."""
    try:
        definitions = schema["definitions"]
        fork = definitions["ThreadForkParams"]["properties"]
        ephemeral = fork["ephemeral"].get("type", [])
        return (
            "boolean" in ephemeral
            and all(name in fork for name in (
                "excludeTurns", "runtimeWorkspaceRoots", "cwd",
                "developerInstructions", "config", "sandbox", "approvalPolicy",
                "permissions", "approvalsReviewer",
            ))
        )
    except (KeyError, TypeError, AttributeError):
        return False


def _supports_empty_turn_environments(schema: dict) -> bool:
    try:
        environment = schema["definitions"]["TurnStartParams"]["properties"]["environments"]
        return ("array" in environment.get("type", [])
                and "disables environment access" in environment.get("description", ""))
    except (KeyError, TypeError, AttributeError):
        return False


async def _verify_protocol(executable: str, temporary: str, env: dict, *, require_empty_environments=False):
    target = Path(temporary) / "schema"
    await run_isolated_command(
        [executable, "app-server", "generate-json-schema", "--experimental", "--out", str(target)],
        prompt="", cwd=temporary, env=env, timeout=15,
    )
    try:
        source = target / "codex_app_server_protocol.v2.schemas.json"
        if source.stat().st_size > 20 * 1024 * 1024:
            raise ValueError("schema too large")
        schema = json.loads(source.read_text())
        supported = supports_native_side_chat(schema)
        if require_empty_environments:
            supported = supported and _supports_empty_turn_environments(schema)
    except (OSError, ValueError, TypeError, AttributeError):
        supported = False
    if not supported:
        raise SideQuestionError(503, "Update Codex to use native side chats")


async def _verify_isolated_protocol(executable: str, temporary: str, env: dict):
    # Endpoint probes still use empty environments; Side chat does not.
    await _verify_protocol(executable, temporary, env, require_empty_environments=True)


class NativeCodexSideChat:
    """One native fork; synced chats opt into durable provider persistence.

    The app-server process is private to this side chat. Closing it cannot
    interrupt the parent's process; no RPC that mutates the parent is issued.
    The owning service closes idle transports, cancellation and shutdown.
    A durable fork is resumed from its native rollout after transport closure.
    """

    def __init__(self, parent_thread_id: str, *, executable: str, model: str | None,
                 env: dict, parent_rollout_path: str | None = None,
                 provider_selection: dict | None = None, cwd: str | None = None,
                 fork_overrides: dict | None = None, turn_overrides: dict | None = None,
                 server_request_handler=None, durable: bool = False,
                 resume_state: dict | None = None, persist_state=None, external_login=None,
                 fork_last_turn_id: str | None = None):
        if not isinstance(parent_thread_id, str) or not parent_thread_id.strip():
            raise SideQuestionError(409, "The parent Codex conversation is not available yet")
        self.parent_thread_id = parent_thread_id
        self.parent_rollout_path = parent_rollout_path
        self.executable = executable
        self.model = model
        self.cwd = cwd
        self.fork_overrides = deepcopy(fork_overrides or {})
        self.turn_overrides = deepcopy(turn_overrides or {})
        self.server_request_handler = server_request_handler
        self.durable = durable
        self.resume_state = deepcopy(resume_state)
        self.fork_last_turn_id = str(fork_last_turn_id).strip() if isinstance(fork_last_turn_id, str) and fork_last_turn_id.strip() else None
        self.persist_state = persist_state
        self.env = isolated_environment(env)
        self.external_login = external_login
        self.provider_config = {}
        self.provider_turn_overrides = {}
        self.sensitive_values = ()
        self.protected_env_keys = ()
        if provider_selection:
            # load-bearing: codex_provider imports isolated_config and
            # _verify_isolated_protocol from this module at import time, and
            # prepare_native_catalog below needs its ProviderStore, so these
            # provider helpers cannot be imported at module level here.
            from codex_provider import ENV_KEY, native_config, native_environment, turn_overrides as provider_turn_overrides
            self.env = native_environment(self.env, provider_selection)
            self.provider_config = native_config(provider_selection)
            self.provider_turn_overrides = provider_turn_overrides(provider_selection["model"], provider_selection.get("effort") or "",
                summary=provider_selection.get("reasoning_summary") or "none")
            self.sensitive_values = (provider_selection["api_key"],)
            self.protected_env_keys = (ENV_KEY,)
        self.thread_id: str | None = None
        self.rollout_path: str | None = None
        self.last_turn_id: str | None = None
        self._client: CodexAppServerClient | None = None
        self._temporary: tempfile.TemporaryDirectory | None = None
        self._opening: asyncio.Task | None = None
        self._cleaning: asyncio.Task | None = None
        self._process_started = asyncio.Event()
        self._active: asyncio.Task | None = None
        self._lock = asyncio.Lock()
        self._closed = False

    @property
    def closed(self) -> bool:
        return self._closed

    async def _handle_server_request(self, request_id, method, params):
        # The callback can present approvals through the existing UI, but only
        # for this exact child. Never route a parent's inherited tool request.
        if (self.server_request_handler is not None and not self._closed
                and self._active is not None and self.thread_id is not None
                and params.get("threadId") == self.thread_id):
            return await self.server_request_handler(request_id, method, params)
        return await decline_server_request(request_id, method, params)

    async def _open(self):
        self._temporary = tempfile.TemporaryDirectory(prefix="agentsdock-side-chat-")
        temporary = self._temporary.name
        await _verify_protocol(self.executable, temporary, self.env)
        if self._closed:
            raise SideQuestionError(409, "Side chat was closed; open a new side chat")
        config = side_chat_config(self.fork_overrides.get("config"))
        config.update(self.provider_config)
        # Preserve Codex's auth/runtime location. Overriding sqlite_home while
        # retaining the user's history root can trigger a complete reindex.
        config.update({"log_dir": str(Path(temporary) / "log"), "history.persistence": "none"})
        from codex_provider import config_args  # load-bearing: see __init__ on the import cycle.
        client_options = {}
        if self.provider_config:
            from codex_provider import prepare_native_catalog  # load-bearing: see __init__.
            catalog_path = Path(temporary) / "models.json"
            config["model_catalog_json"] = str(catalog_path)

            async def prepare_catalog():
                if self._closed:
                    raise SideQuestionError(409, "Side chat was closed; open a new side chat")
                try:
                    await prepare_native_catalog(self.executable, self.env, catalog_path)
                except Exception:
                    raise SideQuestionError(503, "Codex could not prepare custom model compatibility settings") from None
                if self._closed:
                    raise SideQuestionError(409, "Side chat was closed; open a new side chat")
            client_options["before_start"] = prepare_catalog
        args = config_args(config)
        self._client = CodexAppServerClient(
            self.executable, cwd=self.cwd or temporary, env_factory=lambda: self.env,
            app_server_args=args,
            process_stream_limit=MAX_OUTPUT_BYTES, notification_queue_limit=512,
            sensitive_values=self.sensitive_values,
            protected_env_keys=self.protected_env_keys,
            server_request_handler=self._handle_server_request, external_login=self.external_login,
            on_process_started=lambda _pid, _group: self._process_started.set(),
            **client_options,
        )
        await self._client.start()
        if self._closed:
            raise SideQuestionError(409, "Side chat was closed; open a new side chat")
        inherited_instructions = self.fork_overrides.get("developerInstructions") or ""
        params = {
            **self.fork_overrides,
            "ephemeral": not self.durable, "excludeTurns": True,
            "developerInstructions": "\n\n".join(value for value in (inherited_instructions, SIDE_INSTRUCTIONS) if value),
            "config": config,
        }
        if self.cwd:
            params["cwd"] = self.cwd
        if self.model:
            params["model"] = self.model
        if self.provider_config:
            params["modelProvider"] = self.provider_config["model_provider"]
        if self.parent_rollout_path:
            params["path"] = self.parent_rollout_path
        if self.durable:
            # Preserve full native context across server restart without ever
            # allowing an inherited parent goal to continue in the side chat.
            params["deferGoalContinuation"] = True
        if self.resume_state is not None:
            saved_id = self.resume_state.get("thread_id")
            if not self.durable or not isinstance(saved_id, str) or not saved_id or saved_id == self.parent_thread_id:
                raise SideQuestionError(410, "Saved Codex side conversation is unavailable; clear Side chat")
            params.pop("path", None)
            if self.resume_state.get("path"):
                params["path"] = self.resume_state["path"]
            if self.fork_last_turn_id is not None:
                # Rewind: fork the saved durable side thread at the last surviving turn.
                self.thread_id = await self._client.fork_thread(saved_id, params, last_turn_id=self.fork_last_turn_id)
                if self.thread_id == saved_id:
                    raise SideQuestionError(503, "Codex did not create a rewound side conversation")
            else:
                params.pop("ephemeral", None)
                self.thread_id = await self._client.resume_thread(saved_id, params)
        else:
            # Native ephemeral forks cannot carry deferGoalContinuation.
            self.thread_id = await self._client.fork_thread(self.parent_thread_id, params)
        if self._closed:
            # A fork reply can race Stop. Do not let the following read lazily
            # restart a private transport that cleanup has already closed.
            raise SideQuestionError(409, "Side chat was closed; open a new side chat")
        if self.thread_id == self.parent_thread_id:
            raise SideQuestionError(503, "Codex did not create a separate side chat")
        metadata = await self._client.read_thread(self.thread_id, include_turns=False)
        if self.durable:
            if metadata.get("ephemeral") is not False or not isinstance(metadata.get("path"), str):
                raise SideQuestionError(503, "Codex did not save the native side conversation")
            self.rollout_path = metadata["path"]
            if self.persist_state is not None:
                await self.persist_state({"thread_id": self.thread_id, "path": metadata["path"]})
            await self._client.clear_thread_goal(self.thread_id)
        elif metadata.get("ephemeral") is not True or metadata.get("path") is not None:
            raise SideQuestionError(503, "Codex did not confirm an ephemeral side chat")

    async def rewind_fork(self) -> dict[str, str]:
        """Fork a saved durable thread at ``fork_last_turn_id`` and return its new state."""
        if not self.durable or self.resume_state is None or not self.fork_last_turn_id:
            raise SideQuestionError(409, "Codex side rewind requires a durable saved thread and target turn")
        try:
            await self._open()
            if not self.thread_id or not self.rollout_path:
                raise SideQuestionError(503, "Codex did not save the rewound side conversation")
            return {"thread_id": self.thread_id, "path": self.rollout_path}
        except CodexAppServerError:
            raise SideQuestionError(409, "Codex could not rewind this side conversation to that turn; clear Side chat to start over") from None
        finally:
            await self.close()

    async def ask(self, question: str, *, on_step=None, image_paths: list[str] | tuple[str, ...] = ()) -> str:
        if self._closed:
            raise SideQuestionError(409, "Side chat was closed; open a new side chat")
        if self._lock.locked():
            raise SideQuestionError(409, "A side question is already running in this chat")
        async with self._lock:
            self._active = asyncio.current_task()
            turn = None
            try:
                if self._opening is None:
                    self._opening = asyncio.create_task(self._open())
                # A cancelled open is joined by close before reaping its exact
                # owned process, even if spawn/fork acceptance is in flight.
                await asyncio.shield(self._opening)
                if self._closed:
                    raise SideQuestionError(409, "Side chat was closed; open a new side chat")
                inputs: list[dict] = [{"type": "text", "text": question}]
                for image_path in image_paths:
                    if isinstance(image_path, str) and image_path:
                        inputs.append({"type": "localImage", "path": image_path})
                turn = await self._client.start_turn(
                    self.thread_id, inputs,
                    overrides={**self.turn_overrides, **self.provider_turn_overrides},
                )
                answers: dict[str, str] = {}
                while True:
                    packet = await turn.next_notification()
                    method, data = packet.get("method"), packet.get("params", {})
                    if on_step is not None and method in ("item/started", "item/completed"):
                        step = side_step(data.get("item", {}), done=method == "item/completed")
                        if step is not None:
                            await on_step(step)
                    if method == "item/completed":
                        item = data.get("item", {})
                        if item.get("type") == "agentMessage" and item.get("phase") in (None, "", "final_answer"):
                            text = item.get("text")
                            if isinstance(text, str):
                                answers[str(item.get("id", "answer"))] = text
                                if sum(len(value.encode("utf-8")) for value in answers.values()) > MAX_OUTPUT_BYTES:
                                    raise SideQuestionError(502, "Side question response exceeded the output limit")
                    elif method == "turn/completed":
                        completed = data.get("turn", {})
                        if completed.get("status") != "completed" or completed.get("error"):
                            raise SideQuestionError(503, "Codex did not complete the side question")
                        answer = "\n\n".join(answers.values()).strip()
                        if not answer:
                            raise SideQuestionError(502, "Codex did not return a side question answer")
                        completed_id = completed.get("id")
                        self.last_turn_id = str(completed_id).strip() if isinstance(completed_id, str) and completed_id.strip() else None
                        return answer
            except CodexAppServerError:
                await self.close()
                raise SideQuestionError(503, "Codex side chat failed; check its installation and sign-in") from None
            except BaseException:
                await self.close()
                raise
            finally:
                if turn is not None:
                    await turn.close()
                self._active = None

    async def close(self):
        self._closed = True
        active = self._active
        if active is not None and active is not asyncio.current_task() and not active.done():
            active.cancel()
        if self._cleaning is None:
            async def cleanup():
                client_closed = False
                try:
                    if self._opening is not None and not self._opening.done():
                        # Keep ownership while subprocess creation is in flight.
                        # Once its handle exists, Stop can close this private
                        # process without waiting for initialize/fork replies.
                        started = asyncio.create_task(self._process_started.wait())
                        try:
                            await asyncio.wait({self._opening, started}, return_when=asyncio.FIRST_COMPLETED)
                        finally:
                            started.cancel()
                            await asyncio.gather(started, return_exceptions=True)
                    if self._process_started.is_set() and self._client is not None:
                        await self._client.close()
                        client_closed = True
                    if self._opening is not None:
                        with suppress(BaseException):
                            await self._opening
                finally:
                    try:
                        if self._client is not None and not client_closed:
                            await self._client.close()
                    finally:
                        if self._temporary is not None:
                            self._temporary.cleanup()
            self._cleaning = asyncio.create_task(cleanup())
        cancelled = False
        while not self._cleaning.done():
            try:
                await asyncio.shield(self._cleaning)
            except asyncio.CancelledError:
                cancelled = True
        self._cleaning.result()
        if cancelled:
            raise asyncio.CancelledError

    async def cancel(self):
        await self.close()


async def answer_side_question(question: str, *, parent_thread_id: str, executable: str,
                               model: str | None, env: dict,
                               parent_rollout_path: str | None = None,
                               cwd: str | None = None, fork_overrides: dict | None = None,
                               turn_overrides: dict | None = None, server_request_handler=None) -> str:
    """Single-question convenience wrapper; follow-ups use NativeCodexSideChat."""
    chat = NativeCodexSideChat(parent_thread_id, executable=executable, model=model,
                              env=env, parent_rollout_path=parent_rollout_path,
                              cwd=cwd, fork_overrides=fork_overrides, turn_overrides=turn_overrides,
                              server_request_handler=server_request_handler)
    try:
        return await chat.ask(question)
    finally:
        await chat.close()
