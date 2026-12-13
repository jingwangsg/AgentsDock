"""Cursor Agent CLI translation and command construction for AgentsServer.

The parser normalizes newline-delimited ``stream-json`` emitted by compatible
``cursor-agent`` and ``agent`` builds into the provider-neutral lifecycle used
by AgentsDock.  Fixtures in :mod:`test_cursor_agent_client` are captured from
an authenticated Cursor CLI, and the server independently probes the selected
executable before advertising this backend.

Permission names describe headless behavior, not an interactive approval UI:
``default`` uses Cursor's configured permissions without forcing tools,
``full_access`` force-allows commands except explicit Cursor deny rules, and
``plan`` requests planning mode. Cursor's
interactive auto-review mode is intentionally not exposed until AgentsServer
has a bounded approval bridge. The
server also owns wall-clock/startup timeouts and bounded concurrent stderr
draining; this module deliberately contains no process lifecycle state.
"""

from __future__ import annotations

import json
import os
import re
import shlex
import shutil
import uuid
from pathlib import Path
from typing import Any, Iterator


class CursorEventParseError(ValueError):
    """A stream-json line was not valid JSON or had an unrecognized shape."""


CURSOR_SESSION_IDENTIFIER_RE = re.compile(
    r"^[A-Za-z0-9][A-Za-z0-9._:-]{0,255}$"
)
CURSOR_CALL_ID_MAX_CHARS = 240
CURSOR_LIFECYCLE_VALUE_MAX = 2_147_483_647
CURSOR_ANSI_ESCAPE_RE = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07]*(?:\x07|\x1b\\))")
CURSOR_TOOL_SUCCESS_OUTCOMES = (
    "success",
    "complete",
    "registered",
    "startSuccess",
    "saveSuccess",
    "discardSuccess",
)
CURSOR_TOOL_STATUS_OUTCOMES = (
    # These current protobuf-JSON oneofs describe a valid tool response, but
    # not completion of the underlying work. Project them as neutral status
    # instead of the green/successful tool completion used for real outcomes.
    "approved",
    "async",
    "stillRunning",
)
CURSOR_TOOL_CONFIRMATION_OUTCOMES = (
    # AgentsServer has no Cursor approval bridge. This must fail closed rather
    # than claim that the requested PR-management action completed.
    "needsConfirmation",
)
CURSOR_TOOL_FAILURE_OUTCOMES = (
    "failure",
    "error",
    "timeout",
    "spawnError",
    "permissionDenied",
    "readPermissionDenied",
    "writePermissionDenied",
    "fileNotFound",
    "invalidFile",
    "notFile",
    "fileBusy",
    "noSpace",
    "sandboxUnsupported",
    "notFound",
    "serverNotFound",
    "toolNotFound",
)


def canonical_cursor_session_id(value: Any) -> str | None:
    """Return one bounded Cursor resume id or reject protocol/schema drift."""

    if value is None:
        return None
    if not isinstance(value, str):
        raise CursorEventParseError("Cursor session_id must be a string")
    clean = value.strip()
    if not CURSOR_SESSION_IDENTIFIER_RE.fullmatch(clean):
        raise CursorEventParseError(
            "Cursor session_id is not a valid bounded local identifier"
        )
    return clean


def canonical_cursor_call_id(value: Any) -> str:
    """Validate the opaque correlation key used by Cursor tool events."""

    if not isinstance(value, str):
        raise CursorEventParseError("tool_call call_id must be a string")
    # Cursor joins Astra's call and function-call IDs with one literal LF.
    if (
        len(value) <= CURSOR_CALL_ID_MAX_CHARS
        and "\n" in value
        and re.fullmatch(r"call_[A-Za-z0-9_-]+\nfc_[A-Za-z0-9_-]+", value)
    ):
        return value.replace("\n", ":")
    if (
        not value
        or value != value.strip()
        or len(value) > CURSOR_CALL_ID_MAX_CHARS
        or any(ord(character) < 32 or ord(character) == 127 for character in value)
    ):
        raise CursorEventParseError(
            "tool_call call_id must be a bounded nonempty identifier"
        )
    # Reserve the single colon for native LF pairs, including when an ID
    # already contains a doubled colon.
    if value.startswith("call_") and ":fc_" in value:
        return value.replace(":fc_", "::fc_", 1)
    return value


