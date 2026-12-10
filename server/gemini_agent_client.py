"""The Antigravity CLI (`agy`) that runs AgentsServer's Gemini chats, driven over the Agent Client Protocol.

Each turn starts `agy acp`, signs it in with the loopback gateway's per-run token as a Gemini API key (ACP
`authenticate` with `gemini-api-key`, which leaves the user's own agy settings and sign-in alone) and sends
the prompt. Model requests reach only that gateway (gemini_gateway.py); --disable-telemetry keeps the CLI's
usage reports from going to Google as well.
"""
import asyncio
from contextlib import suppress
from datetime import datetime, timezone
import json
import logging
import os
from pathlib import Path
import re
import sqlite3
import subprocess

from gemini_gateway import GatewayError, HUB_MODEL_PREFIX
import gemini_history
from gemini_history import session_id

DEFAULT_MODEL = "gemini-4-neon"
DEFAULT_EFFORT = "xhigh"
DEFAULT_PERMISSION_MODE = "full_access"
# AgentsDock's permission modes and the Antigravity session mode each runs in. Full access adds the CLI's own
# --dangerously-skip-permissions, which approves every tool without asking.
PERMISSIONS = {"default": "default", "accept_edits": "accept-edits", "plan": "plan", "full_access": "default"}
MCP_SERVER_NAME = "agentsdock_internal_provider_9f3a2c71"
PROTOCOL_VERSION = 1
logger = logging.getLogger("agents-server")


class GeminiConfigurationError(ValueError):
    """A configuration error with a public, credential-free description."""


class AcpError(RuntimeError):
    """An ACP request the CLI answered with an error, or a connection that closed first."""


def model_family(model):
    # Chats of the earlier Gemini CLI integration stored the Hub's ids, such as gcp/google/gemini-3.1-pro-preview.
    model = str(model or "")
    return model.removeprefix(HUB_MODEL_PREFIX).removesuffix("-preview") if model.startswith(HUB_MODEL_PREFIX) else model


def parse_models(text):
    """`agy models` lines ("gemini-4-argon-high\tGemini 4 Argon (High)") as {family: (name, [(level, label)])}."""
    families = {}
    for line in text.splitlines():
        slug, _, name = line.partition("\t")
        match = re.fullmatch(r"(.+) \(([^()]+)\)", name.strip())
        if not match or not slug.endswith("-" + match[2].lower()):
            continue
        family = slug[:-len(match[2]) - 1]
        families.setdefault(family, (match[1], []))[1].append((match[2].lower(), match[2]))
    return families


def environment(env, access):
    return {**env, "GEMINI_API_KEY": access["accessToken"], "GOOGLE_GEMINI_BASE_URL": f"http://127.0.0.1:{access['port']}"}


def supports_isolated_app_data(help_text):
    return "--gemini-dir" in help_text and "--app-data-dir" in help_text


def command(executable, permission, *, gemini_dir=None, app_data_dir=None):
    if permission not in PERMISSIONS:
        raise ValueError("Invalid Gemini permission mode.")
    args = [executable, "acp", "--disable-telemetry",
            *(["--dangerously-skip-permissions"] if permission == "full_access" else [])]
    if gemini_dir is not None and app_data_dir is not None:
        args.extend(["--gemini-dir", str(gemini_dir), "--app-data-dir", str(app_data_dir)])
    return args


