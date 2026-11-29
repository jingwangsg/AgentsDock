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

from contextlib import closing
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import sqlite3
import stat
import unicodedata
from typing import Any, Iterator

MAX_METADATA_BYTES = 64 * 1024
MAX_SCAN_ENTRIES = 10_000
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


def read_json(path: Path, root: Path) -> dict | None:
    if not safe_path(path, root):
        return None
    try:
        descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(descriptor, "rb") as stream:
            if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
                return None
            raw = stream.read(MAX_METADATA_BYTES + 1)
        if len(raw) > MAX_METADATA_BYTES:
            return None
        value = json.loads(raw)
        return value if isinstance(value, dict) else None
    except (OSError, ValueError, RecursionError):
        return None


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
        return {
            "id": value.get("agentId"), "title": value.get("name"),
            "is_subagent": subagent is not None,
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
) -> dict[str, tuple[dict, Path]]:
    """The sub-agents of the sessions in ``cwd`` (verified with 2026.11.22): each one's store metadata and
    transcript, under the id of the `task` tool call that started it and under its own id (a `task` call that
    resumes a sub-agent names it). The CLI creates a sub-agent's store within a second of the call.

    The CLI appends one row to the transcript for each step of the sub-agent once the step's tool calls have
    returned, so it can be read while the sub-agent runs. ``seen`` keeps what was read of each store between
    calls: its metadata is written once, and a caller that polls then opens only the stores created since its
    last call. When ``preferred_root_parent_id`` is given and multiple stores share a ``tool_call_id`` (after
    a rewind copied a sub-agent store for a forked conversation), the store belonging to that parent wins.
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
        for key in ("description", "path", "file_path", "target_file", "target_directory", "pattern", "glob_pattern", "query"):
            value = args.get(key)
            if isinstance(value, str) and value.strip():
                detail = value.strip()
                break
        if not detail and name.casefold() in {"shell", "bash", "run_terminal_cmd", "run_terminal_command"}:
            command = args.get("command")
            if isinstance(command, str) and command.strip():
                detail = command.strip().splitlines()[0].strip()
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


def _pending_tool_calls_from_root_blob(data: bytes, cwd: str) -> list[str]:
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
                except (UnicodeDecodeError, ValueError):
                    continue
                if isinstance(message, dict) and message.get("role") == "assistant" and isinstance(message.get("content"), list):
                    for block in message["content"]:
                        if not isinstance(block, dict):
                            continue
                        if block.get("type") not in {"tool-call", "tool_use"}:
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


def _completed_steps_from_transcript(transcript: Path, data_dir: Path, cwd: str) -> list[str]:
    if not safe_path(transcript, data_dir):
        return []
    try:
        descriptor = os.open(transcript, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(descriptor, "rb") as stream:
            if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
                return []
            raw = stream.read(1024 * 1024)
    except OSError:
        return []
    steps: list[str] = []
    for line in raw.splitlines():
        if not line:
            continue
        try:
            row = json.loads(line)
        except ValueError:
            continue
        if not isinstance(row, dict):
            continue
        role = row.get("role")
        message = row.get("message")
        content = message.get("content") if isinstance(message, dict) else None
        if role == "user" and isinstance(content, list):
            if any(
                isinstance(block, dict) and block.get("type") == "text"
                and isinstance(block.get("text"), str) and "<user_query>" in block["text"]
                for block in content
            ):
                # Start tracking completed steps for the latest run only.
                steps = []
            continue
        if role == "assistant" and isinstance(content, list):
            for block in content:
                if isinstance(block, dict) and block.get("type") == "tool_use":
                    step = _format_subagent_step(block.get("name"), block.get("input"), cwd)
                    if step and (not steps or steps[-1] != step):
                        steps.append(step)
    if len(steps) > 4:
        return [steps[0], *steps[-3:]]
    return steps


def subagent_progress_summary(
    subagent_id: str,
    cwd: str,
    *,
    transcript: Path | None = None,
) -> dict[str, Any]:
    """Summarize completed and in-flight tool steps of a stopped sub-agent (verified with 2026.11.22).

    Completed steps come from the sub-agent's latest run in its plaintext JSONL transcript.
    In-flight tool calls that were cut off before writing to the transcript are read from
    protobuf field 4 of the sub-agent store's ``latestRootBlobId``. Never raises.
    """
    empty: dict[str, Any] = {"completed_steps": [], "interrupted_steps": []}
    if not isinstance(subagent_id, str) or not IDENTIFIER.fullmatch(subagent_id):
        return empty
    real_cwd = os.path.realpath(cwd)
    root = config_root(real_cwd)
    data_dir = data_root(real_cwd)
    bucket = root / "chats" / hashlib.md5(real_cwd.encode(), usedforsecurity=False).hexdigest()
    database = bucket / subagent_id / "store.db"
    interrupted_steps: list[str] = []
    resolved_transcript = transcript
    if safe_path(database, root) and database.is_file():
        try:
            connection = sqlite3.connect(database.resolve().as_uri() + "?mode=ro", uri=True, timeout=0.05)
            try:
                connection.execute("PRAGMA query_only = ON")
                connection.execute("PRAGMA trusted_schema = OFF")
                connection.set_progress_handler(lambda: 1, 50_000)
                meta_row = connection.execute(
                    "SELECT substr(value, 1, 32769) FROM meta WHERE key = '0' AND typeof(value) = 'text'",
                ).fetchone()
                if meta_row and len(meta_row[0]) <= 32768:
                    metadata = json.loads(bytes.fromhex(meta_row[0]))
                    if isinstance(metadata, dict):
                        if resolved_transcript is None:
                            sub_info = metadata.get("subagentInfo")
                            parent = sub_info.get("rootParentAgentId") if isinstance(sub_info, dict) else None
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
                                interrupted_steps = _pending_tool_calls_from_root_blob(bytes(blob_row[0]), real_cwd)
            finally:
                connection.close()
        except (OSError, ValueError, RecursionError, sqlite3.Error):
            pass
    completed_steps = (
        _completed_steps_from_transcript(resolved_transcript, data_dir, real_cwd)
        if resolved_transcript is not None else []
    )
    return {"completed_steps": completed_steps, "interrupted_steps": interrupted_steps}


@dataclass(frozen=True)
class LocalSession:
    provider_id: str
    cwd: str
    title: str | None
    updated_at: float
    transcript: Path


def read_session(directory: Path, root: Path, *, expected_cwd: str | None = None) -> LocalSession | None:
    provider_id = directory.name
    if not IDENTIFIER.fullmatch(provider_id) or not safe_path(directory, root):
        return None
    sidecar = read_json(directory / "meta.json", root)
    if not sidecar or type(sidecar.get("schemaVersion")) is not int or sidecar["schemaVersion"] != 1:
        return None
    if sidecar.get("hasConversation") is not True or sidecar.get("isSubagent") is True:
        return None
    cwd = sidecar.get("cwd")
    if (not isinstance(cwd, str) or not cwd or len(cwd) > 16384
            or any(ord(char) < 32 or ord(char) == 127 for char in cwd)
            or not Path(cwd).is_absolute() or os.path.normpath(cwd) != cwd):
        return None
    if expected_cwd is not None and cwd != expected_cwd:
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
    updated = sidecar.get("updatedAtMs")
    timestamp = updated / 1000 if type(updated) is int and 0 < updated < 253402300800000 else info.st_mtime
    title = native_title(metadata["title"]) or native_title(sidecar.get("title"))
    return LocalSession(provider_id, cwd, title, timestamp, transcript)


def session_directory(provider_id: str, cwd: str) -> tuple[Path, dict]:
    """A session's directory and its sidecar, which a copy of the session needs too."""
    root = config_root(cwd)
    source = next((root / "chats").glob(f"*/{provider_id}"), None) if IDENTIFIER.fullmatch(provider_id) else None
    sidecar = read_json(source / "meta.json", root) if source is not None else None
    if not sidecar or not isinstance(sidecar.get("cwd"), str) or not safe_path(source / "store.db", root):
        raise FileNotFoundError("Cursor session store")
    return source, sidecar