def _cursor_tool_call_id(
    event: dict[str, Any],
    body: dict[str, Any],
) -> str:
    """Return Cursor's tool correlation key with one narrow compatibility fallback.

    Cursor documents the correlation key at the top-level ``call_id`` field,
    but current tool payloads also repeat it as ``args.toolCallId``. Some CLI
    events have emitted an invalid top-level value while retaining the valid
    nested copy. Prefer the documented field and consult only that exact
    nested location when top-level validation fails; all candidates still use
    the same bounded, control-free validation.
    """

    try:
        return canonical_cursor_call_id(event.get("call_id"))
    except CursorEventParseError as top_level_error:
        args = body.get("args")
        if not isinstance(args, dict) or "toolCallId" not in args:
            raise
        try:
            return canonical_cursor_call_id(args.get("toolCallId"))
        except CursorEventParseError:
            raise top_level_error from None


def _cursor_lifecycle_session_id(event: dict[str, Any], event_name: str) -> str:
    session_id = canonical_cursor_session_id(event.get("session_id"))
    if not session_id:
        raise CursorEventParseError(f"{event_name} missing session_id")
    return session_id


def _bounded_cursor_lifecycle_int(value: Any) -> int | None:
    if isinstance(value, bool) or not isinstance(value, int):
        return None
    if value < 0 or value > CURSOR_LIFECYCLE_VALUE_MAX:
        return None
    return value


def _cursor_tool_exit_code(value: Any, *, default: int) -> int:
    """Return a bounded tool exit status from a Cursor result envelope."""

    if not isinstance(value, dict):
        return default
    exit_code = value.get("exitCode", value.get("exit_code"))
    if (
        isinstance(exit_code, bool)
        or not isinstance(exit_code, int)
        or exit_code < -CURSOR_LIFECYCLE_VALUE_MAX
        or exit_code > CURSOR_LIFECYCLE_VALUE_MAX
    ):
        return default
    return exit_code


def _cursor_tool_result_outcome(
    value: Any,
) -> tuple[str, dict[str, Any]]:
    """Extract one protobuf-JSON tool result outcome and fail on drift."""

    if not isinstance(value, dict):
        raise CursorEventParseError(
            "completed tool_call result must be an object"
        )
    outcome_keys = (
        *CURSOR_TOOL_SUCCESS_OUTCOMES,
        *CURSOR_TOOL_STATUS_OUTCOMES,
        *CURSOR_TOOL_CONFIRMATION_OUTCOMES,
        "rejected",
        *CURSOR_TOOL_FAILURE_OUTCOMES,
    )
    present = [key for key in outcome_keys if key in value]
    if len(present) != 1:
        raise CursorEventParseError(
            "completed tool_call result must contain exactly one supported "
            "outcome"
        )
    outcome = present[0]
    payload = value.get(outcome)
    if not isinstance(payload, dict):
        raise CursorEventParseError(
            f"{outcome} tool_call result must be an object"
        )
    return outcome, payload


def _cursor_background_task_id(value: Any) -> str | None:
    """The id of work the CLI runs in the background, as one string.

    A shell command's result names it as the number ``shellId``, a sub-agent's as
    ``agentId``; ``task_notification`` and the result of an ``await`` call name
    either as a string.
    """

    if isinstance(value, bool) or not isinstance(value, (int, str)):
        return None
    clean = str(value)
    return clean if 0 < len(clean) <= CURSOR_CALL_ID_MAX_CHARS else None


def _bounded_cursor_query_type(value: Any) -> str | None:
    if not isinstance(value, str):
        return None
    clean = value.strip()
    if len(clean) > 80 or not re.fullmatch(r"[A-Za-z0-9_.:-]+", clean):
        return None
    return clean


def _normalize_cursor_usage(value: Any) -> dict[str, int]:
    if not isinstance(value, dict):
        return {}
    normalized: dict[str, int] = {}
    for source, target in (
        ("inputTokens", "input_tokens"),
        ("outputTokens", "output_tokens"),
        ("cacheReadTokens", "cache_read_tokens"),
        ("cacheWriteTokens", "cache_write_tokens"),
    ):
        bounded = _bounded_cursor_lifecycle_int(value.get(source))
        if bounded is not None:
            normalized[target] = bounded
    return normalized


def cursor_approval_request_text(value: str) -> bool:
    """Recognize approval prompts that a headless runner cannot answer."""

    if value.lstrip().startswith(("{", "[")):
        # Unknown events can quote arbitrary file contents, commands and user text.
        try:
            event = json.loads(value)
        except ValueError:
            return False
        if not isinstance(event, dict):
            return False
        value = " ".join(field for field in (event.get("type"), event.get("subtype")) if isinstance(field, str))
    compact = re.sub(r"[^a-z]+", " ", str(value or "").lower()).strip()
    return any(marker in compact for marker in (
        "request approval",
        "approval request",
        "approval required",
        "waiting for approval",
        "permission request",
        "requires confirmation",
        "approve this command",
    ))


