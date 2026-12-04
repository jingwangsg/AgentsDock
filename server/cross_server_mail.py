"""Chat mail between chats on a hub and on the remote servers the hub manages.

A pair links one chat on one server with one chat on another. Only the hub
creates pairs (from a chat the user picked in the composer) and only the hub
moves mail: it reads every server's outbox and calls the target server, where
the message becomes an ordinary mailbox row. A title one chat gives its paired
chat (`chats title --route`) travels the same way. Remote servers never call the hub,
and the hub relays an item only when its own pair registry links exactly the
item's source and target, so a remote cannot reach a chat it was not paired with.

Storage functions take a connection inside a caller-owned transaction on the
cross-chat ledger, like chat_mailbox.
"""
from __future__ import annotations

import asyncio
import json
import logging
import re
import secrets
import sqlite3
import tempfile
from collections.abc import Awaitable, Callable
from contextlib import suppress
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

import httpx

logger = logging.getLogger("agentsdock.cross_server_mail")

CAPABILITY = "cross_server_mail_v1"
ROUTE_ID_RE = re.compile(r"route_[0-9a-f]{32}\Z")
PAIR_ID_RE = re.compile(r"pair_[0-9a-f]{32}\Z")
MESSAGE_ID_RE = re.compile(r"handoff_[0-9a-f]{32}\Z")
OUTBOX_WAIT_SECONDS = 25.0
DELIVERY_TTL = timedelta(hours=24)
REMOTE_REQUEST_TIMEOUT = 15.0
# An attachment transfer fails when it stalls for REMOTE_REQUEST_TIMEOUT or runs
# slower than this overall; hub-to-remote links measured 100-400 KiB/s.
TRANSFER_MIN_BYTES_PER_SECOND = 32 * 1024
SEARCH_TIMEOUT = 4.0
SEARCH_LIMIT = 500


class Refused(RuntimeError):
    """A server refused the request (unknown chat, pair or message); retrying cannot succeed."""


class IdentityChanged(RuntimeError):
    """A registered remote answered with a different server_identity than expected."""


def now_iso() -> str:
    return datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")


def new_id(prefix: str) -> str:
    return f"{prefix}_{secrets.token_hex(16)}"


def sender_key(server_identity: str, session_id: str) -> str:
    """The id a foreign chat has in this server's mailbox (its `--sender`).

    chat_mailbox.store_message builds the same string in SQL."""
    return f"{server_identity}/{session_id}"


def peer_key(route: dict) -> str:
    return sender_key(route["peer_server_identity"], route["peer_session_id"])


def peer_label(route: dict) -> str:
    """The composer's chip text for the route's peer, without the `@`; a chat on the hub has no server tag."""
    title = route["peer_title"].strip()
    return f"{title} · {route['peer_server_name']}" if route["peer_server_name"] else title


# -- storage -------------------------------------------------------------------

def initialize(connection: sqlite3.Connection) -> None:
    # An outbox created before titles crossed servers accepts two kinds only, and SQLite cannot alter
    # a CHECK: the table is created again below and its rows copied over.
    outbox = connection.execute("SELECT sql FROM sqlite_master WHERE name='cross_server_outbox'").fetchone()
    rebuild = outbox is not None and "'title'" not in outbox[0]
    if rebuild:
        connection.execute("ALTER TABLE cross_server_outbox RENAME TO cross_server_outbox_before_titles")
        # The index keeps its name on the renamed table, and CREATE INDEX IF NOT EXISTS would then skip the new one.
        connection.execute("DROP INDEX IF EXISTS cross_server_outbox_due")
    statements = (
        # This server's half of each pair: one row per local chat and peer.
        """CREATE TABLE IF NOT EXISTS cross_server_routes (
            route_id TEXT PRIMARY KEY, pair_id TEXT NOT NULL, session_id TEXT NOT NULL,
            alias TEXT NOT NULL, peer_server_identity TEXT NOT NULL, peer_server_name TEXT NOT NULL,
            peer_session_id TEXT NOT NULL, peer_title TEXT NOT NULL, created_at TEXT NOT NULL,
            peer_archived INTEGER NOT NULL DEFAULT 0,
            UNIQUE(pair_id, session_id))""",
        # Mail this server's chats sent to foreign chats, read receipts for foreign
        # mail its chats read, and titles its chats gave to foreign chats (the title
        # is the body). The hub drains it.
        """CREATE TABLE IF NOT EXISTS cross_server_outbox (
            id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK(kind IN ('mail','read','title')),
            pair_id TEXT NOT NULL, route_id TEXT NOT NULL,
            source_session_id TEXT NOT NULL, source_title TEXT NOT NULL,
            source_run_id TEXT NOT NULL, idempotency_key TEXT NOT NULL,
            target_server_identity TEXT NOT NULL, target_session_id TEXT NOT NULL,
            body TEXT NOT NULL, reply_to_message_id TEXT, message_id TEXT NOT NULL,
            source_user_instruction TEXT NOT NULL DEFAULT '', source_user_delegation_action TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL, next_attempt_at TEXT NOT NULL,
            attempts INTEGER NOT NULL DEFAULT 0,
            state TEXT NOT NULL CHECK(state IN ('pending','delivered','failed')),
            error TEXT, finished_at TEXT, read_at TEXT, attachments_json TEXT,
            UNIQUE(source_run_id, idempotency_key))""",
        """CREATE INDEX IF NOT EXISTS cross_server_outbox_due
            ON cross_server_outbox(state, next_attempt_at)""",
        # Hub only: the authority for which chats may exchange mail.
        """CREATE TABLE IF NOT EXISTS cross_server_pairs (
            pair_id TEXT PRIMARY KEY,
            a_server_identity TEXT NOT NULL, a_session_id TEXT NOT NULL, a_route_id TEXT NOT NULL,
            b_server_identity TEXT NOT NULL, b_session_id TEXT NOT NULL, b_route_id TEXT NOT NULL,
            created_at TEXT NOT NULL,
            UNIQUE(a_server_identity, a_session_id, b_server_identity, b_session_id))""",
        """CREATE TABLE IF NOT EXISTS cross_server_pending_uninstalls (
            pair_id TEXT NOT NULL, server_identity TEXT NOT NULL, created_at TEXT NOT NULL,
            PRIMARY KEY (pair_id, server_identity))""",
    )
    for statement in statements:
        connection.execute(statement)
    route_columns = {row[1] for row in connection.execute("PRAGMA table_info(cross_server_routes)")}
    if "peer_archived" not in route_columns:
        connection.execute("ALTER TABLE cross_server_routes ADD COLUMN peer_archived INTEGER NOT NULL DEFAULT 0")
    if rebuild:
        # Columns are copied by name: a table from before attachments has one column fewer.
        columns = ", ".join(row[1] for row in connection.execute("PRAGMA table_info(cross_server_outbox_before_titles)"))
        connection.execute(f"INSERT INTO cross_server_outbox ({columns}) SELECT {columns} FROM cross_server_outbox_before_titles")
        connection.execute("DROP TABLE cross_server_outbox_before_titles")


def routes(connection: sqlite3.Connection) -> list[dict]:
    return [dict(row) for row in connection.execute("SELECT * FROM cross_server_routes ORDER BY created_at, route_id")]


