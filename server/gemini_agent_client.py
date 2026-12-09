"""The Antigravity CLI (`agy`) that runs AgentsServer's Gemini chats, driven over the Agent Client Protocol.

Each turn starts `agy acp`, signs it in with the loopback gateway's per-run token as a Gemini API key (ACP
`authenticate` with `gemini-api-key`, which leaves the user's own agy settings and sign-in alone) and sends
the prompt. Model requests reach only that gateway (gemini_gateway.py); --disable-telemetry keeps the CLI's
usage reports from going to Google as well.
"""
import asyncio
from contextlib import suppress
import json
import logging
from pathlib import Path
import re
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

    def __init__(self, secrets=()):
        self.secrets = tuple(secret for secret in secrets if secret)
        self.goal_status = None  # "achieved" or "cleared" once the answer holds a goal marker.
        self.calls = {}  # The tools that started and have not finished.
        self.seen = set()
        self.kinds = {}
        self.changed = set()  # The files the turn's edits touched, as ACP locates them whatever the tool's arguments.
        self.parts = []  # The text of each native text item.
        self.text_block = None
        self.block = 0
        self.thought = None
        self.text_open = False
        self.suffix = {}
        self.size = 0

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

    def text_event(self, text):
        if self.text_block == self.block:
            self.parts[-1] += text
        else:
            self.parts.append(text)
            self.text_block = self.block
        return ("assistant_text", {"text": text, "delta": True, "item_id": f"gemini-text-{self.block}"})

    def flush(self):
        """End the open text or thought: what it held back, then the thought itself."""
        events = []
        if rest := self.release("text", end=True):
            events.append(self.text_event(rest))
        self.text_open = False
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
            return events + ([self.text_event(delta)] if delta else [])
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