def _tool_call_name_and_body(tool_call: dict[str, Any]) -> tuple[str, dict[str, Any]]:
    """Cursor nests each tool call under a dynamic ``<name>ToolCall`` key
    (e.g. ``readToolCall``, ``editToolCall``, ``shellToolCall``, ``globToolCall``)
    instead of a stable ``name`` field. Extract both generically.
    """
    for key, body in tool_call.items():
        if key.endswith("ToolCall") and isinstance(body, dict):
            return key[: -len("ToolCall")], body
    raise CursorEventParseError("tool_call payload has no supported *ToolCall key")


def normalize_cursor_stream_event(raw_line: str) -> dict[str, Any] | None:
    """Parse one raw stream-json line into a small, neutral event shape.

    Returns None for event types the server deliberately does not
    project (e.g. the "user" echo, which AgentsServer already has from the
    prompt it sent). Raises CursorEventParseError for anything unrecognized,
    on purpose - silently dropping an unknown event type would hide a real
    schema change in a future Cursor CLI release.
    """
    raw_line = raw_line.strip()
    if not raw_line:
        return None
    try:
        event = json.loads(raw_line)
    except json.JSONDecodeError as exc:
        raise CursorEventParseError("Cursor stream line is not valid JSON") from exc
    if not isinstance(event, dict):
        raise CursorEventParseError("Cursor stream line must be a JSON object")

    event_type = event.get("type")
    session_id = canonical_cursor_session_id(event.get("session_id"))

    if event_type == "system":
        subtype = event.get("subtype")
        if subtype == "init":
            if not session_id:
                raise CursorEventParseError("system init missing session_id")
            return {
                "kind": "session_started",
                "session_id": session_id,
                "cwd": event.get("cwd"),
                "model": event.get("model"),
            }
        if subtype == "task_notification":
            # The end of work that a tool call left running in the background. The
            # title and detail quote the command or the sub-agent's answer and
            # stay private; the id matches the call's `background_task_started`.
            return {
                "kind": "background_task_notice",
                "session_id": _cursor_lifecycle_session_id(
                    event, "system task_notification"
                ),
                "task_id": _cursor_background_task_id(event.get("task_id")),
            }
        if subtype == "background_shell_timeout":
            return {
                "kind": "background_task_timeout",
                "session_id": _cursor_lifecycle_session_id(
                    event, "system background_shell_timeout"
                ),
                "aborted_count": _bounded_cursor_lifecycle_int(
                    event.get("aborted_count")
                ),
                "timeout_ms": _bounded_cursor_lifecycle_int(
                    event.get("timeout_ms")
                ),
            }
        raise CursorEventParseError("unrecognized system subtype")

    if event_type == "user":
        # AgentsServer already has the prompt it sent; nothing new here.
        return None

    if event_type == "retry":
        subtype = event.get("subtype")
        if subtype not in {"starting", "resuming"}:
            raise CursorEventParseError("unrecognized retry subtype")
        return {
            "kind": "provider_status",
            "session_id": _cursor_lifecycle_session_id(event, "retry"),
            "status": f"retry_{subtype}",
            "attempt": _bounded_cursor_lifecycle_int(event.get("attempt")),
        }

    if event_type == "connection":
        subtype = event.get("subtype")
        if subtype not in {"reconnecting", "reconnected"}:
            raise CursorEventParseError("unrecognized connection subtype")
        return {
            "kind": "provider_status",
            "session_id": _cursor_lifecycle_session_id(event, "connection"),
            "status": subtype,
            "attempt": _bounded_cursor_lifecycle_int(event.get("attempt")),
        }

    if event_type == "interaction_query":
        subtype = event.get("subtype")
        if subtype not in {"request", "response"}:
            raise CursorEventParseError("unrecognized interaction_query subtype")
        # The query/response objects can contain prompts, commands, URLs, and
        # provider permission decisions. Cursor headless mode resolves these
        # internally, so retain only a schema marker and never project either
        # payload into AgentsDock history or logs.
        return {
            "kind": "provider_interaction",
            "session_id": _cursor_lifecycle_session_id(
                event, "interaction_query"
            ),
            "phase": subtype,
            "query_type": _bounded_cursor_query_type(event.get("query_type")),
        }

    if event_type == "thinking":
        subtype = event.get("subtype")
        if subtype == "delta":
            return {
                "kind": "reasoning_delta",
                "session_id": session_id,
                "text": event.get("text", ""),
            }
        if subtype == "completed":
            return {"kind": "reasoning_completed", "session_id": session_id}
        raise CursorEventParseError("unrecognized thinking subtype")

    if event_type == "tool_call":
        subtype = event.get("subtype")
        tool_call = event.get("tool_call")
        if not isinstance(tool_call, dict):
            raise CursorEventParseError("tool_call event missing tool_call payload")
        name, body = _tool_call_name_and_body(tool_call)
        call_id = _cursor_tool_call_id(event, body)
        if subtype == "started":
            return {
                "kind": "tool_started",
                "session_id": session_id,
                "call_id": call_id,
                "tool": name,
                "args": body.get("args"),
            }
        if subtype == "completed":
            outcome, outcome_payload = _cursor_tool_result_outcome(
                body.get("result")
            )
            if outcome in CURSOR_TOOL_STATUS_OUTCOMES:
                status_messages = {
                    "approved": (
                        "Cursor approved the requested action; any underlying "
                        "execution is reported separately."
                    ),
                    "async": "Cursor queued an asynchronous question.",
                    "stillRunning": (
                        "Cursor reports that the underlying task is still "
                        "running."
                    ),
                }
                return {
                    "kind": "tool_status",
                    "session_id": session_id,
                    "call_id": call_id,
                    "tool": name,
                    "args": body.get("args"),
                    "status": outcome,
                    "message": status_messages[outcome],
                }
            if outcome in CURSOR_TOOL_CONFIRMATION_OUTCOMES:
                return {
                    "kind": "tool_confirmation_required",
                    "session_id": session_id,
                    "call_id": call_id,
                    "tool": name,
                    "args": body.get("args"),
                    "message": (
                        "Cursor requires confirmation before this action can "
                        "continue."
                    ),
                }
            # Shell calls can come back as {"rejected": {...}} instead of
            # {"success": {...}} - approval/sandbox policy declined the
            # call rather than it failing. Surface that distinctly; it is
            # not the same thing as a tool erroring.
            if outcome == "rejected":
                return {
                    "kind": "tool_rejected",
                    "session_id": session_id,
                    "call_id": call_id,
                    "tool": name,
                    "args": body.get("args"),
                    "reason": outcome_payload.get("reason") or None,
                }
            if outcome in CURSOR_TOOL_FAILURE_OUTCOMES:
                return {
                    "kind": "tool_finished",
                    "session_id": session_id,
                    "call_id": call_id,
                    "tool": name,
                    "args": body.get("args"),
                    "result": outcome_payload,
                    "exit_code": _cursor_tool_exit_code(
                        outcome_payload,
                        default=1,
                    ),
                }
            # Measured on CLI 2026.11.22. A call that left its work running names
            # the reason in `backgroundReason`: a shell command started in the
            # background or moved there at its timeout (`shellId`), a sub-agent
            # started in the background (`agentId`). A sub-agent that ran in the
            # foreground has the reason `..._UNSPECIFIED`, a command that ended
            # has none. An `await` call that found the work ended reports
            # `complete` with its `taskId`.
            background_reason = outcome_payload.get("backgroundReason")
            started = (
                _cursor_background_task_id(outcome_payload.get("shellId"))
                or _cursor_background_task_id(outcome_payload.get("agentId"))
                if isinstance(background_reason, str)
                and background_reason
                and not background_reason.endswith("_UNSPECIFIED")
                else None
            )
            awaited = outcome_payload.get("complete")
            ended = (
                _cursor_background_task_id(awaited.get("taskId"))
                if isinstance(awaited, dict)
                else None
            )
            return {
                "kind": "tool_finished",
                "session_id": session_id,
                "call_id": call_id,
                "tool": name,
                "args": body.get("args"),
                "result": outcome_payload,
                "exit_code": _cursor_tool_exit_code(
                    outcome_payload,
                    default=0,
                ),
                **({"background_task_started": started} if started else {}),
                **({"background_task_ended": ended} if ended else {}),
            }
        raise CursorEventParseError("unrecognized tool_call subtype")

    if event_type == "assistant":
        message = event.get("message") or {}
        if not isinstance(message, dict):
            raise CursorEventParseError("assistant message must be an object")
        content = message.get("content") or []
        if not isinstance(content, list):
            raise CursorEventParseError("assistant content must be a list")
        parts = [
            part.get("text", "")
            for part in content
            if isinstance(part, dict) and part.get("type") == "text"
        ]
        return {
            "kind": "assistant_text",
            "session_id": session_id,
            "text": "".join(parts),
        }

    if event_type == "result":
        if not session_id:
            raise CursorEventParseError("result missing session_id")
        subtype = event.get("subtype")
        is_error = event.get("is_error")
        result_text = event.get("result", "")
        if subtype not in {"success", "error"}:
            raise CursorEventParseError("unrecognized result subtype")
        if not isinstance(is_error, bool):
            raise CursorEventParseError("result is_error must be a boolean")
        if (subtype == "success") == is_error:
            raise CursorEventParseError(
                "result subtype and is_error disagree"
            )
        if not isinstance(result_text, str):
            raise CursorEventParseError("result text must be a string")
        return {
            "kind": "turn_finished",
            "session_id": session_id,
            "is_error": is_error,
            "result_text": result_text,
            "duration_ms": event.get("duration_ms"),
            "usage": _normalize_cursor_usage(event.get("usage")),
        }

    raise CursorEventParseError("unrecognized Cursor stream event type")