def install_route(connection: sqlite3.Connection, route: dict) -> dict:
    """Idempotent on the exact route (refreshing the peer's label/archive bit); another route for the same pair and chat is a conflict."""
    if not ROUTE_ID_RE.fullmatch(route["route_id"]) or not PAIR_ID_RE.fullmatch(route["pair_id"]):
        raise Refused("Invalid pair or route id")
    peer_archived = 1 if route.get("peer_archived") else 0
    existing = connection.execute("SELECT * FROM cross_server_routes WHERE pair_id=? AND session_id=?",
                                  (route["pair_id"], route["session_id"])).fetchone()
    if existing is not None:
        if existing["route_id"] != route["route_id"]:
            raise Refused("This chat already has another route for the pair")
        connection.execute(
            "UPDATE cross_server_routes SET peer_title=?, peer_server_name=?, peer_archived=? WHERE route_id=?",
            (route["peer_title"], route["peer_server_name"], peer_archived, route["route_id"]),
        )
        return {**dict(existing), "peer_title": route["peer_title"],
                "peer_server_name": route["peer_server_name"], "peer_archived": peer_archived}
    used = {row["alias"] for row in connection.execute(
        "SELECT alias FROM cross_server_routes WHERE session_id=?", (route["session_id"],))}
    alias = next(f"remote{index}" for index in range(1, len(used) + 2) if f"remote{index}" not in used)
    connection.execute("""INSERT INTO cross_server_routes (route_id, pair_id, session_id, alias,
        peer_server_identity, peer_server_name, peer_session_id, peer_title, created_at, peer_archived)
        VALUES (?,?,?,?,?,?,?,?,?,?)""", (route["route_id"], route["pair_id"], route["session_id"], alias,
                                          route["peer_server_identity"], route["peer_server_name"],
                                          route["peer_session_id"], route["peer_title"], now_iso(), peer_archived))
    return dict(connection.execute("SELECT * FROM cross_server_routes WHERE route_id=?",
                                   (route["route_id"],)).fetchone())


def delete_pair_routes(connection: sqlite3.Connection, pair_id: str) -> tuple[list[dict], list[dict]]:
    """Remove this server's halves of a pair; its undelivered mail fails. Returns (routes, failed mail)."""
    removed = [dict(row) for row in connection.execute(
        "SELECT * FROM cross_server_routes WHERE pair_id=?", (pair_id,))]
    connection.execute("DELETE FROM cross_server_routes WHERE pair_id=?", (pair_id,))
    failed = [dict(row) for row in connection.execute(
        "SELECT * FROM cross_server_outbox WHERE pair_id=? AND state='pending' AND kind='mail'", (pair_id,))]
    connection.execute("UPDATE cross_server_outbox SET state='failed', error=?, finished_at=? "
                       "WHERE pair_id=? AND state='pending'", ("This chat pair was removed.", now_iso(), pair_id))
    return removed, [{**row, "state": "failed", "error": "This chat pair was removed."} for row in failed]


def delete_session_routes(connection: sqlite3.Connection, session_id: str) -> tuple[list[dict], list[dict]]:
    """Remove every cross-server route of a deleted local chat and fail its pending outbox mail."""
    removed = [dict(row) for row in connection.execute(
        "SELECT * FROM cross_server_routes WHERE session_id=?", (session_id,))]
    connection.execute("DELETE FROM cross_server_routes WHERE session_id=?", (session_id,))
    failed = [dict(row) for row in connection.execute(
        "SELECT * FROM cross_server_outbox WHERE source_session_id=? AND state='pending' AND kind='mail'", (session_id,))]
    connection.execute("UPDATE cross_server_outbox SET state='failed', error=?, finished_at=? "
                       "WHERE source_session_id=? AND state='pending'", ("The sending chat was deleted.", now_iso(), session_id))
    return removed, [{**row, "state": "failed", "error": "The sending chat was deleted."} for row in failed]


def rename_peer(connection: sqlite3.Connection, route_id: str, title: str, server_name: str) -> None:
    connection.execute("UPDATE cross_server_routes SET peer_title=?, peer_server_name=? WHERE route_id=?",
                       (title, server_name, route_id))


def enqueue(connection: sqlite3.Connection, item: dict) -> tuple[dict, bool]:
    """Store one outgoing item; a retry with the same (run, key) returns the first one."""
    existing = connection.execute("SELECT * FROM cross_server_outbox WHERE source_run_id=? AND idempotency_key=?",
                                  (item["source_run_id"], item["idempotency_key"])).fetchone()
    if existing is not None:
        if any(existing[key] != item[key] for key in ("kind", "route_id", "body", "reply_to_message_id")):
            raise Refused("idempotency key was already used for a different message")
        return dict(existing), False
    timestamp = now_iso()
    if item["kind"] == "title":
        # An earlier title still waiting for a retry would otherwise arrive after this one and replace it.
        connection.execute("""UPDATE cross_server_outbox SET state='failed', error='replaced by a newer title', finished_at=?
            WHERE kind='title' AND route_id=? AND state='pending'""", (timestamp, item["route_id"]))
    connection.execute("""INSERT INTO cross_server_outbox (id, kind, pair_id, route_id, source_session_id,
        source_title, source_run_id, idempotency_key, target_server_identity, target_session_id, body,
        reply_to_message_id, message_id, source_user_instruction, source_user_delegation_action,
        created_at, next_attempt_at, state, attachments_json)
        VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,'pending',?)""",
        (item["id"], item["kind"], item["pair_id"], item["route_id"], item["source_session_id"],
         item["source_title"], item["source_run_id"], item["idempotency_key"], item["target_server_identity"],
         item["target_session_id"], item["body"], item.get("reply_to_message_id"), item["message_id"],
         item.get("source_user_instruction", ""), item.get("source_user_delegation_action", ""),
         timestamp, timestamp, json.dumps(item["attachments"]) if item.get("attachments") else None))
    return dict(connection.execute("SELECT * FROM cross_server_outbox WHERE id=?", (item["id"],)).fetchone()), True


# A server's own relay takes only mail of pairs it created as a hub. The rest
# waits for the hub that created its pair, which reads this outbox remotely.
_PAIRED_HERE = " AND pair_id IN (SELECT pair_id FROM cross_server_pairs)"
# A hub that predates attachments would deliver such mail without its files.
_TEXT_ONLY = " AND attachments_json IS NULL"
# Items the reading hub reported it has no pair for; every other hub still reads them.
_NOT_SKIPPED = " AND id NOT IN (SELECT value FROM json_each(?))"


def due_outbox(connection: sqlite3.Connection, now: str, limit: int = 20, *, paired_here: bool = False,
               with_attachments: bool = True, skipped: list[str] | None = None) -> list[dict]:
    return [{**dict(row), "attachments": json.loads(row["attachments_json"] or "[]")} for row in connection.execute(
        "SELECT * FROM cross_server_outbox WHERE state='pending' AND next_attempt_at<=?"
        + (_PAIRED_HERE if paired_here else "") + ("" if with_attachments else _TEXT_ONLY) + _NOT_SKIPPED
        + " ORDER BY next_attempt_at, created_at LIMIT ?", (now, json.dumps(skipped or []), limit))]


def next_due_at(connection: sqlite3.Connection, *, paired_here: bool = False,
                with_attachments: bool = True, skipped: list[str] | None = None) -> str | None:
    row = connection.execute("SELECT MIN(next_attempt_at) AS due FROM cross_server_outbox WHERE state='pending'"
                             + (_PAIRED_HERE if paired_here else "")
                             + ("" if with_attachments else _TEXT_ONLY) + _NOT_SKIPPED,
                             (json.dumps(skipped or []),)).fetchone()
    return row["due"] if row is not None else None


def outbox_item(connection: sqlite3.Connection, item_id: str) -> dict | None:
    row = connection.execute("SELECT * FROM cross_server_outbox WHERE id=?", (item_id,)).fetchone()
    return {**dict(row), "attachments": json.loads(row["attachments_json"] or "[]")} if row is not None else None