def session_paths(directory: Path, sidecar: dict, cwd: str) -> list[Path]:
    """Every path a session leaves on disk, its directory first; the arguments are ``session_directory``'s."""
    return [directory, data_root(cwd) / "projects" / project_slug(sidecar["cwd"]) / "agent-transcripts" / directory.name]


def copy_session(provider_id: str, copy_id: str, cwd: str, root_blob_id: str | None = None) -> list[Path]:
    """Copy a session's store under another id, for the CLI to resume as a session of its own.

    SQLite's backup reads a consistent store while the session's own CLI writes it. Returns every path
    the copy and its resumed run leave on disk, the copy's directory first. With ``root_blob_id`` the
    copy resumes from that earlier root of the conversation instead of its latest one.
    """
    source, sidecar = session_directory(provider_id, cwd)
    copy = source.with_name(copy_id)
    copy.mkdir(mode=0o700)
    try:
        original = sqlite3.connect((source / "store.db").resolve().as_uri() + "?mode=ro", uri=True)
        target = sqlite3.connect(copy / "store.db")
        try:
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
        finally:
            original.close()
            target.close()
        shutil.copyfile(source / "meta.json", copy / "meta.json")
    except BaseException:
        shutil.rmtree(copy, ignore_errors=True)
        raise
    return session_paths(copy, sidecar, cwd)


