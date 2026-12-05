"""Read-only Cursor CLI discovery (verified with 2026.09.18).

Only the CLI's metadata and plaintext user-facing JSONL export are read. Never
open conversation blobs, decrypt data, invoke the CLI, or migrate native stores.
Cursor IDE and cloud histories are different formats and are not advertised.

The writes are ``copy_session`` and ``copy_subagent_session`` (verified with
2026.11.22): copies of a session's or sub-agent's store under another id,
whose blob pages SQLite copies undecoded. The original store is only read.

A chat's rewind (verified with 2026.11.22) is one reader of conversation
blobs, and only of that chat's own session: ``prompt_roots`` reads its root
blobs and the messages the latest root lists, to place a turn whose root was
not recorded. ``latest_root_blob_id`` reads the store's metadata only, and
``has_blob`` looks up one blob id.

A chat's subagent snapshot (verified with 2026.11.22) reads the metadata of the
stores beside the chat's own and the plaintext JSONL transcript of each of its
sub-agents: ``subagent_transcripts`` finds them. When a sub-agent is cut off
mid-step, ``subagent_progress_summary`` also inspects the sub-agent's own
latest root blob for any in-flight tool call that has not yet been written to
its transcript.
"""
from __future__ import annotations

from collections import deque
from contextlib import ExitStack, closing, suppress
from dataclasses import dataclass
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
import sqlite3
import stat
import time
import unicodedata
from typing import Any, Iterable, Iterator

MAX_METADATA_BYTES = 64 * 1024
MAX_SCAN_ENTRIES = 10_000
MAX_TRANSCRIPT_TAIL_BYTES = 32 * 1024 * 1024
SQLITE_BACKUP_TIMEOUT_SECONDS = 5.0
SUBAGENT_STEP_ALLOWLIST_KEYS = ("description", "pattern", "glob_pattern", "path", "toolName")
IDENTIFIER = re.compile(r"[A-Za-z0-9][A-Za-z0-9._:-]{0,255}")
# A root blob starts with one entry per message of the conversation, in order: the bytes 0a 20,
# then the 32-byte id of the message's blob.
ROOT_ENTRIES = re.compile(rb"(?:\x0a\x20.{32})*", re.DOTALL)


def native_title(value: object) -> str | None:
    """Bound display metadata before choosing between native naming sources.

    Cursor's default is New Agent. Other names (including a user's literal
    'New chat' or 'Untitled') are not generic AgentsDock placeholders here.
    """
    if not isinstance(value, str) or len(value) > 4096:
        return None
    clean = " ".join("".join(
        character for character in value
        if character.isspace()
        or unicodedata.category(character) not in {"Cc", "Cf", "Cs"}
    ).split())[:120]
    return clean if clean and clean.casefold() != "new agent" else None


def config_root(cwd: str | None = None) -> Path:
    config = os.environ.get("CURSOR_CONFIG_DIR", "").strip()
    xdg = os.environ.get("XDG_CONFIG_HOME", "").strip()
    root = Path(config) if config else Path(xdg) / "cursor" if xdg else Path.home() / ".cursor"
    return Path(os.path.abspath(root if root.is_absolute() else Path(cwd or os.getcwd()) / root))


def data_root(cwd: str) -> Path:
    data = os.environ.get("CURSOR_DATA_DIR", "").strip()
    root = Path(data) if data else Path.home() / ".cursor"
    return Path(os.path.abspath(root if root.is_absolute() else Path(cwd) / root))


def project_slug(cwd: str) -> str:
    # Cursor utils/dist/workspace-paths.js; do not guess a cwd by reversing it.
    return re.sub(r"-+", "-", re.sub(r"[^a-zA-Z0-9]", "-", cwd)).strip("-")


def safe_path(path: Path, root: Path) -> bool:
    """Do not follow symlinks beneath the configured native root."""
    try:
        relative = path.relative_to(root)
        if ".." in relative.parts or root.is_symlink():
            return False
        current = root
        for part in relative.parts:
            current = current / part
            if current.is_symlink():
                return False
        return True
    except (OSError, ValueError):
        return False


def _read_sidecar(path: Path, root: Path) -> tuple[str, dict | None]:
    if not safe_path(path, root):
        return "invalid", None
    try:
        descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        return "missing", None
    except OSError:
        return "invalid", None
    try:
        with os.fdopen(descriptor, "rb") as stream:
            if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
                return "invalid", None
            raw = stream.read(MAX_METADATA_BYTES + 1)
    except OSError:
        return "invalid", None
    if len(raw) > MAX_METADATA_BYTES:
        return "invalid", None
    try:
        value = json.loads(raw)
    except (UnicodeDecodeError, json.JSONDecodeError):
        # load-bearing: Cursor CLI overwrites meta.json non-atomically (O_TRUNC), so a crash or
        # node preemption can leave a 0-byte or half-written regular file while store.db and the
        # JSONL transcript remain intact. Only bounded regular files are eligible for recovery.
        return "corrupt", None
    except (ValueError, RecursionError):
        return "invalid", None
    return ("ok", value) if isinstance(value, dict) else ("invalid", None)


def read_json(path: Path, root: Path) -> dict | None:
    status, value = _read_sidecar(path, root)
    return value if status == "ok" else None


def _valid_cwd(cwd: object) -> str | None:
    if (
        not isinstance(cwd, str)
        or not cwd
        or len(cwd) > 16384
        or any(ord(char) < 32 or ord(char) == 127 for char in cwd)
        or not Path(cwd).is_absolute()
        or os.path.normpath(cwd) != cwd
    ):
        return None
    return cwd


def _trusted_workspace_buckets(root: Path, known_cwds: Iterable[str] = ()) -> dict[str, str]:
    """Map md5(cwd) -> verified cwd from caller hints and Cursor's .workspace-trusted files.

    Called lazily only when a bucket actually contains a corrupt/truncated meta.json. Never
    reverses a project slug; every returned path is cryptographically verified by its MD5 bucket.
    """
    buckets: dict[str, str] = {}

    def _register(raw: object) -> None:
        if not isinstance(raw, str) or not raw:
            return
        candidates = [raw]
        try:
            real = os.path.realpath(raw)
            if real != raw:
                candidates.append(real)
        except OSError:
            pass
        for candidate in candidates:
            normalized = _valid_cwd(candidate)
            if normalized is None:
                continue
            try:
                bucket = hashlib.md5(normalized.encode(), usedforsecurity=False).hexdigest()
                if bucket in buckets:
                    continue
                if Path(normalized).is_dir() and config_root(normalized).absolute() == root.absolute():
                    buckets[bucket] = normalized
            except (OSError, ValueError):
                continue

    for cwd in known_cwds:
        _register(cwd)

    data = data_root(os.getcwd())
    projects = data / "projects"
    if safe_path(projects, data):
        remaining = MAX_SCAN_ENTRIES
        try:
            with os.scandir(projects) as entries:
                for entry in entries:
                    remaining -= 1
                    if remaining < 0:
                        break
                    if not entry.is_dir(follow_symlinks=False):
                        continue
                    trusted = read_json(Path(entry.path) / ".workspace-trusted", data)
                    if trusted is not None:
                        _register(trusted.get("workspacePath"))
        except OSError:
            pass
    return buckets


def store_metadata(database: Path, root: Path) -> dict | None:
    if not safe_path(database, root) or not database.is_file():
        return None
    try:
        connection = sqlite3.connect(database.resolve().as_uri() + "?mode=ro", uri=True, timeout=0.05)
        try:
            connection.execute("PRAGMA query_only = ON")
            connection.execute("PRAGMA trusted_schema = OFF")
            connection.set_progress_handler(lambda: 1, 10000)
            row = connection.execute(
                "SELECT substr(value, 1, 32769) FROM meta WHERE key = '0' AND typeof(value) = 'text'",
            ).fetchone()
        finally:
            connection.close()
        if not row or len(row[0]) > 32768:
            return None
        value = json.loads(bytes.fromhex(row[0]))
        if not isinstance(value, dict):
            return None
        # Do not return encryption keys, root blobs, or unrelated metadata.
        subagent = value.get("subagentInfo")
        raw_created = value.get("createdAt")
        created_at_ms: int | None = None
        if (
            isinstance(raw_created, (int, float))
            and not isinstance(raw_created, bool)
            and math.isfinite(raw_created)
            and raw_created > 0
        ):
            # Verified with Cursor CLI 2026.11.22: createdAt is Unix epoch milliseconds.
            # Convert positive epoch seconds (< 1e11) to milliseconds; never fall back to mtime.
            created_at_ms = int(raw_created * 1000) if raw_created < 100_000_000_000 else int(raw_created)
        has_root_blob: bool | None = (
            bool(isinstance(value.get("latestRootBlobId"), str) and value["latestRootBlobId"].strip())
            if "latestRootBlobId" in value
            else None
        )
        return {
            "id": value.get("agentId"), "title": value.get("name"),
            "is_subagent": subagent is not None,
            "created_at_ms": created_at_ms,
            **({"has_root_blob": has_root_blob} if has_root_blob is not None else {}),
            # A sub-agent's type, the `task` tool call that started it, and the session whose transcript
            # directory holds its transcript.
            **({
                "type_name": subagent.get("typeName"), "tool_call_id": subagent.get("toolCallId"),
                "root_parent_id": subagent.get("rootParentAgentId"),
            } if isinstance(subagent, dict) else {}),
        }
    except (OSError, ValueError, RecursionError, sqlite3.Error):
        return None