def wake_target_outbox(connection: sqlite3.Connection, target_server_identity: str, *, now: str | None = None) -> int:
    """Bring forward pending outbox rows for a server that just became reachable again."""
    timestamp = now or now_iso()
    cursor = connection.execute(
        "UPDATE cross_server_outbox SET next_attempt_at=? "
        "WHERE state='pending' AND target_server_identity=? AND next_attempt_at>?",
        (timestamp, target_server_identity, timestamp),
    )
    return int(cursor.rowcount or 0)


def unconfirmed_delivered_mail(
    connection: sqlite3.Connection, target_server_identity: str, *,
    pair_ids: list[str] | None = None, limit: int = 500,
) -> list[dict]:
    """Delivered-but-unread mail for a target, ordered oldest-first for backup-restore recovery."""
    if pair_ids is not None:
        if not pair_ids:
            return []
        rows = connection.execute(
            "SELECT * FROM cross_server_outbox "
            "WHERE kind='mail' AND state='delivered' AND read_at IS NULL "
            "AND target_server_identity=? AND pair_id IN (SELECT value FROM json_each(?)) "
            "ORDER BY created_at, id LIMIT ?",
            (target_server_identity, json.dumps(pair_ids), limit),
        ).fetchall()
    else:
        rows = connection.execute(
            "SELECT * FROM cross_server_outbox "
            "WHERE kind='mail' AND state='delivered' AND read_at IS NULL "
            "AND target_server_identity=? ORDER BY created_at, id LIMIT ?",
            (target_server_identity, limit),
        ).fetchall()
    return [{**dict(row), "attachments": json.loads(row["attachments_json"] or "[]")} for row in rows]


def inspect_inbox(connection: sqlite3.Connection, message_ids: list[str]) -> dict[str, dict]:
    """Report which cross-server messages exist in this server's inbox and whether they were read."""
    wanted = [str(mid) for mid in message_ids if mid]
    if not wanted:
        return {}
    result = {mid: {"present": False, "read_at": None, "excluded": False} for mid in wanted}
    rows = connection.execute(
        "SELECT e.id AS message_id, e.status, m.read_at, m.excluded_at "
        "FROM cross_chat_envelopes e "
        "LEFT JOIN chat_mailbox_messages m ON m.message_id = e.id "
        "WHERE e.id IN (SELECT value FROM json_each(?))",
        (json.dumps(wanted),),
    ).fetchall()
    for row in rows:
        excluded = bool(row["excluded_at"] is not None or row["status"] == "cancelled")
        result[str(row["message_id"])] = {
            "present": True,
            "read_at": None if excluded else (str(row["read_at"]) if row["read_at"] else None),
            "excluded": excluded,
        }
    return result


def outbox_attachment_message_ids(
    connection: sqlite3.Connection, *, pair_id: str | None = None, source_session_id: str | None = None,
) -> list[str]:
    """Message ids whose outbox attachment snapshots belong to a pair or source chat."""
    if pair_id is not None:
        rows = connection.execute(
            "SELECT message_id FROM cross_server_outbox WHERE pair_id=? AND kind='mail' AND attachments_json IS NOT NULL",
            (pair_id,),
        ).fetchall()
    elif source_session_id is not None:
        rows = connection.execute(
            "SELECT message_id FROM cross_server_outbox WHERE source_session_id=? AND kind='mail' AND attachments_json IS NOT NULL",
            (source_session_id,),
        ).fetchall()
    else:
        return []
    return [str(row["message_id"]) for row in rows]


def record_result(connection: sqlite3.Connection, item_id: str, state: str, *, error: str = "",
                  retry_after: float = 0.0) -> dict | None:
    """Record the hub's result: `pending` reschedules the item (any number of times), a final state is kept once."""
    row = connection.execute("SELECT * FROM cross_server_outbox WHERE id=?", (item_id,)).fetchone()
    if row is None or row["state"] != "pending":
        return None
    timestamp = now_iso()
    if state == "pending":
        due = (datetime.now(timezone.utc) + timedelta(seconds=retry_after)).isoformat().replace("+00:00", "Z")
        connection.execute("UPDATE cross_server_outbox SET attempts=attempts+1, next_attempt_at=?, error=? WHERE id=?",
                           (due, error or None, item_id))
        return None
    if state not in ("delivered", "failed"):
        raise Refused("Invalid outbox result")
    connection.execute("UPDATE cross_server_outbox SET state=?, error=?, finished_at=? WHERE id=?",
                       (state, error or None, timestamp, item_id))
    return dict(connection.execute("SELECT * FROM cross_server_outbox WHERE id=?", (item_id,)).fetchone())


def mark_read(connection: sqlite3.Connection, message_id: str, read_at: str) -> dict | None:
    """Source side of a read receipt; returns the sent mail the first time only."""
    row = connection.execute("SELECT * FROM cross_server_outbox WHERE id=? AND kind='mail'", (message_id,)).fetchone()
    if row is None:
        raise Refused("No message with this id was sent from this server")
    if row["read_at"]:
        return None
    connection.execute("UPDATE cross_server_outbox SET read_at=? WHERE id=?", (read_at, message_id))
    return {**dict(row), "read_at": read_at}


def get_pair(connection: sqlite3.Connection, pair_id: str) -> dict | None:
    row = connection.execute("SELECT * FROM cross_server_pairs WHERE pair_id=?", (pair_id,)).fetchone()
    return dict(row) if row is not None else None


def find_pair(connection: sqlite3.Connection, one: tuple[str, str], other: tuple[str, str]) -> dict | None:
    row = connection.execute("""SELECT * FROM cross_server_pairs WHERE
        (a_server_identity=? AND a_session_id=? AND b_server_identity=? AND b_session_id=?) OR
        (a_server_identity=? AND a_session_id=? AND b_server_identity=? AND b_session_id=?)""",
        (*one, *other, *other, *one)).fetchone()
    return dict(row) if row is not None else None


def put_pair(connection: sqlite3.Connection, pair: dict) -> None:
    connection.execute("""INSERT INTO cross_server_pairs (pair_id, a_server_identity, a_session_id, a_route_id,
        b_server_identity, b_session_id, b_route_id, created_at) VALUES (?,?,?,?,?,?,?,?)""",
        (pair["pair_id"], pair["a_server_identity"], pair["a_session_id"], pair["a_route_id"],
         pair["b_server_identity"], pair["b_session_id"], pair["b_route_id"], now_iso()))


def delete_pair(connection: sqlite3.Connection, pair_id: str) -> dict | None:
    pair = get_pair(connection, pair_id)
    connection.execute("DELETE FROM cross_server_pairs WHERE pair_id=?", (pair_id,))
    return pair


def pairs_for(connection: sqlite3.Connection, server_identity: str, session_id: str) -> list[dict]:
    return [dict(row) for row in connection.execute("""SELECT * FROM cross_server_pairs WHERE
        (a_server_identity=? AND a_session_id=?) OR (b_server_identity=? AND b_session_id=?)
        ORDER BY created_at""", (server_identity, session_id, server_identity, session_id))]


def list_pairs(connection: sqlite3.Connection) -> list[dict]:
    return [dict(row) for row in connection.execute("SELECT * FROM cross_server_pairs ORDER BY created_at, pair_id")]


def add_pending_uninstall(connection: sqlite3.Connection, pair_id: str, server_identity: str) -> None:
    connection.execute(
        "INSERT OR IGNORE INTO cross_server_pending_uninstalls (pair_id, server_identity, created_at) VALUES (?,?,?)",
        (pair_id, server_identity, now_iso()),
    )


