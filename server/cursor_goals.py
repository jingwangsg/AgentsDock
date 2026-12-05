"""Read native Cursor CLI goal state without mutating native stores.

Cursor CLI stores a conversation's native ``GoalState`` inside the latest root
blob (``ConversationStateStructure`` protobuf field 32) of
``~/.cursor/chats/<md5(cwd)>/<session_id>/store.db`` and emits native
``createGoalToolCall`` / ``updateGoalToolCall`` tool-call events during headless
``stream-json`` runs.

Call refresh from the existing Cursor runtime/turn path. This module owns no
watcher, timer, provider command, or SQLite write.
"""
from __future__ import annotations

from contextlib import closing
import hashlib
import json
from pathlib import Path
import sqlite3
import time
from typing import Any
from uuid import UUID

import cursor_history


MAX_ROOT_BLOB_BYTES = 16 * 1024 * 1024
MAX_GOAL_OBJECTIVE_CHARS = 16_384
MAX_GOAL_STATE_BYTES = 64 * 1024
MAX_COUNTER_VALUE = 2**53 - 1

CURSOR_GOAL_STATUS_BY_ENUM: dict[int, str] = {
    1: "active",
    2: "paused",
    3: "complete",
    4: "cleared",
}
CURSOR_GOAL_STATUS_BY_NAME: dict[str, str] = {
    "active": "active",
    "goal_status_active": "active",
    "paused": "paused",
    "goal_status_paused": "paused",
    "complete": "complete",
    "goal_status_complete": "complete",
    "cleared": "cleared",
    "goal_status_cleared": "cleared",
}


def normalize_cursor_goal_status(value: Any) -> str | None:
    """Normalize a Cursor GoalStatus enum int or protobuf-JSON string."""
    if type(value) is int:
        return CURSOR_GOAL_STATUS_BY_ENUM.get(value)
    if isinstance(value, str):
        return CURSOR_GOAL_STATUS_BY_NAME.get(value.strip().lower())
    return None


def _bounded_uint(value: Any) -> int | None:
    return value if type(value) is int and 0 <= value <= MAX_COUNTER_VALUE else None


def _bounded_int(value: Any) -> int | None:
    if type(value) is not int:
        return None
    # Protobuf int64 varints are two's-complement 64-bit unsigned on the wire.
    if value >= (1 << 63):
        value -= 1 << 64
    return value if -MAX_COUNTER_VALUE <= value <= MAX_COUNTER_VALUE else None


def _read_varint(data: bytes, pos: int) -> tuple[int, int] | None:
    """Decode one base-128 varint with a hard 10-byte bound."""
    result = 0
    shift = 0
    end = len(data)
    for _ in range(10):
        if pos >= end:
            return None
        byte = data[pos]
        pos += 1
        result |= (byte & 0x7F) << shift
        if not (byte & 0x80):
            return result, pos
        shift += 7
    return None


def _skip_field(data: bytes, pos: int, wire_type: int) -> int | None:
    end = len(data)
    if wire_type == 0:
        parsed = _read_varint(data, pos)
        return parsed[1] if parsed is not None else None
    if wire_type == 1:
        return pos + 8 if pos + 8 <= end else None
    if wire_type == 2:
        parsed = _read_varint(data, pos)
        if parsed is None:
            return None
        length, next_pos = parsed
        return next_pos + length if length >= 0 and next_pos + length <= end else None
    if wire_type == 5:
        return pos + 4 if pos + 4 <= end else None
    return None