def copy_subagent_session(
    subagent_id: str,
    copy_subagent_id: str,
    parent_copy_id: str,
    cwd: str,
) -> list[Path]:
    """Copy a sub-agent's store and transcript under another id, reparented to ``parent_copy_id``.

    Verified with Cursor CLI 2026.11.22: the CLI resumes a sub-agent when its store's
    ``subagentInfo.parentAgentId`` and ``subagentInfo.rootParentAgentId`` match the resumed
    parent conversation. Returns ``[copy_store_dir, copy_transcript_path]`` (copy directory first).
    """
    for value in (subagent_id, copy_subagent_id, parent_copy_id):
        if not isinstance(value, str) or not IDENTIFIER.fullmatch(value):
            raise ValueError("Invalid Cursor sub-agent identifier")
    real_cwd = os.path.realpath(cwd)
    root = config_root(real_cwd)
    data = data_root(real_cwd)
    bucket = root / "chats" / hashlib.md5(real_cwd.encode(), usedforsecurity=False).hexdigest()
    source = bucket / subagent_id
    if not safe_path(source / "store.db", root) or not (source / "store.db").is_file():
        raise FileNotFoundError("Cursor sub-agent store")
    copy = bucket / copy_subagent_id
    if not safe_path(copy, root):
        raise ValueError("Unsafe Cursor sub-agent copy path")
    slug = project_slug(real_cwd)
    copy_transcript = (
        data / "projects" / slug / "agent-transcripts" / parent_copy_id / "subagents" / f"{copy_subagent_id}.jsonl"
    )
    if not safe_path(copy_transcript, data):
        raise ValueError("Unsafe Cursor sub-agent transcript path")

    copy.mkdir(mode=0o700)
    transcript_copied = False
    try:
        original = sqlite3.connect((source / "store.db").resolve().as_uri() + "?mode=ro", uri=True)
        target = sqlite3.connect(copy / "store.db")
        try:
            original.backup(target)
            row = target.execute("SELECT value FROM meta WHERE key = '0'").fetchone()
            if not row:
                raise FileNotFoundError("Cursor sub-agent metadata")
            metadata = json.loads(bytes.fromhex(row[0]))
            if not isinstance(metadata, dict) or not isinstance(metadata.get("subagentInfo"), dict):
                raise ValueError("Cursor sub-agent metadata")
            old_root_parent_id = metadata["subagentInfo"].get("rootParentAgentId")
            metadata["agentId"] = copy_subagent_id
            metadata["subagentInfo"]["parentAgentId"] = parent_copy_id
            metadata["subagentInfo"]["rootParentAgentId"] = parent_copy_id
            with target:
                target.execute("UPDATE meta SET value = ? WHERE key = '0'", (json.dumps(metadata).encode().hex(),))
        finally:
            original.close()
            target.close()
        source_meta = source / "meta.json"
        if source_meta.is_file() and safe_path(source_meta, root):
            shutil.copyfile(source_meta, copy / "meta.json")
        if isinstance(old_root_parent_id, str) and IDENTIFIER.fullmatch(old_root_parent_id):
            old_transcript = (
                data / "projects" / slug / "agent-transcripts" / old_root_parent_id / "subagents" / f"{subagent_id}.jsonl"
            )
            if safe_path(old_transcript, data) and old_transcript.is_file():
                copy_transcript.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(old_transcript, copy_transcript)
                transcript_copied = True
    except BaseException:
        shutil.rmtree(copy, ignore_errors=True)
        if transcript_copied:
            try:
                copy_transcript.unlink(missing_ok=True)
            except OSError:
                pass
        raise
    return [copy, copy_transcript]