def parse_cursor_models_list(output: str) -> list[dict[str, Any]]:
    """Parse Cursor's ``--list-models`` plain-text output.

    Unlike Claude/Codex, this is not JSON - one "id - display name" pair per
    line, with a header line, a blank-line-separated footer tip, and no
    other structure. The model matching the id "auto" is Cursor's own
    server-side model router, not a concrete model; every other line is a
    concrete selectable model.
    """
    models: list[dict[str, Any]] = []
    for raw_line in output.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("Available models") or line.startswith("Tip:"):
            continue
        if " - " not in line:
            continue
        model_id, _, label = line.partition(" - ")
        model_id = model_id.strip()
        label = label.strip()
        # Real captured formats have varied by CLI version: "(current,
        # default)" and, later, plain "(default)". Match "default" as a
        # word inside a trailing parenthetical rather than one exact phrase.
        default_match = re.search(r"\(\s*[^)]*\bdefault\b[^)]*\)\s*$", label, re.IGNORECASE)
        is_default = default_match is not None
        if default_match:
            label = label[: default_match.start()].strip()
        models.append({
            "id": model_id,
            "label": label,
            "is_router": model_id == "auto",
            "is_default": is_default,
        })
    return models


CURSOR_PERMISSION_MODES = ("default", "full_access", "plan")