def subagent_transcripts(
    cwd: str,
    seen: dict[str, dict],
    *,
    preferred_root_parent_id: str | None = None,
    allowed_root_parent_ids: set[str] | frozenset[str] | None = None,
) -> dict[str, tuple[dict, Path]]:
    """The sub-agents of the sessions in ``cwd`` (verified with 2026.11.22): each one's store metadata and
    transcript, under the id of the `task` tool call that started it and under its own id (a `task` call that
    resumes a sub-agent names it). The CLI creates a sub-agent's store within a second of the call.

    The CLI appends one row to the transcript for each step of the sub-agent once the step's tool calls have
    returned, so it can be read while the sub-agent runs. ``seen`` keeps what was read of each store between
    calls: its metadata is written once, and a caller that polls then opens only the stores created since its
    last call. When ``preferred_root_parent_id`` is given and multiple stores share a ``tool_call_id`` (after
    a rewind copied a sub-agent store for a forked conversation), the store belonging to that parent wins.
    When ``allowed_root_parent_ids`` is given, only stores whose ``root_parent_id`` belongs to that set are
    returned (``seen`` still caches every store's metadata so polling does not re-open foreign stores).
    """
    # The CLI files a working directory under its path with symbolic links resolved (measured with 2026.11.22:
    # a chat in /tmp/... on macOS has its stores and transcripts under /private/tmp/...).
    cwd = os.path.realpath(cwd)
    root = config_root(cwd)
    bucket = root / "chats" / hashlib.md5(cwd.encode(), usedforsecurity=False).hexdigest()
    try:
        with os.scandir(bucket) as entries:
            names = [entry.name for entry in entries if IDENTIFIER.fullmatch(entry.name)]
    except OSError:
        return {}
    found: dict[str, tuple[dict, Path]] = {}
    for name in names:
        key = f"{bucket}/{name}"
        if key not in seen:
            metadata = store_metadata(bucket / name / "store.db", root)
            if metadata is None:
                # Not written yet, or not a store: read again at the next call.
                continue
            parent = metadata.get("root_parent_id")
            data = data_root(cwd)
            transcript = (
                data / "projects" / project_slug(cwd) / "agent-transcripts" / parent / "subagents" / f"{name}.jsonl"
                if metadata["id"] == name and isinstance(parent, str) and IDENTIFIER.fullmatch(parent) else None
            )
            seen[key] = {**metadata, "transcript": transcript if transcript is not None and safe_path(transcript, data) else None}
        metadata = seen[key]
        if (
            allowed_root_parent_ids is not None
            and metadata.get("root_parent_id") not in allowed_root_parent_ids
        ):
            continue
        if metadata["transcript"] is not None:
            found[name] = (metadata, metadata["transcript"])
            # A store of a CLI whose metadata names no call is still found by its id.
            if isinstance(call_id := metadata.get("tool_call_id"), str) and call_id:
                existing = found.get(call_id)
                if (
                    existing is None
                    or not preferred_root_parent_id
                    or metadata.get("root_parent_id") == preferred_root_parent_id
                    or existing[0].get("root_parent_id") != preferred_root_parent_id
                ):
                    found[call_id] = found[name]
    return found


def _format_subagent_step(tool_name: object, args: object, cwd: str) -> str | None:
    if not isinstance(tool_name, str) or not tool_name.strip():
        return None
    name = " ".join(tool_name.split())[:48]
    detail = ""
    if isinstance(args, dict):
        # load-bearing: keep the exact allowlist used by build_cursor_subagent_snapshot.
        # Never copy raw shell commands, search queries, prompts, or tool output.
        for key in SUBAGENT_STEP_ALLOWLIST_KEYS:
            value = args.get(key)
            if isinstance(value, str) and value.strip():
                detail = value.strip()
                break
    if detail:
        cwd_prefix = cwd.rstrip("/") + "/"
        if detail.startswith(cwd_prefix):
            detail = detail[len(cwd_prefix):]
        detail = " ".join(detail.split())[:80]
        return f"{name}: {detail}"[:120]
    return name


def _decode_protobuf_varint(data: bytes, pos: int) -> tuple[int, int] | None:
    value = 0
    shift = 0
    while pos < len(data) and shift <= 63:
        byte = data[pos]
        pos += 1
        value |= (byte & 0x7F) << shift
        if not (byte & 0x80):
            return value, pos
        shift += 7
    return None


def _pending_tool_calls_from_root_blob(
    data: bytes,
    cwd: str,
    *,
    completed_call_ids: set[str] | None = None,
) -> list[str]:
    """Read in-flight tool calls stored in protobuf field 4 of a sub-agent's latest root blob."""
    if not isinstance(data, (bytes, bytearray)):
        return []
    pos = ROOT_ENTRIES.match(data).end()
    steps: list[str] = []
    while pos < len(data):
        decoded = _decode_protobuf_varint(data, pos)
        if decoded is None:
            break
        tag, pos = decoded
        field_no = tag >> 3
        wire_type = tag & 0x07
        if wire_type == 0:
            val = _decode_protobuf_varint(data, pos)
            if val is None:
                break
            _, pos = val
        elif wire_type == 1:
            if pos + 8 > len(data):
                break
            pos += 8
        elif wire_type == 2:
            length_info = _decode_protobuf_varint(data, pos)
            if length_info is None:
                break
            length, pos = length_info
            if length < 0 or pos + length > len(data):
                break
            payload = bytes(data[pos:pos + length])
            pos += length
            if field_no == 4:
                try:
                    message = json.loads(payload.decode("utf-8"))
                except (UnicodeDecodeError, ValueError, RecursionError):
                    continue
                if isinstance(message, dict) and message.get("role") == "assistant" and isinstance(message.get("content"), list):
                    for block in message["content"]:
                        if not isinstance(block, dict):
                            continue
                        if block.get("type") not in {"tool-call", "tool_use"}:
                            continue
                        call_id = str(block.get("toolCallId") or block.get("id") or "").strip()
                        if completed_call_ids and call_id and call_id in completed_call_ids:
                            continue
                        step = _format_subagent_step(
                            block.get("toolName") or block.get("name"),
                            block.get("args") if "args" in block else block.get("input"),
                            cwd,
                        )
                        if step and step not in steps:
                            steps.append(step)
        elif wire_type == 5:
            if pos + 4 > len(data):
                break
            pos += 4
        else:
            break
    return steps[:4]


def _bound_completed_steps(steps: list[str]) -> list[str]:
    deduped: list[str] = []
    for step in steps:
        if not deduped or deduped[-1] != step:
            deduped.append(step)
    if len(deduped) > 4:
        return [deduped[0], *deduped[-3:]]
    return deduped


# Exact synthetic error string observed in Cursor CLI 2026.11.22-e9042b2 `store.db` blobs when
# resuming a sub-agent whose Shell call was killed by Stop (SIGTERM):
#   block["result"] == "Error: Shell command was interrupted before it completed. It may still be running."
#   providerOptions.cursor.highLevelToolCallResult == {
#       "output": ["Error: Shell command was interrupted before it completed. It may still be running."],
#       "isError": True,
#       "rawErrorMessages": ["Error: Shell command was interrupted before it completed. It may still be running."],
#   }
_CURSOR_SYNTHETIC_INTERRUPTED_SHELL_ERROR = (
    "error: shell command was interrupted before it completed. it may still be running."
)
# Exact synthetic error template observed in Cursor CLI 2026.11.22-e9042b2 `store.db` blobs when
# resuming a sub-agent interrupted mid-non-Shell tool call (e.g. CallDynamicTool / AwaitShell):
#   "Error: CallDynamicTool was interrupted by the user after 10023ms before it completed."
_CURSOR_SYNTHETIC_INTERRUPTED_TOOL_ERROR_RE = re.compile(
    r"^error: [a-z0-9_.:-]{1,128} was interrupted by the user after \d+ms before it completed\.$",
    re.IGNORECASE,
)