def open_store(provider_id: str, cwd: str) -> sqlite3.Connection:
    """A session's store, read-only, opened as ``store_metadata`` opens one, without its step limit:
    ``prompt_roots`` reads every root of the store."""
    source, _sidecar = session_directory(provider_id, cwd)
    store = sqlite3.connect((source / "store.db").resolve().as_uri() + "?mode=ro", uri=True, timeout=0.05)
    store.execute("PRAGMA query_only = ON")
    store.execute("PRAGMA trusted_schema = OFF")
    return store


def stored_root_blob_id(store: sqlite3.Connection) -> str:
    """The id of the root blob the store's metadata names."""
    root_blob_id = json.loads(bytes.fromhex(store.execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))["latestRootBlobId"]
    # load-bearing: a run records what this returns, and "" in that record means the chat had no conversation.
    if not isinstance(root_blob_id, str) or not root_blob_id:
        raise ValueError("Cursor conversation root")
    return root_blob_id


def latest_root_blob_id(provider_id: str, cwd: str) -> str:
    """The id of the root blob a resume of the session continues from."""
    with closing(open_store(provider_id, cwd)) as store:
        return stored_root_blob_id(store)


def new_session_root_blob_id(provider_id: str, cwd: str) -> str:
    """``latest_root_blob_id`` for a session that began with the CLI start that just ended, "" when that
    start stored nothing: the session has no directory, no store in it, or a store with an empty root.
    Any other store that cannot be read raises: what it holds is not known."""
    source = next((config_root(cwd) / "chats").glob(f"*/{provider_id}"), None) if IDENTIFIER.fullmatch(provider_id) else None
    if source is None or not os.path.lexists(source / "store.db"):
        return ""
    with closing(open_store(provider_id, cwd)) as store:
        if json.loads(bytes.fromhex(store.execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))["latestRootBlobId"] == "":
            return ""
        return stored_root_blob_id(store)


def has_blob(provider_id: str, cwd: str, blob_id: str) -> bool:
    """Whether a session's store holds a blob with this id."""
    with closing(open_store(provider_id, cwd)) as store:
        return store.execute("SELECT 1 FROM blobs WHERE id = ?", (blob_id,)).fetchone() is not None


def prompt_roots(provider_id: str, cwd: str) -> list[tuple[str, str | None]]:
    """A session's user prompts, oldest first, each with the root of the conversation as it stood before it.

    The store keeps every earlier root, so the conversation before a prompt is the root whose entries
    are exactly the entries before that prompt's: None when the store holds no such root or more than
    one. The prompt a conversation begins with has "": no turn is before it.
    """
    with closing(open_store(provider_id, cwd)) as store:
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


def local_sessions() -> Iterator[LocalSession]:
    root = config_root()
    chats = root / "chats"
    if not safe_path(chats, root):
        return
    remaining = MAX_SCAN_ENTRIES
    try:
        with os.scandir(chats) as buckets:
            for bucket in buckets:
                remaining -= 1
                if remaining < 0:
                    return
                if not re.fullmatch(r"[0-9a-f]{32}", bucket.name) or not bucket.is_dir(follow_symlinks=False):
                    continue
                try:
                    with os.scandir(bucket.path) as directories:
                        for entry in directories:
                            remaining -= 1
                            if remaining < 0:
                                return
                            if not entry.is_dir(follow_symlinks=False):
                                continue
                            session = read_session(Path(entry.path), root)
                            if session is not None:
                                yield session
                except OSError:
                    continue
    except OSError:
        return