def cursor_permission_flags(mode: str) -> list[str]:
    """Translate a single-enum permission mode (matching the precedent set by
    AgentsDock's ClaudePermissionMenu.tsx - one user-chosen mode per session,
    not a server-hardcoded default) into real Cursor CLI flags.

    ``--trust`` acknowledges workspace trust but does not override Cursor's
    global/project permission configuration. ``--force`` auto-allows commands
    except operations explicitly denied by Cursor configuration. Interactive
    auto-review is deliberately unavailable because this headless runner
    cannot answer approval prompts.
    """
    if mode == "plan":
        return ["--trust", "--mode", "plan"]
    if mode == "full_access":
        return ["--trust", "--force", "--approve-mcps", "--sandbox", "disabled"]
    # "default" and any unrecognized mode use Cursor's configured permissions
    # without force. This is not an interactive "ask" mode and clients must
    # not label it as one.
    return ["--trust"]


def build_cursor_cmd(
    sess: dict[str, Any],
    *,
    cursor_bin: str = "cursor-agent",
) -> list[str]:
    """Build one Cursor CLI argv from a session dict and composed prompt.

    The prompt is deliberately supplied over stdin by the runner. Cursor's
    documented headless mode accepts piped input, and keeping generated policy,
    user text, and scoped authority out of argv prevents same-user process
    listings from exposing the complete composed prompt.
    """
    cmd = [cursor_bin, "-p", "--output-format", "stream-json"]
    resume_id = sess.get("cursor_session_id")
    if resume_id:
        cmd += ["--resume", str(resume_id)]
    # Reuses the generic "model" field (same one Claude/Codex sessions use)
    # rather than a cursor-specific field - already fully wired through
    # CreateSessionRequest/UpdateSessionRequest with no schema changes
    # needed, and matches the client's existing reset-on-backend-switch
    # behavior (`updateSession(id, { backend, model: null, effort: null })`).
    model = sess.get("model")
    if model:
        cmd += ["--model", str(model)]
    if sess.get("_cursor_single_turn") is True:
        cmd.append("--single-turn")
    cmd += cursor_permission_flags(str(sess.get("cursor_permission_mode") or "full_access"))
    return cmd