def _decode_goal_message(
    payload: bytes,
    *,
    expected_conversation_id: str,
) -> dict[str, Any] | None:
    """Decode protobuf message ``agent.v1.GoalState`` and validate ownership."""
    if not payload or len(payload) > MAX_GOAL_STATE_BYTES:
        return None
    pos = 0
    end = len(payload)
    conversation_id: str | None = None
    goal_id: str | None = None
    objective: str | None = None
    status: str | None = None
    idle_continuations: int | None = None
    active_duration_ms: int | None = None
    last_accrued_at_ms: int | None = None
    continuation_count: int | None = None
    context_tokens_added: int | None = None

    while pos < end:
        tag_pair = _read_varint(payload, pos)
        if tag_pair is None:
            return None
        tag, pos = tag_pair
        field_num = tag >> 3
        wire_type = tag & 7
        if field_num == 0:
            return None
        if wire_type == 0:
            val_pair = _read_varint(payload, pos)
            if val_pair is None:
                return None
            val, pos = val_pair
            if field_num == 4:
                status = normalize_cursor_goal_status(val)
            elif field_num == 5:
                idle_continuations = _bounded_uint(val)
            elif field_num == 6:
                active_duration_ms = _bounded_uint(val)
            elif field_num == 7:
                last_accrued_at_ms = _bounded_uint(val)
            elif field_num == 8:
                continuation_count = _bounded_uint(val)
            elif field_num == 11:
                context_tokens_added = _bounded_int(val)
        elif wire_type == 2:
            len_pair = _read_varint(payload, pos)
            if len_pair is None:
                return None
            length, pos = len_pair
            if length < 0 or pos + length > end:
                return None
            raw = payload[pos : pos + length]
            pos += length
            if field_num == 1:
                try:
                    conversation_id = raw.decode("utf-8")
                except UnicodeDecodeError:
                    return None
            elif field_num == 2:
                try:
                    goal_id = raw.decode("utf-8")
                except UnicodeDecodeError:
                    return None
            elif field_num == 3:
                try:
                    objective = raw.decode("utf-8")
                except UnicodeDecodeError:
                    return None
        else:
            next_pos = _skip_field(payload, pos, wire_type)
            if next_pos is None:
                return None
            pos = next_pos

    # Match Cursor's goal-continuation.js ownership guard: a copied/forked store
    # keeps the parent's conversation_id inside field 32 and must not leak its
    # goal into the child chat.
    if conversation_id != expected_conversation_id:
        return None
    if not isinstance(goal_id, str) or len(goal_id) != 36:
        return None
    try:
        UUID(goal_id)
    except ValueError:
        return None
    if not isinstance(objective, str):
        return None
    clean_objective = objective.strip()
    if not clean_objective or len(clean_objective) > MAX_GOAL_OBJECTIVE_CHARS:
        return None
    if status is None:
        return None

    goal: dict[str, Any] = {
        "goal_id": goal_id,
        "objective": clean_objective,
        "status": status,
    }
    if active_duration_ms is not None:
        goal["active_duration_ms"] = active_duration_ms
    if last_accrued_at_ms is not None:
        goal["last_accrued_at_ms"] = last_accrued_at_ms
    if continuation_count is not None:
        goal["continuation_count"] = continuation_count
    if idle_continuations is not None and idle_continuations > 0:
        goal["idle_continuations"] = idle_continuations
    if context_tokens_added is not None and context_tokens_added >= 0:
        goal["context_tokens_added"] = context_tokens_added
    return goal


def decode_cursor_goal_state(
    root_blob: bytes,
    *,
    expected_conversation_id: str,
) -> dict[str, Any] | None:
    """Extract and decode field 32 (``goal_state``) from a Cursor root blob."""
    if not isinstance(root_blob, (bytes, bytearray)) or not root_blob:
        return None
    if len(root_blob) > MAX_ROOT_BLOB_BYTES:
        return None
    data = bytes(root_blob)
    pos = 0
    end = len(data)
    goal_payload: bytes | None = None
    while pos < end:
        tag_pair = _read_varint(data, pos)
        if tag_pair is None:
            return None
        tag, pos = tag_pair
        field_num = tag >> 3
        wire_type = tag & 7
        if field_num == 0:
            return None
        if field_num == 32 and wire_type == 2:
            len_pair = _read_varint(data, pos)
            if len_pair is None:
                return None
            length, pos = len_pair
            if length < 0 or length > MAX_GOAL_STATE_BYTES or pos + length > end:
                return None
            # Protobuf last-value-wins if field 32 appears more than once.
            goal_payload = data[pos : pos + length]
            pos += length
            continue
        next_pos = _skip_field(data, pos, wire_type)
        if next_pos is None:
            return None
        pos = next_pos
    if goal_payload is None:
        return None
    return _decode_goal_message(
        goal_payload,
        expected_conversation_id=expected_conversation_id,
    )