class AcpConnection:
    """JSON-RPC 2.0 over the CLI's stdio: this side's requests, and the CLI's notifications and requests in order."""

    def __init__(self, proc, *, on_update=None, on_request=None, supports_elicitation=False):
        self.proc = proc
        self.on_update = on_update
        self.on_request = on_request
        self.supports_elicitation = bool(supports_elicitation)
        self.pending = {}
        self.request_tasks = set()
        self.next_id = 0
        self.reader = asyncio.ensure_future(self.read())

    async def _dispatch_request(self, req_id, method, params):
        try:
            reply = (await self.on_request(method, params)
                     if self.on_request else {"error": {"code": -32601, "message": "Method not found"}})
            await self.send({"jsonrpc": "2.0", "id": req_id, **reply})
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            logger.warning("gemini request handler failed method=%s error_type=%s", method, type(exc).__name__)
            with suppress(Exception):
                await self.send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32603, "message": "Internal error"}})

    async def read(self):
        error = AcpError("Antigravity CLI closed its connection.")
        try:
            while line := await self.proc.stdout.readline():
                message = json.loads(line)
                if "method" not in message:
                    future = self.pending.pop(message.get("id"), None)
                    if future is not None and not future.done():
                        future.set_result(message)
                elif "id" in message:
                    task = asyncio.create_task(
                        self._dispatch_request(message["id"], message["method"], message.get("params") or {})
                    )
                    self.request_tasks.add(task)
                    task.add_done_callback(self.request_tasks.discard)
                elif message["method"] == "session/update" and self.on_update:
                    await self.on_update(message.get("params") or {})
        except (ValueError, OSError) as exc:
            # Fails the pending request, which the turn reports; the CLI is then stopped with the turn.
            error = AcpError("Antigravity CLI sent an invalid message." if isinstance(exc, ValueError) else str(exc))
        except Exception as exc:
            # The type only: a failed record of an update can carry the conversation's text.
            logger.warning("gemini update could not be recorded error_type=%s", type(exc).__name__)
            error = AcpError("AgentsServer could not record the Antigravity CLI's output.")
        finally:
            for task in list(self.request_tasks):
                task.cancel()
            self.request_tasks.clear()
            for future in self.pending.values():
                if not future.done():
                    future.set_exception(error)
            self.pending.clear()

    async def send(self, message):
        self.proc.stdin.write(json.dumps(message).encode() + b"\n")
        await self.proc.stdin.drain()

    async def start_request(self, method, params):
        if self.reader.done():
            raise AcpError("Antigravity CLI closed its connection.")
        self.next_id += 1
        req_id = self.next_id
        future = asyncio.get_running_loop().create_future()
        self.pending[req_id] = future
        try:
            await self.send({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
        except Exception:
            self.pending.pop(req_id, None)
            raise
        return future

    async def await_reply(self, future):
        reply = await future
        if "error" in reply:
            raise AcpError(str((reply["error"] or {}).get("message") or "Antigravity CLI rejected the request."))
        return reply.get("result") or {}

    async def request(self, method, params):
        return await self.await_reply(await self.start_request(method, params))

    async def notify(self, method, params):
        await self.send({"jsonrpc": "2.0", "method": method, "params": params})

    async def start(self):
        """Initialize, then sign in with the gateway token in GEMINI_API_KEY."""
        caps = {"fs": {"readTextFile": False, "writeTextFile": False}, "terminal": False}
        if self.supports_elicitation:
            caps["elicitation"] = {"form": {}}
        await self.request("initialize", {
            "protocolVersion": PROTOCOL_VERSION, "clientInfo": {"name": "AgentsServer", "version": "1"},
            "clientCapabilities": caps,
        })
        await self.request("authenticate", {"methodId": "gemini-api-key"})

    async def open(self, conversation, *, cwd, model, effort, permission, mcp_servers=(), directories=()):
        """Resume ``conversation``, or start one when it is None, and set its model, thinking level and mode.

        Returns the conversation's id.
        """
        params = {"cwd": cwd, "mcpServers": list(mcp_servers), "additionalDirectories": list(directories)}
        if conversation:
            await self.request("session/resume", {"sessionId": conversation, **params})
        else:
            conversation = session_id((await self.request("session/new", params)).get("sessionId"))
            if not conversation:
                raise AcpError("Antigravity CLI returned an invalid conversation id.")
        await self.request("session/set_config_option", {"sessionId": conversation, "configId": "model", "value": model})
        if effort:
            await self.request("session/set_config_option",
                               {"sessionId": conversation, "configId": "thought_level", "value": effort})
        await self.request("session/set_mode", {"sessionId": conversation, "modeId": PERMISSIONS[permission]})
        return conversation

    async def close(self, terminate):
        """Close stdin, on which the CLI saves the conversation and exits; ``terminate`` it when it does not."""
        with suppress(Exception):
            self.proc.stdin.close()
            await asyncio.wait_for(self.proc.wait(), 10)
        if self.proc.returncode is None:
            await terminate(self.proc)
        await asyncio.gather(self.reader, return_exceptions=True)


# The CLI's /goal runs until its answer holds one of these, as its goal stop hook instructs the model. The terminal
# shows no marker; the answer shown here holds none either.
GOAL_MARKERS = {"<!-- GOAL_COMPLETE -->": "achieved", "<!-- GOAL_CANCELLED -->": "cleared"}


def strip_goal_markers(text):
    """The text without goal markers, and the goal status the markers in it set (None without one)."""
    status = None
    for marker, outcome in GOAL_MARKERS.items():
        if marker in text:
            status = outcome
            text = text.replace(marker, "")
    return text, status


class AcpTurn:
    """Project one prompt's session updates as AgentsServer events, in the order the CLI sent them."""

    def __init__(self, secrets=(), suppress_line=None):
        self.secrets = tuple(secret for secret in secrets if secret)
        self.suppress_line = suppress_line
        self.goal_status = None  # "achieved" or "cleared" once the answer holds a goal marker.
        self.calls = {}  # The tools that started and have not finished.
        self.seen = set()
        self.kinds = {}
        self.changed = set()  # The files the turn's edits touched, as ACP locates them whatever the tool's arguments.
        self.parts = []  # The text of each native text item.
        self.raw_text = ""  # All sanitized text chunks, including suppressed transient warning banners.
        self.text_block = None
        self.block = 0
        self.thought = None
        self.text_open = False
        self.suffix = {}
        self.size = 0
        self._at_line_start = True
        self._pending_ws = ""
        self._pending_warning = None
        self._emitted_in_block = False
        self._suppressed_in_block = False
        self._need_newline_after_suppress = False

    def redact(self, value):
        text = json.dumps(value, ensure_ascii=False)
        for secret in self.secrets:
            text = text.replace(secret, "[redacted]")
        return json.loads(text)

    def release(self, stream, delta="", *, end=False):
        """The stream's text that can be shown now, redacted and without goal markers.

        A delta can end inside a bearer or a marker. Just that suffix is held until the stream's next delta, so
        streamed and persisted text have identical redaction.
        """
        text = self.suffix.pop(stream, "") + delta
        held = self.secrets
        if stream == "text":
            # Only the answer ends a goal: a thought can name a marker while it plans. Removed before redaction, so a
            # marker cannot split a secret.
            text, status = strip_goal_markers(text)
            self.goal_status = status or self.goal_status
            held += tuple(GOAL_MARKERS)
        for secret in self.secrets:
            text = text.replace(secret, "[redacted]")
        if not end:
            tail = max((n for value in held for n in range(1, min(len(text) + 1, len(value)))
                        if text.endswith(value[:n])), default=0)
            if tail:
                self.suffix[stream], text = text[-tail:], text[:-tail]
        return text

    def _record_raw_text(self, text):
        if not text:
            return
        if self.raw_text and not self.raw_text.endswith("\n") and text.lstrip().startswith("⚠"):
            self.raw_text += "\n"
        self.raw_text += text

    def text_event(self, text):
        if self.text_block == self.block:
            self.parts[-1] += text
        else:
            self.parts.append(text)
            self.text_block = self.block
        return ("assistant_text", {"text": text, "delta": True, "item_id": f"gemini-text-{self.block}"})

    def _finish_warning_line(self, ws, line, had_newline, emit_chunks):
        self._record_raw_text(ws)
        self._record_raw_text(line)
        if self.suppress_line is not None and self.suppress_line(line):
            if had_newline:
                self._record_raw_text("\n")
            self._suppressed_in_block = True
            if had_newline or "\n" in ws:
                self._need_newline_after_suppress = True
            return
        if self._need_newline_after_suppress and self._emitted_in_block and "\n" not in ws:
            emit_chunks.append("\n")
        self._need_newline_after_suppress = False
        emit_chunks.append(ws)
        emit_chunks.append(line)
        self._emitted_in_block = True
        if had_newline:
            self._pending_ws += "\n"

    def _consume_text_for_emit(self, text, *, end=False):
        if self.suppress_line is None:
            if not text:
                return []
            self._record_raw_text(text)
            return [self.text_event(text)]
        emit_chunks = []
        rest = text
        while rest:
            if self._pending_warning is not None:
                nl = rest.find("\n")
                if nl >= 0:
                    line = self._pending_warning + rest[:nl]
                    self._pending_warning = None
                    ws = self._pending_ws
                    self._pending_ws = ""
                    self._finish_warning_line(ws, line, True, emit_chunks)
                    rest = rest[nl + 1:]
                    self._at_line_start = True
                else:
                    self._pending_warning += rest
                    rest = ""
                continue
            if self._at_line_start:
                idx = 0
                while idx < len(rest) and rest[idx] in (" ", "\t", "\r", "\n"):
                    idx += 1
                if idx == len(rest):
                    self._pending_ws += rest
                    rest = ""
                    continue
                self._pending_ws += rest[:idx]
                rest = rest[idx:]
                if rest[0] == "⚠":
                    self._pending_warning = ""
                    continue
                ws = self._pending_ws
                self._pending_ws = ""
                if self._need_newline_after_suppress and self._emitted_in_block and "\n" not in ws:
                    emit_chunks.append("\n")
                self._need_newline_after_suppress = False
                if ws:
                    self._record_raw_text(ws)
                    emit_chunks.append(ws)
                self._at_line_start = False
            nl = rest.find("\n")
            if nl >= 0:
                seg = rest[:nl]
                if seg:
                    self._record_raw_text(seg)
                    emit_chunks.append(seg)
                    self._emitted_in_block = True
                self._pending_ws += "\n"
                self._at_line_start = True
                rest = rest[nl + 1:]
            else:
                self._record_raw_text(rest)
                emit_chunks.append(rest)
                self._emitted_in_block = True
                rest = ""
        if end:
            if self._pending_warning is not None:
                line = self._pending_warning
                self._pending_warning = None
                ws = self._pending_ws
                self._pending_ws = ""
                self._finish_warning_line(ws, line, False, emit_chunks)
            elif self._pending_ws:
                ws = self._pending_ws
                self._pending_ws = ""
                self._record_raw_text(ws)
                if self._emitted_in_block or not self._suppressed_in_block:
                    emit_chunks.append(ws)
        emitted = "".join(emit_chunks)
        return [self.text_event(emitted)] if emitted else []

    def flush(self):
        """End the open text or thought: what it held back, then the thought itself."""
        events = []
        rest = self.release("text", end=True)
        if rest or self._pending_warning is not None or self._pending_ws:
            events.extend(self._consume_text_for_emit(rest, end=True))
        self.text_open = False
        self._at_line_start = True
        self._emitted_in_block = False
        self._suppressed_in_block = False
        self._need_newline_after_suppress = False
        if self.thought is not None:
            if rest := self.release("thought", end=True):
                events.append(("reasoning_delta", {"item_id": self.thought, "delta": rest}))
            events.append(("reasoning_done", {"item_id": self.thought}))
            self.thought = None
        return events

    def update(self, update):
        kind = update.get("sessionUpdate")
        if kind in ("agent_message_chunk", "agent_thought_chunk"):
            content = update.get("content") or {}
            text = content.get("text") if content.get("type") == "text" else None
            if not isinstance(text, str) or not text:
                return []
            self.size += len(text)
            if self.size > 4_000_000:
                raise ValueError("Antigravity response exceeds the output limit.")
            if kind == "agent_thought_chunk":
                events = [] if self.thought is not None else self.flush()
                if self.thought is None:
                    self.block += 1
                    self.thought = f"gemini-thought-{self.block}"
                delta = self.release("thought", text)
                return events + ([("reasoning_delta", {"item_id": self.thought, "delta": delta})] if delta else [])
            events = [] if self.text_open else self.flush()
            if not self.text_open:
                self.block += 1
                self.text_open = True
            delta = self.release("text", text)
            return events + (self._consume_text_for_emit(delta) if delta else [])
        if kind not in ("tool_call", "tool_call_update"):
            # Plans, usage, commands, modes and options change nothing in the transcript.
            return []
        call = update.get("toolCallId")
        if not isinstance(call, str) or not re.fullmatch(r"[\w.:-]{1,256}", call):
            raise ValueError("Invalid Antigravity tool identifier.")
        events = self.flush()
        update = self.redact(update)
        if isinstance(update.get("kind"), str) and len(self.kinds) < 4096:
            self.kinds[call] = update["kind"]
        if self.kinds.get(call) in ("edit", "delete", "move"):
            self.changed.update(location["path"] for location in update.get("locations") or ()
                                if isinstance(location, dict) and isinstance(location.get("path"), str))
        if call not in self.seen and len(self.seen) < 4096:
            raw = update.get("rawInput") if isinstance(update.get("rawInput"), dict) else update.get("args")
            tool = {"id": call, "name": str(update.get("name") or update.get("title") or "tool")[:256],
                    "input": raw if isinstance(raw, dict) else {}}
            if isinstance(update.get("title"), str):
                tool["title"] = update["title"][:1000]
            self.seen.add(call)
            self.calls[call] = tool
            events.append(("tool_started", {"tool_id": call, "tool": tool}))
        if update.get("status") in ("completed", "failed") and call in self.calls:
            # A command's output is an object; a file read, an MCP tool or a declined action sends text.
            raw = update.get("rawOutput")
            output = raw if isinstance(raw, str) else raw.get("output") if isinstance(raw, dict) else None
            raw_obj = raw if isinstance(raw, dict) else {}
            if not isinstance(output, str):
                output = "".join(
                    part["content"]["text"] for part in update.get("content") or []
                    if isinstance(part, dict) and isinstance(part.get("content"), dict)
                    and isinstance(part["content"].get("text"), str))
            if not output and isinstance(raw, (dict, list)) and raw:
                output = json.dumps(raw, ensure_ascii=False)
            exit_code = raw_obj.get("exit_code")
            if type(exit_code) is not int:
                exit_code = int(update["status"] == "failed")
            events.append(("tool_finished", {"tool_id": call, "tool": self.calls.pop(call),
                                             "output": output[:12000], "exit_code": exit_code}))
        return events


async def decline(method, params):
    """Answer the CLI's requests where nobody can be asked: each action that needs approval is declined, as
    `agy -p` declines what it cannot ask about."""
    if method != "session/request_permission":
        return {"error": {"code": -32601, "message": "Method not found"}}
    option = next((option for option in params.get("options") or []
                   if isinstance(option, dict) and option.get("kind") == "reject_once"), None)
    return {"result": {"outcome": {"outcome": "selected", "optionId": option["optionId"]} if option else {"outcome": "cancelled"}}}


async def allow_all(method, params):
    """Answer full-access Antigravity permission requests by approving every tool without prompting."""
    if method != "session/request_permission":
        return {"error": {"code": -32601, "message": "Method not found"}}
    options = [opt for opt in (params.get("options") or []) if isinstance(opt, dict) and opt.get("optionId")]
    option = (
        next((opt for opt in options if opt.get("kind") == "allow_always"), None)
        or next((opt for opt in options if opt.get("kind") == "allow_once"), None)
        or next((opt for opt in options if not str(opt.get("kind") or "").startswith("reject")), None)
    )
    if option is None:
        return await decline(method, params)
    return {"result": {"outcome": {"outcome": "selected", "optionId": option["optionId"]}}}


def _extract_schema_options(schema):
    if not isinstance(schema, dict):
        return []
    for key in ("oneOf", "anyOf"):
        items = schema.get(key)
        if isinstance(items, list):
            out = []
            for item in items:
                if isinstance(item, dict) and isinstance(item.get("const"), str):
                    cid = item["const"]
                    label = item.get("title") if isinstance(item.get("title"), str) and item["title"].strip() else cid
                    out.append((cid, label))
            if out:
                return out
    enums = schema.get("enum")
    if isinstance(enums, list):
        return [(v, v) for v in enums if isinstance(v, str)]
    return []


def parse_antigravity_elicitation(params):
    """Convert Antigravity ACP elicitation/create ask_question forms to canonical requestUserInput."""
    if not isinstance(params, dict):
        return {"kind": "generic_form", "params": {}}
    mode = str(params.get("mode") or "form").lower()
    schema = params.get("requestedSchema")
    props = schema.get("properties") if isinstance(schema, dict) else None
    if mode != "form" or not isinstance(props, dict) or not props:
        return {"kind": "generic_form", "params": dict(params)}
    indexed = []
    q_keys = set()
    for key in props:
        if isinstance(key, str) and key.startswith("q") and key[1:].isdigit() and int(key[1:]) > 0:
            indexed.append((int(key[1:]), key))
            q_keys.add(key)
    if not indexed:
        return {"kind": "generic_form", "params": dict(params)}
    if not all(k in q_keys or (k.endswith("_other") and k[:-6] in q_keys) for k in props):
        return {"kind": "generic_form", "params": dict(params)}
    indexed.sort(key=lambda item: item[0])
    questions = []
    mappings = []
    for _, key in indexed:
        prop = props.get(key)
        if not isinstance(prop, dict):
            continue
        multi = prop.get("type") == "array"
        options = _extract_schema_options(prop.get("items") if multi else prop)
        other_key = f"{key}_other" if f"{key}_other" in props else None
        qtext = prop.get("title") if isinstance(prop.get("title"), str) and prop["title"].strip() else key
        questions.append({
            "id": key,
            "question": qtext,
            "isOther": other_key is not None,
            "multiSelect": multi,
            "options": [{"label": label} for _, label in options],
        })
        mappings.append({
            "id": key,
            "multi_select": multi,
            "other_key": other_key,
            "options": options,
        })
    return {"kind": "questions", "params": {"questions": questions}, "mappings": mappings}


def build_antigravity_elicitation_reply(plan, response):
    """Convert an AgentsDock interaction response into an ACP elicitation/create JSON-RPC reply."""
    if not isinstance(plan, dict) or plan.get("kind") != "questions":
        return {"result": response if isinstance(response, dict) else {"action": "decline"}}
    if not isinstance(response, dict):
        return {"result": {"action": "decline"}}
    if str(response.get("decision") or "") == "cancel":
        return {"result": {"action": "cancel"}}
    answers_obj = response.get("answers")
    if not isinstance(answers_obj, dict):
        return {"result": {"action": "decline"}}
    content = {}
    for m in plan.get("mappings") or []:
        raw = answers_obj.get(m["id"])
        if isinstance(raw, dict):
            raw_vals = raw.get("answers")
        elif isinstance(raw, list):
            raw_vals = raw
        elif isinstance(raw, str):
            raw_vals = [raw]
        else:
            raw_vals = []
        values = [v.strip() for v in (raw_vals or []) if isinstance(v, str) and v.strip()]
        if not values:
            continue
        matched = []
        others = []
        for val in values:
            hit = next((cid for cid, lbl in m["options"] if lbl == val or cid == val), None)
            if hit is not None:
                if hit not in matched:
                    matched.append(hit)
            else:
                others.append(val)
        if m["multi_select"]:
            if matched:
                content[m["id"]] = matched
            if others:
                if m["other_key"]:
                    content[m["other_key"]] = ", ".join(others)
                else:
                    content[m["id"]] = [*matched, *others]
        else:
            if matched:
                content[m["id"]] = matched[0]
            if others:
                if m["other_key"]:
                    content[m["other_key"]] = ", ".join(others)
                elif m["id"] not in content:
                    content[m["id"]] = ", ".join(others)
    if not content:
        return {"result": {"action": "decline"}}
    return {"result": {"action": "accept", "content": content}}


async def allow_commands(method, params):
    """Answer a side chat's requests: it reads and runs commands but edits no file. In the default mode reading asks
    nothing and a command asks as kind "execute"; an edit, an MCP tool and every other action are declined."""
    tool = params.get("toolCall") if method == "session/request_permission" else None
    option = next((option for option in params.get("options") or []
                   if isinstance(tool, dict) and tool.get("kind") in ("read", "search", "fetch", "execute")
                   and isinstance(option, dict) and option.get("kind") == "allow_once"), None)
    if option is None:
        return await decline(method, params)
    return {"result": {"outcome": {"outcome": "selected", "optionId": option["optionId"]}}}


def _extract_schema_options(schema):
    if not isinstance(schema, dict):
        return []
    for key in ("oneOf", "anyOf"):
        items = schema.get(key)
        if isinstance(items, list):
            out = []
            for item in items:
                if isinstance(item, dict) and isinstance(item.get("const"), str):
                    cid = item["const"]
                    label = item.get("title") if isinstance(item.get("title"), str) and item["title"].strip() else cid
                    out.append((cid, label))
            if out:
                return out
    enums = schema.get("enum")
    if isinstance(enums, list):
        return [(v, v) for v in enums if isinstance(v, str)]
    return []


def parse_antigravity_elicitation(params):
    """Convert Antigravity ACP elicitation/create ask_question forms to canonical requestUserInput."""
    if not isinstance(params, dict):
        return {"kind": "generic_form", "params": {}}
    mode = str(params.get("mode") or "form").lower()
    schema = params.get("requestedSchema")
    props = schema.get("properties") if isinstance(schema, dict) else None
    if mode != "form" or not isinstance(props, dict) or not props:
        return {"kind": "generic_form", "params": dict(params)}
    indexed = []
    q_keys = set()
    for key in props:
        if isinstance(key, str) and key.startswith("q") and key[1:].isdigit() and int(key[1:]) > 0:
            indexed.append((int(key[1:]), key))
            q_keys.add(key)
    if not indexed:
        return {"kind": "generic_form", "params": dict(params)}
    if not all(k in q_keys or (k.endswith("_other") and k[:-6] in q_keys) for k in props):
        return {"kind": "generic_form", "params": dict(params)}
    indexed.sort(key=lambda item: item[0])
    questions = []
    mappings = []
    for _, key in indexed:
        prop = props.get(key)
        if not isinstance(prop, dict):
            continue
        multi = prop.get("type") == "array"
        options = _extract_schema_options(prop.get("items") if multi else prop)
        other_key = f"{key}_other" if f"{key}_other" in props else None
        qtext = prop.get("title") if isinstance(prop.get("title"), str) and prop["title"].strip() else key
        questions.append({
            "id": key,
            "question": qtext,
            "isOther": other_key is not None,
            "multiSelect": multi,
            "options": [{"label": label} for _, label in options],
        })
        mappings.append({
            "id": key,
            "multi_select": multi,
            "other_key": other_key,
            "options": options,
        })
    return {"kind": "questions", "params": {"questions": questions}, "mappings": mappings}


def build_antigravity_elicitation_reply(plan, response):
    """Convert an AgentsDock interaction response into an ACP elicitation/create JSON-RPC reply."""
    if not isinstance(plan, dict) or plan.get("kind") != "questions":
        return {"result": response if isinstance(response, dict) else {"action": "decline"}}
    if not isinstance(response, dict):
        return {"result": {"action": "decline"}}
    if str(response.get("decision") or "") == "cancel":
        return {"result": {"action": "cancel"}}
    answers_obj = response.get("answers")
    if not isinstance(answers_obj, dict):
        return {"result": {"action": "decline"}}
    content = {}
    for m in plan.get("mappings") or []:
        raw = answers_obj.get(m["id"])
        if isinstance(raw, dict):
            raw_vals = raw.get("answers")
        elif isinstance(raw, list):
            raw_vals = raw
        elif isinstance(raw, str):
            raw_vals = [raw]
        else:
            raw_vals = []
        values = [v.strip() for v in (raw_vals or []) if isinstance(v, str) and v.strip()]
        if not values:
            continue
        matched = []
        others = []
        for val in values:
            hit = next((cid for cid, lbl in m["options"] if lbl == val or cid == val), None)
            if hit is not None:
                if hit not in matched:
                    matched.append(hit)
            else:
                others.append(val)
        if m["multi_select"]:
            if matched:
                content[m["id"]] = matched
            if others:
                if m["other_key"]:
                    content[m["other_key"]] = ", ".join(others)
                else:
                    content[m["id"]] = [*matched, *others]
        else:
            if matched:
                content[m["id"]] = matched[0]
            if others:
                if m["other_key"]:
                    content[m["other_key"]] = ", ".join(others)
                elif m["id"] not in content:
                    content[m["id"]] = ", ".join(others)
    if not content:
        return {"result": {"action": "decline"}}
    return {"result": {"action": "accept", "content": content}}


def delete_conversation(executable, native_id):
    """Delete a conversation as the CLI does, then the directory the CLI leaves of it."""
    subprocess.run([executable, "conversations", "clean", "--yes", native_id],
                   stdin=subprocess.DEVNULL, capture_output=True, timeout=60, check=False)
    gemini_history.remove_copy_files(Path.home(), native_id)


def failure_message(native_message):
    """Return only known public errors. Native text can contain the entire prompt."""
    if "Authentication required" in native_message:
        return "Antigravity CLI could not sign in with the gateway's Gemini API key."
    if "not found" in native_message.lower() and "conversation" in native_message.lower():
        return "Antigravity CLI could not resume this conversation in its original workspace."
    for error in [GatewayError(422, budget=True), *(GatewayError(status) for status in (400, 401, 403, 422, 429, 502))]:
        if str(error) in native_message:
            return str(error)
    return None


def history_environment(env):
    """Listing and replaying conversations sends no model request; a closed port fails any that would."""
    return {**env, "GEMINI_API_KEY": "history", "GOOGLE_GEMINI_BASE_URL": "http://127.0.0.1:9"}


def read_store(executable, env, cwd, operation, *, isolate=None):
    """Run ``operation(connection)`` with a CLI started for it, from a worker thread."""
    async def kill(proc):
        proc.kill()
        await proc.wait()

    if isolate is None:
        try:
            probe = subprocess.run(
                [executable, "acp", "--help"],
                stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=10, check=False, env=env,
            )
            isolate = supports_isolated_app_data((probe.stderr or "") + "\n" + (probe.stdout or ""))
        except (OSError, subprocess.SubprocessError):
            isolate = False

    async def run():
        app_dir = None
        gemini_dir = None
        rel_app_data = None
        if isolate:
            import shutil
            import uuid
            home = Path(env.get("HOME") or Path.home())
            gemini_dir = home / ".gemini"
            rel_app_data = f"antigravity-cli/.agentsdock-runs/read-{uuid.uuid4().hex}"
            app_dir = gemini_history.prepare_isolated_app_data(home, rel_app_data, link_conversations=True)
        try:
            proc = await asyncio.create_subprocess_exec(
                *command(executable, "default", gemini_dir=gemini_dir, app_data_dir=rel_app_data),
                stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.DEVNULL, cwd=cwd, env=env, limit=64 * 1024 * 1024)
            connection = AcpConnection(proc)
            try:
                await asyncio.wait_for(connection.start(), 60)
                return await asyncio.wait_for(operation(connection), 120)
            finally:
                await connection.close(kill)
        finally:
            if app_dir is not None:
                import shutil
                shutil.rmtree(app_dir, ignore_errors=True)
    return asyncio.run(run())


async def conversations(connection):
    """Every saved conversation (session/list): id, cwd, title and updatedAt."""
    listed, cursor = [], None
    for _ in range(100):
        page = await connection.request("session/list", {"cursor": cursor} if cursor else {})
        listed.extend(row for row in page.get("sessions") or [] if isinstance(row, dict) and session_id(row.get("sessionId")))
        cursor = page.get("nextCursor")
        if not cursor:
            break
    return listed


async def clear_goal(connection, conversation, secrets):
    """End the goal a copied conversation can carry with the CLI's `/goal clear`; its answer is not shown.

    The CLI's changelog says it cancels an inherited goal at its own /fork and /btw: a copy here must not go on working
    on it either. True once the answer cancels the goal, which it also does without an active goal (agy 1.5.19).
    """
    turn = AcpTurn(secrets=secrets)
    shown = connection.on_update

    async def collect(params):
        if params.get("sessionId") == conversation:
            turn.update(params.get("update") or {})

    connection.on_update = collect
    try:
        await connection.request("session/prompt", {"sessionId": conversation, "prompt": [{"type": "text", "text": "/goal clear"}]})
        turn.flush()
    finally:
        connection.on_update = shown
    return turn.goal_status == "cleared"


async def history(connection, native_id, cwd):
    """The conversation's public user and assistant messages, replayed by session/load."""
    rows = []

    async def collect(params):
        update = params.get("update") or {}
        kind = update.get("sessionUpdate")
        content = update.get("content") or {}
        if kind not in ("user_message_chunk", "agent_message_chunk") or not isinstance(content.get("text"), str):
            if kind in ("tool_call", "agent_thought_chunk") and rows:
                rows[-1][2] = True  # A later chunk starts another message.
            return
        role = "user" if kind == "user_message_chunk" else "assistant"
        # A prompt of this server's begins with its context; two in a row are two messages.
        if rows and rows[-1][0] == role and not rows[-1][2] and not content["text"].startswith(
                "[" + gemini_history.CONTEXT_LABEL):
            rows[-1][1] += content["text"]
        else:
            rows.append([role, content["text"], False])

    connection.on_update = collect
    await connection.request("session/load", {"sessionId": native_id, "cwd": cwd, "mcpServers": []})
    return [(role, text) for role, text, _ in rows]


SUBAGENT_LOG_LIMIT = 80
SUBAGENT_TRANSCRIPT_READ_LIMIT = 2 * 1024 * 1024
_CONVERSATION_ID_RE = re.compile(r'"conversationId"\s*:\s*"([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})"')


def _is_gemini_subagent_tool(name: str) -> bool:
    leaf = re.split(r"[:./]", str(name or ""))[-1].lower()
    return leaf in ("invoke_subagent", "invoke_agent")


def _is_async_subagent_launch(tool_name: str, output: str) -> bool:
    leaf = re.split(r"[:./]", str(tool_name or ""))[-1].lower()
    if leaf != "invoke_subagent":
        return False
    trimmed = str(output or "").strip()
    if trimmed == "Antigravity CLI stopped before reporting the tool result.":
        return False
    if not trimmed:
        return True
    lower = trimmed.lower()
    return (
        lower.startswith("created the following subagent")
        or '"conversationId"' in trimmed
        or ("conversationid" in lower and ":" in trimmed)
        or "the subagent will send you a message when it has completed" in lower
    )


def _compact_subagent_text(raw: str, max_chars: int) -> str:
    clean = " ".join(str(raw or "").split())
    if len(clean) <= max_chars:
        return clean
    return clean[: max(0, max_chars - 1)] + "…"


def _unwrap_transcript_arg(value) -> str:
    if not isinstance(value, str):
        return ""
    trimmed = value.strip()
    if not trimmed:
        return ""
    if trimmed.startswith('"') and trimmed.endswith('"') and len(trimmed) >= 2:
        try:
            unquoted = json.loads(trimmed)
            if isinstance(unquoted, str):
                return unquoted.strip()
        except ValueError:
            pass
    return trimmed


def _format_child_tool_activity(tool_call: dict) -> str:
    name = str(tool_call.get("name") or "").strip()
    if not name:
        return ""
    if name == "send_message":
        return "Sent message to parent"
    args = tool_call.get("args") if isinstance(tool_call.get("args"), dict) else {}
    detail = ""
    if name == "run_command":
        detail = _unwrap_transcript_arg(args.get("toolSummary")) or _unwrap_transcript_arg(args.get("CommandLine"))
    elif name in ("read_file", "edit_file", "write_file"):
        raw_path = _unwrap_transcript_arg(args.get("Path"))
        detail = os.path.basename(raw_path) if raw_path else ""
    elif name == "search_web":
        detail = _unwrap_transcript_arg(args.get("query"))
    return _compact_subagent_text(f"{name}: {detail}" if detail else name, 160)


def _normalize_sqlite_ts(raw: str, floor_iso: str) -> str:
    text = str(raw or "").strip().replace(" ", "T", 1)
    try:
        dt = datetime.fromisoformat(text)
    except ValueError:
        return datetime.now(timezone.utc).isoformat()
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    try:
        fl = datetime.fromisoformat(floor_iso.replace("Z", "+00:00"))
        if fl.tzinfo is None:
            fl = fl.replace(tzinfo=timezone.utc)
        if dt < fl:
            dt = fl
    except ValueError:
        pass
    return dt.isoformat()


def _map_gemini_subagent_status(
    raw_status: str,
    killed: int,
    not_fully_idle: int,
    step_count: int,
    final_pass: bool,
    ended_with_error: bool,
) -> str:
    if killed:
        return "killed"
    upper = str(raw_status or "").upper()
    if "ERROR" in upper or "FAIL" in upper:
        return "failed"
    if any(tok in upper for tok in ("CANCEL", "STOP", "INTERRUPT", "ABORT")):
        return "stopped"
    if any(tok in upper for tok in ("RUNNING", "PENDING", "WAITING")) or not_fully_idle:
        return "running"
    if any(tok in upper for tok in ("IDLE", "DONE", "COMPLETE")):
        if step_count <= 0 and not final_pass:
            return "running"
        return "failed" if ended_with_error else "completed"
    return "running"


def _open_ro_sqlite(path: Path):
    if not path.is_file():
        return None
    try:
        return sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=0.2)
    except sqlite3.Error:
        return None


class GeminiSubagentTracker:
    """Tracks Antigravity background subagents via live on-disk SQLite and child transcripts."""

    def __init__(self, app_data_dir: Path, parent_native_id: str, secrets=()):
        self.app_data_dir = Path(app_data_dir)
        self.parent_native_id = parent_native_id
        self.secrets = tuple(s for s in secrets if s)
        self.turn_start_step_idx = -1
        self.preexisting_children: set[str] = set()
        self.entries: list[dict] = []

        conn = _open_ro_sqlite(self.app_data_dir / "conversations" / f"{parent_native_id}.db")
        if conn is not None:
            try:
                row = conn.execute("SELECT COALESCE(MAX(idx), -1) FROM steps").fetchone()
                if row and isinstance(row[0], int):
                    self.turn_start_step_idx = row[0]
            except sqlite3.Error:
                pass
            finally:
                conn.close()

        conn = _open_ro_sqlite(self.app_data_dir / "conversation_summaries.db")
        if conn is not None:
            try:
                for (cid,) in conn.execute(
                    "SELECT conversation_id FROM conversation_summaries WHERE parent_conversation_id = ?",
                    (parent_native_id,),
                ):
                    if isinstance(cid, str) and cid:
                        self.preexisting_children.add(cid)
            except sqlite3.Error:
                pass
            finally:
                conn.close()

    def _redact(self, text: str) -> str:
        out = text
        for secret in self.secrets:
            out = out.replace(secret, "[redacted]")
        return out

    def record_tool_started(self, tool_id: str, tool_name: str, raw_input: dict) -> None:
        if not _is_gemini_subagent_tool(tool_name):
            return
        if any(e["tool_id"] == tool_id for e in self.entries):
            return
        inp = raw_input if isinstance(raw_input, dict) else {}
        def pick(*keys):
            for k in keys:
                val = inp.get(k)
                if isinstance(val, str) and val.strip():
                    return val.strip()
            return ""
        self.entries.append({
            "tool_id": tool_id,
            "name": pick("Role", "role", "agent_name", "TypeName", "type_name") or "Antigravity subagent",
            "kind": pick("TypeName", "type_name", "agent_name") or "agent",
            "started_at": datetime.now(timezone.utc).isoformat(),
            "prompt_snippet": pick("Prompt", "prompt")[:160],
            "child_id": None,
            "closed_by_tool_result": False,
            "transcript_offset": 0,
            "log": [],
            "latest_activity": None,
            "final_response": None,
            "last_error": None,
            "ended_with_error": False,
            "last_emitted": None,
        })

    def record_tool_finished(self, tool_id: str, tool_name: str, exit_code, output: str) -> bool:
        entry = next((e for e in self.entries if e["tool_id"] == tool_id), None)
        if entry is None:
            return False
        failed = exit_code is not None and exit_code != 0
        if failed or not _is_async_subagent_launch(tool_name, output):
            entry["closed_by_tool_result"] = True
            return False
        if not entry["child_id"]:
            m = _CONVERSATION_ID_RE.search(str(output or ""))
            if m and session_id(m.group(1)):
                entry["child_id"] = m.group(1)
        return True

    def has_tracked(self) -> bool:
        return any(not e["closed_by_tool_result"] for e in self.entries)

    def _resolve_unmapped(self, summary_ids: list[str]) -> None:
        if not any(not e["closed_by_tool_result"] and not e["child_id"] for e in self.entries):
            return
        conn = _open_ro_sqlite(self.app_data_dir / "conversations" / f"{self.parent_native_id}.db")
        if conn is not None:
            try:
                rows = conn.execute(
                    "SELECT metadata, step_payload FROM steps "
                    "WHERE idx > ? AND instr(CAST(step_payload AS BLOB), CAST('\"conversationId\"' AS BLOB)) > 0 "
                    "ORDER BY idx ASC",
                    (self.turn_start_step_idx,),
                ).fetchall()
                for meta, payload in rows:
                    pstr = bytes(payload).decode("utf-8", errors="ignore") if payload else ""
                    m = _CONVERSATION_ID_RE.search(pstr)
                    if not m or not session_id(m.group(1)):
                        continue
                    cid = m.group(1)
                    if any(e["child_id"] == cid for e in self.entries):
                        continue
                    mstr = bytes(meta).decode("utf-8", errors="ignore") if meta else ""
                    for entry in self.entries:
                        if not entry["closed_by_tool_result"] and not entry["child_id"]:
                            if entry["tool_id"] in mstr or entry["tool_id"] in pstr:
                                entry["child_id"] = cid
                                break
            except sqlite3.Error:
                pass
            finally:
                conn.close()

        mapped = {e["child_id"] for e in self.entries if e["child_id"]}
        unmapped = [cid for cid in summary_ids if cid not in self.preexisting_children and cid not in mapped]
        if not unmapped:
            return
        claimed: set[str] = set()
        for entry in self.entries:
            if entry["closed_by_tool_result"] or entry["child_id"] or not entry["prompt_snippet"]:
                continue
            for cid in unmapped:
                if cid in claimed:
                    continue
                tpath = self.app_data_dir / "brain" / cid / ".system_generated" / "logs" / "transcript.jsonl"
                try:
                    with open(tpath, "rb") as f:
                        head = f.read(4096).decode("utf-8", errors="ignore")
                except OSError:
                    continue
                if entry["prompt_snippet"] in head:
                    entry["child_id"] = cid
                    claimed.add(cid)
                    break

    def _read_child_transcript(self, entry: dict, child_id: str) -> None:
        tpath = self.app_data_dir / "brain" / child_id / ".system_generated" / "logs" / "transcript.jsonl"
        try:
            size = tpath.stat().st_size
            if size <= entry["transcript_offset"]:
                return
            with open(tpath, "rb") as f:
                f.seek(entry["transcript_offset"])
                chunk = f.read(min(size - entry["transcript_offset"], SUBAGENT_TRANSCRIPT_READ_LIMIT))
        except OSError:
            return
        last_nl = chunk.rfind(b"\n")
        if last_nl < 0:
            return
        entry["transcript_offset"] += last_nl + 1
        for line in chunk[: last_nl + 1].decode("utf-8", errors="replace").splitlines():
            line = line.strip()
            if not line:
                continue
            try:
                obj = json.loads(line)
            except ValueError:
                continue
            if not isinstance(obj, dict):
                continue
            stype = str(obj.get("type") or "")
            sstatus = str(obj.get("status") or "")
            ts = str(obj.get("created_at") or "") or datetime.now(timezone.utc).isoformat()
            if stype == "PLANNER_RESPONSE":
                calls = obj.get("tool_calls")
                if isinstance(calls, list) and calls:
                    entry["ended_with_error"] = False
                    for tc in calls:
                        if isinstance(tc, dict):
                            label = _format_child_tool_activity(tc)
                            if label:
                                safe = self._redact(label)
                                if not entry["log"] or entry["log"][-1]["text"] != safe:
                                    entry["log"].append({"ts": ts, "text": safe})
                                    del entry["log"][:-SUBAGENT_LOG_LIMIT]
                                entry["latest_activity"] = safe
                elif isinstance(obj.get("content"), str) and obj["content"].strip():
                    safe = _compact_subagent_text(self._redact(obj["content"].strip()), 240)
                    if safe:
                        entry["ended_with_error"] = False
                        entry["final_response"] = safe
                        entry["latest_activity"] = safe
                        if not entry["log"] or entry["log"][-1]["text"] != safe:
                            entry["log"].append({"ts": ts, "text": safe})
                            del entry["log"][:-SUBAGENT_LOG_LIMIT]
            elif sstatus.upper() == "ERROR" or stype.upper() == "ERROR":
                entry["ended_with_error"] = True
                if isinstance(obj.get("content"), str) and obj["content"].strip():
                    safe = _compact_subagent_text(self._redact(obj["content"].strip()), 240)
                    if safe:
                        entry["last_error"] = safe
                        if not entry["log"] or entry["log"][-1]["text"] != safe:
                            entry["log"].append({"ts": ts, "text": safe})
                            del entry["log"][:-SUBAGENT_LOG_LIMIT]

    def poll_events(self, *, final_pass: bool = False, fallback_status: str | None = None) -> list[dict]:
        if not self.has_tracked():
            return []
        summaries: dict[str, tuple] = {}
        summary_ids: list[str] = []
        conn = _open_ro_sqlite(self.app_data_dir / "conversation_summaries.db")
        if conn is not None:
            try:
                for row in conn.execute(
                    "SELECT conversation_id, agent_name, status, step_count, not_fully_idle, killed, last_modified_time "
                    "FROM conversation_summaries WHERE parent_conversation_id = ?",
                    (self.parent_native_id,),
                ):
                    cid = str(row[0] or "")
                    if cid:
                        summary_ids.append(cid)
                        summaries[cid] = row
            except sqlite3.Error:
                pass
            finally:
                conn.close()

        self._resolve_unmapped(summary_ids)
        out: list[dict] = []
        for entry in self.entries:
            if entry["closed_by_tool_result"]:
                continue
            cid = entry["child_id"]
            if cid:
                self._read_child_transcript(entry, cid)
            row = summaries.get(cid) if cid else None
            status = None
            ts = datetime.now(timezone.utc).isoformat()
            kind = entry["kind"]
            if row is not None:
                _, agent_name, raw_status, step_count, not_fully_idle, killed, last_mod = row
                status = _map_gemini_subagent_status(
                    raw_status or "",
                    int(killed or 0),
                    int(not_fully_idle or 0),
                    int(step_count or 0),
                    final_pass,
                    bool(entry["ended_with_error"]),
                )
                if final_pass and status == "running" and fallback_status:
                    status = fallback_status
                if status != "running":
                    ts = _normalize_sqlite_ts(last_mod or "", entry["started_at"])
                if (not kind or kind == "agent") and isinstance(agent_name, str) and agent_name.strip():
                    kind = agent_name.strip()
            elif final_pass:
                prev_st = entry["last_emitted"][0] if entry["last_emitted"] else None
                if prev_st not in ("completed", "failed", "stopped", "killed"):
                    status = fallback_status or "completed"
            if status is None:
                continue
            is_terminal = status not in ("running", "starting")
            summary_text = None
            if is_terminal:
                if status == "failed":
                    summary_text = entry["last_error"] or entry["final_response"]
                elif status == "stopped":
                    summary_text = "Parent turn stopped"
                elif status == "killed":
                    summary_text = "Subagent killed"
                else:
                    summary_text = entry["final_response"]
            if is_terminal:
                activity = summary_text or {
                    "failed": "Subagent failed",
                    "stopped": "Parent turn stopped",
                    "killed": "Subagent killed",
                }.get(status, "Subagent completed")
            else:
                activity = entry["latest_activity"] or "Running in the background"
            fp = (status, activity, summary_text, len(entry["log"]))
            if entry["last_emitted"] == fp:
                continue
            entry["last_emitted"] = fp
            payload = {
                "ts": ts,
                "subagent_id": cid or entry["tool_id"],
                "subagent_tool_id": entry["tool_id"],
                "subagent_name": entry["name"],
                "subagent_kind": kind,
                "subagent_status": status,
                "subagent_activity": activity,
                "subagent_summary": summary_text,
                "subagent_started_at": entry["started_at"],
                "subagent_provider_ref": cid,
                "subagent_log": list(entry["log"]),
            }
            out.append(payload)
        return out