# The body of the stand-in that cursor_shell_environment gives the CLI as its shell. The command string is the
# argument after the option group that holds `c` (`-c`, `-ilc`), which is how the CLI calls its shell; a call
# of any other form runs unchanged. The lines of $restore go before the command string, where they run after
# the shell's start-up files: HOME as the stand-in was started with it, if it had one, and at the end of PATH
# the entries it was started with that the start-up files left out. The order the start-up files gave PATH is
# kept: what a command name resolved to before, it still resolves to. `builtin` and `[[` as in the CLI's own
# command strings: an interactive shell may have aliased or redefined the names of commands. `${name-}`: a
# start-up file may have set `nounset` and unset PATH, and a reference to an unset name then ends the command.
CURSOR_SHELL_STAND_IN = """\
restore='[[ -z ${__agentsdock_home-} ]] || HOME=$__agentsdock_home
__agentsdock_path=${__agentsdock_path-}:
while [[ -n $__agentsdock_path ]]; do
  __agentsdock_entry=${__agentsdock_path%%:*}
  __agentsdock_path=${__agentsdock_path#*:}
  [[ -z $__agentsdock_entry || :${PATH-}: == *":${__agentsdock_entry}:"* ]] || PATH=${PATH:+${PATH}:}$__agentsdock_entry
done
builtin export HOME PATH
builtin unset __agentsdock_home __agentsdock_path __agentsdock_entry'
state=option
for argument do
  shift
  case $state:$argument in
  option:[-+][oO]) state=name ;;
  option:--) state=done ;;
  option:--*) ;;
  option:-*c*) state=command ;;
  option:[-+]*) ;;
  name:*) state=option ;;
  command:[-+]*) state=done ;;
  command:*)
    state=done
    __agentsdock_home=$HOME __agentsdock_path=$PATH
    export __agentsdock_home __agentsdock_path
    argument="$restore
$argument" ;;
  *) state=done ;;
  esac
  set -- "$@" "$argument"
done
case ${__AGENTSDOCK_CURSOR_GIT_SSH_ACTION-} in
unset) unset GIT_SSH_COMMAND ;;
restore) GIT_SSH_COMMAND=${__AGENTSDOCK_CURSOR_ORIG_GIT_SSH_COMMAND-}; export GIT_SSH_COMMAND ;;
esac
case ${__AGENTSDOCK_CURSOR_GIT_CONFIG_ACTION-} in
unset) unset GIT_CONFIG_PARAMETERS ;;
restore) GIT_CONFIG_PARAMETERS=${__AGENTSDOCK_CURSOR_ORIG_GIT_CONFIG_PARAMETERS-}; export GIT_CONFIG_PARAMETERS ;;
esac
unset __AGENTSDOCK_CURSOR_GIT_SSH_ACTION __AGENTSDOCK_CURSOR_ORIG_GIT_SSH_COMMAND __AGENTSDOCK_CURSOR_GIT_CONFIG_ACTION __AGENTSDOCK_CURSOR_ORIG_GIT_CONFIG_PARAMETERS
exec "$real" "$@"
"""


CURSOR_PLUGIN_GIT_SSH_COMMAND = "ssh -o ConnectTimeout=8 -o ConnectionAttempts=1"
CURSOR_PLUGIN_GIT_HTTP_LOW_SPEED_LIMIT = 1000
CURSOR_PLUGIN_GIT_HTTP_LOW_SPEED_TIME_SECONDS = 20
_CURSOR_GIT_LOW_SPEED_LIMIT_RE = re.compile(
    r"(?:^|[\s'\"])http\.lowspeedlimit\s*=",
    re.IGNORECASE,
)
_CURSOR_GIT_LOW_SPEED_TIME_RE = re.compile(
    r"(?:^|[\s'\"])http\.lowspeedtime\s*=",
    re.IGNORECASE,
)