def delete_pending_uninstall(connection: sqlite3.Connection, pair_id: str, server_identity: str) -> None:
    connection.execute(
        "DELETE FROM cross_server_pending_uninstalls WHERE pair_id=? AND server_identity=?",
        (pair_id, server_identity),
    )


def list_pending_uninstalls(connection: sqlite3.Connection) -> list[dict]:
    return [dict(row) for row in connection.execute(
        "SELECT pair_id, server_identity, created_at FROM cross_server_pending_uninstalls ORDER BY created_at, pair_id")]


# -- hub relay -----------------------------------------------------------------

class End:
    """One server as the hub sees it: the hub itself or a remote behind its tunnel."""

    identity: str
    name: str  # "" for the hub: the composer shows no server tag for its chats
    accepts_attachments = True  # False for a remote that predates mail attachments
    group_chats_supported = True  # False for a remote that predates group_chats_v1
    # Where a chat created here without a working directory starts; "" when not known. A remote's is read
    # once, when the relay first reaches it: it only names the placeholder, the chat starts in the current one.
    default_cwd = ""
    # Monotonic counter reported by outbox polls; changes when any paired chat is archived, unarchived or deleted.
    state_version = -1

    # `hub` is the reading hub's identity: a pending result that names it makes only that hub skip the item for `retry_after` seconds.
    async def outbox(self, wait: float, hub: str) -> list[dict]: raise NotImplementedError
    async def record_result(self, item_id: str, state: str, error: str = "", retry_after: float = 0.0,
                            hub: str = "") -> None: raise NotImplementedError
    async def deliver(self, item: dict, source_identity: str, source_name: str) -> None: raise NotImplementedError
    # A file of mail this server sent: its path here, or a download into `folder`.
    async def attachment(self, item: dict, index: int, folder: Path) -> Path: raise NotImplementedError
    async def put_attachment(self, item: dict, index: int, path: Path) -> None: raise NotImplementedError
    async def receipt(self, item: dict) -> None: raise NotImplementedError
    # The item's body is the title its source chat gave to its target chat.
    async def set_title(self, item: dict, source_identity: str) -> None: raise NotImplementedError
    async def describe(self, session_id: str) -> dict: raise NotImplementedError
    async def install(self, route: dict) -> None: raise NotImplementedError
    async def uninstall(self, pair_id: str) -> None: raise NotImplementedError
    async def chats(self) -> list[dict]: raise NotImplementedError
    async def create(self, chat: dict) -> dict: raise NotImplementedError
    async def inspect_pairs(self, entries: list[dict]) -> dict[str, dict] | None: return None
    async def wake_target(self, target_server_identity: str) -> None: return None
    async def unconfirmed_delivered_mail(self, target_server_identity: str,
                                         pair_ids: list[str] | None = None) -> list[dict]: return []
    async def inspect_inbox(self, message_ids: list[str]) -> dict[str, dict] | None: return None


def transfer_timeout(size: int) -> float:
    return REMOTE_REQUEST_TIMEOUT + size / TRANSFER_MIN_BYTES_PER_SECOND


def advertises_attachments(health: dict | None) -> bool:
    return ((((health or {}).get("capabilities") or {}).get(CAPABILITY) or {}).get("attachments")) is True


def advertises_group_chats(health: dict | None) -> bool:
    return ((((health or {}).get("capabilities") or {}).get("group_chats_v1") or {}).get("available")) is True