def _open_readonly_uri(uri: str) -> sqlite3.Connection:
    conn = sqlite3.connect(uri, uri=True, timeout=0.1)
    try:
        conn.execute("PRAGMA query_only = ON")
        conn.execute("PRAGMA trusted_schema = OFF")
        conn.set_progress_handler(lambda: 1, 50_000)
        # Force SQLite to open/validate WAL/SHM state immediately so callers
        # can fall back to immutable=1 when -wal is absent and -shm cannot be
        # created in read-only mode.
        conn.execute("SELECT 1 FROM sqlite_master LIMIT 1").fetchone()
        return conn
    except BaseException:
        conn.close()
        raise


def open_cursor_store_readonly(database: Path) -> sqlite3.Connection:
    """Open a Cursor ``store.db`` read-only, handling WAL with or without ``-shm``.

    When ``agent`` is running, ``store.db-wal`` holds uncheckpointed frames and
    must be read via plain ``?mode=ro``. Once ``agent`` exits and removes
    ``-wal``/``-shm``, a WAL-mode database without ``-shm`` can reject plain
    ``?mode=ro`` on the first read with ``SQLITE_CANTOPEN``; only when ``-wal``
    is absent is ``?mode=ro&immutable=1`` safe to use as a fallback.
    """
    resolved_db = database.resolve()
    wal_path = Path(f"{resolved_db}-wal")
    resolved_uri = resolved_db.as_uri()
    has_wal = wal_path.exists()
    try:
        return _open_readonly_uri(f"{resolved_uri}?mode=ro")
    except sqlite3.OperationalError:
        if has_wal or wal_path.exists():
            raise
        return _open_readonly_uri(f"{resolved_uri}?mode=ro&immutable=1")


def _locate_cursor_store_db(provider_id: str, cwd: str, *, preferred_cwd: str | None = None) -> Path:
    """Resolve one Cursor session's ``store.db`` safely within ``config_root``."""
    try:
        source, _sidecar = cursor_history.session_directory(provider_id, cwd, preferred_cwd=preferred_cwd)
        database = source / "store.db"
        if database.is_file():
            return database
    except FileNotFoundError:
        pass
    if not cursor_history.IDENTIFIER.fullmatch(provider_id):
        raise FileNotFoundError("Cursor session store")
    root = cursor_history.config_root(cwd)
    raw_candidates = [item for item in (preferred_cwd, cwd) if isinstance(item, str) and item]
    expanded: list[str] = []
    for item in raw_candidates:
        for variant in (item, str(Path(item).resolve())):
            if variant not in expanded:
                expanded.append(variant)
    for candidate_cwd in expanded:
        bucket = hashlib.md5(candidate_cwd.encode("utf-8"), usedforsecurity=False).hexdigest()
        database = root / "chats" / bucket / provider_id / "store.db"
        if cursor_history.safe_path(database, root) and database.is_file():
            return database
    raise FileNotFoundError("Cursor session store")