def _is_interrupted_tool_result(msg: dict[str, Any], block: dict[str, Any]) -> bool:
    """Return True only for the exact synthetic Stop/resume interruption shapes observed in Cursor CLI.

    Observed verbatim with Cursor CLI 2026.11.22-e9042b2:
      1. Structured ``providerOptions.cursor.highLevelToolCallResult.output.failure.exitCode == -1``
         (written when Stop terminates an in-flight Shell call).
      2. ``isError == True`` with exact text
         ``"Error: Shell command was interrupted before it completed. It may still be running."``
         (synthesized in ``store.db`` when resuming that stopped sub-agent).
      3. ``isError == True`` with exact non-Shell template
         ``"Error: <ToolName> was interrupted by the user after <N>ms before it completed."``
         (synthesized in ``store.db`` when resuming a sub-agent interrupted mid-tool).

    Intentionally does NOT match generic failure wording (such as ``"The operation was aborted"``,
    ``"the request was cancelled"``, or ``"rebase was interrupted"``) or plain-text ``"Exit code: -1"``
    in stdout so real tool failures and ordinary tool output are never misclassified as interrupted.
    """
    provider_opts = msg.get("providerOptions") if isinstance(msg, dict) else None
    cursor_opts = provider_opts.get("cursor") if isinstance(provider_opts, dict) else None
    if not isinstance(cursor_opts, dict):
        block_opts = block.get("providerOptions")
        cursor_opts = block_opts.get("cursor") if isinstance(block_opts, dict) else None
    high_level = cursor_opts.get("highLevelToolCallResult") if isinstance(cursor_opts, dict) else None
    is_error = bool(
        block.get("isError") is True
        or block.get("is_error") is True
        or (isinstance(high_level, dict) and high_level.get("isError") is True)
    )
    texts: list[str] = []
    if isinstance(high_level, dict):
        hl_output = high_level.get("output")
        if isinstance(hl_output, dict):
            failure = hl_output.get("failure")
            if isinstance(failure, dict) and type(failure.get("exitCode")) is int and failure["exitCode"] == -1:
                return True
        elif isinstance(hl_output, list):
            texts.extend(item for item in hl_output if isinstance(item, str))
        raw_errors = high_level.get("rawErrorMessages")
        if isinstance(raw_errors, list):
            texts.extend(item for item in raw_errors if isinstance(item, str))
    if not is_error:
        return False
    for field in ("result", "content"):
        value = block.get(field)
        if isinstance(value, str):
            texts.append(value)
        elif isinstance(value, list):
            for entry in value:
                if isinstance(entry, dict) and isinstance(entry.get("text"), str):
                    texts.append(entry["text"])
    return any(
        (stripped := text.strip()).lower() == _CURSOR_SYNTHETIC_INTERRUPTED_SHELL_ERROR
        or _CURSOR_SYNTHETIC_INTERRUPTED_TOOL_ERROR_RE.fullmatch(stripped) is not None
        for text in texts
    )


def _extract_user_query_text(content: Any) -> str | None:
    if isinstance(content, str):
        text = content
    elif isinstance(content, list):
        text = "".join(str(block.get("text") or "") for block in content if isinstance(block, dict))
    else:
        return None
    return text if "<user_query>" in text else None


_USER_QUERY_WRAPPER_RE = re.compile(
    r"^\s*(?:<timestamp>[^<>\r\n]{1,128}</timestamp>\s*)?<user_query>(.*?)</user_query>\s*$",
    re.DOTALL,
)


def _normalize_user_query(prompt: str) -> str:
    match = _USER_QUERY_WRAPPER_RE.match(prompt)
    if match:
        return match.group(1).strip()
    return prompt.strip()


def _steps_from_root_blob(
    connection: sqlite3.Connection,
    root_data: bytes,
    cwd: str,
    *,
    target_run_index: int | None = None,
) -> tuple[bool, list[str], list[str]]:
    """Read verified completed (tool-call + non-interrupted tool-result) and in-flight steps.

    Returns ``(has_message_blobs, completed_steps, interrupted_steps)``. When ``has_message_blobs`` is
    True, ``completed_steps`` contains only tool calls that have a matching non-interrupted
    ``tool-result`` blob in ``ROOT_ENTRIES`` (so a step cut off by Stop—whether left without a
    result, marked ``exitCode: -1``, or given Cursor CLI's synthetic interrupted-error result on
    resume before rewind—is reported under ``interrupted_steps``, never ``completed_steps``).
    """
    entries_end = ROOT_ENTRIES.match(root_data).end()
    if entries_end == 0:
        return False, [], _pending_tool_calls_from_root_blob(root_data, cwd)

    messages: list[dict[str, Any]] = []
    for offset in range(0, entries_end, 34):
        blob_id = root_data[offset + 2:offset + 34].hex()
        row = connection.execute("SELECT data FROM blobs WHERE id = ?", (blob_id,)).fetchone()
        if not row or not isinstance(row[0], (bytes, bytearray)):
            continue
        try:
            msg = json.loads(row[0])
        except (UnicodeDecodeError, ValueError, RecursionError):
            continue
        if isinstance(msg, dict):
            messages.append(msg)

    if not messages:
        return False, [], _pending_tool_calls_from_root_blob(root_data, cwd)

    run_index = -1
    last_prompt: str | None = None
    run_calls: list[tuple[str, str]] = []
    call_outcomes: dict[str, str] = {}

    for msg in messages:
        role = msg.get("role")
        content = msg.get("content")
        if role == "user":
            text = _extract_user_query_text(content)
            if text is not None:
                if text != last_prompt:
                    last_prompt = text
                    run_index += 1
                    if target_run_index is None:
                        run_calls = []
                        call_outcomes = {}
                    elif run_index > target_run_index:
                        break
                continue
        if not isinstance(content, list):
            continue
        if target_run_index is not None and 0 <= run_index < target_run_index:
            continue
        if role == "assistant":
            for block in content:
                if not isinstance(block, dict):
                    continue
                if block.get("type") not in {"tool-call", "tool_use"}:
                    continue
                call_id = str(block.get("toolCallId") or block.get("id") or "").strip()
                step = _format_subagent_step(
                    block.get("toolName") or block.get("name"),
                    block.get("args") if "args" in block else block.get("input"),
                    cwd,
                )
                if step:
                    run_calls.append((call_id, step))
        if role in {"tool", "user"}:
            for block in content:
                if not isinstance(block, dict):
                    continue
                if block.get("type") in {"tool-result", "tool_result"}:
                    call_id = str(block.get("toolCallId") or block.get("tool_use_id") or "").strip()
                    if call_id:
                        call_outcomes[call_id] = (
                            "interrupted" if _is_interrupted_tool_result(msg, block) else "completed"
                        )

    completed_call_ids = {cid for cid, outcome in call_outcomes.items() if outcome == "completed"}
    completed_raw: list[str] = []
    interrupted_steps: list[str] = []
    for call_id, step in run_calls:
        if call_id and call_id in completed_call_ids:
            completed_raw.append(step)
        elif step not in interrupted_steps:
            interrupted_steps.append(step)
    for pending_step in _pending_tool_calls_from_root_blob(root_data, cwd, completed_call_ids=completed_call_ids):
        if pending_step not in interrupted_steps:
            interrupted_steps.append(pending_step)
    return True, _bound_completed_steps(completed_raw), interrupted_steps[:4]


def _transcript_user_query_prompt(row: dict[str, Any]) -> str | None:
    if row.get("role") != "user":
        return None
    message = row.get("message")
    content = message.get("content") if isinstance(message, dict) else row.get("content")
    return _extract_user_query_text(content)