def cursor_plugin_git_environment(
    env: dict[str, str],
    *,
    restore_in_shell: bool = False,
) -> dict[str, str]:
    """Return environment entries that bound git network stalls during Cursor CLI startup plugin sync.

    # load-bearing: Cursor CLI (observed on 2026.12.02-8b70b6c) syncs enabled marketplace
    # plugins before emitting its first stream-json init line, with marketplace plugins
    # unconditionally enabled and no wait budget on plugin skill loading. Its git helper
    # tries SSH first (appending ``-oBatchMode=yes`` to ``GIT_SSH_COMMAND`` without a
    # ``ConnectTimeout``) and merges ``GIT_CONFIG_PARAMETERS`` without ``http.lowSpeed*``
    # (using a 30-minute remote timeout on fetches). When its 30 s ``ls-remote`` timeout
    # kills a hung SSH process, it treats the killed error as budget-exhausted and skips
    # the HTTPS fallback. Bounding SSH connect to 8 s forces a clean non-killed exit well
    # under 30 s so HTTPS fallback runs; bounding HTTP low-speed stalls to 20 s lets Cursor
    # fall back from its Origin mirror to GitHub, cached plugin revisions, or skipping the
    # failed plugin instead of hitting AgentsDock's startup timeout.
    #
    # When ``restore_in_shell`` is True, ``CURSOR_SHELL_STAND_IN`` restores the caller's
    # original ``GIT_SSH_COMMAND`` and ``GIT_CONFIG_PARAMETERS`` before running tool shells
    # or hooks so user git commands are unaffected.
    """
    updates: dict[str, str] = {}
    if not (env.get("GIT_SSH_COMMAND") or "").strip():
        updates["GIT_SSH_COMMAND"] = CURSOR_PLUGIN_GIT_SSH_COMMAND
        if restore_in_shell:
            if "GIT_SSH_COMMAND" in env:
                updates["__AGENTSDOCK_CURSOR_GIT_SSH_ACTION"] = "restore"
                updates["__AGENTSDOCK_CURSOR_ORIG_GIT_SSH_COMMAND"] = env["GIT_SSH_COMMAND"]
            else:
                updates["__AGENTSDOCK_CURSOR_GIT_SSH_ACTION"] = "unset"

    existing_params = (env.get("GIT_CONFIG_PARAMETERS") or "").strip()
    added_params: list[str] = []
    if not _CURSOR_GIT_LOW_SPEED_LIMIT_RE.search(existing_params):
        added_params.append(f"'http.lowSpeedLimit={CURSOR_PLUGIN_GIT_HTTP_LOW_SPEED_LIMIT}'")
    if not _CURSOR_GIT_LOW_SPEED_TIME_RE.search(existing_params):
        added_params.append(f"'http.lowSpeedTime={CURSOR_PLUGIN_GIT_HTTP_LOW_SPEED_TIME_SECONDS}'")
    if added_params:
        updates["GIT_CONFIG_PARAMETERS"] = (
            f"{existing_params} {' '.join(added_params)}"
            if existing_params
            else " ".join(added_params)
        )
        if restore_in_shell:
            if "GIT_CONFIG_PARAMETERS" in env:
                updates["__AGENTSDOCK_CURSOR_GIT_CONFIG_ACTION"] = "restore"
                updates["__AGENTSDOCK_CURSOR_ORIG_GIT_CONFIG_PARAMETERS"] = env["GIT_CONFIG_PARAMETERS"]
            else:
                updates["__AGENTSDOCK_CURSOR_GIT_CONFIG_ACTION"] = "unset"
    return updates


def cursor_shell_environment(env: dict[str, str], state_dir: Path) -> dict[str, str]:
    """Return the environment change that keeps a Cursor run's HOME and PATH entries through its shells'
    start-up files.

    The CLI (observed on 2026.11.22) runs every tool command and every hook in a shell whose state it first
    takes from an interactive login shell (``-ilc``). A start-up file that sets HOME or PATH there replaces
    what the server passed, for every command and hook of the run: a hook then looks for its files under
    another home. The CLI takes its shell from SHELL when that names zsh or bash, and otherwise runs the first
    of zsh and bash on PATH. It is given a stand-in of that name as SHELL, which runs that same shell: the
    start-up files still run, and what they add stays.

    The stand-in is one file per kind of shell under ``state_dir``, written when it is not there with this
    content: no run owns it and none removes it. Nothing is changed (``{}``) where a stand-in cannot be the
    shell the CLI would have run, or cannot be written.
    """
    kinds = ("zsh", "bash")
    shell = env.get("SHELL") or ""
    name = next((kind for kind in kinds if kind in shell), None)
    if name:
        # load-bearing: only a SHELL that is an executable here. One forwarded from another machine may name
        # no file, and the stand-in would then run nothing.
        real = shutil.which(shell, path=env.get("PATH"))
    else:
        name, real = next(
            ((kind, found) for kind in kinds if (found := shutil.which(kind, path=env.get("PATH")))),
            (None, None),
        )
    if not real:
        return {}
    # Resolved: the CLI starts SHELL from the chat's working directory, not from this process's.
    stand_in = state_dir.resolve() / "cursor-shell" / name
    # load-bearing: the CLI reads the kind of shell off the whole path, zsh first. In a directory whose own
    # path names the other shell it would call this stand-in with that shell's arguments.
    if next(kind for kind in kinds if kind in str(stand_in)) != name:
        return {}
    # load-bearing: SHELL is this stand-in already, in a process that was started with a run's environment.
    # Written in as the shell to run, the stand-in would run itself without end.
    if Path(real).resolve() == stand_in.resolve():
        return {}
    script = (
        f"#!/bin/sh\nreal={shlex.quote(real)}\n"
        # The shell and its commands get SHELL as the server passed it, not this file.
        + (f"SHELL={shlex.quote(env['SHELL'])}\n" if "SHELL" in env else "unset SHELL\n")
        + CURSOR_SHELL_STAND_IN
    )
    written = stand_in.with_name(f"{name}.{uuid.uuid4().hex}")
    try:
        stand_in.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        if not stand_in.is_file() or stand_in.read_text(encoding="utf-8") != script:
            # load-bearing: replaced in one step. Another run's CLI may start this file at any moment.
            written.write_text(script, encoding="utf-8")
            written.chmod(0o700)
            written.replace(stand_in)
        elif not stand_in.stat().st_mode & 0o100:
            # load-bearing: by the mode, not by os.access: on a directory mounted noexec that stays false,
            # and every run would change the file's mode again.
            stand_in.chmod(0o700)
    except OSError:
        # The state directory cannot be written now (full, read-only): the CLI is started as it was.
        written.unlink(missing_ok=True)
        return {}
    # load-bearing: from a directory mounted noexec the CLI could not start any shell.
    return {"SHELL": str(stand_in)} if os.access(stand_in, os.X_OK) else {}