def read_cursor_store_goal(
    provider_id: str,
    cwd: str,
    *,
    cached_root_blob_id: str | None = None,
    preferred_cwd: str | None = None,
) -> tuple[str | None, dict[str, Any] | None, bool]:
    """Read ``(latest_root_blob_id, goal, unchanged)`` from one Cursor store.

    Returns ``(cached_root_blob_id, None, True)`` when ``latestRootBlobId`` has
    not moved since ``cached_root_blob_id`` so callers avoid re-reading blobs.
    Raises ``FileNotFoundError`` / ``sqlite3.Error`` / ``OSError`` if the store
    cannot be read (callers keep their last observed state on transient errors).
    """
    database = _locate_cursor_store_db(provider_id, cwd, preferred_cwd=preferred_cwd)
    with closing(open_cursor_store_readonly(database)) as conn:
        meta_row = conn.execute(
            "SELECT substr(value, 1, 32769) FROM meta WHERE key = '0' AND typeof(value) = 'text'",
        ).fetchone()
        if not meta_row or len(meta_row[0]) > 32768:
            return None, None, False
        metadata = json.loads(bytes.fromhex(meta_row[0]))
        if not isinstance(metadata, dict) or metadata.get("agentId") != provider_id:
            return None, None, False
        root_blob_id = metadata.get("latestRootBlobId")
        if not isinstance(root_blob_id, str) or not root_blob_id:
            return "", None, cached_root_blob_id == ""
        if cached_root_blob_id is not None and root_blob_id == cached_root_blob_id:
            return root_blob_id, None, True
        blob_row = conn.execute(
            "SELECT CASE WHEN typeof(data) = 'blob' AND length(data) <= ? THEN data ELSE NULL END "
            "FROM blobs WHERE id = ?",
            (MAX_ROOT_BLOB_BYTES, root_blob_id),
        ).fetchone()
        if not blob_row or not isinstance(blob_row[0], (bytes, bytearray)):
            return root_blob_id, None, False
        goal = decode_cursor_goal_state(
            bytes(blob_row[0]),
            expected_conversation_id=provider_id,
        )
        return root_blob_id, goal, False


def _stored_reflects_live_goal(
    stored_goal: dict[str, Any] | None,
    live_goal: dict[str, Any],
    base_goal: dict[str, Any] | None,
) -> bool:
    """Return whether ``store.db`` has checkpointed past ``base_goal`` to match ``live_goal``."""
    if stored_goal is None:
        return False
    if (
        stored_goal.get("objective") != live_goal.get("objective")
        or stored_goal.get("status") != live_goal.get("status")
    ):
        return False
    if (
        base_goal is not None
        and base_goal.get("objective") == live_goal.get("objective")
        and base_goal.get("status") == live_goal.get("status")
    ):
        return stored_goal.get("goal_id") != base_goal.get("goal_id")
    return True