class RemoteEnd(End):
    def __init__(self, http: httpx.AsyncClient, server: Any, identity: str, *, accepts_attachments: bool = False,
                 group_chats_supported: bool = False, default_cwd: str = "", verify_identity: bool = False) -> None:
        self.http = http
        self.server = server
        self.identity = identity
        self.name = server.name
        self.accepts_attachments = accepts_attachments
        self.group_chats_supported = group_chats_supported
        self.default_cwd = default_cwd
        self.verify_identity = verify_identity

    async def _request(self, method: str, path: str, *, timeout: float = REMOTE_REQUEST_TIMEOUT, **kwargs: Any) -> Any:
        response = await self.http.request(
            method, f"http://127.0.0.1:{self.server.local_port}{path}",
            headers={"X-AgentsDock-Token": self.server.token}, timeout=timeout, **kwargs,
        )
        if response.status_code in (404, 409, 422):
            detail = ""
            with suppress(ValueError):
                detail = str((response.json() or {}).get("detail") or "")
            raise Refused(detail or f"HTTP {response.status_code}")
        response.raise_for_status()
        return response.json()

    async def outbox(self, wait: float, hub: str) -> list[dict]:
        # A server that predates `hub` or `state_version` ignores them.
        params: dict[str, Any] = {"wait": wait, "attachments": True, "hub": hub}
        if self.state_version >= 0:
            params["state_version"] = self.state_version
        data = await self._request("GET", "/api/admin/cross-server/outbox",
                                   params=params, timeout=wait + 10)
        reported_identity = data.get("server_identity")
        if self.verify_identity and isinstance(reported_identity, str) and reported_identity and reported_identity != self.identity:
            raise IdentityChanged(
                f"remote server {self.name} reported identity {reported_identity}, expected {self.identity}"
            )
        version = data.get("state_version")
        if isinstance(version, int) and not isinstance(version, bool) and version >= 0:
            self.state_version = version
        return list(data.get("items") or [])

    async def record_result(self, item_id: str, state: str, error: str = "", retry_after: float = 0.0,
                            hub: str = "") -> None:
        # A server that predates `hub` ignores it and delays the item for every hub.
        await self._request("POST", f"/api/admin/cross-server/outbox/{item_id}/result",
                            json={"state": state, "error": error, "retry_after": retry_after, "hub": hub})

    async def deliver(self, item: dict, source_identity: str, source_name: str) -> None:
        # Never the source's retry bookkeeping or anything beyond the message itself.
        fields = ("message_id", "pair_id", "source_session_id", "source_title", "source_run_id",
                  "idempotency_key", "target_session_id", "body", "reply_to_message_id",
                  "source_user_instruction", "source_user_delegation_action")
        # A source that predates attachments lists none.
        attachments = item.get("attachments") or []
        await self._request("POST", "/api/admin/cross-server/inbox",
                            json={**{key: item.get(key) for key in fields}, "attachments": attachments,
                                  "source_server_identity": source_identity, "source_server_name": source_name},
                            # The receiving server checks and copies the files before it answers.
                            timeout=transfer_timeout(sum(attachment["size"] for attachment in attachments)))

    async def attachment(self, item: dict, index: int, folder: Path) -> Path:
        path = folder / str(index)

        async def download() -> None:
            async with self.http.stream(
                "GET", f"http://127.0.0.1:{self.server.local_port}/api/admin/cross-server/outbox/{item['id']}/attachments/{index}",
                headers={"X-AgentsDock-Token": self.server.token}, timeout=REMOTE_REQUEST_TIMEOUT,
            ) as response:
                if response.status_code == 404:
                    raise Refused("The sending server no longer has this attachment.")
                response.raise_for_status()
                with path.open("wb") as handle:
                    async for chunk in response.aiter_bytes():
                        await asyncio.to_thread(handle.write, chunk)

        await asyncio.wait_for(download(), transfer_timeout(item["attachments"][index]["size"]))
        return path

    async def put_attachment(self, item: dict, index: int, path: Path) -> None:
        async def chunks():
            with path.open("rb") as handle:
                while chunk := await asyncio.to_thread(handle.read, 1024 * 1024):
                    yield chunk

        await asyncio.wait_for(
            self._request("PUT", f"/api/admin/cross-server/inbox/{item['message_id']}/attachments/{index}", content=chunks()),
            transfer_timeout(path.stat().st_size),
        )

    async def receipt(self, item: dict) -> None:
        await self._request("POST", "/api/admin/cross-server/receipts",
                            json={"message_id": item["message_id"], "read_at": item["created_at"]})

    async def set_title(self, item: dict, source_identity: str) -> None:
        # A server that predates this answers 404, which fails the item at once.
        await self._request("POST", "/api/admin/cross-server/titles",
                            json={"pair_id": item["pair_id"], "source_server_identity": source_identity,
                                  "source_session_id": item["source_session_id"],
                                  "target_session_id": item["target_session_id"], "title": item["body"]})

    async def describe(self, session_id: str) -> dict:
        return await self._request("GET", f"/api/admin/cross-server/sessions/{session_id}")

    async def install(self, route: dict) -> None:
        await self._request("POST", "/api/admin/cross-server/routes", json=route)

    async def uninstall(self, pair_id: str) -> None:
        await self._request("DELETE", f"/api/admin/cross-server/pairs/{pair_id}")

    async def inspect_pairs(self, entries: list[dict]) -> dict[str, dict] | None:
        response = await self.http.request(
            "POST", f"http://127.0.0.1:{self.server.local_port}/api/admin/cross-server/inspect",
            headers={"X-AgentsDock-Token": self.server.token},
            json={"entries": entries},
            timeout=REMOTE_REQUEST_TIMEOUT,
        )
        if response.status_code == 404:
            # Older remote: fall back to session summaries so archived/deleted peers still reconcile.
            summary = await self._request("GET", "/api/sessions", params={"summary": "true"})
            by_id = {str(item.get("id") or ""): item for item in (summary.get("sessions") or []) if isinstance(item, dict)}
            result: dict[str, dict] = {}
            for entry in entries:
                session = by_id.get(str(entry["session_id"]))
                if session is None:
                    state, title = "missing", ""
                elif session.get("archived"):
                    state, title = "archived", str(session.get("title") or "Untitled")
                else:
                    state, title = "active", str(session.get("title") or "Untitled")
                result[str(entry["pair_id"])] = {
                    "session_state": state, "has_route": None, "peer_archived": False,
                    "supports_peer_archived": False, "peer_title": "", "peer_server_name": "", "title": title,
                }
            return result
        response.raise_for_status()
        return dict((response.json() or {}).get("pairs") or {})

    async def wake_target(self, target_server_identity: str) -> None:
        response = await self.http.request(
            "POST", f"http://127.0.0.1:{self.server.local_port}/api/admin/cross-server/outbox/wake",
            headers={"X-AgentsDock-Token": self.server.token},
            json={"target_server_identity": target_server_identity},
            timeout=REMOTE_REQUEST_TIMEOUT,
        )
        if response.status_code == 404:
            return
        response.raise_for_status()

    async def unconfirmed_delivered_mail(self, target_server_identity: str,
                                         pair_ids: list[str] | None = None) -> list[dict]:
        response = await self.http.request(
            "POST", f"http://127.0.0.1:{self.server.local_port}/api/admin/cross-server/outbox/delivered",
            headers={"X-AgentsDock-Token": self.server.token},
            json={"target_server_identity": target_server_identity, "pair_ids": pair_ids},
            timeout=REMOTE_REQUEST_TIMEOUT,
        )
        if response.status_code == 404:
            return []
        response.raise_for_status()
        return list((response.json() or {}).get("items") or [])

    async def inspect_inbox(self, message_ids: list[str]) -> dict[str, dict] | None:
        if not message_ids:
            return {}
        response = await self.http.request(
            "POST", f"http://127.0.0.1:{self.server.local_port}/api/admin/cross-server/inbox/inspect",
            headers={"X-AgentsDock-Token": self.server.token},
            json={"message_ids": message_ids},
            timeout=REMOTE_REQUEST_TIMEOUT,
        )
        if response.status_code == 404:
            return None
        response.raise_for_status()
        return dict((response.json() or {}).get("messages") or {})

    async def chats(self) -> list[dict]:
        data = await self._request("GET", "/api/chats/search", params={"limit": SEARCH_LIMIT}, timeout=SEARCH_TIMEOUT)
        return list(data.get("chats") or [])

    async def create(self, chat: dict) -> dict:
        try:
            return dict((await self._request("POST", "/api/sessions", json=chat)).get("session") or {})
        except httpx.HTTPStatusError as exc:
            if exc.response.status_code != 400:
                raise
            # A 400 is the server's own refusal (model, directory): its detail reaches the user
            # as Refused; any other status stays a transport error (502 upstream).
            detail = ""
            with suppress(ValueError):
                detail = str((exc.response.json() or {}).get("detail") or "")
            raise Refused(detail or "HTTP 400") from exc

    async def describe_group_member(self, session_id: str) -> dict:
        return dict(await self._request("GET", f"/api/admin/group-chats/members/{session_id}"))

    async def submit_group_dispatch(self, payload: dict) -> dict:
        return dict((await self._request("POST", "/api/admin/group-chats/dispatches", json=payload)).get("receipt") or {})

    async def get_group_dispatch(self, dispatch_id: str) -> dict | None:
        response = await self.http.request(
            "GET", f"http://127.0.0.1:{self.server.local_port}/api/admin/group-chats/dispatches/{dispatch_id}",
            headers={"X-AgentsDock-Token": self.server.token}, timeout=REMOTE_REQUEST_TIMEOUT,
        )
        if response.status_code == 404:
            return None
        response.raise_for_status()
        return dict((response.json() or {}).get("receipt") or {})

    async def cancel_group_dispatch(self, dispatch_id: str) -> dict | None:
        return dict(await self._request("POST", f"/api/admin/group-chats/dispatches/{dispatch_id}/cancel", json={}))

    async def retire_group_context(self, payload: dict) -> None:
        await self._request("POST", "/api/admin/group-chats/contexts/retire", json=payload)


