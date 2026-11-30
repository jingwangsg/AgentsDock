"""Cross-server multi-agent Group Chats: host store, durable dispatcher, and target isolated execution.

Architecture:
- Single SQLite database (`STATE_DIR/group_chats/group_chats.db`, WAL mode) stores both host
  group-chat state (groups, membership epochs/intervals, monotonic events, frozen per-message
  recipients, durable dispatches, idempotent agent creations) and target-side isolated execution
  state (per-membership hidden execution contexts and idempotent dispatch receipts).
- Every member executes inside an isolated `_group_chat_internal` session keyed by
  `(home_server_identity, group_id, member_session_id, membership_id)` on the member's server.
  This keeps 1-on-1 private chats, provider threads, queues, shares, forks, mailbox wakes, and
  scheduled-job holds completely separate from group chats, and separates different groups that
  include the same agent.
- All network calls run strictly outside SQLite locks/transactions.
"""
from __future__ import annotations

import asyncio
import hashlib
import json
import logging
import re
import secrets
import sqlite3
from collections.abc import Awaitable, Callable
from contextlib import suppress
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

logger = logging.getLogger("agentsdock.group_chats")

CAPABILITY = "group_chats_v1"
DISPATCH_PURPOSE = "group_chat_broadcast"
DEFAULT_MAX_RELAY_ROUNDS = 3
MIN_MAX_RELAY_ROUNDS = 0
MAX_MAX_RELAY_ROUNDS = 10
MAX_WAVE_AUTO_RELAYS_HARD_CAP = 30
COALESCE_DELAY_SECONDS = 0.25
REMOTE_POLL_INITIAL_SECONDS = 0.4
REMOTE_POLL_MAX_SECONDS = 2.0
PENDING_SEND_RETRY_DELAYS = (1.0, 2.0, 4.0)
MAX_TITLE_CHARS = 160
MAX_FOLDER_CHARS = 240
MAX_MESSAGE_CHARS = 64_000
MAX_EVENTS_PAGE_LIMIT = 500
MAX_GROUP_MEMBERS = 64

GROUP_ID_RE = re.compile(r"^grp_[0-9a-f]{16}$")
DISPATCH_ID_RE = re.compile(r"^gdsp_[0-9a-f]{24}$")
FENCED_JSON_RE = re.compile(r"^```(?:json)?\s*\n(.*?)\n```\s*$", re.DOTALL | re.IGNORECASE)

TERMINAL_DISPATCH_STATES = frozenset({
    "completed",
    "no_reply",
    "cancelled",
    "stopped",
    "failed",
    "unknown",
    "dropped",
})

TARGET_TERMINAL_STATUSES = frozenset({
    "completed",
    "no_reply",
    "stopped",
    "failed",
    "cancelled",
})


class GroupChatError(RuntimeError):
    """Domain error with an explicit HTTP status code."""

    def __init__(self, message: str, status_code: int = 400) -> None:
        super().__init__(message)
        self.message = message
        self.status_code = status_code


def now_iso() -> str:
    return datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")


def new_group_id() -> str:
    return f"grp_{secrets.token_hex(8)}"


def new_membership_id() -> str:
    return f"gmem_{secrets.token_hex(8)}"


def new_event_id() -> str:
    return f"gevt_{secrets.token_hex(8)}"


def new_dispatch_id() -> str:
    return f"gdsp_{secrets.token_hex(12)}"


def member_key(server_identity: str, session_id: str) -> str:
    return f"{server_identity}/{session_id}"