class CursorGoalProjection:
    """One Cursor session's native goal state from ``store.db`` plus live tool events.

    ``store.db`` is authoritative whenever it checkpoints the updated goal or a
    run finishes. During an in-flight run, Cursor may emit ``createGoal`` /
    ``updateGoal`` tool completions before checkpointing ``store.db`` (and may
    write intermediate root blobs for prompt/tool turns carrying the previous
    goal); those native tool outcomes project live until ``store.db`` reflects
    the updated goal or the run ends.
    """

    def __init__(self, provider_session_id: str = ""):
        self.provider_session_id = ""
        self._stored_root_blob_id: str | None = None
        self._stored_goal: dict[str, Any] | None = None
        self._live_goal: dict[str, Any] | None = None
        self._live_run_id: str | None = None
        self._live_base_root_id: str | None = None
        self._live_base_goal: dict[str, Any] | None = None
        self.reset(provider_session_id)

    def reset(self, provider_session_id: str = "") -> None:
        self.provider_session_id = str(provider_session_id or "")
        self._stored_root_blob_id = None
        self._stored_goal = None
        self._live_goal = None
        self._live_run_id = None
        self._live_base_root_id = None
        self._live_base_goal = None

    @property
    def goal(self) -> dict[str, Any] | None:
        current = self._live_goal if self._live_goal is not None else self._stored_goal
        return dict(current) if current is not None else None

    def record_tool_event(
        self,
        *,
        run_id: str,
        provider_session_id: str | None,
        tool: str,
        args: Any,
        result: Any,
        now_ms: int | None = None,
    ) -> bool:
        """Fold one successful native ``createGoal`` or ``updateGoal`` completion."""
        if provider_session_id and self.provider_session_id and provider_session_id != self.provider_session_id:
            self.reset(provider_session_id)
        elif provider_session_id and not self.provider_session_id:
            self.provider_session_id = str(provider_session_id)

        previous = self.goal
        timestamp_ms = int(time.time() * 1000) if now_ms is None else int(now_ms)
        args_dict = args if isinstance(args, dict) else {}
        result_dict = result if isinstance(result, dict) else {}

        if tool == "createGoal":
            raw_objective = args_dict.get("objective")
            if not isinstance(raw_objective, str):
                return False
            objective = raw_objective.strip()
            if not objective or len(objective) > MAX_GOAL_OBJECTIVE_CHARS:
                return False
            self._live_run_id = run_id
            self._live_base_root_id = self._stored_root_blob_id
            self._live_base_goal = dict(self._stored_goal) if self._stored_goal is not None else None
            self._live_goal = {
                "objective": objective,
                "status": "active",
                "active_duration_ms": 0,
                "last_accrued_at_ms": timestamp_ms,
                "continuation_count": 0,
            }
            return self.goal != previous

        if tool == "updateGoal":
            next_status = (
                normalize_cursor_goal_status(result_dict.get("status"))
                or normalize_cursor_goal_status(args_dict.get("status"))
            )
            if next_status is None:
                return False
            base = self._live_goal or self._stored_goal
            if base is None:
                return False
            updated = dict(base)
            previous_status = updated.get("status")
            updated["status"] = next_status
            if next_status == "active" and previous_status != "active":
                updated["last_accrued_at_ms"] = timestamp_ms
            elif next_status != "active":
                last_accrued = updated.pop("last_accrued_at_ms", None)
                if previous_status == "active" and isinstance(last_accrued, int):
                    accrued = max(0, timestamp_ms - last_accrued)
                    updated["active_duration_ms"] = min(
                        MAX_COUNTER_VALUE,
                        int(updated.get("active_duration_ms") or 0) + accrued,
                    )
            self._live_run_id = run_id
            self._live_base_root_id = self._stored_root_blob_id
            self._live_base_goal = dict(self._stored_goal) if self._stored_goal is not None else None
            self._live_goal = updated
            return self.goal != previous

        return False

    def finish_run(self, run_id: str) -> bool:
        """Clear run-scoped live overlay once the CLI process has ended."""
        if self._live_run_id != run_id:
            return False
        previous = self.goal
        self._live_goal = None
        self._live_run_id = None
        self._live_base_root_id = None
        self._live_base_goal = None
        return self.goal != previous

    def refresh(
        self,
        provider_session_id: str,
        cwd: str,
        *,
        preferred_cwd: str | None = None,
    ) -> bool:
        """Re-read native ``store.db`` off the event loop; return if visible goal changed."""
        previous = self.goal
        clean_id = str(provider_session_id or "").strip()
        if not clean_id:
            # Preserve an active run's live overlay on turn 1 before the
            # chat's cursor_session_id is persisted to STORE; finish_run()
            # clears it if the run ends without persisting a session.
            if self._live_goal is not None:
                return False
            if self.provider_session_id or self._stored_goal is not None:
                self.reset("")
            return self.goal != previous
        if self.provider_session_id and clean_id != self.provider_session_id:
            self.reset(clean_id)
        else:
            self.provider_session_id = clean_id
        try:
            root_blob_id, stored_goal, unchanged = read_cursor_store_goal(
                clean_id,
                cwd,
                cached_root_blob_id=self._stored_root_blob_id,
                preferred_cwd=preferred_cwd,
            )
        except (FileNotFoundError, OSError, ValueError, RecursionError, sqlite3.Error):
            # A brand-new chat before its first checkpoint or a briefly busy DB
            # preserves the last observed native state.
            return self.goal != previous
        if unchanged:
            return self.goal != previous
        self._stored_root_blob_id = root_blob_id
        self._stored_goal = stored_goal
        # Once store.db moves past the base root and reflects the live tool
        # update, hand off cleanly to the checkpointed native GoalState.
        # Intermediate roots carrying the pre-update goal keep the live overlay
        # active until the goal checkpoint lands or finish_run() runs.
        if (
            self._live_goal is not None
            and root_blob_id is not None
            and root_blob_id != self._live_base_root_id
            and _stored_reflects_live_goal(
                stored_goal,
                self._live_goal,
                self._live_base_goal,
            )
        ):
            self._live_goal = None
            self._live_run_id = None
            self._live_base_root_id = None
            self._live_base_goal = None
        return self.goal != previous