class Relay:
    """Move outbox items between the hub and its remotes; the hub's pair registry decides."""

    def __init__(self, *, local: End, remotes: Any, ledger: Callable[..., Awaitable[Any]],
                 pair_lock: asyncio.Lock | None = None) -> None:
        self.local = local
        self.remotes = remotes  # remote_servers.RemoteServerManager
        self.ledger = ledger    # CrossChatStore.cross_server_call
        self.pair_lock = pair_lock
        self.remote_ends: dict[str, RemoteEnd] = {}  # remote id -> end, only remotes that advertise mail
        self.pumps: dict[str, asyncio.Task] = {}
        self.supervisor: asyncio.Task | None = None
        # Remote ids whose health probe answered for the current RemoteServer object; only when every
        # registered remote is here is `self.ends()` complete enough to sweep removed-server pairs.
        self._probed_remote_ids: set[str] = set()
        self._removed_identities: set[str] = set()
        self._reconcile_lock = asyncio.Lock()
        self._reconcile_tasks: set[asyncio.Task] = set()

    def start(self) -> None:
        self.supervisor = asyncio.create_task(self._supervise(), name="cross-server-mail-relay")

    async def stop(self) -> None:
        tasks = [task for task in (self.supervisor, *self.pumps.values(), *self._reconcile_tasks) if task is not None]
        for task in tasks:
            task.cancel()
        for task in tasks:
            with suppress(asyncio.CancelledError, Exception):
                await task
        self.pumps.clear()
        self._reconcile_tasks.clear()

    def ends(self) -> dict[str, End]:
        """Every server the relay last found reachable and supporting mail, by identity; never probes."""
        # The source of relayed mail is the end it was read from, so no remote may
        # stand in for this server (refresh also refuses duplicate identities).
        return {**{end.identity: end for end in self.remote_ends.values()}, self.local.identity: self.local}

    def _all_remotes_probed(self) -> bool:
        servers = getattr(self.remotes, "servers", None)
        return isinstance(servers, dict) and set(servers).issubset(self._probed_remote_ids)

    def schedule_reconcile(self, *, server_identity: str | None = None, refresh_first: bool = False,
                           recover_mail: bool = False) -> None:
        if self.supervisor is None or self.supervisor.done() or self._is_delegated():
            return

        async def run() -> None:
            if self._is_delegated():
                return
            with suppress(Exception):
                added: list[str] = []
                if refresh_first:
                    added = await self.refresh()
                for remote_id, end in self.remote_ends.items():
                    task = self.pumps.get(remote_id)
                    if task is None or task.done():
                        self.pumps[remote_id] = asyncio.create_task(self._pump(end), name=f"cross-server-mail:{remote_id}")
                await self.reconcile_pairs(server_identity=server_identity,
                                           recover_mail=recover_mail or bool(added))

        task = asyncio.create_task(run(), name="cross-server-mail-reconcile")
        self._reconcile_tasks.add(task)
        task.add_done_callback(self._reconcile_tasks.discard)

    def _drop_remote_end(self, end: End) -> None:
        for remote_id, current in list(self.remote_ends.items()):
            if current is end:
                self.remote_ends.pop(remote_id, None)
                self._probed_remote_ids.discard(remote_id)
                self.pumps.pop(remote_id, None)
                break

    async def refresh(self) -> list[str]:
        """Probe remotes not yet known to support mail; forget removed or re-registered ones."""
        current = dict(self.remotes.servers)
        for remote_id in [key for key, end in self.remote_ends.items() if current.get(key) is not end.server]:
            removed_end = self.remote_ends.pop(remote_id)
            if remote_id not in current:
                # Only explicit removal (not PATCH replacement under the same remote_id) retires pairs.
                self._removed_identities.add(removed_end.identity)
            self._probed_remote_ids.discard(remote_id)
            # Its pump holds the old port and token.
            if (pump := self.pumps.pop(remote_id, None)) is not None:
                pump.cancel()
        for remote_id in [key for key in self._probed_remote_ids if key not in current]:
            self._probed_remote_ids.discard(remote_id)
        unknown = [server for remote_id, server in current.items() if remote_id not in self.remote_ends]
        added: list[str] = []
        for server, health in zip(unknown, await asyncio.gather(*(self.remotes.probe_health(server) for server in unknown))):
            if health is not None and current.get(server.id) is server:
                self._probed_remote_ids.add(server.id)
            identity = (health or {}).get("server_identity")
            if (server.id in self.remote_ends or not isinstance(identity, str)
                    or not (((health or {}).get("capabilities") or {}).get(CAPABILITY) or {}).get("available")):
                continue
            if identity in self.ends():
                logger.warning("remote server %s reports another server's identity; cross-server mail skips it", server.name)
                continue
            self._removed_identities.discard(identity)
            self.remote_ends[server.id] = RemoteEnd(self.remotes.http, server, identity,
                                                    accepts_attachments=advertises_attachments(health),
                                                    group_chats_supported=advertises_group_chats(health),
                                                    default_cwd=str(health.get("default_cwd") or ""),
                                                    verify_identity=True)
            added.append(identity)
        return added

    async def _delete_dead_pair(self, pair: dict, ends: dict[str, End], *, removed_servers: set[str]) -> bool:
        """Uninstall surviving halves of a dead pair and delete its hub row once every surviving end confirmed."""
        pair_id = str(pair["pair_id"])
        surviving = [ident for ident in (pair["a_server_identity"], pair["b_server_identity"])
                     if ident not in removed_servers]
        if any(ident not in ends for ident in surviving):
            return False

        async def apply() -> bool:
            if await self.ledger("get_pair", pair_id) is None:
                return True
            for ident in surviving:
                try:
                    await ends[ident].uninstall(pair_id)
                except Exception as exc:
                    logger.debug("could not uninstall pair %s on %s: %s", pair_id, ident, exc)
                    return False
            await self.ledger("delete_pair", pair_id)
            return True

        if self.pair_lock is not None:
            async with self.pair_lock:
                return await apply()
        return await apply()

    async def _apply_inspected_pair(self, pair: dict, ends: dict[str, End],
                                    info_a: dict, info_b: dict) -> set[str]:
        repaired: set[str] = set()
        if info_a.get("session_state") == "missing" or info_b.get("session_state") == "missing":
            await self._delete_dead_pair(pair, ends, removed_servers=set())
            return repaired
        sides = (
            (pair["a_server_identity"], pair["a_session_id"], pair["a_route_id"], info_a,
             pair["b_server_identity"], pair["b_session_id"], info_b),
            (pair["b_server_identity"], pair["b_session_id"], pair["b_route_id"], info_b,
             pair["a_server_identity"], pair["a_session_id"], info_a),
        )
        for local_id, local_sess, local_route, local_info, peer_id, peer_sess, peer_info in sides:
            peer_end = ends[peer_id]
            desired_archived = peer_info.get("session_state") == "archived"
            has_route = local_info.get("has_route")
            supports_archived = local_info.get("supports_peer_archived", True)
            needs_install = has_route is False or (
                has_route is True
                and supports_archived
                and bool(local_info.get("peer_archived")) != desired_archived
            )
            if not needs_install:
                continue
            # Keep the existing peer_title (e.g. a "New agent" chip label) when refreshing archive state.
            peer_title = (str(local_info.get("peer_title") or "") if has_route else "") or str(peer_info.get("title") or "Untitled")
            route_payload = {
                "route_id": local_route, "pair_id": pair["pair_id"], "session_id": local_sess,
                "peer_server_identity": peer_id, "peer_server_name": peer_end.name,
                "peer_session_id": peer_sess, "peer_title": peer_title,
                "peer_archived": desired_archived,
            }

            async def sync_half() -> bool:
                if await self.ledger("get_pair", pair["pair_id"]) is None:
                    return False
                try:
                    await ends[local_id].install(route_payload)
                except Refused:
                    return False
                return True

            try:
                if self.pair_lock is not None:
                    async with self.pair_lock:
                        installed = await sync_half()
                else:
                    installed = await sync_half()
                if installed and has_route is False and local_info.get("session_state") == "active":
                    repaired.add(local_id)
            except Exception as exc:
                logger.debug("could not sync pair %s on %s: %s", pair["pair_id"], local_id, exc)
        return repaired

    async def _reconcile_pair(self, pair: dict, ends: dict[str, End]) -> set[str]:
        a_id, b_id = pair["a_server_identity"], pair["b_server_identity"]
        end_a, end_b = ends.get(a_id), ends.get(b_id)
        if end_a is None or end_b is None:
            return set()
        async with self._reconcile_lock:
            entry_a = [{"pair_id": pair["pair_id"], "session_id": pair["a_session_id"], "route_id": pair["a_route_id"]}]
            entry_b = [{"pair_id": pair["pair_id"], "session_id": pair["b_session_id"], "route_id": pair["b_route_id"]}]
            res_a, res_b = await asyncio.gather(
                end_a.inspect_pairs(entry_a), end_b.inspect_pairs(entry_b), return_exceptions=True,
            )
            if not isinstance(res_a, dict) or not isinstance(res_b, dict):
                return set()
            info_a = res_a.get(pair["pair_id"])
            info_b = res_b.get(pair["pair_id"])
            if info_a is None or info_b is None:
                return set()
            return await self._apply_inspected_pair(pair, ends, info_a, info_b)

    async def _deliver_mail_item(self, source: End, target: End, item: dict) -> None:
        if item.get("attachments") and not target.accepts_attachments:
            # The relay probes a remote once; it may have been updated since.
            target.accepts_attachments = advertises_attachments(await self.remotes.probe_health(target.server))
            if not target.accepts_attachments:
                raise Refused("The other chat's server does not accept attachments yet; update it.")
        # The target stores the message only once every file has arrived.
        with tempfile.TemporaryDirectory(prefix="agentsdock-mail-") as folder:
            for index in range(len(item.get("attachments") or [])):
                await target.put_attachment(item, index, await source.attachment(item, index, Path(folder)))
        await target.deliver(item, source.identity, source.name)

    async def _recover_mail_edges(
        self,
        ends: dict[str, End],
        active_edges: dict[tuple[str, str], dict[str, tuple[str, str]]],
        wake_edges: set[tuple[str, str]],
    ) -> None:
        # Redeliver delivered-but-unread mail missing on a target restored from an older backup
        # before waking newer pending outbox items so chronological/reply order is preserved.
        for (src_id, dst_id), pair_sessions in active_edges.items():
            source, target = ends.get(src_id), ends.get(dst_id)
            if source is None or target is None:
                continue
            try:
                candidates = await source.unconfirmed_delivered_mail(dst_id, pair_ids=list(pair_sessions))
            except Exception as exc:
                logger.debug("could not list delivered mail from %s to %s: %s", src_id, dst_id, exc)
                continue
            if not candidates:
                continue
            try:
                inbox_status = await target.inspect_inbox([str(item["message_id"]) for item in candidates])
            except Exception as exc:
                logger.debug("could not inspect inbox on %s for recovery from %s: %s", dst_id, src_id, exc)
                continue
            if inbox_status is None:
                continue
            for item in candidates:
                pair_id = str(item.get("pair_id") or "")
                expected = pair_sessions.get(pair_id)
                if expected != (item.get("source_session_id"), item.get("target_session_id")):
                    continue
                message_id = str(item.get("message_id") or "")
                status = inbox_status.get(message_id)
                if status and status.get("present"):
                    if status.get("read_at") and not status.get("excluded"):
                        with suppress(Exception):
                            await source.receipt({"message_id": message_id, "created_at": status["read_at"]})
                    continue
                pair = await self.ledger("get_pair", pair_id)
                sides = {(pair["a_server_identity"], pair["a_session_id"]),
                         (pair["b_server_identity"], pair["b_session_id"])} if pair else set()
                if sides != {(src_id, item.get("source_session_id")), (dst_id, item.get("target_session_id"))}:
                    continue
                try:
                    await self._deliver_mail_item(source, target, item)
                except Refused as exc:
                    logger.debug("skipped backup-restore redelivery of %s to %s: %s", message_id, dst_id, exc)
                except Exception as exc:
                    logger.debug("could not redeliver %s to %s: %s", message_id, dst_id, exc)
                    break
        # Wake pending outbox rows whose retry backoff would otherwise stall after reconnect.
        for src_id, dst_id in wake_edges:
            source = ends.get(src_id)
            if source is None:
                continue
            with suppress(Exception):
                await source.wake_target(dst_id)

    async def reconcile_pairs(self, *, server_identity: str | None = None, recover_mail: bool = False) -> None:
        """Align hub pairs and both servers' halves with archived, deleted, and removed-server state."""
        async with self._reconcile_lock:
            if self.pair_lock is not None:
                async with self.pair_lock:
                    pairs = await self.ledger("list_pairs")
                    pending_uninstalls = await self.ledger("list_pending_uninstalls")
            else:
                pairs = await self.ledger("list_pairs")
                pending_uninstalls = await self.ledger("list_pending_uninstalls")
            if not pairs and not pending_uninstalls:
                self._removed_identities.clear()
                return
            ends = self.ends()
            removed = {ident for ident in self._removed_identities if ident not in ends}
            if self._all_remotes_probed():
                for pair in pairs:
                    for ident in (pair["a_server_identity"], pair["b_server_identity"]):
                        if ident not in ends:
                            removed.add(ident)
                for pending in pending_uninstalls:
                    if pending["server_identity"] not in ends:
                        removed.add(pending["server_identity"])
            # 0. Drain uninstalls deferred when DELETE /api/cross-server/pairs ran while a server was offline.
            for pending in pending_uninstalls:
                ident = pending["server_identity"]
                if server_identity is not None and ident != server_identity:
                    continue
                if ident in removed:
                    await self.ledger("delete_pending_uninstall", pending["pair_id"], ident)
                    continue
                end = ends.get(ident)
                if end is None:
                    continue
                try:
                    await end.uninstall(pending["pair_id"])
                except Exception as exc:
                    logger.debug("could not drain pending uninstall %s on %s: %s", pending["pair_id"], ident, exc)
                    continue
                await self.ledger("delete_pending_uninstall", pending["pair_id"], ident)
            if not pairs:
                if server_identity is None:
                    self._removed_identities.clear()
                return
            filtered = [
                pair for pair in pairs
                if server_identity is None or server_identity in (pair["a_server_identity"], pair["b_server_identity"])
            ]
            # 1. Retire pairs pointing at removed servers once surviving sides confirm uninstall.
            still_referenced_removed: set[str] = set()
            live_pairs: list[dict] = []
            for pair in filtered:
                a_id, b_id = pair["a_server_identity"], pair["b_server_identity"]
                if a_id in removed or b_id in removed:
                    deleted = await self._delete_dead_pair(pair, ends, removed_servers=removed)
                    if not deleted:
                        for ident in (a_id, b_id):
                            if ident in removed:
                                still_referenced_removed.add(ident)
                elif a_id in ends and b_id in ends:
                    live_pairs.append(pair)
            if server_identity is None:
                self._removed_identities.intersection_update(still_referenced_removed)
            if not live_pairs:
                return
            # 2. Inspect paired chats in one batch per involved server.
            by_server: dict[str, list[dict]] = {}
            for pair in live_pairs:
                by_server.setdefault(pair["a_server_identity"], []).append(
                    {"pair_id": pair["pair_id"], "session_id": pair["a_session_id"], "route_id": pair["a_route_id"]})
                by_server.setdefault(pair["b_server_identity"], []).append(
                    {"pair_id": pair["pair_id"], "session_id": pair["b_session_id"], "route_id": pair["b_route_id"]})
            server_ids = list(by_server)
            results = await asyncio.gather(
                *(ends[ident].inspect_pairs(by_server[ident]) for ident in server_ids),
                return_exceptions=True,
            )
            inspected = {
                ident: res for ident, res in zip(server_ids, results) if isinstance(res, dict)
            }
            active_edges: dict[tuple[str, str], dict[str, tuple[str, str]]] = {}
            wake_edges: set[tuple[str, str]] = set()
            for pair in live_pairs:
                map_a = inspected.get(pair["a_server_identity"])
                map_b = inspected.get(pair["b_server_identity"])
                if map_a is None or map_b is None:
                    continue
                info_a = map_a.get(pair["pair_id"])
                info_b = map_b.get(pair["pair_id"])
                if info_a is None or info_b is None:
                    continue
                await self._apply_inspected_pair(pair, ends, info_a, info_b)
                if not recover_mail or info_a.get("session_state") == "missing" or info_b.get("session_state") == "missing":
                    continue
                a_id, b_id = pair["a_server_identity"], pair["b_server_identity"]
                wake_edges.add((a_id, b_id))
                wake_edges.add((b_id, a_id))
                if info_b.get("session_state") == "active":
                    active_edges.setdefault((a_id, b_id), {})[pair["pair_id"]] = (pair["a_session_id"], pair["b_session_id"])
                if info_a.get("session_state") == "active":
                    active_edges.setdefault((b_id, a_id), {})[pair["pair_id"]] = (pair["b_session_id"], pair["a_session_id"])
            if recover_mail and (active_edges or wake_edges):
                await self._recover_mail_edges(ends, active_edges, wake_edges)

    def _is_delegated(self) -> bool:
        fn = getattr(self.remotes, "delegated_hub_server", None)
        return callable(fn) and fn() is not None

    async def _supervise(self) -> None:
        first_pass = True
        while True:
            if self._is_delegated():
                for key in list(self.pumps):
                    self.pumps.pop(key).cancel()
                self.remote_ends.clear()
                self._probed_remote_ids.clear()
                first_pass = True
                await asyncio.sleep(5)
                continue
            local_pump = self.pumps.get("local")
            if local_pump is None or local_pump.done():
                self.pumps["local"] = asyncio.create_task(self._pump(self.local), name="cross-server-mail:local")
            with suppress(Exception):
                added = await self.refresh()
                await self.reconcile_pairs(recover_mail=first_pass or bool(added))
                first_pass = False
            for remote_id, end in self.remote_ends.items():
                task = self.pumps.get(remote_id)
                if task is None or task.done():
                    self.pumps[remote_id] = asyncio.create_task(self._pump(end), name=f"cross-server-mail:{remote_id}")
            for remote_id in [key for key in self.pumps if key != "local" and key not in self.remote_ends]:
                self.pumps.pop(remote_id).cancel()
            # Registry changes are rare; an unreachable remote is probed again here.
            await asyncio.sleep(30)

    async def _pump(self, end: End) -> None:
        backoff = 1.0
        while True:
            prev_version = end.state_version
            was_offline = backoff > 1.0
            try:
                # Poll immediately after an outage so recovery runs without waiting a full long-poll cycle.
                items = await end.outbox(0.0 if was_offline else OUTBOX_WAIT_SECONDS, self.local.identity)
                backoff = 1.0
            except asyncio.CancelledError:
                raise
            except IdentityChanged as exc:
                logger.warning("cross-server remote identity changed: %s", exc)
                self._drop_remote_end(end)
                self.schedule_reconcile(refresh_first=True)
                return
            except Exception as exc:
                if isinstance(end, RemoteEnd):
                    servers = getattr(self.remotes, "servers", None)
                    if isinstance(servers, dict) and end.server.id in servers and servers[end.server.id] is not end.server:
                        self._drop_remote_end(end)
                        self.schedule_reconcile(refresh_first=True)
                        return
                logger.debug("cross-server outbox of %s unavailable: %s", end.name or "this server", exc)
                await asyncio.sleep(backoff)
                backoff = min(backoff * 2, 60.0)
                continue
            if was_offline and isinstance(end, RemoteEnd):
                # Re-verify identity via /api/health too so older remotes without server_identity in /outbox are covered.
                health = None
                with suppress(Exception):
                    health = await self.remotes.probe_health(end.server)
                reported = (health or {}).get("server_identity")
                if isinstance(reported, str) and reported and reported != end.identity:
                    logger.warning("cross-server remote %s changed identity from %s to %s; dropping stale end",
                                   end.name, end.identity, reported)
                    self._drop_remote_end(end)
                    self.schedule_reconcile(refresh_first=True)
                    return
            version_changed = end.state_version >= 0 and end.state_version != prev_version and (prev_version >= 0 or end.state_version > 0)
            version_reset = prev_version > 0 and 0 <= end.state_version < prev_version
            if was_offline or version_reset:
                with suppress(Exception):
                    await self.reconcile_pairs(server_identity=end.identity, recover_mail=True)
            elif version_changed:
                with suppress(Exception):
                    await self.reconcile_pairs(server_identity=end.identity)
            # A target that failed in this batch is not called again for the rest of it.
            unreachable: set[str] = set()
            for item in items:
                try:
                    await self._route(end, item, unreachable)
                except asyncio.CancelledError:
                    raise
                except Exception:
                    logger.warning("cross-server item %s from %s could not be routed", item.get("id"),
                                   end.name or "this server", exc_info=True)

    async def _route(self, source: End, item: dict, unreachable: set[str]) -> None:
        expired = (datetime.now(timezone.utc) - datetime.fromisoformat(str(item["created_at"]).replace("Z", "+00:00"))
                   > DELIVERY_TTL)
        pair = await self.ledger("get_pair", str(item.get("pair_id") or ""))
        sides = {(pair["a_server_identity"], pair["a_session_id"]),
                 (pair["b_server_identity"], pair["b_session_id"])} if pair else set()
        if sides != {(source.identity, item.get("source_session_id")),
                     (item.get("target_server_identity"), item.get("target_session_id"))}:
            # A removed pair fails its mail when its halves are uninstalled. Not
            # failing here leaves the item to another hub that lists this remote
            # and created the pair; naming this hub makes only this hub skip
            # the item for `retry_after` seconds, so that hub still reads it at once.
            if expired:
                await source.record_result(item["id"], "failed", "No hub delivered this message within 24 hours.")
            else:
                await source.record_result(item["id"], "pending", "this hub has no such chat pair", retry_after=300.0,
                                           hub=self.local.identity)
            return
        if expired and item["kind"] == "title":
            # Mail this late is still wanted; a title would replace whatever the chat was named since.
            await source.record_result(item["id"], "failed", "No hub delivered this title within 24 hours.")
            return
        target_identity = item["target_server_identity"]
        target = self.ends().get(target_identity)
        for attempt in (0, 1):
            try:
                if target_identity in unreachable:
                    raise ConnectionError("target server did not answer earlier in this batch")
                if target is None:
                    # A remote that came up after the relay last probed the registry.
                    added = await self.refresh()
                    target = self.ends().get(target_identity)
                    if target is not None and target_identity in added:
                        with suppress(Exception):
                            await self.reconcile_pairs(server_identity=target_identity, recover_mail=True)
                if target is None:
                    raise ConnectionError("target server is not reachable from the hub")
                if item["kind"] == "mail":
                    await self._deliver_mail_item(source, target, item)
                elif item["kind"] == "title":
                    await target.set_title(item, source.identity)
                else:
                    await target.receipt(item)
                break
            except Refused as exc:
                repaired: set[str] = set()
                if attempt == 0 and pair is not None and item["kind"] in ("mail", "title"):
                    with suppress(Exception):
                        repaired = await self._reconcile_pair(pair, self.ends())
                # If target was missing its route half while still active, heal and retry delivery once before failing.
                if target_identity in repaired:
                    continue
                await source.record_result(item["id"], "failed", str(exc))
                return
            except Exception as exc:
                unreachable.add(target_identity)
                if expired and item["kind"] == "title":
                    await source.record_result(item["id"], "failed", "The other chat's server was unreachable for 24 hours.")
                else:
                    # Valid-pair mail and read receipts stay pending across outages >24h until target reconnects
                    # or the pair/chat is explicitly removed, archived, or deleted.
                    attempts = min(int(item.get("attempts") or 0), 10)
                    await source.record_result(item["id"], "pending", str(exc)[:300],
                                               retry_after=min(15.0 * 2 ** attempts, 600.0))
                return
        await source.record_result(item["id"], "delivered")