def _completed_steps_from_transcript(
    transcript: Path,
    data_dir: Path,
    cwd: str,
    *,
    target_run_index: int | None = None,
    interrupted_steps: list[str] | None = None,
    interrupted_out: list[str] | None = None,
) -> list[str]:
    if not safe_path(transcript, data_dir):
        return []
    first_step: str | None = None
    recent_steps: deque[str] = deque(maxlen=8)
    last_step: str | None = None
    total_steps = 0
    last_prompt: str | None = None
    run_index = -1
    saw_tool_results = False
    run_entries: list[tuple[str, str]] = []
    call_outcomes: dict[str, str] = {}
    try:
        descriptor = os.open(transcript, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(descriptor, "rb") as stream:
            st = os.fstat(stream.fileno())
            if not stat.S_ISREG(st.st_mode):
                return []
            if target_run_index is None and st.st_size > MAX_TRANSCRIPT_TAIL_BYTES:
                stream.seek(st.st_size - MAX_TRANSCRIPT_TAIL_BYTES)
                stream.readline()
            for raw_line in stream:
                if not raw_line.strip():
                    continue
                try:
                    row = json.loads(raw_line)
                except (ValueError, RecursionError):
                    continue
                if not isinstance(row, dict):
                    continue
                prompt = _transcript_user_query_prompt(row)
                if prompt is not None:
                    # Match build_cursor_subagent_snapshot's run boundary rule: Cursor CLI can repeat
                    # the same prompt row inside a single run after a context row.
                    if prompt != last_prompt:
                        last_prompt = prompt
                        run_index += 1
                        if target_run_index is None:
                            first_step = None
                            recent_steps.clear()
                            last_step = None
                            total_steps = 0
                            saw_tool_results = False
                            run_entries = []
                            call_outcomes = {}
                        elif run_index > target_run_index:
                            break
                    continue
                if target_run_index is not None and 0 <= run_index < target_run_index:
                    continue
                role = row.get("role")
                message = row.get("message")
                content = message.get("content") if isinstance(message, dict) else row.get("content")
                if not isinstance(content, list):
                    continue
                if role in {"user", "tool"}:
                    msg_dict = message if isinstance(message, dict) else {}
                    for block in content:
                        if isinstance(block, dict) and block.get("type") in {"tool_result", "tool-result"}:
                            saw_tool_results = True
                            tid = str(block.get("tool_use_id") or block.get("toolCallId") or "").strip()
                            if tid:
                                is_interrupted = (
                                    _is_interrupted_tool_result(msg_dict, block)
                                    or _is_interrupted_tool_result(row, block)
                                )
                                call_outcomes[tid] = "interrupted" if is_interrupted else "completed"
                    continue
                if role != "assistant":
                    continue
                for block in content:
                    if isinstance(block, dict) and block.get("type") in {"tool_use", "tool-call"}:
                        step = _format_subagent_step(
                            block.get("name") or block.get("toolName"),
                            block.get("input") if "input" in block else block.get("args"),
                            cwd,
                        )
                        tid = str(block.get("id") or block.get("toolCallId") or "").strip()
                        if step:
                            run_entries.append((tid, step))
                            if step != last_step:
                                if first_step is None:
                                    first_step = step
                                recent_steps.append(step)
                                last_step = step
                                total_steps += 1
    except OSError:
        return []
    if saw_tool_results and run_entries:
        completed_ids = {cid for cid, outcome in call_outcomes.items() if outcome == "completed"}
        verified: list[str] = []
        for tid, step in run_entries:
            if tid and tid in completed_ids:
                verified.append(step)
            elif interrupted_out is not None and step not in interrupted_out:
                interrupted_out.append(step)
        return _bound_completed_steps(verified)
    recent_list = list(recent_steps)
    # In fallback mode (no store.db message blobs), a cut-off step flushed to .jsonl on resume
    # appears at the tail of the run and matches interrupted_steps; never report it as completed.
    if interrupted_steps:
        interrupted_set = set(interrupted_steps)
        while recent_list and recent_list[-1] in interrupted_set:
            recent_list.pop()
            total_steps = max(0, total_steps - 1)
        if total_steps == 0:
            return []
        if first_step is not None and total_steps == 1 and first_step in interrupted_set and not recent_list:
            return []
    if total_steps > 4 and first_step is not None:
        return [first_step, *recent_list[-3:]]
    return recent_list[-4:]


def subagent_progress_summary(
    subagent_id: str,
    cwd: str,
    *,
    transcript: Path | None = None,
    target_run_index: int | None = None,
    expected_root_parent_id: str | None = None,
) -> dict[str, Any]:
    """Summarize completed and in-flight tool steps of a stopped sub-agent (verified with 2026.11.22).

    When ``store.db`` contains readable message blobs under ``latestRootBlobId``, completed steps
    are verified directly against matching ``tool-result`` blobs so an interrupted tool call (even
    one later flushed to ``.jsonl`` on resume before rewind) is never reported as completed. Falls
    back to the plaintext JSONL transcript when message blobs are unavailable. When
    ``expected_root_parent_id`` is given, refuses to read any store or transcript that does not
    belong to that parent conversation. Never raises.
    """
    empty: dict[str, Any] = {"completed_steps": [], "interrupted_steps": []}
    try:
        if not isinstance(subagent_id, str) or not IDENTIFIER.fullmatch(subagent_id):
            return empty
        expected_parent = str(expected_root_parent_id or "").strip() or None
        if expected_parent is not None and not IDENTIFIER.fullmatch(expected_parent):
            return empty
        real_cwd = os.path.realpath(cwd)
        root = config_root(real_cwd)
        data_dir = data_root(real_cwd)
        bucket = root / "chats" / hashlib.md5(real_cwd.encode(), usedforsecurity=False).hexdigest()
        database = bucket / subagent_id / "store.db"
        has_blob_steps = False
        completed_steps: list[str] = []
        interrupted_steps: list[str] = []
        resolved_transcript = transcript
        verified_parent = expected_parent is None
        if safe_path(database, root) and database.is_file():
            try:
                connection = sqlite3.connect(database.resolve().as_uri() + "?mode=ro", uri=True, timeout=0.05)
                try:
                    connection.execute("PRAGMA query_only = ON")
                    connection.execute("PRAGMA trusted_schema = OFF")
                    meta_row = connection.execute(
                        "SELECT substr(value, 1, 32769) FROM meta WHERE key = '0' AND typeof(value) = 'text'",
                    ).fetchone()
                    if meta_row and len(meta_row[0]) <= 32768:
                        metadata = json.loads(bytes.fromhex(meta_row[0]))
                        if isinstance(metadata, dict):
                            sub_info = metadata.get("subagentInfo")
                            parent = sub_info.get("rootParentAgentId") if isinstance(sub_info, dict) else None
                            if expected_parent is not None:
                                if parent != expected_parent:
                                    return empty
                                verified_parent = True
                            if resolved_transcript is None:
                                if isinstance(parent, str) and IDENTIFIER.fullmatch(parent):
                                    candidate = (
                                        data_dir / "projects" / project_slug(real_cwd)
                                        / "agent-transcripts" / parent / "subagents" / f"{subagent_id}.jsonl"
                                    )
                                    if safe_path(candidate, data_dir):
                                        resolved_transcript = candidate
                            root_blob_id = metadata.get("latestRootBlobId")
                            if isinstance(root_blob_id, str) and root_blob_id:
                                blob_row = connection.execute(
                                    "SELECT data FROM blobs WHERE id = ?",
                                    (root_blob_id,),
                                ).fetchone()
                                if blob_row and isinstance(blob_row[0], (bytes, bytearray)):
                                    has_blob_steps, completed_steps, interrupted_steps = _steps_from_root_blob(
                                        connection,
                                        bytes(blob_row[0]),
                                        real_cwd,
                                        target_run_index=target_run_index,
                                    )
                finally:
                    connection.close()
            except (OSError, ValueError, RecursionError, sqlite3.Error):
                pass
        if expected_parent is not None:
            expected_tx = (
                data_dir / "projects" / project_slug(real_cwd)
                / "agent-transcripts" / expected_parent / "subagents" / f"{subagent_id}.jsonl"
            )
            if resolved_transcript is not None:
                if not safe_path(resolved_transcript, data_dir) or resolved_transcript.resolve() != expected_tx.resolve():
                    return empty
            elif not verified_parent:
                if safe_path(expected_tx, data_dir) and expected_tx.is_file():
                    resolved_transcript = expected_tx
                else:
                    return empty
        elif not verified_parent:
            return empty
        if not has_blob_steps:
            jsonl_interrupted: list[str] = []
            completed_steps = (
                _completed_steps_from_transcript(
                    resolved_transcript,
                    data_dir,
                    real_cwd,
                    target_run_index=target_run_index,
                    interrupted_steps=interrupted_steps,
                    interrupted_out=jsonl_interrupted,
                )
                if resolved_transcript is not None else []
            )
            for step in jsonl_interrupted:
                if step not in interrupted_steps:
                    interrupted_steps.append(step)
            interrupted_steps = interrupted_steps[:4]
        return {"completed_steps": completed_steps, "interrupted_steps": interrupted_steps}
    except Exception:
        return empty


@dataclass(frozen=True)
class LocalSession:
    provider_id: str
    cwd: str
    title: str | None
    updated_at: float
    transcript: Path


def read_session(
    directory: Path,
    root: Path,
    *,
    expected_cwd: str | None = None,
    fallback_cwd: str | None = None,
) -> LocalSession | None:
    provider_id = directory.name
    if not IDENTIFIER.fullmatch(provider_id) or not safe_path(directory, root):
        return None
    sidecar_status, sidecar = _read_sidecar(directory / "meta.json", root)
    recovered_sidecar = False
    if sidecar_status == "ok":
        assert sidecar is not None
        if type(sidecar.get("schemaVersion")) is not int or sidecar["schemaVersion"] != 1:
            return None
        if sidecar.get("hasConversation") is not True or sidecar.get("isSubagent") is True:
            return None
        cwd = _valid_cwd(sidecar.get("cwd"))
        if cwd is None:
            return None
        if expected_cwd is not None and cwd != expected_cwd:
            return None
    elif sidecar_status == "corrupt":
        cwd = _valid_cwd(expected_cwd if expected_cwd is not None else fallback_cwd)
        if cwd is None:
            return None
        recovered_sidecar = True
    else:
        return None
    try:
        bucket = hashlib.md5(cwd.encode(), usedforsecurity=False).hexdigest()
        usable = Path(cwd).is_dir() and config_root(cwd).absolute() == root.absolute()
    except (OSError, ValueError):
        return None
    if bucket != directory.parent.name:
        return None
    # CLI resume is workspace-bound. Do not silently substitute DEFAULT_CWD
    # for a vanished temporary project, which would create an unrelated chat.
    if not usable:
        return None
    metadata = store_metadata(directory / "store.db", root)
    if not metadata or metadata["id"] != provider_id or metadata["is_subagent"]:
        return None
    if recovered_sidecar and metadata.get("has_root_blob") is False:
        return None
    # Native configuration and transcript data have independent roots.
    data = data_root(cwd)
    projects = data / "projects"
    slug = project_slug(cwd)
    if not slug:
        return None
    transcript = projects / slug / "agent-transcripts" / provider_id / f"{provider_id}.jsonl"
    if not safe_path(transcript, data):
        return None
    try:
        info = transcript.stat()
        if not stat.S_ISREG(info.st_mode):
            return None
    except OSError:
        return None
    if recovered_sidecar and info.st_size <= 0:
        return None
    updated = sidecar.get("updatedAtMs") if sidecar is not None else None
    timestamp = updated / 1000 if type(updated) is int and 0 < updated < 253402300800000 else info.st_mtime
    title = native_title(metadata["title"]) or (native_title(sidecar.get("title")) if sidecar is not None else None)
    return LocalSession(provider_id, cwd, title, timestamp, transcript)


def _cwd_bucket_candidates(cwd: str | None) -> list[tuple[str, str]]:
    """Return deduplicated ``(path, md5_bucket)`` pairs for ``cwd`` (realpath first, then abspath)."""
    if not isinstance(cwd, str) or not cwd.strip():
        return []
    candidates: list[str] = []
    for raw in (os.path.realpath(cwd), os.path.abspath(cwd)):
        if raw and raw not in candidates:
            candidates.append(raw)
    result: list[tuple[str, str]] = []
    seen_buckets: set[str] = set()
    for path in candidates:
        try:
            bucket = hashlib.md5(path.encode(), usedforsecurity=False).hexdigest()
        except ValueError:
            continue
        if bucket not in seen_buckets:
            seen_buckets.add(bucket)
            result.append((path, bucket))
    return result


def _session_dir_candidates(
    provider_id: str,
    cwd: str,
    *,
    preferred_cwd: str | None = None,
    allow_cross_bucket: bool = True,
) -> tuple[Path, list[Path]]:
    """Return ``(config_root, candidate_dirs)`` ordered by preferred/current bucket before cross-bucket scan."""
    root = config_root(cwd)
    if not isinstance(provider_id, str) or not IDENTIFIER.fullmatch(provider_id):
        return root, []
    chats = root / "chats"
    ordered: list[Path] = []
    seen_buckets: set[str] = set()
    for hint in (preferred_cwd, cwd):
        for _path, bucket in _cwd_bucket_candidates(hint):
            if bucket in seen_buckets:
                continue
            seen_buckets.add(bucket)
            candidate = chats / bucket / provider_id
            if os.path.lexists(candidate):
                # load-bearing: never bypass a symlinked store in the expected bucket by scanning other buckets.
                if not safe_path(candidate / "store.db", root):
                    raise FileNotFoundError("Cursor session store")
                ordered.append(candidate)
    if allow_cross_bucket and safe_path(chats, root) and chats.is_dir():
        for candidate in sorted(chats.glob(f"*/{provider_id}")):
            if candidate.parent.name in seen_buckets:
                continue
            seen_buckets.add(candidate.parent.name)
            ordered.append(candidate)
    return root, ordered


def session_directory(
    provider_id: str,
    cwd: str,
    *,
    preferred_cwd: str | None = None,
    allow_cross_bucket: bool = True,
) -> tuple[Path, dict]:
    """A session's directory and its sidecar, which a copy of the session needs too."""
    root, candidates = _session_dir_candidates(
        provider_id, cwd, preferred_cwd=preferred_cwd, allow_cross_bucket=allow_cross_bucket,
    )
    recovery_cwds: list[str] = []
    for hint in (preferred_cwd, cwd):
        if not isinstance(hint, str) or not hint:
            continue
        for raw in (hint, os.path.realpath(hint)):
            if raw and raw not in recovery_cwds:
                recovery_cwds.append(raw)
    for source in candidates:
        if not safe_path(source / "store.db", root) or not (source / "store.db").is_file():
            continue
        sidecar_status, sidecar = _read_sidecar(source / "meta.json", root)
        if sidecar_status == "ok" and sidecar is not None and isinstance(sidecar.get("cwd"), str):
            return source, sidecar
        if sidecar_status == "corrupt":
            metadata = store_metadata(source / "store.db", root)
            if metadata and metadata["id"] == provider_id and not metadata["is_subagent"] and metadata.get("has_root_blob") is not False:
                for candidate in recovery_cwds:
                    normalized = _valid_cwd(candidate)
                    if normalized is None:
                        continue
                    try:
                        bucket = hashlib.md5(normalized.encode(), usedforsecurity=False).hexdigest()
                        if bucket == source.parent.name and Path(normalized).is_dir():
                            synthesized: dict[str, Any] = {
                                "schemaVersion": 1,
                                "hasConversation": True,
                                "cwd": normalized,
                            }
                            if metadata.get("created_at_ms"):
                                synthesized["createdAtMs"] = metadata["created_at_ms"]
                            return source, synthesized
                    except (OSError, ValueError):
                        continue
    raise FileNotFoundError("Cursor session store")


def session_paths(directory: Path, sidecar: dict, cwd: str) -> list[Path]:
    """Every path a session leaves on disk, its directory first; the arguments are ``session_directory``'s."""
    return [directory, data_root(cwd) / "projects" / project_slug(sidecar["cwd"]) / "agent-transcripts" / directory.name]


def _backup_sqlite_with_timeout(
    original: sqlite3.Connection,
    target: sqlite3.Connection,
    *,
    timeout_seconds: float = SQLITE_BACKUP_TIMEOUT_SECONDS,
) -> None:
    """Copy a SQLite store in a single step, timing out only while stalled on a lock.

    Using ``pages=-1`` matches SQLite's one-step backup so concurrent writers do not cause
    chunk-by-chunk restarts and large stores on slow disks are never capped while copying;
    ``progress`` still fires on ``SQLITE_BUSY`` / ``SQLITE_LOCKED`` so an exclusively locked
    rollback-journal store aborts after ``timeout_seconds``.
    """
    stall_limit = max(0.05, float(timeout_seconds))
    done_code = getattr(sqlite3, "SQLITE_DONE", 101)
    busy_codes = {getattr(sqlite3, "SQLITE_BUSY", 5), getattr(sqlite3, "SQLITE_LOCKED", 6)}
    stalled_since: float | None = time.monotonic()

    def _progress(status: int, _remaining: int, _total: int) -> None:
        nonlocal stalled_since
        if status == done_code:
            return
        if status in busy_codes:
            now = time.monotonic()
            if stalled_since is None:
                stalled_since = now
            elif now - stalled_since >= stall_limit:
                raise TimeoutError("Timed out copying Cursor SQLite store")
        else:
            stalled_since = None

    original.backup(target, pages=-1, progress=_progress, sleep=0.05)


def copy_session(
    provider_id: str,
    copy_id: str,
    cwd: str,
    root_blob_id: str | None = None,
    *,
    source_cwd: str | None = None,
) -> list[Path]:
    """Copy a session's store under another id, for the CLI to resume as a session of its own.

    SQLite's backup reads a consistent store while the session's own CLI writes it. Returns every path
    the copy and its resumed run leave on disk, the copy's directory first. With ``root_blob_id`` the
    copy resumes from that earlier root of the conversation instead of its latest one. When ``cwd``
    maps to a different MD5 bucket than the source store, writes the copy into ``cwd``'s bucket with
    updated sidecar ``cwd`` so Cursor CLI resumes it with full history in the new directory.
    """
    if not isinstance(copy_id, str) or not IDENTIFIER.fullmatch(copy_id):
        raise ValueError("Invalid Cursor session identifier")
    source, sidecar = session_directory(provider_id, cwd, preferred_cwd=source_cwd)
    dest_candidates = _cwd_bucket_candidates(cwd)
    same_bucket = any(source.parent.name == bucket for _, bucket in dest_candidates)
    created_bucket = False
    if same_bucket:
        dest_root = config_root(cwd)
        copy = source.with_name(copy_id)
        if not safe_path(copy, dest_root):
            raise ValueError("Unsafe Cursor session copy path")
        dest_bucket = copy.parent
        target_sidecar = sidecar
        target_cwd = cwd
    else:
        dest_real = os.path.realpath(cwd)
        if not Path(dest_real).is_dir():
            raise FileNotFoundError("Target Cursor workspace")
        dest_root = config_root(dest_real)
        dest_bucket = dest_root / "chats" / hashlib.md5(dest_real.encode(), usedforsecurity=False).hexdigest()
        copy = dest_bucket / copy_id
        if not safe_path(copy, dest_root):
            raise ValueError("Unsafe Cursor session copy path")
        created_bucket = not dest_bucket.exists()
        dest_bucket.mkdir(parents=True, mode=0o700, exist_ok=True)
        target_sidecar = {**sidecar, "cwd": dest_real}
        target_cwd = dest_real
    try:
        copy.mkdir(mode=0o700)
        with ExitStack() as stack:
            original = stack.enter_context(closing(sqlite3.connect((source / "store.db").resolve().as_uri() + "?mode=ro", uri=True)))
            target = stack.enter_context(closing(sqlite3.connect(copy / "store.db")))
            original.backup(target)
            metadata = json.loads(bytes.fromhex(target.execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))
            metadata["agentId"] = copy_id
            if root_blob_id is not None:
                # load-bearing: the CLI resumes a root the store lacks as an empty conversation, without an error.
                if target.execute("SELECT 1 FROM blobs WHERE id = ?", (root_blob_id,)).fetchone() is None:
                    raise FileNotFoundError("Cursor conversation root")
                metadata["latestRootBlobId"] = root_blob_id
            with target:
                target.execute("UPDATE meta SET value = ? WHERE key = '0'", (json.dumps(metadata).encode().hex(),))
        if same_bucket and _read_sidecar(source / "meta.json", config_root(cwd))[0] == "ok":
            shutil.copyfile(source / "meta.json", copy / "meta.json")
        else:
            (copy / "meta.json").write_text(json.dumps(target_sidecar, separators=(",", ":")), encoding="utf-8")
    except BaseException:
        shutil.rmtree(copy, ignore_errors=True)
        if created_bucket:
            with suppress(OSError):
                dest_bucket.rmdir()
        raise
    return session_paths(copy, target_sidecar, target_cwd)


def _root_blob_user_query_runs(
    connection: sqlite3.Connection,
    root_data: bytes,
) -> list[tuple[int, str]] | None:
    """Return ``[(offset, raw_prompt_text), ...]`` for distinct ``<user_query>`` runs in a root blob.

    Returns ``None`` if a referenced message blob is missing or unreadable.
    """
    entries_end = ROOT_ENTRIES.match(root_data).end()
    runs: list[tuple[int, str]] = []
    last_prompt: str | None = None
    for offset in range(0, entries_end, 34):
        msg_row = connection.execute(
            "SELECT data FROM blobs WHERE id = ?",
            (root_data[offset + 2:offset + 34].hex(),),
        ).fetchone()
        if not msg_row or not isinstance(msg_row[0], (bytes, bytearray, str)):
            return None
        message = json.loads(msg_row[0])
        if not isinstance(message, dict) or message.get("role") != "user":
            continue
        text = _extract_user_query_text(message.get("content"))
        if text is not None and text != last_prompt:
            last_prompt = text
            runs.append((offset, text))
    return runs


def subagent_rewind_root_blob_id(
    subagent_id: str,
    cwd: str,
    kept_runs: int,
    *,
    removed_resumes: int = 0,
) -> tuple[bool, str | None]:
    """Check whether a sub-agent store holds runs beyond ``kept_runs`` and find the root before them.

    Verified with Cursor CLI 2026.11.22: a sub-agent's store keeps every earlier root blob, just as a
    parent conversation's store does. Returns ``(needs_rewind, root_blob_id)``:
    - ``(False, None)`` when the store has at most ``kept_runs`` runs and ``removed_resumes == 0``;
    - ``(True, root_blob_id)`` when a later run exists and the root immediately before it is resolved;
    - ``(True, None)`` when a rewind is required (``removed_resumes > 0`` or extra runs present) but
      its pre-run root could not be uniquely determined (e.g. a removed run shared a kept run's prompt).
    """
    must_rewind = removed_resumes > 0
    if not isinstance(subagent_id, str) or not IDENTIFIER.fullmatch(subagent_id) or kept_runs < 1:
        return True, None
    real_cwd = os.path.realpath(cwd)
    root = config_root(real_cwd)
    bucket = root / "chats" / hashlib.md5(real_cwd.encode(), usedforsecurity=False).hexdigest()
    database = bucket / subagent_id / "store.db"
    if not safe_path(database, root) or not database.is_file():
        return True, None
    try:
        connection = sqlite3.connect(database.resolve().as_uri() + "?mode=ro", uri=True, timeout=0.5)
        try:
            connection.execute("PRAGMA query_only = ON")
            connection.execute("PRAGMA trusted_schema = OFF")
            row = connection.execute(
                "SELECT substr(value, 1, 32769) FROM meta WHERE key = '0' AND typeof(value) = 'text'",
            ).fetchone()
            if not row or len(row[0]) > 32768:
                return True, None
            metadata = json.loads(bytes.fromhex(row[0]))
            latest_id = metadata.get("latestRootBlobId") if isinstance(metadata, dict) else None
            if not isinstance(latest_id, str) or not latest_id:
                return (True, None) if must_rewind else (False, None)
            latest_row = connection.execute("SELECT data FROM blobs WHERE id = ?", (latest_id,)).fetchone()
            if not latest_row or not isinstance(latest_row[0], (bytes, bytearray)):
                return True, None
            latest = bytes(latest_row[0])
            latest_entries_end = ROOT_ENTRIES.match(latest).end()
            before: dict[int, list[str]] = {}
            for blob_id, data in connection.execute("SELECT id, data FROM blobs WHERE substr(data, 1, 2) = x'0a20'"):
                size = ROOT_ENTRIES.match(data).end()
                if size <= latest_entries_end and data[:size] == latest[:size]:
                    before.setdefault(size, []).append(blob_id)
            runs = _root_blob_user_query_runs(connection, latest)
            if runs is None:
                return True, None
            run_offsets = [offset for offset, _ in runs]
        finally:
            connection.close()
    except (OSError, ValueError, RecursionError, sqlite3.Error):
        return True, None
    if len(run_offsets) <= kept_runs:
        return (True, None) if must_rewind else (False, None)
    if removed_resumes > 0 and len(run_offsets) < kept_runs + removed_resumes:
        return True, None
    cut_offset = run_offsets[kept_runs]
    prev_offset = run_offsets[kept_runs - 1]
    exact = before.get(cut_offset)
    if exact and len(exact) == 1:
        return True, exact[0]
    # If the CLI inserted a synthetic message right before the resumed prompt, pick the latest unique
    # prefix root strictly between the kept run's prompt and the removed run's prompt.
    candidates = [sz for sz in before if prev_offset < sz <= cut_offset]
    if candidates:
        best = max(candidates)
        if len(before[best]) == 1:
            return True, before[best][0]
    return True, None


def _copy_transcript_prefix(
    source: Path,
    destination: Path,
    *,
    max_runs: int | None,
    expected_kept_prompts: list[str] | None = None,
    expected_cut_prompt: str | None = None,
) -> None:
    if max_runs is None:
        shutil.copyfile(source, destination)
        return
    if max_runs < 1:
        raise ValueError("Cursor sub-agent transcript rewind boundary unavailable")
    run_index = -1
    last_prompt: str | None = None
    truncated = False
    with source.open("rb") as src, destination.open("wb") as dst:
        for raw_line in src:
            if raw_line.strip():
                try:
                    row = json.loads(raw_line)
                except (ValueError, RecursionError):
                    row = None
                if isinstance(row, dict):
                    prompt = _transcript_user_query_prompt(row)
                    if prompt is not None and prompt != last_prompt:
                        last_prompt = prompt
                        run_index += 1
                        normalized_prompt = _normalize_user_query(prompt)
                        if run_index >= max_runs:
                            if expected_cut_prompt is not None and normalized_prompt != expected_cut_prompt:
                                raise ValueError("Cursor sub-agent transcript rewind boundary mismatch")
                            truncated = True
                            break
                        if expected_kept_prompts is not None and (
                            run_index >= len(expected_kept_prompts)
                            or normalized_prompt != expected_kept_prompts[run_index]
                        ):
                            raise ValueError("Cursor sub-agent transcript rewind boundary mismatch")
            dst.write(raw_line)
    if not truncated:
        raise ValueError("Cursor sub-agent transcript rewind boundary unavailable")


def copy_subagent_session(
    subagent_id: str,
    copy_subagent_id: str,
    parent_copy_id: str,
    cwd: str,
    *,
    source_cwd: str | None = None,
    root_blob_id: str | None = None,
    max_transcript_runs: int | None = None,
    timeout_seconds: float = SQLITE_BACKUP_TIMEOUT_SECONDS,
) -> list[Path]:
    """Copy a sub-agent's store and transcript under another id, reparented to ``parent_copy_id``.

    Verified with Cursor CLI 2026.11.22: the CLI resumes a sub-agent when its store's
    ``subagentInfo.parentAgentId`` and ``subagentInfo.rootParentAgentId`` match the resumed
    parent conversation. When ``root_blob_id`` is given, the copy's ``latestRootBlobId`` is
    repointed to that earlier root blob (and when ``max_transcript_runs`` is given, the copied
    transcript keeps only the first ``max_transcript_runs`` runs). When ``source_cwd`` differs from
    ``cwd``, migrates the sub-agent store and transcript into ``cwd``'s bucket and project slug.
    Returns ``[copy_store_dir, copy_transcript_path]`` (copy directory first).
    """
    for value in (subagent_id, copy_subagent_id, parent_copy_id):
        if not isinstance(value, str) or not IDENTIFIER.fullmatch(value):
            raise ValueError("Invalid Cursor sub-agent identifier")
    real_source_cwd = os.path.realpath(source_cwd or cwd)
    real_target_cwd = os.path.realpath(cwd)
    source_root = config_root(real_source_cwd)
    source_data = data_root(real_source_cwd)
    target_root = config_root(real_target_cwd)
    target_data = data_root(real_target_cwd)
    source_bucket = source_root / "chats" / hashlib.md5(real_source_cwd.encode(), usedforsecurity=False).hexdigest()
    target_bucket = target_root / "chats" / hashlib.md5(real_target_cwd.encode(), usedforsecurity=False).hexdigest()
    source = source_bucket / subagent_id
    if not safe_path(source / "store.db", source_root) or not (source / "store.db").is_file():
        raise FileNotFoundError("Cursor sub-agent store")
    copy = target_bucket / copy_subagent_id
    if not safe_path(copy, target_root):
        raise ValueError("Unsafe Cursor sub-agent copy path")
    source_slug = project_slug(real_source_cwd)
    target_slug = project_slug(real_target_cwd)
    copy_transcript = (
        target_data / "projects" / target_slug / "agent-transcripts" / parent_copy_id / "subagents" / f"{copy_subagent_id}.jsonl"
    )
    if not safe_path(copy_transcript, target_data):
        raise ValueError("Unsafe Cursor sub-agent transcript path")

    created_bucket = not target_bucket.exists()
    target_bucket.mkdir(parents=True, mode=0o700, exist_ok=True)
    copy.mkdir(mode=0o700)
    subagents_dir = copy_transcript.parent
    parent_transcript_dir = subagents_dir.parent
    created_subagents_dir = not subagents_dir.exists()
    created_parent_dir = not parent_transcript_dir.exists()
    try:
        connect_timeout = min(0.5, max(0.05, float(timeout_seconds)))
        with ExitStack() as stack:
            original = stack.enter_context(closing(sqlite3.connect((source / "store.db").resolve().as_uri() + "?mode=ro", uri=True, timeout=connect_timeout)))
            target = stack.enter_context(closing(sqlite3.connect(copy / "store.db", timeout=connect_timeout)))
            _backup_sqlite_with_timeout(original, target, timeout_seconds=timeout_seconds)
            row = target.execute("SELECT value FROM meta WHERE key = '0'").fetchone()
            if not row:
                raise FileNotFoundError("Cursor sub-agent metadata")
            metadata = json.loads(bytes.fromhex(row[0]))
            if not isinstance(metadata, dict) or not isinstance(metadata.get("subagentInfo"), dict):
                raise ValueError("Cursor sub-agent metadata")
            old_root_parent_id = metadata["subagentInfo"].get("rootParentAgentId")
            expected_kept_prompts: list[str] | None = None
            expected_cut_prompt: str | None = None
            if max_transcript_runs is not None:
                if max_transcript_runs < 1:
                    raise ValueError("Cursor sub-agent rewind run boundary unavailable")
                old_latest_id = metadata.get("latestRootBlobId")
                if not isinstance(old_latest_id, str) or not old_latest_id:
                    raise ValueError("Cursor sub-agent rewind run boundary unavailable")
                old_latest_row = target.execute("SELECT data FROM blobs WHERE id = ?", (old_latest_id,)).fetchone()
                if not old_latest_row or not isinstance(old_latest_row[0], (bytes, bytearray)):
                    raise ValueError("Cursor sub-agent rewind run boundary unavailable")
                old_runs = _root_blob_user_query_runs(target, bytes(old_latest_row[0]))
                if old_runs is None or len(old_runs) <= max_transcript_runs:
                    raise ValueError("Cursor sub-agent rewind run boundary unavailable")
                normalized_runs = [_normalize_user_query(text) for _, text in old_runs]
                expected_kept_prompts = normalized_runs[:max_transcript_runs]
                expected_cut_prompt = normalized_runs[max_transcript_runs]
            metadata["agentId"] = copy_subagent_id
            metadata["subagentInfo"]["parentAgentId"] = parent_copy_id
            metadata["subagentInfo"]["rootParentAgentId"] = parent_copy_id
            if root_blob_id is not None:
                if target.execute("SELECT 1 FROM blobs WHERE id = ?", (root_blob_id,)).fetchone() is None:
                    raise FileNotFoundError("Cursor sub-agent conversation root")
                metadata["latestRootBlobId"] = root_blob_id
            with target:
                target.execute("UPDATE meta SET value = ? WHERE key = '0'", (json.dumps(metadata).encode().hex(),))
        source_meta = source / "meta.json"
        if source_meta.is_file() and safe_path(source_meta, source_root):
            if real_source_cwd == real_target_cwd:
                shutil.copyfile(source_meta, copy / "meta.json")
            else:
                meta_status, meta_dict = _read_sidecar(source_meta, source_root)
                if meta_status == "ok" and meta_dict is not None:
                    (copy / "meta.json").write_text(
                        json.dumps({**meta_dict, "cwd": real_target_cwd}, separators=(",", ":")),
                        encoding="utf-8",
                    )
                else:
                    shutil.copyfile(source_meta, copy / "meta.json")
        if isinstance(old_root_parent_id, str) and IDENTIFIER.fullmatch(old_root_parent_id):
            old_transcript = (
                source_data / "projects" / source_slug / "agent-transcripts" / old_root_parent_id / "subagents" / f"{subagent_id}.jsonl"
            )
            if safe_path(old_transcript, source_data) and old_transcript.is_file():
                subagents_dir.mkdir(parents=True, exist_ok=True)
                _copy_transcript_prefix(
                    old_transcript,
                    copy_transcript,
                    max_runs=max_transcript_runs,
                    expected_kept_prompts=expected_kept_prompts,
                    expected_cut_prompt=expected_cut_prompt,
                )
    except BaseException:
        shutil.rmtree(copy, ignore_errors=True)
        if created_bucket:
            with suppress(OSError):
                target_bucket.rmdir()
        with suppress(OSError):
            copy_transcript.unlink(missing_ok=True)
        if created_subagents_dir:
            with suppress(OSError):
                subagents_dir.rmdir()
        if created_parent_dir:
            with suppress(OSError):
                parent_transcript_dir.rmdir()
        raise
    return [copy, copy_transcript]


def open_store(provider_id: str, cwd: str, *, preferred_cwd: str | None = None) -> sqlite3.Connection:
    """A session's store, read-only, opened as ``store_metadata`` opens one, without its step limit:
    ``prompt_roots`` reads every root of the store."""
    source, _sidecar = session_directory(provider_id, cwd, preferred_cwd=preferred_cwd)
    store = sqlite3.connect((source / "store.db").resolve().as_uri() + "?mode=ro", uri=True, timeout=0.05)
    try:
        store.execute("PRAGMA query_only = ON")
        store.execute("PRAGMA trusted_schema = OFF")
    except BaseException:
        store.close()
        raise
    return store


def stored_root_blob_id(store: sqlite3.Connection) -> str:
    """The id of the root blob the store's metadata names."""
    root_blob_id = json.loads(bytes.fromhex(store.execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))["latestRootBlobId"]
    # load-bearing: a run records what this returns, and "" in that record means the chat had no conversation.
    if not isinstance(root_blob_id, str) or not root_blob_id:
        raise ValueError("Cursor conversation root")
    return root_blob_id


def latest_root_blob_id(provider_id: str, cwd: str, *, preferred_cwd: str | None = None) -> str:
    """The id of the root blob a resume of the session continues from."""
    with closing(open_store(provider_id, cwd, preferred_cwd=preferred_cwd)) as store:
        return stored_root_blob_id(store)


def new_session_root_blob_id(provider_id: str, cwd: str) -> str:
    """``latest_root_blob_id`` for a session that began with the CLI start that just ended, "" when that
    start stored nothing: the session has no directory, no store in it, or a store with an empty root.
    Any other store that cannot be read raises: what it holds is not known."""
    try:
        _root, candidates = _session_dir_candidates(provider_id, cwd)
    except FileNotFoundError:
        raise
    source = next((cand for cand in candidates if os.path.lexists(cand / "store.db")), None)
    if source is None:
        return ""
    with closing(open_store(provider_id, cwd)) as store:
        if json.loads(bytes.fromhex(store.execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))["latestRootBlobId"] == "":
            return ""
        return stored_root_blob_id(store)


def has_blob(provider_id: str, cwd: str, blob_id: str, *, preferred_cwd: str | None = None) -> bool:
    """Whether a session's store holds a blob with this id."""
    with closing(open_store(provider_id, cwd, preferred_cwd=preferred_cwd)) as store:
        return store.execute("SELECT 1 FROM blobs WHERE id = ?", (blob_id,)).fetchone() is not None


def prompt_roots(provider_id: str, cwd: str, *, preferred_cwd: str | None = None) -> list[tuple[str, str | None]]:
    """A session's user prompts, oldest first, each with the root of the conversation as it stood before it.

    The store keeps every earlier root, so the conversation before a prompt is the root whose entries
    are exactly the entries before that prompt's: None when the store holds no such root or more than
    one. The prompt a conversation begins with has "": no turn is before it.
    """
    with closing(open_store(provider_id, cwd, preferred_cwd=preferred_cwd)) as store:
        latest = store.execute("SELECT data FROM blobs WHERE id = ?", (stored_root_blob_id(store),)).fetchone()[0]
        before: dict[int, list[str]] = {}
        for blob_id, data in store.execute("SELECT id, data FROM blobs WHERE substr(data, 1, 2) = x'0a20'"):
            size = ROOT_ENTRIES.match(data).end()
            if data[:size] == latest[:size]:
                before.setdefault(size, []).append(blob_id)
        prompts = []
        for offset in range(0, ROOT_ENTRIES.match(latest).end(), 34):
            # A message that is not readable JSON raises: with a message unread, no prompt can be called the only one.
            message = json.loads(store.execute(
                "SELECT data FROM blobs WHERE id = ?", (latest[offset + 2:offset + 34].hex(),),
            ).fetchone()[0])
            if message["role"] != "user" or not isinstance(message["content"], list):
                continue
            # The CLI wraps a prompt like this; its other user messages (workspace context, tool results) are not prompts.
            query = re.fullmatch(
                r"(?:<timestamp>[^<>\r\n]{1,128}</timestamp>\s*)?<user_query>\n(.*)\n</user_query>\s*",
                "".join(block["text"] for block in message["content"] if block["type"] == "text"), flags=re.DOTALL,
            )
            if query is not None:
                roots = before.get(offset, [])
                # A conversation opens with a system message and a context message; a store without the
                # context message has its second prompt at this place.
                prompts.append((query[1], "" if offset == 2 * 34 and not prompts else roots[0] if len(roots) == 1 else None))
    return prompts


def find_session(provider_id: str, cwd: str) -> LocalSession | None:
    if not isinstance(provider_id, str) or not IDENTIFIER.fullmatch(provider_id) or not isinstance(cwd, str):
        return None
    root = config_root(cwd)
    try:
        bucket = hashlib.md5(cwd.encode(), usedforsecurity=False).hexdigest()
    except ValueError:
        return None
    return read_session(root / "chats" / bucket / provider_id, root, expected_cwd=cwd)


def local_sessions(*, known_cwds: Iterable[str] = ()) -> Iterator[LocalSession]:
    root = config_root()
    chats = root / "chats"
    if not safe_path(chats, root):
        return
    remaining = MAX_SCAN_ENTRIES
    trusted_buckets: dict[str, str] | None = None
    try:
        with os.scandir(chats) as buckets:
            for bucket in buckets:
                remaining -= 1
                if remaining < 0:
                    return
                if not re.fullmatch(r"[0-9a-f]{32}", bucket.name) or not bucket.is_dir(follow_symlinks=False):
                    continue
                bucket_cwd: str | None = None
                corrupt_dirs: list[Path] = []
                try:
                    with os.scandir(bucket.path) as directories:
                        for entry in directories:
                            remaining -= 1
                            if remaining < 0:
                                return
                            if not entry.is_dir(follow_symlinks=False):
                                continue
                            directory = Path(entry.path)
                            session = read_session(directory, root)
                            if session is not None:
                                if bucket_cwd is None:
                                    bucket_cwd = session.cwd
                                yield session
                                continue
                            status, sidecar = _read_sidecar(directory / "meta.json", root)
                            if status == "ok" and bucket_cwd is None and sidecar is not None:
                                candidate_cwd = _valid_cwd(sidecar.get("cwd"))
                                if candidate_cwd is not None:
                                    try:
                                        if hashlib.md5(candidate_cwd.encode(), usedforsecurity=False).hexdigest() == bucket.name:
                                            bucket_cwd = candidate_cwd
                                    except ValueError:
                                        pass
                            elif status == "corrupt":
                                corrupt_dirs.append(directory)
                except OSError:
                    continue
                if corrupt_dirs:
                    if bucket_cwd is None:
                        if trusted_buckets is None:
                            trusted_buckets = _trusted_workspace_buckets(root, known_cwds)
                        bucket_cwd = trusted_buckets.get(bucket.name)
                    if bucket_cwd is not None:
                        for directory in corrupt_dirs:
                            session = read_session(directory, root, fallback_cwd=bucket_cwd)
                            if session is not None:
                                yield session
    except OSError:
        return