def parse_cursor_auth_status(
    status_output: str,
    *,
    executable_name: str = "cursor-agent",
) -> dict[str, Any]:
    """Parse Cursor ``status`` output into a ready/unauthenticated
    shape matching the vocabulary /api/runtime/catalog already reports for
    Claude and Codex (ready, missing, unauthenticated, error).
    """
    text = CURSOR_ANSI_ESCAPE_RE.sub("", status_output).strip()
    lower = text.lower()
    if any(marker in lower for marker in (
        "not logged in",
        "not authenticated",
        "authentication required",
        "login required",
    )):
        return {
            "state": "unauthenticated",
            "action": (
                f"Run '{executable_name} login', or set CURSOR_API_KEY."
            ),
        }
    if re.search(
        r"(?:is_?authenticated|authenticated)\s*[\":=]*\s*false\b",
        lower,
    ):
        return {
            "state": "unauthenticated",
            "action": (
                f"Run '{executable_name} login', or set CURSOR_API_KEY."
            ),
        }
    logged_in_match = re.search(
        r"(?:^|\n)\s*(?:✓\s*)?logged in as\s+([^\r\n]+)",
        text,
        re.IGNORECASE,
    )
    if logged_in_match:
        email = logged_in_match.group(1).strip()
        return {"state": "ready", "email": email or None}
    if re.search(
        r"(?:is_?authenticated|authenticated)\s*[\":=]*\s*true\b",
        lower,
    ) or re.search(r"(?:^|\n)\s*authenticated\s*$", lower):
        return {"state": "ready", "email": None}
    return {"state": "error", "message": text}


# Cursor reports a free-form "Subscription Tier" value. Only explicit free
# labels lock named models; unknown/future paid labels remain usable and Cursor
# itself returns the authoritative model-access error when necessary.
CURSOR_EXPLICIT_FREE_TIERS = {"free", "hobby", "individual free"}


def parse_cursor_account_tier(about_output: str) -> str | None:
    """Parse ``agent about``'s table output for the ``Subscription Tier`` row.

    Real captured output (2026.08.11-e8db854, authenticated):
        About Cursor CLI

        CLI Version         2026.08.11-e8db854
        Model               Claude Sonnet 5 300K High
        Subscription Tier   Pro
        OS                  darwin (arm64)
        ...

    Returns the raw tier string (e.g. "Pro") verbatim, or None if the row
    isn't present (older CLI, or output shape changed).
    """
    for raw_line in about_output.splitlines():
        match = re.match(
            r"^\s*subscription\s+tier\s*(?::\s*|\s+)(.*?)\s*$",
            raw_line,
            re.IGNORECASE,
        )
        if match:
            return match.group(1).strip() or None
    return None


def parse_cursor_cli_version(version_output: str) -> tuple[int, int, int] | None:
    """Parse ``agent about`` or ``agent --version`` into ``(year, month, day)``."""
    cleaned_lines = [
        CURSOR_ANSI_ESCAPE_RE.sub("", raw_line).strip()
        for raw_line in str(version_output or "").splitlines()
    ]
    for line in cleaned_lines:
        match = re.match(
            r"^cli\s+version\s*(?::\s*|\s+)(\d{4})\.(\d{1,2})\.(\d{1,2})(?:\b|-|$)",
            line,
            re.IGNORECASE,
        )
        if match:
            return int(match.group(1)), int(match.group(2)), int(match.group(3))
    for line in cleaned_lines:
        match = re.match(
            r"^(?:(?:cursor-agent|agent)\s+)?v?(\d{4})\.(\d{1,2})\.(\d{1,2})(?:\b|-|$)",
            line,
            re.IGNORECASE,
        )
        if match:
            return int(match.group(1)), int(match.group(2)), int(match.group(3))
    return None


def cursor_account_is_free_tier(tier: str | None) -> bool:
    """True only for an explicit Cursor free-tier label.

    ``agent about`` may report service accounts, API-key users, or future paid
    plans with an unfamiliar label. Treating every unknown as free silently
    disabled named models for paying users; Cursor remains the final authority
    if an account cannot use a selected model.
    """
    clean = re.sub(r"[^a-z0-9]+", " ", str(tier or "").strip().lower()).strip()
    return clean in CURSOR_EXPLICIT_FREE_TIERS