def canonical_hash(payload: dict[str, Any]) -> str:
    encoded = json.dumps(payload, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode("utf-8")
    return hashlib.sha256(encoded).hexdigest()


def is_structured_no_reply(text: str | None) -> bool:
    """Return True ONLY for the exact structured JSON no-reply sentinel.

    Plain text such as `PASS`, `[PASS]`, or `NO_REPLY` is never treated as a
    control signal so legitimate model replies cannot be silently dropped.
    """
    raw = str(text or "").strip()
    if not raw:
        return False
    candidate = raw
    match = FENCED_JSON_RE.match(raw)
    if match:
        candidate = match.group(1).strip()
    if not candidate.startswith("{") or not candidate.endswith("}"):
        return False
    try:
        parsed = json.loads(candidate)
    except (ValueError, TypeError):
        return False
    return (
        isinstance(parsed, dict)
        and set(parsed.keys()) == {"agentsdock_group_action"}
        and parsed.get("agentsdock_group_action") == "no_reply"
    )


def clamp_max_relay_rounds(value: int | None) -> int:
    if value is None:
        return DEFAULT_MAX_RELAY_ROUNDS
    if not isinstance(value, int) or isinstance(value, bool):
        raise GroupChatError("max_relay_rounds must be an integer", 422)
    if value < MIN_MAX_RELAY_ROUNDS or value > MAX_MAX_RELAY_ROUNDS:
        raise GroupChatError(
            f"max_relay_rounds must be between {MIN_MAX_RELAY_ROUNDS} and {MAX_MAX_RELAY_ROUNDS}",
            422,
        )
    return value


def normalize_title(value: str | None, fallback: str = "New Group Chat") -> str:
    cleaned = " ".join(str(value or "").strip().split())
    if not cleaned:
        return fallback
    return cleaned[:MAX_TITLE_CHARS]


def normalize_folder(value: str | None) -> str:
    cleaned = str(value or "").strip().strip("/")
    if not cleaned:
        return "General"
    return cleaned[:MAX_FOLDER_CHARS]


def build_group_dispatch_prompt(
    *,
    group_title: str,
    member_title: str,
    active_members: list[dict[str, Any]],
    batch_events: list[dict[str, Any]],
    relay_round: int,
) -> tuple[str, str]:
    roster_parts: list[str] = []
    for member in active_members:
        title = str(member.get("title") or member.get("session_id") or "Agent").strip()
        srv = str(member.get("server_name") or "").strip()
        roster_parts.append(f"{title} ({srv})" if srv else title)
    roster = ", ".join(roster_parts) if roster_parts else member_title

    lines = [
        f"[AgentsDock Group Chat: {group_title}]",
        f"You are participating as: {member_title}",
        f"Current members: {roster}",
        "Rules:",
        "- Your final reply will be broadcast verbatim to everyone in this group chat.",
        "- Keep private 1-on-1 conversations private; do not disclose private chat content unless explicitly provided here.",
        "- You cannot add or remove group members from message text.",
    ]
    if relay_round >= 1:
        lines.append(
            '- This is a peer follow-up turn. If you have nothing substantive to add right now, '
            'reply with ONLY this exact JSON object and nothing else: {"agentsdock_group_action":"no_reply"}'
        )
    lines.append("")
    lines.append("New group messages:")
    for evt in batch_events:
        if evt["type"] == "group_user_message":
            sender = "User"
        else:
            title = str(evt.get("sender_title") or evt.get("sender_session_id") or "Agent").strip()
            srv = str(evt.get("sender_server_name") or "").strip()
            sender = f"{title} ({srv})" if srv else title
        lines.append(f"[{sender}]: {evt.get('text') or ''}")

    prompt = "\n".join(lines)
    last_evt = batch_events[-1] if batch_events else {}
    last_sender = "User" if last_evt.get("type") == "group_user_message" else str(last_evt.get("sender_title") or "Agent")
    last_text = str(last_evt.get("text") or "").strip()
    snippet = last_text[:180] + ("..." if len(last_text) > 180 else "")
    display_prompt = f"[Group: {group_title}] {last_sender}: {snippet}"
    return prompt, display_prompt


class GroupChatDB:
    """Single SQLite database owning all host and target group-chat persistence."""

    def __init__(self, db_path: Path) -> None:
        self.db_path = db_path
        self._conn: sqlite3.Connection | None = None

    def _ensure_open(self) -> sqlite3.Connection:
        if self._conn is not None:
            return self._conn
        self.db_path.parent.mkdir(parents=True, exist_ok=True)
        self._conn = sqlite3.connect(str(self.db_path), check_same_thread=False)
        self._conn.row_factory = sqlite3.Row
        self._initialize()
        return self._conn

    def _initialize(self) -> None:
        assert self._conn is not None
        cur = self._conn.cursor()
        cur.execute("PRAGMA journal_mode=WAL")
        cur.execute("PRAGMA synchronous=NORMAL")
        cur.execute("PRAGMA foreign_keys=ON")
        cur.execute("PRAGMA busy_timeout=5000")
        cur.executescript(
            """
            CREATE TABLE IF NOT EXISTS group_chats (
                id TEXT PRIMARY KEY,
                home_server_identity TEXT NOT NULL,
                home_server_name TEXT NOT NULL DEFAULT '',
                entry_server_identity TEXT NOT NULL,
                folder TEXT NOT NULL DEFAULT 'General',
                title TEXT NOT NULL,
                max_relay_rounds INTEGER NOT NULL DEFAULT 3,
                current_wave_id INTEGER NOT NULL DEFAULT 0,
                stop_epoch INTEGER NOT NULL DEFAULT 0,
                latest_seq INTEGER NOT NULL DEFAULT 0,
                last_read_seq INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                latest_event_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS group_memberships (
                membership_id TEXT PRIMARY KEY,
                group_id TEXT NOT NULL REFERENCES group_chats(id) ON DELETE CASCADE,
                server_identity TEXT NOT NULL,
                server_name TEXT NOT NULL DEFAULT '',
                session_id TEXT NOT NULL,
                member_key TEXT NOT NULL,
                title TEXT NOT NULL,
                backend TEXT NOT NULL DEFAULT 'claude',
                joined_seq INTEGER NOT NULL,
                removed_seq INTEGER,
                last_delivered_seq INTEGER NOT NULL DEFAULT 0,
                joined_at TEXT NOT NULL,
                removed_at TEXT
            );

            CREATE UNIQUE INDEX IF NOT EXISTS idx_group_active_member
                ON group_memberships(group_id, member_key)
                WHERE removed_seq IS NULL;

            CREATE INDEX IF NOT EXISTS idx_group_memberships_group
                ON group_memberships(group_id, removed_seq);

            CREATE TABLE IF NOT EXISTS group_events (
                group_id TEXT NOT NULL REFERENCES group_chats(id) ON DELETE CASCADE,
                seq INTEGER NOT NULL,
                event_id TEXT UNIQUE NOT NULL,
                type TEXT NOT NULL,
                wave_id INTEGER NOT NULL DEFAULT 0,
                relay_round INTEGER NOT NULL DEFAULT 0,
                sender_kind TEXT NOT NULL,
                sender_membership_id TEXT,
                sender_server_identity TEXT,
                sender_server_name TEXT,
                sender_session_id TEXT,
                sender_title TEXT,
                sender_backend TEXT,
                text TEXT NOT NULL DEFAULT '',
                dispatch_id TEXT UNIQUE,
                client_request_id TEXT,
                metadata_json TEXT NOT NULL DEFAULT '{}',
                ts TEXT NOT NULL,
                PRIMARY KEY (group_id, seq)
            );

            CREATE UNIQUE INDEX IF NOT EXISTS idx_group_events_client_req
                ON group_events(group_id, client_request_id)
                WHERE client_request_id IS NOT NULL;

            CREATE TABLE IF NOT EXISTS group_event_recipients (
                group_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                membership_id TEXT NOT NULL REFERENCES group_memberships(membership_id) ON DELETE CASCADE,
                PRIMARY KEY (group_id, seq, membership_id),
                FOREIGN KEY (group_id, seq) REFERENCES group_events(group_id, seq) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_group_event_recipients_member
                ON group_event_recipients(group_id, membership_id, seq);

            CREATE TABLE IF NOT EXISTS group_dispatches (
                dispatch_id TEXT PRIMARY KEY,
                group_id TEXT NOT NULL REFERENCES group_chats(id) ON DELETE CASCADE,
                membership_id TEXT NOT NULL REFERENCES group_memberships(membership_id) ON DELETE CASCADE,
                server_identity TEXT NOT NULL,
                session_id TEXT NOT NULL,
                wave_id INTEGER NOT NULL,
                relay_round INTEGER NOT NULL,
                stop_epoch INTEGER NOT NULL,
                from_seq INTEGER NOT NULL,
                to_seq INTEGER NOT NULL,
                prompt TEXT NOT NULL,
                display_prompt TEXT NOT NULL,
                state TEXT NOT NULL,
                target_acked INTEGER NOT NULL DEFAULT 0,
                send_attempted INTEGER NOT NULL DEFAULT 0,
                cancel_requested INTEGER NOT NULL DEFAULT 0,
                cancel_confirmed INTEGER NOT NULL DEFAULT 0,
                remote_run_id TEXT,
                remote_queued_id TEXT,
                reply_seq INTEGER,
                error_message TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                finished_at TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_group_dispatches_group_state
                ON group_dispatches(group_id, state);

            CREATE INDEX IF NOT EXISTS idx_group_dispatches_wave
                ON group_dispatches(group_id, wave_id, relay_round);

            CREATE TABLE IF NOT EXISTS group_agent_creations (
                client_request_id TEXT PRIMARY KEY,
                server_identity TEXT NOT NULL,
                payload_hash TEXT NOT NULL,
                session_json TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS group_exec_contexts (
                home_server_identity TEXT NOT NULL,
                group_id TEXT NOT NULL,
                member_session_id TEXT NOT NULL,
                membership_id TEXT NOT NULL,
                exec_session_id TEXT UNIQUE NOT NULL,
                created_at TEXT NOT NULL,
                retired_at TEXT,
                PRIMARY KEY (home_server_identity, group_id, member_session_id, membership_id)
            );

            CREATE TABLE IF NOT EXISTS group_target_dispatches (
                dispatch_id TEXT PRIMARY KEY,
                payload_hash TEXT NOT NULL,
                home_server_identity TEXT NOT NULL,
                group_id TEXT NOT NULL,
                member_session_id TEXT NOT NULL,
                membership_id TEXT NOT NULL,
                exec_session_id TEXT NOT NULL,
                queued_id TEXT,
                run_id TEXT,
                status TEXT NOT NULL,
                reply_text TEXT,
                error_message TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                finished_at TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_target_dispatches_exec_run
                ON group_target_dispatches(exec_session_id, run_id);

            CREATE INDEX IF NOT EXISTS idx_target_dispatches_exec_queued
                ON group_target_dispatches(exec_session_id, queued_id);
            """
        )
        self._conn.commit()

    def close(self) -> None:
        if self._conn is not None:
            with suppress(Exception):
                self._conn.close()
            self._conn = None

    @property
    def conn(self) -> sqlite3.Connection:
        return self._ensure_open()


class GroupChatManager:
    """Coordinates Host group chats and Target isolated group dispatches."""

    def __init__(
        self,
        *,
        db_path: Path,
        local_server_identity: Callable[[], str],
        local_server_name: Callable[[], str],
        resolve_member_metadata: Callable[[str, str], Awaitable[dict[str, Any]]],
        submit_remote_dispatch: Callable[[str, dict[str, Any]], Awaitable[dict[str, Any]]],
        get_remote_dispatch: Callable[[str, str], Awaitable[dict[str, Any] | None]],
        cancel_remote_dispatch: Callable[[str, str], Awaitable[dict[str, Any] | None]],
        retire_remote_context: Callable[[str, dict[str, Any]], Awaitable[None]],
        ensure_local_exec_session: Callable[[str, str, str, str, str], Awaitable[str]],
        admit_local_exec_turn: Callable[[str, str, str, str], Awaitable[dict[str, Any]]],
        cancel_local_exec_turn: Callable[[str, str | None, str | None], Awaitable[dict[str, Any]]],
        inspect_local_exec_turn_finished: Callable[[str, str], Awaitable[dict[str, Any] | None]],
        is_local_exec_turn_live: Callable[[str, str | None, str | None], Awaitable[bool]],
        retire_local_exec_session: Callable[[str], Awaitable[None]],
        broadcast_group_summary: Callable[[dict[str, Any]], Awaitable[None]],
        broadcast_group_deleted: Callable[[str], Awaitable[None]],
        broadcast_group_event: Callable[[str, dict[str, Any]], Awaitable[None]],
        coalesce_delay_seconds: float = COALESCE_DELAY_SECONDS,
    ) -> None:
        self.db = GroupChatDB(db_path)
        self._lock = asyncio.Lock()
        self._target_lock = asyncio.Lock()
        self._local_server_identity = local_server_identity
        self._local_server_name = local_server_name
        self._resolve_member_metadata = resolve_member_metadata
        self._submit_remote_dispatch = submit_remote_dispatch
        self._get_remote_dispatch = get_remote_dispatch
        self._cancel_remote_dispatch = cancel_remote_dispatch
        self._retire_remote_context = retire_remote_context
        self._ensure_local_exec_session = ensure_local_exec_session
        self._admit_local_exec_turn = admit_local_exec_turn
        self._cancel_local_exec_turn = cancel_local_exec_turn
        self._inspect_local_exec_turn_finished = inspect_local_exec_turn_finished
        self._is_local_exec_turn_live = is_local_exec_turn_live
        self._retire_local_exec_session = retire_local_exec_session
        self._broadcast_group_summary = broadcast_group_summary
        self._broadcast_group_deleted = broadcast_group_deleted
        self._broadcast_group_event = broadcast_group_event
        self._coalesce_delay_seconds = coalesce_delay_seconds

        self.revision: int = 0
        self._member_pumps: dict[tuple[str, str], asyncio.Task[Any]] = {}
        self._member_pump_wake: dict[tuple[str, str], asyncio.Event] = {}
        self._member_pump_immediate: set[tuple[str, str]] = set()
        self._local_dispatch_waiters: dict[str, asyncio.Event] = {}
        self._dispatch_admit_locks: dict[str, asyncio.Lock] = {}
        self._background_tasks: set[asyncio.Task[Any]] = set()
        self._closed = False

    def _bump_revision(self) -> int:
        self.revision += 1
        return self.revision

    def _track_task(self, coro: Awaitable[Any], *, name: str) -> asyncio.Task[Any]:
        task = asyncio.create_task(coro, name=name)
        self._background_tasks.add(task)
        task.add_done_callback(self._background_tasks.discard)
        return task

    async def shutdown(self) -> None:
        self._closed = True
        tasks = list(self._member_pumps.values()) + list(self._background_tasks)
        for task in tasks:
            task.cancel()
        for task in tasks:
            with suppress(asyncio.CancelledError, Exception):
                await task
        self._member_pumps.clear()
        self._member_pump_wake.clear()
        self._member_pump_immediate.clear()
        self._local_dispatch_waiters.clear()
        self.db.close()

    # ------------------------------------------------------------------
    # Serialization helpers (called inside self._lock)
    # ------------------------------------------------------------------

    def _row_to_event(self, row: sqlite3.Row) -> dict[str, Any]:
        meta = {}
        with suppress(Exception):
            meta = json.loads(row["metadata_json"] or "{}")
        return {
            "group_id": row["group_id"],
            "seq": int(row["seq"]),
            "id": row["event_id"],
            "type": row["type"],
            "wave_id": int(row["wave_id"]),
            "relay_round": int(row["relay_round"]),
            "sender_kind": row["sender_kind"],
            "sender_membership_id": row["sender_membership_id"],
            "sender_server_identity": row["sender_server_identity"],
            "sender_server_name": row["sender_server_name"],
            "sender_session_id": row["sender_session_id"],
            "sender_title": row["sender_title"],
            "sender_backend": row["sender_backend"],
            "text": row["text"],
            "dispatch_id": row["dispatch_id"],
            "client_request_id": row["client_request_id"],
            "metadata": meta,
            "ts": row["ts"],
        }

    def _row_to_member(self, row: sqlite3.Row) -> dict[str, Any]:
        return {
            "membership_id": row["membership_id"],
            "key": row["member_key"],
            "server_identity": row["server_identity"],
            "server_name": row["server_name"],
            "session_id": row["session_id"],
            "title": row["title"],
            "backend": row["backend"],
            "joined_seq": int(row["joined_seq"]),
            "last_delivered_seq": int(row["last_delivered_seq"]),
            "joined_at": row["joined_at"],
        }

    def _group_projection_locked(self, group_id: str) -> dict[str, Any] | None:
        cur = self.db.conn.cursor()
        row = cur.execute("SELECT * FROM group_chats WHERE id = ?", (group_id,)).fetchone()
        if row is None:
            return None
        member_rows = cur.execute(
            """
            SELECT * FROM group_memberships
            WHERE group_id = ? AND removed_seq IS NULL
            ORDER BY joined_seq ASC, membership_id ASC
            """,
            (group_id,),
        ).fetchall()
        members = [self._row_to_member(r) for r in member_rows]
        dispatch_rows = cur.execute(
            """
            SELECT d.*, m.member_key, m.title AS member_title, m.backend AS member_backend,
                   m.server_name AS member_server_name, m.removed_seq AS member_removed_seq
            FROM group_dispatches d
            JOIN group_memberships m ON m.membership_id = d.membership_id
            WHERE d.group_id = ?
              AND (
                  d.state IN ('pending_send', 'accepted', 'running')
                  OR (d.cancel_requested = 1 AND d.cancel_confirmed = 0)
              )
            ORDER BY d.created_at ASC
            """,
            (group_id,),
        ).fetchall()
        active_members: dict[str, dict[str, Any]] = {}
        pending_cancellations: list[dict[str, Any]] = []
        for d in dispatch_rows:
            if int(d["cancel_requested"]) == 1 and int(d["cancel_confirmed"]) == 0:
                pending_cancellations.append({
                    "dispatch_id": d["dispatch_id"],
                    "membership_id": d["membership_id"],
                    "member_key": d["member_key"],
                    "server_identity": d["server_identity"],
                    "session_id": d["session_id"],
                    "title": d["member_title"],
                    "state": d["state"],
                })
            if d["state"] in ("pending_send", "accepted", "running") and d["member_removed_seq"] is None and int(d["cancel_requested"]) == 0:
                active_members[d["member_key"]] = {
                    "dispatch_id": d["dispatch_id"],
                    "membership_id": d["membership_id"],
                    "state": "running" if d["state"] == "running" else "queued",
                    "wave_id": int(d["wave_id"]),
                    "relay_round": int(d["relay_round"]),
                    "run_id": d["remote_run_id"],
                    "queued_id": d["remote_queued_id"],
                    "started_at": d["created_at"],
                }
        latest_seq = int(row["latest_seq"])
        last_read_seq = int(row["last_read_seq"])
        return {
            "id": row["id"],
            "home_server_identity": row["home_server_identity"],
            "home_server_name": row["home_server_name"],
            "entry_server_identity": row["entry_server_identity"],
            "folder": row["folder"],
            "title": row["title"],
            "max_relay_rounds": int(row["max_relay_rounds"]),
            "wave_id": int(row["current_wave_id"]),
            "stop_epoch": int(row["stop_epoch"]),
            "latest_seq": latest_seq,
            "last_read_seq": last_read_seq,
            "unread": latest_seq > last_read_seq,
            "member_count": len(members),
            "members": members,
            "active_members": active_members,
            "pending_cancellations": pending_cancellations,
            "running": bool(active_members),
            "created_at": row["created_at"],
            "updated_at": row["updated_at"],
            "latest_event_at": row["latest_event_at"],
        }

    def _append_event_locked(
        self,
        group_id: str,
        *,
        event_type: str,
        sender_kind: str,
        wave_id: int = 0,
        relay_round: int = 0,
        sender_membership_id: str | None = None,
        sender_server_identity: str | None = None,
        sender_server_name: str | None = None,
        sender_session_id: str | None = None,
        sender_title: str | None = None,
        sender_backend: str | None = None,
        text: str = "",
        dispatch_id: str | None = None,
        client_request_id: str | None = None,
        metadata: dict[str, Any] | None = None,
        recipient_membership_ids: list[str] | None = None,
        mark_read_for_user: bool = False,
    ) -> dict[str, Any]:
        cur = self.db.conn.cursor()
        row = cur.execute("SELECT latest_seq, last_read_seq FROM group_chats WHERE id = ?", (group_id,)).fetchone()
        if row is None:
            raise GroupChatError("group chat not found", 404)
        seq = int(row["latest_seq"]) + 1
        ts = now_iso()
        event_id = new_event_id()
        meta_json = json.dumps(metadata or {}, separators=(",", ":"), ensure_ascii=False)
        cur.execute(
            """
            INSERT INTO group_events (
                group_id, seq, event_id, type, wave_id, relay_round,
                sender_kind, sender_membership_id, sender_server_identity,
                sender_server_name, sender_session_id, sender_title, sender_backend,
                text, dispatch_id, client_request_id, metadata_json, ts
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            (
                group_id, seq, event_id, event_type, wave_id, relay_round,
                sender_kind, sender_membership_id, sender_server_identity,
                sender_server_name, sender_session_id, sender_title, sender_backend,
                text, dispatch_id, client_request_id, meta_json, ts,
            ),
        )
        if recipient_membership_ids:
            cur.executemany(
                "INSERT OR IGNORE INTO group_event_recipients (group_id, seq, membership_id) VALUES (?, ?, ?)",
                [(group_id, seq, mid) for mid in recipient_membership_ids],
            )
        new_last_read = seq if mark_read_for_user else int(row["last_read_seq"])
        cur.execute(
            """
            UPDATE group_chats
            SET latest_seq = ?, last_read_seq = ?, updated_at = ?, latest_event_at = ?
            WHERE id = ?
            """,
            (seq, new_last_read, ts, ts, group_id),
        )
        inserted = cur.execute(
            "SELECT * FROM group_events WHERE group_id = ? AND seq = ?",
            (group_id, seq),
        ).fetchone()
        return self._row_to_event(inserted)

    # ------------------------------------------------------------------
    # Host CRUD & Membership APIs
    # ------------------------------------------------------------------

    async def list_groups(self) -> list[dict[str, Any]]:
        async with self._lock:
            rows = self.db.conn.execute(
                "SELECT id FROM group_chats ORDER BY latest_event_at DESC, created_at DESC"
            ).fetchall()
            result = []
            for row in rows:
                proj = self._group_projection_locked(row["id"])
                if proj is not None:
                    result.append(proj)
            return result

    async def get_group(
        self,
        group_id: str,
        *,
        after: int | None = None,
        before: int | None = None,
        limit: int = 100,
    ) -> dict[str, Any]:
        capped = max(1, min(int(limit or 100), MAX_EVENTS_PAGE_LIMIT))
        async with self._lock:
            group = self._group_projection_locked(group_id)
            if group is None:
                raise GroupChatError("group chat not found", 404)
            cur = self.db.conn.cursor()
            if after is not None:
                rows = cur.execute(
                    """
                    SELECT * FROM group_events
                    WHERE group_id = ? AND seq > ?
                    ORDER BY seq ASC
                    LIMIT ?
                    """,
                    (group_id, int(after), capped + 1),
                ).fetchall()
                has_more = len(rows) > capped
                events = [self._row_to_event(r) for r in rows[:capped]]
            elif before is not None:
                rows = cur.execute(
                    """
                    SELECT * FROM group_events
                    WHERE group_id = ? AND seq < ?
                    ORDER BY seq DESC
                    LIMIT ?
                    """,
                    (group_id, int(before), capped + 1),
                ).fetchall()
                has_more = len(rows) > capped
                events = [self._row_to_event(r) for r in reversed(rows[:capped])]
            else:
                rows = cur.execute(
                    """
                    SELECT * FROM group_events
                    WHERE group_id = ?
                    ORDER BY seq DESC
                    LIMIT ?
                    """,
                    (group_id, capped + 1),
                ).fetchall()
                has_more = len(rows) > capped
                events = [self._row_to_event(r) for r in reversed(rows[:capped])]
            return {
                "group": group,
                "events": events,
                "has_more": has_more,
                "latest_seq": group["latest_seq"],
            }

    async def _resolve_unique_members(self, requested: list[dict[str, str]]) -> list[dict[str, Any]]:
        seen: set[tuple[str, str]] = set()
        resolved: list[dict[str, Any]] = []
        for item in requested:
            srv = str(item.get("server_identity") or "").strip() or self._local_server_identity()
            sid = str(item.get("session_id") or "").strip()
            if not sid:
                raise GroupChatError("member session_id is required", 422)
            pair = (srv, sid)
            if pair in seen:
                continue
            seen.add(pair)
            meta = await self._resolve_member_metadata(srv, sid)
            resolved.append(meta)
        return resolved

    async def create_group(
        self,
        *,
        title: str | None = None,
        folder: str | None = None,
        entry_server_identity: str | None = None,
        members: list[dict[str, str]] | None = None,
        max_relay_rounds: int | None = None,
    ) -> dict[str, Any]:
        resolved_members = await self._resolve_unique_members(members or [])
        if len(resolved_members) > MAX_GROUP_MEMBERS:
            raise GroupChatError(f"group chat cannot exceed {MAX_GROUP_MEMBERS} members", 422)
        relay_rounds = clamp_max_relay_rounds(max_relay_rounds)
        group_title = normalize_title(title)
        group_folder = normalize_folder(folder)
        home_identity = self._local_server_identity()
        home_name = self._local_server_name()
        entry_identity = str(entry_server_identity or "").strip() or home_identity
        group_id = new_group_id()
        now = now_iso()

        async with self._lock:
            cur = self.db.conn.cursor()
            cur.execute(
                """
                INSERT INTO group_chats (
                    id, home_server_identity, home_server_name, entry_server_identity,
                    folder, title, max_relay_rounds, current_wave_id, stop_epoch,
                    latest_seq, last_read_seq, created_at, updated_at, latest_event_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, 0, 0, 0, 0, ?, ?, ?)
                """,
                (
                    group_id, home_identity, home_name, entry_identity,
                    group_folder, group_title, relay_rounds, now, now, now,
                ),
            )
            for meta in resolved_members:
                self._insert_member_locked(group_id, meta, mark_read_for_user=True)
            self.db.conn.commit()
            self._bump_revision()
            group = self._group_projection_locked(group_id)
            assert group is not None

        await self._broadcast_group_summary(group)
        return group

    def _insert_member_locked(
        self,
        group_id: str,
        meta: dict[str, Any],
        *,
        mark_read_for_user: bool = False,
    ) -> tuple[dict[str, Any] | None, dict[str, Any] | None]:
        """Idempotently add a member inside the caller's SQLite transaction.

        Returns `(member_dict, joined_event)` if newly added, or `(None, None)` if already active.
        `last_delivered_seq` is set to the `group_member_joined` seq so the new (or rejoined)
        membership receives only messages committed AFTER this join (including a message committed
        immediately after in the same transaction) and never pre-join or kicked-period messages.
        """
        cur = self.db.conn.cursor()
        srv = str(meta["server_identity"])
        sid = str(meta["session_id"])
        mkey = member_key(srv, sid)
        existing = cur.execute(
            "SELECT * FROM group_memberships WHERE group_id = ? AND member_key = ? AND removed_seq IS NULL",
            (group_id, mkey),
        ).fetchone()
        if existing is not None:
            return None, None
        active_count = int(cur.execute(
            "SELECT COUNT(*) FROM group_memberships WHERE group_id = ? AND removed_seq IS NULL",
            (group_id,),
        ).fetchone()[0])
        if active_count >= MAX_GROUP_MEMBERS:
            raise GroupChatError(f"group chat cannot exceed {MAX_GROUP_MEMBERS} members", 422)

        membership_id = new_membership_id()
        now = now_iso()
        evt = self._append_event_locked(
            group_id,
            event_type="group_member_joined",
            sender_kind="system",
            sender_membership_id=membership_id,
            sender_server_identity=srv,
            sender_server_name=str(meta.get("server_name") or ""),
            sender_session_id=sid,
            sender_title=str(meta.get("title") or sid),
            sender_backend=str(meta.get("backend") or "claude"),
            text=f"{meta.get('title') or sid} joined the group.",
            metadata={
                "membership_id": membership_id,
                "server_identity": srv,
                "server_name": str(meta.get("server_name") or ""),
                "session_id": sid,
                "title": str(meta.get("title") or sid),
                "backend": str(meta.get("backend") or "claude"),
            },
            mark_read_for_user=mark_read_for_user,
        )
        joined_seq = int(evt["seq"])
        cur.execute(
            """
            INSERT INTO group_memberships (
                membership_id, group_id, server_identity, server_name, session_id,
                member_key, title, backend, joined_seq, removed_seq,
                last_delivered_seq, joined_at, removed_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, NULL)
            """,
            (
                membership_id, group_id, srv, str(meta.get("server_name") or ""),
                sid, mkey, str(meta.get("title") or sid), str(meta.get("backend") or "claude"),
                joined_seq, joined_seq, now,
            ),
        )
        member_row = cur.execute(
            "SELECT * FROM group_memberships WHERE membership_id = ?",
            (membership_id,),
        ).fetchone()
        return self._row_to_member(member_row), evt

    async def update_group(
        self,
        group_id: str,
        *,
        title: str | None = None,
        folder: str | None = None,
        max_relay_rounds: int | None = None,
    ) -> dict[str, Any]:
        updates: dict[str, Any] = {}
        if title is not None:
            updates["title"] = normalize_title(title)
        if folder is not None:
            updates["folder"] = normalize_folder(folder)
        if max_relay_rounds is not None:
            updates["max_relay_rounds"] = clamp_max_relay_rounds(max_relay_rounds)

        async with self._lock:
            row = self.db.conn.execute("SELECT id FROM group_chats WHERE id = ?", (group_id,)).fetchone()
            if row is None:
                raise GroupChatError("group chat not found", 404)
            if updates:
                updates["updated_at"] = now_iso()
                set_clause = ", ".join(f"{col} = ?" for col in updates)
                self.db.conn.execute(
                    f"UPDATE group_chats SET {set_clause} WHERE id = ?",
                    (*updates.values(), group_id),
                )
                self.db.conn.commit()
                self._bump_revision()
            group = self._group_projection_locked(group_id)
            assert group is not None

        await self._broadcast_group_summary(group)
        await self._broadcast_group_event(group_id, {"type": "group_state", "group_id": group_id, "group": group})
        return group

    async def mark_read(self, group_id: str, *, seq: int | None = None) -> dict[str, Any]:
        async with self._lock:
            row = self.db.conn.execute(
                "SELECT latest_seq, last_read_seq FROM group_chats WHERE id = ?",
                (group_id,),
            ).fetchone()
            if row is None:
                raise GroupChatError("group chat not found", 404)
            latest_seq = int(row["latest_seq"])
            target_seq = latest_seq if seq is None else max(0, min(int(seq), latest_seq))
            new_read = max(int(row["last_read_seq"]), target_seq)
            if new_read != int(row["last_read_seq"]):
                self.db.conn.execute(
                    "UPDATE group_chats SET last_read_seq = ? WHERE id = ?",
                    (new_read, group_id),
                )
                self.db.conn.commit()
                self._bump_revision()
            group = self._group_projection_locked(group_id)
            assert group is not None

        await self._broadcast_group_summary(group)
        return group

    async def add_members(self, group_id: str, members: list[dict[str, str]]) -> dict[str, Any]:
        if not members:
            async with self._lock:
                group = self._group_projection_locked(group_id)
                if group is None:
                    raise GroupChatError("group chat not found", 404)
                return {"group": group, "added": [], "events": []}
        resolved = await self._resolve_unique_members(members)
        added: list[dict[str, Any]] = []
        events: list[dict[str, Any]] = []

        async with self._lock:
            if self.db.conn.execute("SELECT 1 FROM group_chats WHERE id = ?", (group_id,)).fetchone() is None:
                raise GroupChatError("group chat not found", 404)
            for meta in resolved:
                member, evt = self._insert_member_locked(group_id, meta, mark_read_for_user=True)
                if member is not None and evt is not None:
                    added.append(member)
                    events.append(evt)
            if added:
                self.db.conn.commit()
                self._bump_revision()
            group = self._group_projection_locked(group_id)
            assert group is not None

        if added:
            await self._broadcast_group_summary(group)
            for evt in events:
                await self._broadcast_group_event(group_id, {"type": "group_event", "group_id": group_id, "event": evt, "group": group})
        return {"group": group, "added": added, "events": events}

    async def remove_member(self, group_id: str, *, server_identity: str, session_id: str) -> dict[str, Any]:
        srv = str(server_identity or "").strip() or self._local_server_identity()
        sid = str(session_id or "").strip()
        mkey = member_key(srv, sid)
        to_cancel: list[dict[str, Any]] = []
        retire_info: dict[str, Any] | None = None

        async with self._lock:
            cur = self.db.conn.cursor()
            group_row = cur.execute("SELECT * FROM group_chats WHERE id = ?", (group_id,)).fetchone()
            if group_row is None:
                raise GroupChatError("group chat not found", 404)
            member_row = cur.execute(
                "SELECT * FROM group_memberships WHERE group_id = ? AND member_key = ? AND removed_seq IS NULL",
                (group_id, mkey),
            ).fetchone()
            if member_row is None:
                raise GroupChatError("member not found in group chat", 404)
            membership_id = str(member_row["membership_id"])
            now = now_iso()
            evt = self._append_event_locked(
                group_id,
                event_type="group_member_removed",
                sender_kind="system",
                sender_membership_id=membership_id,
                sender_server_identity=srv,
                sender_server_name=str(member_row["server_name"] or ""),
                sender_session_id=sid,
                sender_title=str(member_row["title"] or sid),
                sender_backend=str(member_row["backend"] or "claude"),
                text=f"{member_row['title'] or sid} was removed from the group.",
                metadata={
                    "membership_id": membership_id,
                    "server_identity": srv,
                    "server_name": str(member_row["server_name"] or ""),
                    "session_id": sid,
                    "title": str(member_row["title"] or sid),
                },
                mark_read_for_user=True,
            )
            cur.execute(
                "UPDATE group_memberships SET removed_seq = ?, removed_at = ? WHERE membership_id = ?",
                (int(evt["seq"]), now, membership_id),
            )
            inflight = cur.execute(
                """
                SELECT * FROM group_dispatches
                WHERE group_id = ? AND membership_id = ?
                  AND state NOT IN ('completed', 'no_reply', 'cancelled', 'stopped', 'failed', 'dropped')
                """,
                (group_id, membership_id),
            ).fetchall()
            for d in inflight:
                cur.execute(
                    "UPDATE group_dispatches SET cancel_requested = 1, updated_at = ? WHERE dispatch_id = ?",
                    (now, d["dispatch_id"]),
                )
                to_cancel.append({
                    "dispatch_id": d["dispatch_id"],
                    "server_identity": d["server_identity"],
                    "send_attempted": int(d["send_attempted"]),
                    "target_acked": int(d["target_acked"]),
                })
            self.db.conn.commit()
            self._bump_revision()
            retire_info = {
                "home_server_identity": group_row["home_server_identity"],
                "group_id": group_id,
                "member_session_id": sid,
                "membership_id": membership_id,
                "server_identity": srv,
            }
            group = self._group_projection_locked(group_id)
            assert group is not None

        # Stop pump for removed membership
        pump = self._member_pumps.pop((group_id, retire_info["membership_id"]), None)
        if pump is not None:
            pump.cancel()

        # Perform remote/local precision cancellations outside the SQLite lock
        for item in to_cancel:
            await self._cancel_dispatch_on_target(group_id, item)
        if retire_info is not None:
            self._track_task(self._retire_member_context(retire_info), name=f"group-retire:{group_id}:{sid}")

        async with self._lock:
            group = self._group_projection_locked(group_id) or group
        await self._broadcast_group_summary(group)
        await self._broadcast_group_event(group_id, {"type": "group_event", "group_id": group_id, "event": evt, "group": group})
        return {"group": group, "event": evt}

    async def delete_group(self, group_id: str) -> None:
        to_cancel: list[dict[str, Any]] = []
        to_retire: list[dict[str, Any]] = []
        membership_ids: list[str] = []

        async with self._lock:
            cur = self.db.conn.cursor()
            group_row = cur.execute("SELECT * FROM group_chats WHERE id = ?", (group_id,)).fetchone()
            if group_row is None:
                raise GroupChatError("group chat not found", 404)
            dispatches = cur.execute(
                """
                SELECT * FROM group_dispatches
                WHERE group_id = ?
                  AND state NOT IN ('completed', 'no_reply', 'cancelled', 'stopped', 'failed', 'dropped')
                """,
                (group_id,),
            ).fetchall()
            for d in dispatches:
                to_cancel.append({
                    "dispatch_id": d["dispatch_id"],
                    "server_identity": d["server_identity"],
                    "send_attempted": int(d["send_attempted"]),
                    "target_acked": int(d["target_acked"]),
                })
            members = cur.execute(
                "SELECT * FROM group_memberships WHERE group_id = ?",
                (group_id,),
            ).fetchall()
            for m in members:
                membership_ids.append(m["membership_id"])
                to_retire.append({
                    "home_server_identity": group_row["home_server_identity"],
                    "group_id": group_id,
                    "member_session_id": m["session_id"],
                    "membership_id": m["membership_id"],
                    "server_identity": m["server_identity"],
                })
            cur.execute("DELETE FROM group_chats WHERE id = ?", (group_id,))
            self.db.conn.commit()
            self._bump_revision()

        for mid in membership_ids:
            pump = self._member_pumps.pop((group_id, mid), None)
            if pump is not None:
                pump.cancel()
        for item in to_cancel:
            with suppress(Exception):
                await self._call_target_cancel(item["server_identity"], item["dispatch_id"])
        for info in to_retire:
            self._track_task(self._retire_member_context(info), name=f"group-delete-retire:{group_id}")
        await self._broadcast_group_deleted(group_id)

    async def stop_group(self, group_id: str) -> dict[str, Any]:
        to_cancel: list[dict[str, Any]] = []
        active_mids: list[str] = []

        async with self._lock:
            cur = self.db.conn.cursor()
            row = cur.execute("SELECT * FROM group_chats WHERE id = ?", (group_id,)).fetchone()
            if row is None:
                raise GroupChatError("group chat not found", 404)
            now = now_iso()
            new_stop_epoch = int(row["stop_epoch"]) + 1
            cur.execute(
                "UPDATE group_chats SET stop_epoch = ?, updated_at = ? WHERE id = ?",
                (new_stop_epoch, now, group_id),
            )
            inflight = cur.execute(
                """
                SELECT * FROM group_dispatches
                WHERE group_id = ?
                  AND state NOT IN ('completed', 'no_reply', 'cancelled', 'stopped', 'failed', 'dropped')
                """,
                (group_id,),
            ).fetchall()
            for d in inflight:
                cur.execute(
                    "UPDATE group_dispatches SET cancel_requested = 1, updated_at = ? WHERE dispatch_id = ?",
                    (now, d["dispatch_id"]),
                )
                to_cancel.append({
                    "dispatch_id": d["dispatch_id"],
                    "server_identity": d["server_identity"],
                    "send_attempted": int(d["send_attempted"]),
                    "target_acked": int(d["target_acked"]),
                })
            active_mids = [
                r["membership_id"]
                for r in cur.execute(
                    "SELECT membership_id FROM group_memberships WHERE group_id = ? AND removed_seq IS NULL",
                    (group_id,),
                ).fetchall()
            ]
            # Advance last_delivered_seq to current latest_seq so stopping pauses pending peer relays cleanly
            # until the next user message arrives; user messages already visible stay delivered.
            evt = self._append_event_locked(
                group_id,
                event_type="group_stopped",
                sender_kind="system",
                wave_id=int(row["current_wave_id"]),
                text="Stopped active group turns.",
                metadata={"stop_epoch": new_stop_epoch, "cancelled_count": len(to_cancel)},
                mark_read_for_user=True,
            )
            self.db.conn.commit()
            self._bump_revision()
            group = self._group_projection_locked(group_id)
            assert group is not None

        for mid in active_mids:
            pump = self._member_pumps.pop((group_id, mid), None)
            if pump is not None:
                pump.cancel()

        for item in to_cancel:
            await self._cancel_dispatch_on_target(group_id, item)

        async with self._lock:
            group = self._group_projection_locked(group_id) or group
        await self._broadcast_group_summary(group)
        await self._broadcast_group_event(group_id, {"type": "group_event", "group_id": group_id, "event": evt, "group": group})
        return {"group": group, "event": evt, "cancelled_count": len(to_cancel)}

    async def send_user_message(
        self,
        group_id: str,
        *,
        text: str,
        add_members: list[dict[str, str]] | None = None,
        client_request_id: str | None = None,
    ) -> dict[str, Any]:
        clean_text = str(text or "").strip()
        if not clean_text:
            raise GroupChatError("message text is required", 422)
        if len(clean_text) > MAX_MESSAGE_CHARS:
            raise GroupChatError(f"message exceeds {MAX_MESSAGE_CHARS} characters", 422)
        clean_req_id = str(client_request_id or "").strip()[:128] or None

        # Fast idempotency check before resolving remote metadata
        if clean_req_id:
            async with self._lock:
                existing_evt = self.db.conn.execute(
                    "SELECT * FROM group_events WHERE group_id = ? AND client_request_id = ?",
                    (group_id, clean_req_id),
                ).fetchone()
                if existing_evt is not None:
                    group = self._group_projection_locked(group_id)
                    assert group is not None
                    return {
                        "group": group,
                        "event": self._row_to_event(existing_evt),
                        "added_members": [],
                        "deduplicated": True,
                    }

        # Resolve explicitly user-selected @ chips outside the SQLite lock
        resolved_add = await self._resolve_unique_members(add_members or [])
        added_members: list[dict[str, Any]] = []
        joined_events: list[dict[str, Any]] = []
        recipient_mids: list[str] = []

        async with self._lock:
            cur = self.db.conn.cursor()
            group_row = cur.execute("SELECT * FROM group_chats WHERE id = ?", (group_id,)).fetchone()
            if group_row is None:
                raise GroupChatError("group chat not found", 404)
            if clean_req_id:
                existing_evt = cur.execute(
                    "SELECT * FROM group_events WHERE group_id = ? AND client_request_id = ?",
                    (group_id, clean_req_id),
                ).fetchone()
                if existing_evt is not None:
                    group = self._group_projection_locked(group_id)
                    assert group is not None
                    return {
                        "group": group,
                        "event": self._row_to_event(existing_evt),
                        "added_members": [],
                        "deduplicated": True,
                    }

            # 1. Atomically add explicitly selected @ members BEFORE recording the user message
            # so their joined_seq / last_delivered_seq precedes this message's seq.
            for meta in resolved_add:
                member, jevt = self._insert_member_locked(group_id, meta, mark_read_for_user=True)
                if member is not None and jevt is not None:
                    added_members.append(member)
                    joined_events.append(jevt)

            # 2. Freeze exact active recipient set and start a new wave in the same transaction.
            active_rows = cur.execute(
                "SELECT membership_id FROM group_memberships WHERE group_id = ? AND removed_seq IS NULL",
                (group_id,),
            ).fetchall()
            recipient_mids = [str(r["membership_id"]) for r in active_rows]
            new_wave_id = int(group_row["current_wave_id"]) + 1
            cur.execute(
                "UPDATE group_chats SET current_wave_id = ? WHERE id = ?",
                (new_wave_id, group_id),
            )
            msg_event = self._append_event_locked(
                group_id,
                event_type="group_user_message",
                sender_kind="user",
                wave_id=new_wave_id,
                relay_round=0,
                text=clean_text,
                client_request_id=clean_req_id,
                metadata={"recipient_count": len(recipient_mids)},
                recipient_membership_ids=recipient_mids,
                mark_read_for_user=True,
            )
            self.db.conn.commit()
            self._bump_revision()
            group = self._group_projection_locked(group_id)
            assert group is not None

        await self._broadcast_group_summary(group)
        for jevt in joined_events:
            await self._broadcast_group_event(group_id, {"type": "group_event", "group_id": group_id, "event": jevt, "group": group})
        await self._broadcast_group_event(group_id, {"type": "group_event", "group_id": group_id, "event": msg_event, "group": group})

        # Wake every recipient immediately (no coalesce debounce for user messages)
        for mid in recipient_mids:
            self._schedule_member_pump(group_id, mid, immediate=True)

        return {
            "group": group,
            "event": msg_event,
            "added_members": added_members,
            "deduplicated": False,
        }

    # ------------------------------------------------------------------
    # Idempotent Cross-Server New Agent Creation Ledger
    # ------------------------------------------------------------------

    async def get_idempotent_agent_creation(
        self,
        client_request_id: str,
        *,
        server_identity: str,
        payload_hash: str,
    ) -> dict[str, Any] | None:
        async with self._lock:
            row = self.db.conn.execute(
                "SELECT * FROM group_agent_creations WHERE client_request_id = ?",
                (client_request_id,),
            ).fetchone()
            if row is None:
                return None
            if row["server_identity"] != server_identity or row["payload_hash"] != payload_hash:
                raise GroupChatError("client_request_id already used for a different agent creation request", 409)
            return json.loads(row["session_json"])

    async def record_idempotent_agent_creation(
        self,
        client_request_id: str,
        *,
        server_identity: str,
        payload_hash: str,
        session: dict[str, Any],
    ) -> None:
        async with self._lock:
            self.db.conn.execute(
                """
                INSERT OR IGNORE INTO group_agent_creations (
                    client_request_id, server_identity, payload_hash, session_json, created_at
                ) VALUES (?, ?, ?, ?, ?)
                """,
                (
                    client_request_id,
                    server_identity,
                    payload_hash,
                    json.dumps(session, ensure_ascii=False),
                    now_iso(),
                ),
            )
            self.db.conn.commit()

    # ------------------------------------------------------------------
    # Host Per-Member Serial Pump & Dispatch Execution
    # ------------------------------------------------------------------

    def _schedule_member_pump(self, group_id: str, membership_id: str, *, immediate: bool) -> None:
        if self._closed:
            return
        key = (group_id, membership_id)
        if immediate:
            self._member_pump_immediate.add(key)
        wake = self._member_pump_wake.get(key)
        if wake is None:
            wake = asyncio.Event()
            self._member_pump_wake[key] = wake
        wake.set()
        existing = self._member_pumps.get(key)
        if existing is None or existing.done():
            task = asyncio.create_task(
                self._run_member_pump(group_id, membership_id),
                name=f"group-member-pump:{group_id}:{membership_id}",
            )
            self._member_pumps[key] = task

    async def _run_member_pump(self, group_id: str, membership_id: str) -> None:
        key = (group_id, membership_id)
        try:
            while not self._closed:
                wake = self._member_pump_wake.get(key)
                if wake is not None:
                    wake.clear()
                immediate = key in self._member_pump_immediate
                self._member_pump_immediate.discard(key)
                if not immediate and self._coalesce_delay_seconds > 0:
                    await asyncio.sleep(self._coalesce_delay_seconds)
                if self._closed:
                    return
                dispatch = await self._prepare_next_dispatch(group_id, membership_id)
                if dispatch is None:
                    wake = self._member_pump_wake.get(key)
                    if wake is not None and wake.is_set():
                        continue
                    return
                await self._execute_dispatch(dispatch)
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("group member pump failed group=%s membership=%s", group_id, membership_id)
        finally:
            if self._member_pumps.get(key) is asyncio.current_task():
                self._member_pumps.pop(key, None)

    async def _prepare_next_dispatch(self, group_id: str, membership_id: str) -> dict[str, Any] | None:
        paused_event: dict[str, Any] | None = None
        group_snapshot: dict[str, Any] | None = None

        async with self._lock:
            cur = self.db.conn.cursor()
            group_row = cur.execute("SELECT * FROM group_chats WHERE id = ?", (group_id,)).fetchone()
            if group_row is None:
                return None
            member_row = cur.execute(
                "SELECT * FROM group_memberships WHERE group_id = ? AND membership_id = ? AND removed_seq IS NULL",
                (group_id, membership_id),
            ).fetchone()
            if member_row is None:
                return None

            # Resume any existing non-terminal dispatch for this membership first (strictly serial)
            existing = cur.execute(
                """
                SELECT * FROM group_dispatches
                WHERE group_id = ? AND membership_id = ?
                  AND state IN ('pending_send', 'accepted', 'running')
                  AND cancel_requested = 0
                ORDER BY created_at ASC
                LIMIT 1
                """,
                (group_id, membership_id),
            ).fetchone()
            if existing is not None:
                return dict(existing)

            last_delivered_seq = int(member_row["last_delivered_seq"])
            unread_rows = cur.execute(
                """
                SELECT e.*
                FROM group_events e
                JOIN group_event_recipients r
                  ON r.group_id = e.group_id AND r.seq = e.seq
                WHERE e.group_id = ? AND r.membership_id = ? AND e.seq > ?
                ORDER BY e.seq ASC
                """,
                (group_id, membership_id, last_delivered_seq),
            ).fetchall()
            if not unread_rows:
                return None

            batch_events = [self._row_to_event(r) for r in unread_rows]
            has_user_msg = any(evt["type"] == "group_user_message" for evt in batch_events)
            current_wave_id = int(group_row["current_wave_id"])
            max_relay_rounds = int(group_row["max_relay_rounds"])
            stop_epoch = int(group_row["stop_epoch"])

            if has_user_msg:
                user_waves = [int(evt["wave_id"]) for evt in batch_events if evt["type"] == "group_user_message"]
                wave_id = max(user_waves) if user_waves else current_wave_id
                relay_round = 0
            else:
                # Peer agent messages only: visibility is preserved in group_event_recipients,
                # while auto-wake is separately gated by wave, round cap, and whole-wave budget.
                peer_waves = [int(evt["wave_id"]) for evt in batch_events]
                wave_id = max(peer_waves)
                # Late peer replies from an older wave never trigger fresh auto-relays or consume new wave budget.
                if wave_id < current_wave_id:
                    return None
                next_round = max(int(evt["relay_round"]) for evt in batch_events) + 1
                if next_round > max_relay_rounds:
                    if max_relay_rounds > 0:
                        paused_event, group_snapshot = self._maybe_emit_relay_paused_locked(
                            group_id, wave_id, max_relay_rounds, reason="round_limit"
                        )
                    return None
                # Per-(wave, membership, round) cap: at most 1 non-cancelled dispatch per round.
                already_round = int(cur.execute(
                    """
                    SELECT COUNT(*) FROM group_dispatches
                    WHERE group_id = ? AND wave_id = ? AND membership_id = ? AND relay_round = ?
                      AND state NOT IN ('cancelled', 'dropped')
                    """,
                    (group_id, wave_id, membership_id, next_round),
                ).fetchone()[0])
                if already_round > 0:
                    return None
                # Whole-wave budget across all members.
                active_member_count = int(cur.execute(
                    "SELECT COUNT(*) FROM group_memberships WHERE group_id = ? AND removed_seq IS NULL",
                    (group_id,),
                ).fetchone()[0])
                wave_budget = min(MAX_WAVE_AUTO_RELAYS_HARD_CAP, max(0, max_relay_rounds) * max(1, active_member_count))
                wave_used = int(cur.execute(
                    """
                    SELECT COUNT(*) FROM group_dispatches
                    WHERE group_id = ? AND wave_id = ? AND relay_round >= 1
                      AND state NOT IN ('cancelled', 'dropped')
                    """,
                    (group_id, wave_id),
                ).fetchone()[0])
                if wave_used >= wave_budget:
                    paused_event, group_snapshot = self._maybe_emit_relay_paused_locked(
                        group_id, wave_id, max_relay_rounds, reason="wave_budget"
                    )
                    return None
                relay_round = next_round

            active_members = [
                self._row_to_member(r)
                for r in cur.execute(
                    "SELECT * FROM group_memberships WHERE group_id = ? AND removed_seq IS NULL ORDER BY joined_seq ASC",
                    (group_id,),
                ).fetchall()
            ]
            prompt, display_prompt = build_group_dispatch_prompt(
                group_title=str(group_row["title"]),
                member_title=str(member_row["title"]),
                active_members=active_members,
                batch_events=batch_events,
                relay_round=relay_round,
            )
            dispatch_id = new_dispatch_id()
            from_seq = int(batch_events[0]["seq"])
            to_seq = int(batch_events[-1]["seq"])
            now = now_iso()
            cur.execute(
                """
                INSERT INTO group_dispatches (
                    dispatch_id, group_id, membership_id, server_identity, session_id,
                    wave_id, relay_round, stop_epoch, from_seq, to_seq,
                    prompt, display_prompt, state, target_acked, send_attempted,
                    cancel_requested, cancel_confirmed, created_at, updated_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending_send', 0, 0, 0, 0, ?, ?)
                """,
                (
                    dispatch_id, group_id, membership_id,
                    str(member_row["server_identity"]), str(member_row["session_id"]),
                    wave_id, relay_round, stop_epoch, from_seq, to_seq,
                    prompt, display_prompt, now, now,
                ),
            )
            self.db.conn.commit()
            dispatch_row = dict(cur.execute(
                "SELECT * FROM group_dispatches WHERE dispatch_id = ?",
                (dispatch_id,),
            ).fetchone())
            group_snapshot = self._group_projection_locked(group_id)

        if paused_event is not None and group_snapshot is not None:
            await self._broadcast_group_summary(group_snapshot)
            await self._broadcast_group_event(
                group_id, {"type": "group_event", "group_id": group_id, "event": paused_event, "group": group_snapshot}
            )
            return None
        if group_snapshot is not None:
            await self._broadcast_group_summary(group_snapshot)
            await self._broadcast_group_event(
                group_id, {"type": "group_state", "group_id": group_id, "group": group_snapshot}
            )
        return dispatch_row

    def _maybe_emit_relay_paused_locked(
        self,
        group_id: str,
        wave_id: int,
        max_relay_rounds: int,
        *,
        reason: str,
    ) -> tuple[dict[str, Any] | None, dict[str, Any] | None]:
        cur = self.db.conn.cursor()
        exists = cur.execute(
            "SELECT 1 FROM group_events WHERE group_id = ? AND type = 'group_relay_paused' AND wave_id = ? LIMIT 1",
            (group_id, wave_id),
        ).fetchone()
        if exists is not None:
            return None, None
        text = (
            f"Auto-relay paused after reaching the wave limit ({max_relay_rounds} rounds). Send a message to continue."
            if reason == "wave_budget"
            else f"Auto-relay paused at {max_relay_rounds} round(s). Send a message to continue."
        )
        evt = self._append_event_locked(
            group_id,
            event_type="group_relay_paused",
            sender_kind="system",
            wave_id=wave_id,
            relay_round=max_relay_rounds,
            text=text,
            metadata={"reason": reason, "max_relay_rounds": max_relay_rounds},
        )
        self.db.conn.commit()
        self._bump_revision()
        return evt, self._group_projection_locked(group_id)

    async def _execute_dispatch(self, dispatch: dict[str, Any]) -> None:
        dispatch_id = str(dispatch["dispatch_id"])
        group_id = str(dispatch["group_id"])
        server_identity = str(dispatch["server_identity"])
        is_local = server_identity == self._local_server_identity()

        # Phase 1: Ensure target accepted the dispatch (with lost-ACK reconciliation via GET first!)
        receipt: dict[str, Any] | None = None
        if int(dispatch["target_acked"]) == 0:
            receipt = await self._send_or_reconcile_dispatch(dispatch, is_local=is_local)
            if receipt is None:
                return
        else:
            receipt = await self._fetch_target_dispatch(server_identity, dispatch_id, is_local=is_local)

        # Phase 2: Wait until target dispatch reaches terminal state (event-driven locally, bounded poll remotely)
        poll_delay = REMOTE_POLL_INITIAL_SECONDS
        while not self._closed:
            if receipt is not None and str(receipt.get("status") or "") in TARGET_TERMINAL_STATUSES:
                await self._finalize_host_dispatch(dispatch_id, receipt)
                return

            # Check if group stopped or member removed while waiting
            async with self._lock:
                cur_d = self.db.conn.execute(
                    "SELECT cancel_requested, state FROM group_dispatches WHERE dispatch_id = ?",
                    (dispatch_id,),
                ).fetchone()
                if cur_d is None or int(cur_d["cancel_requested"]) == 1 or cur_d["state"] in TERMINAL_DISPATCH_STATES:
                    return
                if receipt is not None:
                    self._update_host_dispatch_progress_locked(dispatch_id, receipt)
                    self.db.conn.commit()
                    group_snap = self._group_projection_locked(group_id)
                else:
                    group_snap = None
            if group_snap is not None:
                await self._broadcast_group_event(
                    group_id, {"type": "group_state", "group_id": group_id, "group": group_snap}
                )

            if is_local:
                waiter = self._local_dispatch_waiters.setdefault(dispatch_id, asyncio.Event())
                waiter.clear()
                # Re-read target DB before waiting to avoid missing an update between fetch and clear
                receipt = await self._fetch_target_dispatch(server_identity, dispatch_id, is_local=True)
                if receipt is not None and str(receipt.get("status") or "") in TARGET_TERMINAL_STATUSES:
                    await self._finalize_host_dispatch(dispatch_id, receipt)
                    return
                with suppress(asyncio.TimeoutError):
                    await asyncio.wait_for(waiter.wait(), timeout=15.0)
                receipt = await self._fetch_target_dispatch(server_identity, dispatch_id, is_local=True)
            else:
                await asyncio.sleep(poll_delay)
                poll_delay = min(REMOTE_POLL_MAX_SECONDS, poll_delay * 1.4)
                try:
                    receipt = await self._fetch_target_dispatch(server_identity, dispatch_id, is_local=False)
                except Exception as exc:
                    logger.debug("group dispatch poll retry dispatch=%s error=%s", dispatch_id, exc)
                    receipt = None

    async def _send_or_reconcile_dispatch(
        self,
        dispatch: dict[str, Any],
        *,
        is_local: bool,
    ) -> dict[str, Any] | None:
        dispatch_id = str(dispatch["dispatch_id"])
        group_id = str(dispatch["group_id"])
        server_identity = str(dispatch["server_identity"])
        send_attempted = bool(int(dispatch["send_attempted"]))

        async with self._lock:
            group_row = self.db.conn.execute("SELECT * FROM group_chats WHERE id = ?", (group_id,)).fetchone()
            if group_row is None:
                return None
            payload = {
                "dispatch_id": dispatch_id,
                "home_server_identity": str(group_row["home_server_identity"]),
                "group_id": group_id,
                "group_title": str(group_row["title"]),
                "member_session_id": str(dispatch["session_id"]),
                "membership_id": str(dispatch["membership_id"]),
                "wave_id": int(dispatch["wave_id"]),
                "relay_round": int(dispatch["relay_round"]),
                "prompt": str(dispatch["prompt"]),
                "display_prompt": str(dispatch["display_prompt"]),
            }

        attempts = (0.0, *PENDING_SEND_RETRY_DELAYS)
        last_error: str = ""
        for idx, delay in enumerate(attempts):
            if self._closed:
                return None
            if delay > 0:
                await asyncio.sleep(delay)

            # Check if cancelled or membership revoked before attempting send
            async with self._lock:
                row = self.db.conn.execute(
                    """
                    SELECT d.cancel_requested, d.stop_epoch, g.stop_epoch AS g_stop_epoch, m.removed_seq
                    FROM group_dispatches d
                    JOIN group_chats g ON g.id = d.group_id
                    JOIN group_memberships m ON m.membership_id = d.membership_id
                    WHERE d.dispatch_id = ?
                    """,
                    (dispatch_id,),
                ).fetchone()
                if (
                    row is None
                    or int(row["cancel_requested"]) == 1
                    or int(row["stop_epoch"]) != int(row["g_stop_epoch"])
                    or row["removed_seq"] is not None
                ):
                    if row is not None:
                        self.db.conn.execute(
                            "UPDATE group_dispatches SET state = 'cancelled', cancel_confirmed = 1, updated_at = ?, finished_at = ? WHERE dispatch_id = ?",
                            (now_iso(), now_iso(), dispatch_id),
                        )
                        self.db.conn.commit()
                    return None

            # Always reconcile via GET before retrying after an unacknowledged attempt!
            if send_attempted or idx > 0:
                try:
                    existing_receipt = await self._fetch_target_dispatch(server_identity, dispatch_id, is_local=is_local)
                    if existing_receipt is not None:
                        await self._mark_host_dispatch_acked(dispatch_id, existing_receipt)
                        return existing_receipt
                except Exception as exc:
                    last_error = str(exc)
                    continue

            # Mark send_attempted durably BEFORE invoking the network call so a crash mid-flight
            # reconciles via GET on restart instead of blindly re-running.
            if not send_attempted:
                async with self._lock:
                    self.db.conn.execute(
                        "UPDATE group_dispatches SET send_attempted = 1, updated_at = ? WHERE dispatch_id = ?",
                        (now_iso(), dispatch_id),
                    )
                    self.db.conn.commit()
                send_attempted = True

            try:
                if is_local:
                    receipt = await self.accept_target_dispatch(payload)
                else:
                    receipt = await self._submit_remote_dispatch(server_identity, payload)
                await self._mark_host_dispatch_acked(dispatch_id, receipt)
                return receipt
            except GroupChatError as exc:
                # 4xx refusal from target: never accepted, fail cleanly without retrying
                if 400 <= exc.status_code < 500 and exc.status_code != 408:
                    await self._mark_host_dispatch_terminal_error(
                        dispatch_id, state="failed", error_message=exc.message
                    )
                    return None
                last_error = exc.message
            except Exception as exc:
                last_error = str(exc)

        # Target unreachable after send attempt: mark 'unknown' (NEVER blindly create a duplicate dispatch!)
        await self._mark_host_dispatch_terminal_error(
            dispatch_id,
            state="unknown" if send_attempted else "failed",
            error_message=(
                f"Dispatch delivery status unknown after network interruption ({last_error or 'unreachable'}). "
                "It will reconcile when the server reconnects."
                if send_attempted
                else (last_error or "Could not reach member server.")
            ),
        )
        return None

    async def _mark_host_dispatch_acked(self, dispatch_id: str, receipt: dict[str, Any]) -> None:
        group_snapshot: dict[str, Any] | None = None
        group_id = ""
        async with self._lock:
            cur = self.db.conn.cursor()
            row = cur.execute("SELECT * FROM group_dispatches WHERE dispatch_id = ?", (dispatch_id,)).fetchone()
            if row is None:
                return
            group_id = str(row["group_id"])
            status = str(receipt.get("status") or "accepted")
            # Keep host dispatch state non-terminal until _finalize_host_dispatch atomically
            # commits the reply/error event and marks the dispatch terminal in one transaction.
            next_state = "running" if status == "running" else "accepted"
            now = now_iso()
            cur.execute(
                """
                UPDATE group_dispatches
                SET target_acked = 1,
                    state = CASE WHEN state IN ('completed','no_reply','cancelled','stopped','failed','dropped') THEN state ELSE ? END,
                    remote_run_id = COALESCE(?, remote_run_id),
                    remote_queued_id = COALESCE(?, remote_queued_id),
                    updated_at = ?
                WHERE dispatch_id = ?
                """,
                (next_state, receipt.get("run_id"), receipt.get("queued_id"), now, dispatch_id),
            )
            # Advance contiguous delivery cursor ONLY when target acknowledges receipt!
            cur.execute(
                """
                UPDATE group_memberships
                SET last_delivered_seq = MAX(last_delivered_seq, ?)
                WHERE membership_id = ?
                """,
                (int(row["to_seq"]), row["membership_id"]),
            )
            self.db.conn.commit()
            self._bump_revision()
            group_snapshot = self._group_projection_locked(group_id)
        if group_snapshot is not None:
            await self._broadcast_group_summary(group_snapshot)
            await self._broadcast_group_event(
                group_id, {"type": "group_state", "group_id": group_id, "group": group_snapshot}
            )

    def _update_host_dispatch_progress_locked(self, dispatch_id: str, receipt: dict[str, Any]) -> None:
        status = str(receipt.get("status") or "accepted")
        next_state = "running" if status == "running" else "accepted"
        self.db.conn.execute(
            """
            UPDATE group_dispatches
            SET state = CASE WHEN state IN ('pending_send','accepted','running') THEN ? ELSE state END,
                remote_run_id = COALESCE(?, remote_run_id),
                remote_queued_id = COALESCE(?, remote_queued_id),
                updated_at = ?
            WHERE dispatch_id = ?
            """,
            (next_state, receipt.get("run_id"), receipt.get("queued_id"), now_iso(), dispatch_id),
        )

    async def _mark_host_dispatch_terminal_error(
        self,
        dispatch_id: str,
        *,
        state: str,
        error_message: str,
    ) -> None:
        evt: dict[str, Any] | None = None
        group_snapshot: dict[str, Any] | None = None
        group_id = ""
        async with self._lock:
            cur = self.db.conn.cursor()
            row = cur.execute(
                """
                SELECT d.*, m.title AS member_title, m.server_name AS member_server_name,
                       m.backend AS member_backend, m.removed_seq
                FROM group_dispatches d
                JOIN group_memberships m ON m.membership_id = d.membership_id
                WHERE d.dispatch_id = ?
                """,
                (dispatch_id,),
            ).fetchone()
            if row is None or row["state"] in TERMINAL_DISPATCH_STATES:
                return
            group_id = str(row["group_id"])
            now = now_iso()
            cur.execute(
                """
                UPDATE group_dispatches
                SET state = ?, error_message = ?, updated_at = ?, finished_at = ?
                WHERE dispatch_id = ?
                """,
                (state, error_message, now, now, dispatch_id),
            )
            if row["removed_seq"] is None and int(row["cancel_requested"]) == 0:
                evt = self._append_event_locked(
                    group_id,
                    event_type="group_delivery_error",
                    sender_kind="system",
                    wave_id=int(row["wave_id"]),
                    relay_round=int(row["relay_round"]),
                    sender_membership_id=str(row["membership_id"]),
                    sender_server_identity=str(row["server_identity"]),
                    sender_server_name=str(row["member_server_name"] or ""),
                    sender_session_id=str(row["session_id"]),
                    sender_title=str(row["member_title"] or row["session_id"]),
                    sender_backend=str(row["member_backend"] or "claude"),
                    text=error_message,
                    metadata={"dispatch_id": dispatch_id, "state": state},
                )
            self.db.conn.commit()
            self._bump_revision()
            group_snapshot = self._group_projection_locked(group_id)

        if group_snapshot is not None:
            await self._broadcast_group_summary(group_snapshot)
            if evt is not None:
                await self._broadcast_group_event(
                    group_id, {"type": "group_event", "group_id": group_id, "event": evt, "group": group_snapshot}
                )
            else:
                await self._broadcast_group_event(
                    group_id, {"type": "group_state", "group_id": group_id, "group": group_snapshot}
                )

    async def _finalize_host_dispatch(self, dispatch_id: str, receipt: dict[str, Any]) -> None:
        posted_event: dict[str, Any] | None = None
        peer_mids: list[str] = []
        group_snapshot: dict[str, Any] | None = None
        group_id = ""

        async with self._lock:
            cur = self.db.conn.cursor()
            row = cur.execute(
                """
                SELECT d.*, g.stop_epoch AS g_stop_epoch,
                       m.removed_seq, m.title AS member_title, m.server_name AS member_server_name,
                       m.backend AS member_backend
                FROM group_dispatches d
                JOIN group_chats g ON g.id = d.group_id
                JOIN group_memberships m ON m.membership_id = d.membership_id
                WHERE d.dispatch_id = ?
                """,
                (dispatch_id,),
            ).fetchone()
            if row is None:
                return
            if row["state"] in TERMINAL_DISPATCH_STATES and row["state"] != "unknown":
                return
            group_id = str(row["group_id"])
            now = now_iso()
            target_status = str(receipt.get("status") or "failed")
            reply_text = str(receipt.get("reply_text") or "").strip()
            error_msg = str(receipt.get("error_message") or "").strip()

            # Ensure delivery cursor is advanced if reconciled straight from unknown/pending_send
            if int(row["target_acked"]) == 0:
                cur.execute(
                    "UPDATE group_memberships SET last_delivered_seq = MAX(last_delivered_seq, ?) WHERE membership_id = ?",
                    (int(row["to_seq"]), row["membership_id"]),
                )

            # Strict commit-time authority check: membership still active, not cancelled, stop_epoch unchanged!
            authorized = (
                row["removed_seq"] is None
                and int(row["cancel_requested"]) == 0
                and int(row["stop_epoch"]) == int(row["g_stop_epoch"])
            )
            if not authorized:
                cur.execute(
                    """
                    UPDATE group_dispatches
                    SET target_acked = 1, state = 'dropped', cancel_confirmed = 1,
                        updated_at = ?, finished_at = ?
                    WHERE dispatch_id = ?
                    """,
                    (now, now, dispatch_id),
                )
                self.db.conn.commit()
                self._bump_revision()
                group_snapshot = self._group_projection_locked(group_id)
            elif target_status == "completed" and reply_text and not is_structured_no_reply(reply_text):
                # Deduplicate reply commit by UNIQUE dispatch_id!
                existing_reply = cur.execute(
                    "SELECT seq FROM group_events WHERE dispatch_id = ?",
                    (dispatch_id,),
                ).fetchone()
                if existing_reply is not None:
                    cur.execute(
                        """
                        UPDATE group_dispatches
                        SET target_acked = 1, state = 'completed', reply_seq = ?,
                            updated_at = ?, finished_at = ?
                        WHERE dispatch_id = ?
                        """,
                        (int(existing_reply["seq"]), now, now, dispatch_id),
                    )
                else:
                    peer_rows = cur.execute(
                        """
                        SELECT membership_id FROM group_memberships
                        WHERE group_id = ? AND removed_seq IS NULL AND membership_id != ?
                        """,
                        (group_id, row["membership_id"]),
                    ).fetchall()
                    peer_mids = [str(r["membership_id"]) for r in peer_rows]
                    posted_event = self._append_event_locked(
                        group_id,
                        event_type="group_agent_message",
                        sender_kind="agent",
                        wave_id=int(row["wave_id"]),
                        relay_round=int(row["relay_round"]),
                        sender_membership_id=str(row["membership_id"]),
                        sender_server_identity=str(row["server_identity"]),
                        sender_server_name=str(row["member_server_name"] or ""),
                        sender_session_id=str(row["session_id"]),
                        sender_title=str(row["member_title"] or row["session_id"]),
                        sender_backend=str(row["member_backend"] or "claude"),
                        text=reply_text,
                        dispatch_id=dispatch_id,
                        metadata={"recipient_count": len(peer_mids)},
                        recipient_membership_ids=peer_mids,
                    )
                    cur.execute(
                        """
                        UPDATE group_dispatches
                        SET target_acked = 1, state = 'completed', reply_seq = ?,
                            updated_at = ?, finished_at = ?
                        WHERE dispatch_id = ?
                        """,
                        (int(posted_event["seq"]), now, now, dispatch_id),
                    )
                self.db.conn.commit()
                self._bump_revision()
                group_snapshot = self._group_projection_locked(group_id)
            elif target_status in ("no_reply", "completed"):
                cur.execute(
                    """
                    UPDATE group_dispatches
                    SET target_acked = 1, state = 'no_reply', updated_at = ?, finished_at = ?
                    WHERE dispatch_id = ?
                    """,
                    (now, now, dispatch_id),
                )
                self.db.conn.commit()
                self._bump_revision()
                group_snapshot = self._group_projection_locked(group_id)
            elif target_status in ("stopped", "cancelled"):
                cur.execute(
                    """
                    UPDATE group_dispatches
                    SET target_acked = 1, state = 'cancelled', cancel_confirmed = 1,
                        updated_at = ?, finished_at = ?
                    WHERE dispatch_id = ?
                    """,
                    (now, now, dispatch_id),
                )
                self.db.conn.commit()
                self._bump_revision()
                group_snapshot = self._group_projection_locked(group_id)
            else:
                cur.execute(
                    """
                    UPDATE group_dispatches
                    SET target_acked = 1, state = 'failed', error_message = ?,
                        updated_at = ?, finished_at = ?
                    WHERE dispatch_id = ?
                    """,
                    (error_msg or "Member turn failed.", now, now, dispatch_id),
                )
                posted_event = self._append_event_locked(
                    group_id,
                    event_type="group_delivery_error",
                    sender_kind="system",
                    wave_id=int(row["wave_id"]),
                    relay_round=int(row["relay_round"]),
                    sender_membership_id=str(row["membership_id"]),
                    sender_server_identity=str(row["server_identity"]),
                    sender_server_name=str(row["member_server_name"] or ""),
                    sender_session_id=str(row["session_id"]),
                    sender_title=str(row["member_title"] or row["session_id"]),
                    sender_backend=str(row["member_backend"] or "claude"),
                    text=error_msg or "Member turn failed.",
                    metadata={"dispatch_id": dispatch_id, "state": "failed"},
                )
                self.db.conn.commit()
                self._bump_revision()
                group_snapshot = self._group_projection_locked(group_id)

        if group_snapshot is not None:
            await self._broadcast_group_summary(group_snapshot)
            if posted_event is not None:
                await self._broadcast_group_event(
                    group_id, {"type": "group_event", "group_id": group_id, "event": posted_event, "group": group_snapshot}
                )
            else:
                await self._broadcast_group_event(
                    group_id, {"type": "group_state", "group_id": group_id, "group": group_snapshot}
                )

        # Schedule peer relays (debounced) if a valid group agent message was posted
        if posted_event is not None and posted_event["type"] == "group_agent_message":
            for mid in peer_mids:
                self._schedule_member_pump(group_id, mid, immediate=False)

    async def _fetch_target_dispatch(
        self,
        server_identity: str,
        dispatch_id: str,
        *,
        is_local: bool,
    ) -> dict[str, Any] | None:
        if is_local:
            return await self.get_target_dispatch(dispatch_id)
        return await self._get_remote_dispatch(server_identity, dispatch_id)

    async def _call_target_cancel(self, server_identity: str, dispatch_id: str) -> dict[str, Any] | None:
        if server_identity == self._local_server_identity():
            return await self.cancel_target_dispatch(dispatch_id)
        return await self._cancel_remote_dispatch(server_identity, dispatch_id)

    async def _cancel_dispatch_on_target(self, group_id: str, item: dict[str, Any]) -> None:
        dispatch_id = str(item["dispatch_id"])
        server_identity = str(item["server_identity"])
        confirmed = False
        if not item.get("send_attempted") and not item.get("target_acked"):
            confirmed = True
        else:
            try:
                await self._call_target_cancel(server_identity, dispatch_id)
                confirmed = True
            except Exception as exc:
                logger.warning(
                    "group dispatch cancel pending confirmation dispatch=%s server=%s error=%s",
                    dispatch_id, server_identity, exc,
                )
        if confirmed:
            async with self._lock:
                self.db.conn.execute(
                    """
                    UPDATE group_dispatches
                    SET state = CASE WHEN state IN ('completed','no_reply','dropped') THEN state ELSE 'cancelled' END,
                        cancel_confirmed = 1,
                        updated_at = ?,
                        finished_at = COALESCE(finished_at, ?)
                    WHERE dispatch_id = ?
                    """,
                    (now_iso(), now_iso(), dispatch_id),
                )
                self.db.conn.commit()
                self._bump_revision()

    async def _retire_member_context(self, info: dict[str, Any]) -> None:
        payload = {
            "home_server_identity": info["home_server_identity"],
            "group_id": info["group_id"],
            "member_session_id": info["member_session_id"],
            "membership_id": info["membership_id"],
        }
        try:
            if info["server_identity"] == self._local_server_identity():
                await self.retire_target_context(payload)
            else:
                await self._retire_remote_context(info["server_identity"], payload)
        except Exception as exc:
            logger.debug("retire member context deferred group=%s error=%s", info["group_id"], exc)

    # ------------------------------------------------------------------
    # Target Server Execution & Atomic Dispatch Endpoints
    # ------------------------------------------------------------------

    def _target_row_to_receipt(self, row: sqlite3.Row) -> dict[str, Any]:
        return {
            "dispatch_id": row["dispatch_id"],
            "home_server_identity": row["home_server_identity"],
            "group_id": row["group_id"],
            "member_session_id": row["member_session_id"],
            "membership_id": row["membership_id"],
            "exec_session_id": row["exec_session_id"],
            "queued_id": row["queued_id"],
            "run_id": row["run_id"],
            "status": row["status"],
            "reply_text": row["reply_text"] or "",
            "error_message": row["error_message"] or "",
            "created_at": row["created_at"],
            "updated_at": row["updated_at"],
            "finished_at": row["finished_at"],
        }

    async def accept_target_dispatch(self, payload: dict[str, Any]) -> dict[str, Any]:
        """Idempotently accept a group dispatch into an isolated execution session on this server."""
        dispatch_id = str(payload.get("dispatch_id") or "").strip()
        if not DISPATCH_ID_RE.fullmatch(dispatch_id):
            raise GroupChatError("invalid dispatch_id", 422)
        home_srv = str(payload.get("home_server_identity") or "").strip()
        group_id = str(payload.get("group_id") or "").strip()
        group_title = str(payload.get("group_title") or "Group Chat").strip()
        member_sid = str(payload.get("member_session_id") or "").strip()
        membership_id = str(payload.get("membership_id") or "").strip()
        prompt = str(payload.get("prompt") or "")
        display_prompt = str(payload.get("display_prompt") or "")
        wave_id = int(payload.get("wave_id") or 0)
        relay_round = int(payload.get("relay_round") or 0)
        if not home_srv or not group_id or not member_sid or not membership_id or not prompt.strip():
            raise GroupChatError("missing required dispatch fields", 422)

        payload_hash = canonical_hash({
            "home_server_identity": home_srv,
            "group_id": group_id,
            "member_session_id": member_sid,
            "membership_id": membership_id,
            "wave_id": wave_id,
            "relay_round": relay_round,
            "prompt": prompt,
        })

        admit_lock = self._dispatch_admit_locks.setdefault(dispatch_id, asyncio.Lock())
        try:
            async with admit_lock:
                async with self._target_lock:
                    cur = self.db.conn.cursor()
                    existing = cur.execute(
                        "SELECT * FROM group_target_dispatches WHERE dispatch_id = ?",
                        (dispatch_id,),
                    ).fetchone()
                    if existing is not None:
                        if existing["payload_hash"] != payload_hash:
                            raise GroupChatError("dispatch_id conflict with different payload", 409)
                        return self._target_row_to_receipt(existing)

                    ctx = cur.execute(
                        """
                        SELECT exec_session_id, retired_at FROM group_exec_contexts
                        WHERE home_server_identity = ? AND group_id = ?
                          AND member_session_id = ? AND membership_id = ?
                        """,
                        (home_srv, group_id, member_sid, membership_id),
                    ).fetchone()
                    if ctx is not None and ctx["retired_at"] is not None:
                        raise GroupChatError("membership context has been retired", 409)

                # Create/ensure hidden isolated execution session outside SQLite target lock
                exec_session_id = await self._ensure_local_exec_session(
                    home_srv, group_id, member_sid, membership_id, group_title
                )

                # Persist durable target dispatch receipt BEFORE starting provider turn
                async with self._target_lock:
                    cur = self.db.conn.cursor()
                    now = now_iso()
                    cur.execute(
                        """
                        INSERT OR IGNORE INTO group_exec_contexts (
                            home_server_identity, group_id, member_session_id, membership_id,
                            exec_session_id, created_at, retired_at
                        ) VALUES (?, ?, ?, ?, ?, ?, NULL)
                        """,
                        (home_srv, group_id, member_sid, membership_id, exec_session_id, now),
                    )
                    cur.execute(
                        """
                        INSERT INTO group_target_dispatches (
                            dispatch_id, payload_hash, home_server_identity, group_id,
                            member_session_id, membership_id, exec_session_id,
                            queued_id, run_id, status, reply_text, error_message,
                            created_at, updated_at, finished_at
                        ) VALUES (?, ?, ?, ?, ?, ?, ?, NULL, NULL, 'accepted', '', '', ?, ?, NULL)
                        """,
                        (
                            dispatch_id, payload_hash, home_srv, group_id,
                            member_sid, membership_id, exec_session_id, now, now,
                        ),
                    )
                    self.db.conn.commit()

                # Admit turn strictly OUTSIDE _target_lock so turn_started / turn_finished hooks never deadlock!
                try:
                    admitted = await self._admit_local_exec_turn(exec_session_id, dispatch_id, prompt, display_prompt)
                except Exception as exc:
                    err_msg = str(getattr(exc, "detail", None) or exc)
                    async with self._target_lock:
                        cur = self.db.conn.cursor()
                        cur.execute(
                            """
                            UPDATE group_target_dispatches
                            SET status = CASE WHEN status IN ('completed','no_reply','stopped','failed','cancelled') THEN status ELSE 'failed' END,
                                error_message = CASE WHEN error_message = '' THEN ? ELSE error_message END,
                                updated_at = ?,
                                finished_at = COALESCE(finished_at, ?)
                            WHERE dispatch_id = ?
                            """,
                            (err_msg, now_iso(), now_iso(), dispatch_id),
                        )
                        self.db.conn.commit()
                        row = cur.execute("SELECT * FROM group_target_dispatches WHERE dispatch_id = ?", (dispatch_id,)).fetchone()
                    self._notify_local_dispatch_waiter(dispatch_id)
                    return self._target_row_to_receipt(row)

                run_id = admitted.get("run_id")
                queued_id = admitted.get("queued_id")
                new_status = "running" if run_id else "accepted"
                async with self._target_lock:
                    cur = self.db.conn.cursor()
                    cur.execute(
                        """
                        UPDATE group_target_dispatches
                        SET run_id = COALESCE(?, run_id),
                            queued_id = COALESCE(?, queued_id),
                            status = CASE WHEN status IN ('completed','no_reply','stopped','failed','cancelled') THEN status ELSE ? END,
                            updated_at = ?
                        WHERE dispatch_id = ?
                        """,
                        (run_id, queued_id, new_status, now_iso(), dispatch_id),
                    )
                    self.db.conn.commit()
                    row = cur.execute("SELECT * FROM group_target_dispatches WHERE dispatch_id = ?", (dispatch_id,)).fetchone()
                return self._target_row_to_receipt(row)
        finally:
            if not admit_lock.locked():
                self._dispatch_admit_locks.pop(dispatch_id, None)

    async def get_target_dispatch(self, dispatch_id: str) -> dict[str, Any] | None:
        async with self._target_lock:
            row = self.db.conn.execute(
                "SELECT * FROM group_target_dispatches WHERE dispatch_id = ?",
                (dispatch_id,),
            ).fetchone()
            if row is None:
                return None
            return self._target_row_to_receipt(row)

    async def cancel_target_dispatch(self, dispatch_id: str) -> dict[str, Any]:
        """Atomically unqueue or interrupt ONLY the exact dispatch on its isolated context."""
        async with self._target_lock:
            cur = self.db.conn.cursor()
            row = cur.execute(
                "SELECT * FROM group_target_dispatches WHERE dispatch_id = ?",
                (dispatch_id,),
            ).fetchone()
            if row is None:
                return {"cancelled": False, "not_found": True, "receipt": None}
            if row["status"] in TARGET_TERMINAL_STATUSES:
                return {"cancelled": False, "already_terminal": True, "receipt": self._target_row_to_receipt(row)}
            exec_session_id = str(row["exec_session_id"])
            queued_id = row["queued_id"]
            run_id = row["run_id"]

        # Release target_lock before calling stop_turn/unqueue_turn (which may emit turn_stopped/turn_unqueued hooks!)
        outcome = await self._cancel_local_exec_turn(exec_session_id, queued_id, run_id)

        # Retry once if queued_id promoted to run_id during the handoff window
        if not outcome.get("cancelled"):
            async with self._target_lock:
                row2 = self.db.conn.execute(
                    "SELECT * FROM group_target_dispatches WHERE dispatch_id = ?",
                    (dispatch_id,),
                ).fetchone()
                if row2 is not None and row2["status"] not in TARGET_TERMINAL_STATUSES:
                    new_run_id = row2["run_id"]
                    new_queued_id = row2["queued_id"]
                else:
                    new_run_id = None
                    new_queued_id = None
            if new_run_id and new_run_id != run_id:
                await self._cancel_local_exec_turn(exec_session_id, new_queued_id, new_run_id)

        async with self._target_lock:
            cur = self.db.conn.cursor()
            row = cur.execute(
                "SELECT * FROM group_target_dispatches WHERE dispatch_id = ?",
                (dispatch_id,),
            ).fetchone()
            if row is None:
                return {"cancelled": False, "not_found": True, "receipt": None}
            if row["status"] not in TARGET_TERMINAL_STATUSES:
                now = now_iso()
                cur.execute(
                    """
                    UPDATE group_target_dispatches
                    SET status = 'cancelled', updated_at = ?, finished_at = ?
                    WHERE dispatch_id = ?
                    """,
                    (now, now, dispatch_id),
                )
                self.db.conn.commit()
                row = cur.execute("SELECT * FROM group_target_dispatches WHERE dispatch_id = ?", (dispatch_id,)).fetchone()
            self._notify_local_dispatch_waiter(dispatch_id)
            return {"cancelled": True, "already_terminal": False, "receipt": self._target_row_to_receipt(row)}

    async def retire_target_context(self, payload: dict[str, Any]) -> None:
        home_srv = str(payload.get("home_server_identity") or "").strip()
        group_id = str(payload.get("group_id") or "").strip()
        member_sid = str(payload.get("member_session_id") or "").strip()
        membership_id = str(payload.get("membership_id") or "").strip()
        dispatch_ids: list[str] = []
        exec_session_id: str | None = None

        async with self._target_lock:
            cur = self.db.conn.cursor()
            ctx = cur.execute(
                """
                SELECT exec_session_id FROM group_exec_contexts
                WHERE home_server_identity = ? AND group_id = ?
                  AND member_session_id = ? AND membership_id = ?
                """,
                (home_srv, group_id, member_sid, membership_id),
            ).fetchone()
            if ctx is None:
                return
            exec_session_id = str(ctx["exec_session_id"])
            cur.execute(
                """
                UPDATE group_exec_contexts SET retired_at = COALESCE(retired_at, ?)
                WHERE home_server_identity = ? AND group_id = ?
                  AND member_session_id = ? AND membership_id = ?
                """,
                (now_iso(), home_srv, group_id, member_sid, membership_id),
            )
            rows = cur.execute(
                """
                SELECT dispatch_id FROM group_target_dispatches
                WHERE exec_session_id = ? AND status NOT IN ('completed','no_reply','stopped','failed','cancelled')
                """,
                (exec_session_id,),
            ).fetchall()
            dispatch_ids = [str(r["dispatch_id"]) for r in rows]
            self.db.conn.commit()

        for did in dispatch_ids:
            with suppress(Exception):
                await self.cancel_target_dispatch(did)
        if exec_session_id:
            with suppress(Exception):
                await self._retire_local_exec_session(exec_session_id)

    # ------------------------------------------------------------------
    # Target Execution Hooks (called from agent_server.py on exec_session events)
    # ------------------------------------------------------------------

    async def on_exec_turn_started(
        self,
        exec_session_id: str,
        *,
        run_id: str,
        queued_id: str | None = None,
        dispatch_id: str | None = None,
    ) -> None:
        resolved_dispatch_id: str | None = None
        async with self._target_lock:
            cur = self.db.conn.cursor()
            row = None
            if dispatch_id and DISPATCH_ID_RE.fullmatch(str(dispatch_id)):
                row = cur.execute(
                    "SELECT dispatch_id FROM group_target_dispatches WHERE dispatch_id = ? AND exec_session_id = ?",
                    (str(dispatch_id), exec_session_id),
                ).fetchone()
            if row is None and queued_id:
                row = cur.execute(
                    "SELECT dispatch_id FROM group_target_dispatches WHERE exec_session_id = ? AND queued_id = ?",
                    (exec_session_id, queued_id),
                ).fetchone()
            if row is None and run_id:
                row = cur.execute(
                    "SELECT dispatch_id FROM group_target_dispatches WHERE exec_session_id = ? AND run_id = ?",
                    (exec_session_id, run_id),
                ).fetchone()
            if row is None:
                return
            resolved_dispatch_id = str(row["dispatch_id"])
            cur.execute(
                """
                UPDATE group_target_dispatches
                SET run_id = ?,
                    status = CASE WHEN status IN ('completed','no_reply','stopped','failed','cancelled') THEN status ELSE 'running' END,
                    updated_at = ?
                WHERE dispatch_id = ?
                """,
                (run_id, now_iso(), resolved_dispatch_id),
            )
            self.db.conn.commit()
        if resolved_dispatch_id:
            self._notify_local_dispatch_waiter(resolved_dispatch_id)

    async def on_exec_turn_stopped(
        self,
        exec_session_id: str,
        *,
        run_id: str | None = None,
        queued_id: str | None = None,
        dispatch_id: str | None = None,
    ) -> None:
        resolved_dispatch_id: str | None = None
        async with self._target_lock:
            cur = self.db.conn.cursor()
            row = None
            if dispatch_id and DISPATCH_ID_RE.fullmatch(str(dispatch_id)):
                row = cur.execute(
                    "SELECT dispatch_id FROM group_target_dispatches WHERE dispatch_id = ? AND exec_session_id = ?",
                    (str(dispatch_id), exec_session_id),
                ).fetchone()
            if row is None and run_id:
                row = cur.execute(
                    "SELECT dispatch_id FROM group_target_dispatches WHERE exec_session_id = ? AND run_id = ?",
                    (exec_session_id, run_id),
                ).fetchone()
            if row is None and queued_id:
                row = cur.execute(
                    "SELECT dispatch_id FROM group_target_dispatches WHERE exec_session_id = ? AND queued_id = ?",
                    (exec_session_id, queued_id),
                ).fetchone()
            if row is None:
                return
            resolved_dispatch_id = str(row["dispatch_id"])
            now = now_iso()
            cur.execute(
                """
                UPDATE group_target_dispatches
                SET status = CASE WHEN status IN ('completed','no_reply','stopped','failed','cancelled') THEN status ELSE 'stopped' END,
                    updated_at = ?,
                    finished_at = COALESCE(finished_at, ?)
                WHERE dispatch_id = ?
                """,
                (now, now, resolved_dispatch_id),
            )
            self.db.conn.commit()
        if resolved_dispatch_id:
            self._notify_local_dispatch_waiter(resolved_dispatch_id)

    async def on_exec_turn_finished(self, exec_session_id: str, event: dict[str, Any]) -> None:
        """Record ONLY committed final `turn_finished` result_text for a registered group dispatch.

        Never scrapes assistant_text, commentary, tool output, partials, errors, or imported history.
        """
        if event.get("imported") or str(event.get("run_id") or "").startswith("import_"):
            return
        run_id = str(event.get("run_id") or "").strip()
        event_dispatch_id = str(event.get("group_dispatch_id") or "").strip()
        if not run_id and not event_dispatch_id:
            return
        dispatch_id: str | None = None
        async with self._target_lock:
            cur = self.db.conn.cursor()
            row = None
            if event_dispatch_id and DISPATCH_ID_RE.fullmatch(event_dispatch_id):
                row = cur.execute(
                    "SELECT * FROM group_target_dispatches WHERE dispatch_id = ? AND exec_session_id = ?",
                    (event_dispatch_id, exec_session_id),
                ).fetchone()
            if row is None and run_id:
                row = cur.execute(
                    "SELECT * FROM group_target_dispatches WHERE exec_session_id = ? AND run_id = ?",
                    (exec_session_id, run_id),
                ).fetchone()
            if row is None:
                return
            dispatch_id = str(row["dispatch_id"])
            if row["status"] in TARGET_TERMINAL_STATUSES:
                self._notify_local_dispatch_waiter(dispatch_id)
                return

            stopped = bool(event.get("stopped")) or str(event.get("status") or "").lower() in {"stopped", "cancelled"}
            failed = (
                bool(event.get("is_error"))
                or str(event.get("status") or "").lower() in {"failed", "error"}
                or event.get("exit_code") not in (None, 0)
            )
            now = now_iso()
            if stopped:
                cur.execute(
                    "UPDATE group_target_dispatches SET run_id = COALESCE(?, run_id), status = 'stopped', updated_at = ?, finished_at = ? WHERE dispatch_id = ?",
                    (run_id or None, now, now, dispatch_id),
                )
            elif failed:
                err_msg = str(event.get("message") or event.get("error") or "Member turn failed.").strip()
                cur.execute(
                    "UPDATE group_target_dispatches SET run_id = COALESCE(?, run_id), status = 'failed', error_message = ?, updated_at = ?, finished_at = ? WHERE dispatch_id = ?",
                    (run_id or None, err_msg, now, now, dispatch_id),
                )
            else:
                raw_result = str(event.get("result_text") or "").strip()
                if not raw_result or is_structured_no_reply(raw_result):
                    cur.execute(
                        "UPDATE group_target_dispatches SET run_id = COALESCE(?, run_id), status = 'no_reply', reply_text = '', updated_at = ?, finished_at = ? WHERE dispatch_id = ?",
                        (run_id or None, now, now, dispatch_id),
                    )
                else:
                    cur.execute(
                        "UPDATE group_target_dispatches SET run_id = COALESCE(?, run_id), status = 'completed', reply_text = ?, updated_at = ?, finished_at = ? WHERE dispatch_id = ?",
                        (run_id or None, raw_result, now, now, dispatch_id),
                    )
            self.db.conn.commit()
        if dispatch_id:
            self._notify_local_dispatch_waiter(dispatch_id)

    def _notify_local_dispatch_waiter(self, dispatch_id: str) -> None:
        waiter = self._local_dispatch_waiters.get(dispatch_id)
        if waiter is not None:
            waiter.set()

    # ------------------------------------------------------------------
    # Startup Recovery & Reconciliation (Target + Host)
    # ------------------------------------------------------------------

    async def recover_on_startup(self) -> None:
        """Reconcile target receipts and host dispatches after a server restart."""
        # 1. Reconcile target-side dispatches that were active before restart
        async with self._target_lock:
            stale_target = [
                dict(r)
                for r in self.db.conn.execute(
                    "SELECT * FROM group_target_dispatches WHERE status IN ('accepted', 'running')"
                ).fetchall()
            ]
        for row in stale_target:
            exec_sid = str(row["exec_session_id"])
            run_id = row["run_id"]
            queued_id = row["queued_id"]
            finished_evt = await self._inspect_local_exec_turn_finished(exec_sid, str(run_id or "")) if run_id else None
            if finished_evt is not None:
                await self.on_exec_turn_finished(exec_sid, finished_evt)
                continue
            still_live = await self._is_local_exec_turn_live(exec_sid, run_id, queued_id)
            if not still_live:
                async with self._target_lock:
                    now = now_iso()
                    self.db.conn.execute(
                        """
                        UPDATE group_target_dispatches
                        SET status = CASE WHEN status IN ('accepted','running') THEN 'stopped' ELSE status END,
                            error_message = COALESCE(NULLIF(error_message, ''), 'Server restarted before turn completed.'),
                            updated_at = ?,
                            finished_at = COALESCE(finished_at, ?)
                        WHERE dispatch_id = ?
                        """,
                        (now, now, row["dispatch_id"]),
                    )
                    self.db.conn.commit()

        # 2. Reconcile host-side pending cancellations & unfinished/unknown dispatches
        async with self._lock:
            pending_cancels = [
                dict(r)
                for r in self.db.conn.execute(
                    "SELECT * FROM group_dispatches WHERE cancel_requested = 1 AND cancel_confirmed = 0"
                ).fetchall()
            ]
            resumable = [
                dict(r)
                for r in self.db.conn.execute(
                    """
                    SELECT d.group_id, d.membership_id, d.dispatch_id, d.state
                    FROM group_dispatches d
                    JOIN group_memberships m ON m.membership_id = d.membership_id
                    WHERE d.cancel_requested = 0
                      AND m.removed_seq IS NULL
                      AND d.state IN ('pending_send', 'accepted', 'running', 'unknown')
                    """
                ).fetchall()
            ]

        for item in pending_cancels:
            self._track_task(
                self._cancel_dispatch_on_target(str(item["group_id"]), item),
                name=f"group-recover-cancel:{item['dispatch_id']}",
            )
        for item in resumable:
            if item["state"] == "unknown":
                self._track_task(
                    self._reconcile_unknown_dispatch(str(item["dispatch_id"])),
                    name=f"group-recover-unknown:{item['dispatch_id']}",
                )
            else:
                self._schedule_member_pump(str(item["group_id"]), str(item["membership_id"]), immediate=True)

    async def _reconcile_unknown_dispatch(self, dispatch_id: str) -> None:
        async with self._lock:
            row = self.db.conn.execute("SELECT * FROM group_dispatches WHERE dispatch_id = ?", (dispatch_id,)).fetchone()
            if row is None or row["state"] != "unknown":
                return
            dispatch = dict(row)
        is_local = str(dispatch["server_identity"]) == self._local_server_identity()
        try:
            receipt = await self._fetch_target_dispatch(str(dispatch["server_identity"]), dispatch_id, is_local=is_local)
        except Exception:
            return
        if receipt is None:
            return
        await self._mark_host_dispatch_acked(dispatch_id, receipt)
        if str(receipt.get("status") or "") in TARGET_TERMINAL_STATUSES:
            await self._finalize_host_dispatch(dispatch_id, receipt)
        else:
            self._schedule_member_pump(str(dispatch["group_id"]), str(dispatch["membership_id"]), immediate=True)
