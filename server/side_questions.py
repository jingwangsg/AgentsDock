"""Native side questions, durable side chats and request ownership.

Nothing starts on import. This module has no access to the main turn, queue,
goal, provider authority, or provider history import. Side-chat persistence
is separate from the main conversation's event history.
"""
from __future__ import annotations

import asyncio
from contextlib import suppress, closing
from dataclasses import dataclass
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import sqlite3
import time
import uuid
from copy import deepcopy

from fastapi import APIRouter, HTTPException, Request
from fastapi.responses import JSONResponse


MAX_QUESTION_CHARS = 8000
MAX_ATTACHMENT_FILES = 20
MAX_HISTORY_ITEMS = 32
MAX_HISTORY_CHARS = 60000
MAX_REQUEST_BYTES = 512 * 1024
MAX_OUTPUT_BYTES = 1024 * 1024
# Each step rewrites the whole document and every open client re-reads it; bound its size.
MAX_SIDE_STEPS = 50
RECEIPT_TTL_SECONDS = 600
IDENTIFIER = re.compile(r"[A-Za-z0-9_-]{1,128}\Z")


def receipt_digest(question: str, file_ids: list[str] | tuple[str, ...] = ()) -> str:
    """Stable digest for duplicate request detection (backward compatible with text-only receipts)."""
    if not file_ids:
        return hashlib.sha256(question.encode()).hexdigest()
    return hashlib.sha256(
        json.dumps({"question": question, "file_ids": list(file_ids)}, separators=(",", ":")).encode()
    ).hexdigest()


class SideQuestionError(Exception):
    def __init__(self, status_code: int, message: str):
        super().__init__(message)
        self.status_code = status_code


def capability(backends):
    return {"available": True, "version": 2, "native_context": True, "backends": list(backends),
            "max_question_chars": MAX_QUESTION_CHARS, "sync": True,
            "rewind": True, "attachments": True}


class SideChatCarrier:
    """One backend's way to answer a side conversation of a chat: the composer's Side chat or a Canvas comment thread.

    A side conversation is the one the server stores: its exchanges and what a carrier saved for it. A carrier
    answers its messages for a while. The server makes one at a message that finds none, bound to the chat's
    provider conversation as it is then, uses it for the messages that follow, and awaits ``close`` after thirty
    minutes without one, after a failed or cancelled message, on Clear, on the chat's removal and at shutdown.

    ``close`` ends the carrier, not the side conversation. It releases what the carrier holds in this server: a
    process, a connection, files. What a durable carrier saved with ``persist_state`` stays usable at the
    provider: the side conversation's next carrier gets it as ``persisted_state`` and takes it up again. Clear
    discards the saved state; the carrier is closed as on any other path and is not told why.

    One message runs at a time. A message is cancelled by cancelling the task that awaits ``ask``, followed by
    ``close``. The class attributes and ``available`` say what a carrier can do: the callers read them, never a
    backend's name. ``server/docs/NATIVE_SIDE_CHAT.md`` has the full contract.
    """

    # Answers the composer's Side chat. False: Canvas comment threads only.
    composer = True
    # The provider knows that it answers beside the chat: a native side question, a fork with side instructions.
    # False: it is the chat's own CLI on a copy, and the composer's question has to say so.
    side_aware = True
    # A run can wait for an approval, which then belongs to the side run alone.
    approvals = False

    @staticmethod
    def usable() -> bool:
        """Whether this server can run the backend at all. The Side chat capability lists a composer carrier while it can."""
        return True

    @staticmethod
    def provider_id(session) -> str:
        """The id of the chat's provider conversation, empty before it exists."""
        raise NotImplementedError

    @staticmethod
    def provider_revision(session):
        """What else has to stay as it is for a side conversation to go on, such as the provider account in use."""
        return None

    @classmethod
    def available(cls, session, question, *, edit) -> bool:
        """Whether this server can answer this message for this chat. Asked before a Canvas comment is accepted."""
        return bool(cls.provider_id(session))

    # The server passes every argument. The defaults are for CopiedSessionSideChat(session_id), which runs one
    # message outside a side conversation and reads none of them.
    def __init__(self, session_id, binding=None, *, current=None, durable=False, persisted_state=None, persist_state=None):
        self.session_id = session_id
        # {"backend", "parent_id", "provider_revision"} of the chat when the side conversation started.
        self.binding = binding
        # () -> the chat's session now. Raises SideQuestionError once the side conversation cannot go on.
        self.current = current
        # The side conversation is stored and outlives this carrier: save what its next carrier needs.
        self.durable = durable
        # What an earlier carrier of this side conversation saved, or None.
        self.persisted_state = persisted_state
        # async (value) -> None, for a JSON value.
        self.persist_state = persist_state

    def check(self, session) -> None:
        """Raise SideQuestionError when the carrier cannot go on for the chat as it is now. Called around every ``ask``."""

    def uses_side_instruction(self, *, edit=False, file_ids=()) -> bool:
        """Whether the composer's read-only side-chat instruction must be prepended for this call."""
        return not self.side_aware

    def lacks(self, history, *, edit=False, file_ids=(), runtime=None) -> bool:
        """Whether the provider would answer the next message without these earlier exchanges.

        Where it would, the caller writes them into the question and passes no history. A carrier whose provider
        keeps the side conversation, or takes the exchanges from ``ask``, answers False for them.
        """
        return bool(history)

    async def ask(self, question, *, history, edit=False, on_step=None, file_ids=(), runtime=None) -> dict:
        """Answer one message: ``{"answer": str, "context_note": str}``.

        ``context_note`` is one line about the context the answer was given from; the desktop shows it under the
        side chat's description. ``history`` is the side conversation so far, ``[{"question", "response"}]``, at
        most twenty exchanges. A question (``edit`` False) reads the workspace and runs commands that change
        nothing; it never changes the chat's provider conversation, and changes no file on its own account. An
        edit request changes files with the chat's own permissions. ``on_step``, when given, takes the run's
        tool calls and interim messages as ``{"id", "kind", "title", "status", "output"?}``. ``runtime``
        overrides only the model and effort of this message, never the parent or the next message.
        """
        raise NotImplementedError

    async def close(self) -> None:
        """End the carrier: release what it holds in this server. Awaited on every path above, possibly twice."""


def validate_history(value) -> tuple[tuple[str, str], ...]:
    """Freeze complete side-question pairs; nothing here becomes an API role."""
    if not isinstance(value, list) or len(value) > MAX_HISTORY_ITEMS or len(value) % 2:
        raise SideQuestionError(400, "History must contain at most 32 messages in complete user/assistant pairs")
    total = 0
    frozen = []
    for index, message in enumerate(value):
        role = "user" if index % 2 == 0 else "assistant"
        if (not isinstance(message, dict) or set(message) != {"role", "text"}
                or message.get("role") != role):
            raise SideQuestionError(400, "History must alternate user and assistant messages with only role and text")
        text = message["text"]
        if not isinstance(text, str) or not text.strip():
            raise SideQuestionError(400, "History messages must contain text")
        try:
            text.encode("utf-8")
        except UnicodeEncodeError:
            raise SideQuestionError(400, "History must contain valid Unicode text") from None
        total += len(text)
        if total > MAX_HISTORY_CHARS:
            raise SideQuestionError(400, "History must not exceed 60000 characters")
        frozen.append((role, text))
    return tuple(frozen)


def history_messages(history: tuple[tuple[str, str], ...]) -> list[dict]:
    return [{"role": role, "text": text} for role, text in history]


@dataclass
class _Receipt:
    question: str | None
    history: tuple[tuple[str, str], ...] = ()
    task: asyncio.Task | None = None
    expires_at: float = float("inf")
    cancelled: bool = False
    waiters: int = 0
    side_chat_id: str | None = None
    after_request_id: str | None = None


@dataclass
class _NativeConversation:
    handle: object = None
    last_request_id: str | None = None
    history: list = None
    busy: bool = False
    closed: bool = False
    timer: object = None
    close_task: asyncio.Task | None = None


NATIVE_IDLE_SECONDS = 30 * 60


class SideQuestions:
    def __init__(self, *, native_factory=None, storage_path=None, notify=None, admission_check=None,
                 native_rewind=None, validate_files=None, resolve_files=None,
                 comment_storage_path=None, comment_factory=None, comment_notify=None, comment_validate_files=None):
        self.native_factory = native_factory
        self.admission_check = admission_check
        self.receipts: dict[tuple[str, str, str], _Receipt] = {}
        self.conversations: dict[tuple[str, str, str], _NativeConversation] = {}
        self.cleanup_tasks: set[asyncio.Task] = set()
        self.synced = (SyncedSideChats(storage_path, native_factory=native_factory, notify=notify,
                                       admission_check=admission_check, native_rewind=native_rewind,
                                       validate_files=validate_files, resolve_files=resolve_files)
                       if storage_path is not None else None)
        # One side chat per Canvas comment thread, keyed by the thread id where a client's side chat is keyed
        # by its owner, so the threads' questions run at the same time.
        # idle_seconds=0: every question gets a new handle, a copy of the chat as it stands then.
        self.comment_chats = (SyncedSideChats(comment_storage_path, native_factory=comment_factory,
                                              notify=comment_notify, admission_check=admission_check,
                                              validate_files=comment_validate_files or validate_files, resolve_files=resolve_files,
                                              idle_seconds=0)
                              if comment_storage_path is not None else None)

    @property
    def durable(self):
        return [chats for chats in (self.synced, self.comment_chats) if chats is not None]

    def active_session_ids(self):
        sessions = {key[1] for key, receipt in self.receipts.items()
                    if receipt.task is not None and not receipt.task.done()}
        for chats in self.durable:
            sessions.update(key[1] for key, task in chats.tasks.items() if not task.done())
        return sessions

    def active_work_labels(self):
        return [f"Side chat in {session_id}" for session_id in sorted(self.active_session_ids())]

    async def _close_conversation(self, conversation):
        conversation.closed = True
        if conversation.timer is not None:
            conversation.timer.cancel()
        if conversation.handle is not None and conversation.close_task is None:
            handle, conversation.handle = conversation.handle, None
            conversation.close_task = asyncio.create_task(handle.close(), name="side-chat-close")
            self.cleanup_tasks.add(conversation.close_task)
            def finished(task):
                self.cleanup_tasks.discard(task)
                if not task.cancelled():
                    task.exception()
            conversation.close_task.add_done_callback(finished)
        if conversation.close_task is not None:
            # A disconnected DELETE only loses its waiter, never ownership of
            # native child cleanup. Concurrent Clear requests join this task.
            await asyncio.shield(conversation.close_task)

    def _expire_conversation(self, key, conversation):
        if self.conversations.get(key) is not conversation or conversation.busy:
            return
        self.conversations.pop(key, None)
        task = asyncio.create_task(self._close_conversation(conversation), name="side-chat-expiry")
        self.cleanup_tasks.add(task)
        def finished(task):
            self.cleanup_tasks.discard(task)
            if not task.cancelled():
                task.exception()
        task.add_done_callback(finished)

    async def _native_answer(self, owner, session_id, request_id, question, side_chat_id, after_request_id):
        key = (owner, session_id, side_chat_id)
        conversation = self.conversations.get(key)
        if conversation is None:
            if after_request_id is not None:
                raise SideQuestionError(410, "Side chat expired. Clear Side chat to start a new native conversation.")
            conversation = self.conversations[key] = _NativeConversation(history=[])
        if conversation.closed:
            raise SideQuestionError(410, "Side chat ended. Clear Side chat to start a new native conversation.")
        if conversation.busy:
            raise SideQuestionError(409, "A side question is already running in this conversation")
        if conversation.last_request_id != after_request_id:
            raise SideQuestionError(409, "Side chat changed; refresh or clear the side conversation")
        conversation.busy = True
        if conversation.timer is not None:
            conversation.timer.cancel()
        try:
            if conversation.handle is None:
                conversation.handle = await self.native_factory(session_id)
            if conversation.closed:
                raise SideQuestionError(410, "Side chat ended")
            result = await conversation.handle.ask(question, history=list(conversation.history))
            if conversation.closed:
                raise SideQuestionError(410, "Side chat ended")
            # Claude /btw replays the last twenty side exchanges natively.
            # Codex keeps its separate ephemeral transcript and ignores this.
            conversation.history = (conversation.history + [{"question": question, "response": result["answer"]}])[-20:]
            conversation.last_request_id = request_id
            return result
        except BaseException:
            await self._close_conversation(conversation)
            raise
        finally:
            conversation.busy = False
            conversation.timer = asyncio.get_running_loop().call_later(
                NATIVE_IDLE_SECONDS, self._expire_conversation, key, conversation)

    async def close_conversation(self, owner, session_id, side_chat_id):
        key = (owner, session_id, side_chat_id)
        conversation = self.conversations.setdefault(key, _NativeConversation(history=[]))
        conversation.closed = True
        for receipt_key, receipt in tuple(self.receipts.items()):
            if receipt_key[:2] == key[:2] and receipt.side_chat_id == side_chat_id:
                await self.cancel(*receipt_key)
        await self._close_conversation(conversation)
        conversation.timer = asyncio.get_running_loop().call_later(
            NATIVE_IDLE_SECONDS, self._expire_conversation, key, conversation)

    def _prune(self):
        now = time.monotonic()
        for key, receipt in tuple(self.receipts.items()):
            if receipt.expires_at <= now and (receipt.task is None or receipt.task.done()):
                self.receipts.pop(key, None)

    def submit(self, owner: str, session_id: str, request_id: str, question: str, *, history: list[dict] | None = None,
               side_chat_id: str | None = None, after_request_id: str | None = None):
        if self.admission_check is not None:
            self.admission_check()
        frozen_history = validate_history([] if history is None else history)
        self._prune()
        key = (owner, session_id, request_id)
        receipt = self.receipts.get(key)
        if receipt is not None:
            if receipt.cancelled:
                raise SideQuestionError(409, "Side question was cancelled; submit with a new request ID")
            if (receipt.question != question or receipt.history != frozen_history
                    or receipt.side_chat_id != side_chat_id or receipt.after_request_id != after_request_id):
                raise SideQuestionError(409, "Request ID already belongs to a different side question")
            return receipt
        if not side_chat_id or frozen_history:
            raise SideQuestionError(409, "Update the app to use native Side chat; copied conversation history is no longer accepted.")
        receipt = _Receipt(question, history=frozen_history, side_chat_id=side_chat_id, after_request_id=after_request_id)
        self.receipts[key] = receipt

        async def run():
            try:
                # A live side answer may be thinking, using tools or waiting
                # for approval. Only explicit cancellation or provider failure
                # ends it; elapsed time does not close its native conversation.
                return await self._native_answer(owner, session_id, request_id, question, side_chat_id, after_request_id)
            finally:
                receipt.expires_at = time.monotonic() + RECEIPT_TTL_SECONDS

        receipt.task = asyncio.create_task(run(), name="side-question")
        # A disconnected request can leave a failed receipt without a waiter.
        receipt.task.add_done_callback(lambda task: None if task.cancelled() else task.exception())
        return receipt

    async def cancel(self, owner: str, session_id: str, request_id: str) -> str:
        self._prune()
        key = (owner, session_id, request_id)
        receipt = self.receipts.get(key)
        status = "not_found" if receipt is None else "cancelled"
        if receipt is None:
            # A close can overtake POST in transit. Keep a short tombstone so
            # the delayed POST cannot start work after cancellation returned.
            receipt = self.receipts[key] = _Receipt(None)
        was_cancelled = receipt.cancelled
        receipt.cancelled = True
        receipt.expires_at = time.monotonic() + RECEIPT_TTL_SECONDS
        if receipt.task is not None and not receipt.task.done():
            if not was_cancelled:
                receipt.task.cancel()
            await asyncio.gather(receipt.task, return_exceptions=True)
        return status

    async def close_session(self, session_id):
        for key in tuple(self.receipts):
            if key[1] == session_id:
                await self.cancel(*key)
        for key, conversation in tuple(self.conversations.items()):
            if key[1] == session_id:
                await self._close_conversation(conversation)
                self.conversations.pop(key, None)
        for chats in self.durable:
            await chats.close_session(session_id)

    def delete_history(self, session_id):
        for chats in self.durable:
            chats.delete_history(session_id)

    async def store_carried_history(self, token, session_id, document):
        # load-bearing: the same owner key the side-question routes derive from the request token.
        owner = hashlib.sha256(token.encode()).hexdigest()
        return await self.synced.store_carried_history(owner, session_id, document)

    def provider_thread_ids(self):
        return self.synced.store.provider_thread_ids() if self.synced is not None else set()

    async def close(self):
        for chats in self.durable:
            await chats.close()
        tasks = [receipt.task for receipt in self.receipts.values()
                 if receipt.task is not None and not receipt.task.done()]
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        self.receipts.clear()
        await asyncio.gather(*(self._close_conversation(item) for item in self.conversations.values()), return_exceptions=True)
        self.conversations.clear()
        await asyncio.gather(*self.cleanup_tasks, return_exceptions=True)


def side_chat_timestamp():
    return datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")


class SideChatStore:
    """Private, atomic side-chat state; never part of the main event log.

    A request receipt is retained after Clear so a delayed/retried submission
    cannot re-run a previously accepted tool-using request. Opening a database
    after process restart marks unfinished answers interrupted, never resends.
    """

    def __init__(self, path):
        self.path = Path(path)
        self.database = None

    def _db(self):
        if self.database is None:
            self.path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
            descriptor = os.open(self.path, os.O_CREAT | os.O_RDWR, 0o600)
            os.close(descriptor)
            database = sqlite3.connect(self.path)
            database.execute("CREATE TABLE IF NOT EXISTS chats (owner TEXT, session TEXT, document TEXT NOT NULL, PRIMARY KEY(owner, session))")
            database.execute("CREATE TABLE IF NOT EXISTS receipts (owner TEXT, session TEXT, request TEXT, side_chat TEXT NOT NULL, question TEXT NOT NULL, PRIMARY KEY(owner, session, request))")
            database.execute("CREATE TABLE IF NOT EXISTS provider_threads (thread TEXT PRIMARY KEY)")
            database.execute("CREATE TABLE IF NOT EXISTS provider_copies (backend TEXT, copy TEXT, cwd TEXT NOT NULL, PRIMARY KEY(backend, copy))")
            with database:
                if database.execute("PRAGMA user_version").fetchone()[0] == 0:
                    # Early development databases stored receipt question
                    # text. Only a digest is needed for duplicate detection.
                    for owner, session, request, question in database.execute("SELECT owner, session, request, question FROM receipts").fetchall():
                        database.execute("UPDATE receipts SET question=? WHERE owner=? AND session=? AND request=?",
                            (hashlib.sha256(question.encode()).hexdigest(), owner, session, request))
                    database.execute("PRAGMA user_version=1")
                for owner, session, raw in database.execute("SELECT owner, session, document FROM chats").fetchall():
                    document = json.loads(raw)
                    thread = ((document.get("_provider_state") or {}).get("codex") or {}).get("thread_id")
                    if isinstance(thread, str) and thread:
                        database.execute("INSERT OR IGNORE INTO provider_threads VALUES(?)", (thread,))
                    changed = False
                    for exchange in document["exchanges"]:
                        if exchange["status"] == "running":
                            exchange.update(status="interrupted", error="side_question_interrupted", updated_at=side_chat_timestamp())
                            document["last_request_id"] = exchange["request_id"]
                            changed = True
                    if changed:
                        document["revision"] += 1
                        database.execute("UPDATE chats SET document=? WHERE owner=? AND session=?",
                                         (json.dumps(document), owner, session))
            self.database = database
        return self.database

    def load(self, owner, session):
        row = self._db().execute("SELECT document FROM chats WHERE owner=? AND session=?", (owner, session)).fetchone()
        if row:
            return json.loads(row[0])
        document = {"session_id": session, "side_chat_id": uuid.uuid4().hex, "revision": 0,
                    "exchanges": [], "last_request_id": None, "_provider_state": None}
        self.save(owner, session, document)
        return document

    def save(self, owner, session, document, *, receipt=None):
        database = self._db()
        with database:
            if receipt is not None:
                database.execute("INSERT INTO receipts VALUES(?,?,?,?,?)",
                                 (owner, session, receipt["request_id"], document["side_chat_id"],
                                  receipt_digest(receipt["question"], receipt.get("file_ids") or ())))
            provider_state = document.get("_provider_state") or {}
            thread_id = (provider_state.get("codex") or {}).get("thread_id")
            if isinstance(thread_id, str) and thread_id:
                database.execute("INSERT OR IGNORE INTO provider_threads VALUES(?)", (thread_id,))
            database.execute("INSERT OR REPLACE INTO chats VALUES(?,?,?)",
                             (owner, session, json.dumps(document, ensure_ascii=False)))

    def receipt(self, owner, session, request_id):
        return self._db().execute("SELECT side_chat, question FROM receipts WHERE owner=? AND session=? AND request=?",
                                  (owner, session, request_id)).fetchone()

    def close(self):
        if self.database is not None:
            self.database.close()
            self.database = None

    def delete_session(self, session):
        if self.database is None and not self.path.exists():
            return
        database = self._db()
        with database:
            database.execute("DELETE FROM chats WHERE session=?", (session,))
            database.execute("DELETE FROM receipts WHERE session=?", (session,))

    # A carrier that runs a side message in a copy of the chat's provider session records the copy under its
    # backend before it makes it, and forgets it once it has removed it. While recorded, the copy is not an
    # Import Chat candidate (provider_thread_ids), and after a server that ended during the run, the next
    # one finds here what to remove. `cwd` is the chat's directory, which a CLI needs to find a session.

    def record_copy(self, backend, copy_id, cwd):
        database = self._db()
        with database:
            database.execute("INSERT INTO provider_copies VALUES(?,?,?)", (backend, copy_id, cwd))

    def forget_copy(self, backend, copy_id):
        database = self._db()
        with database:
            database.execute("DELETE FROM provider_copies WHERE backend=? AND copy=?", (backend, copy_id))

    def recorded_copies(self, backend):
        if self.database is None and not self.path.exists():
            return []
        return self._db().execute("SELECT copy, cwd FROM provider_copies WHERE backend=?", (backend,)).fetchall()

    def provider_thread_ids(self):
        # Local history discovery runs in a worker thread. Use a separate
        # read-only connection instead of sharing the event-loop writer. The
        # opaque registry survives Clear/deletion so old side forks never
        # reappear as importable main chats.
        if not self.path.exists():
            return set()
        with closing(sqlite3.connect(self.path.resolve().as_uri() + "?mode=ro", uri=True)) as database:
            tables = {row[0] for row in database.execute("SELECT name FROM sqlite_master WHERE type='table'")}
            if "provider_threads" in tables:
                # A database last written by a server without provider_copies has no such table yet.
                copies = database.execute("SELECT copy FROM provider_copies") if "provider_copies" in tables else ()
                return {row[0] for row in (*database.execute("SELECT thread FROM provider_threads"), *copies)}
            if "chats" in tables:
                threads = set()
                for (raw,) in database.execute("SELECT document FROM chats"):
                    state = json.loads(raw).get("_provider_state") or {}
                    thread = (state.get("codex") or {}).get("thread_id")
                    if isinstance(thread, str) and thread:
                        threads.add(thread)
                return threads
            return set()


class SyncedSideChats:
    """Own detached requests and persisted native provider continuations.

    The single server event loop serializes admission and state changes. The
    SQLite commit precedes task creation, so accepted requests remain visible
    after an app disconnect or an unexpected process exit.
    """

    def __init__(self, path, *, native_factory, notify=None, admission_check=None,
                 native_rewind=None, validate_files=None, resolve_files=None,
                 idle_seconds=NATIVE_IDLE_SECONDS):
        self.store = SideChatStore(path)
        self.native_factory = native_factory
        self.notify = notify
        self.admission_check = admission_check
        self.native_rewind = native_rewind
        self.validate_files = validate_files
        self.resolve_files = resolve_files
        self.idle_seconds = idle_seconds
        self.locks = {}
        self.tasks = {}
        self.handles = {}
        self.timers = {}
        self.cleanup_tasks = set()
        self.pending_writes = {}
        self.stopping = False

    def _lock(self, key):
        return self.locks.setdefault(key, asyncio.Lock())

    def _load(self, key):
        pending = self.pending_writes.get(key)
        if pending is not None:
            # A disk failure after an answer must not strand a permanently
            # running receipt. The next client read retries only this write,
            # never the provider request or its tools.
            self.store.save(*key, pending)
            self.pending_writes.pop(key, None)
        return self.store.load(*key)

    def public(self, document):
        result = deepcopy({key: value for key, value in document.items() if not key.startswith("_")})
        session_id = result.get("session_id")
        public_exchanges = []
        for exchange in result.get("exchanges", []):
            item = {key: value for key, value in exchange.items() if not key.startswith("_")}
            file_ids = item.get("file_ids")
            if file_ids and self.resolve_files is not None and isinstance(session_id, str):
                files = self.resolve_files(session_id, file_ids)
                if files:
                    item["files"] = files
            public_exchanges.append(item)
        result["exchanges"] = public_exchanges
        return result

    async def _changed(self, document):
        if self.notify is not None:
            # Notification is invalidation only. Loss of a socket never rolls
            # back accepted work; reconnect always reads authoritative state.
            with suppress(Exception):
                await self.notify(document["session_id"], {
                    "type": "side_chat_updated", "session_id": document["session_id"],
                    "revision": document["revision"],
                })

    async def snapshot(self, owner, session):
        async with self._lock((owner, session)):
            return self.public(self._load((owner, session)))

    def _clean_file_ids(self, session, file_ids):
        if not file_ids:
            return []
        if not isinstance(file_ids, list) or len(file_ids) > MAX_ATTACHMENT_FILES:
            raise SideQuestionError(400, f"At most {MAX_ATTACHMENT_FILES} files may be attached")
        cleaned = []
        seen = set()
        for value in file_ids:
            if not isinstance(value, str) or not IDENTIFIER.fullmatch(value):
                raise SideQuestionError(400, "Invalid attachment file ID")
            if value not in seen:
                seen.add(value)
                cleaned.append(value)
        if self.validate_files is not None:
            return list(self.validate_files(session, cleaned))
        return cleaned

    def _history_question_text(self, session, item):
        text = str(item.get("question") or "").strip()
        file_ids = item.get("file_ids") or []
        if not file_ids:
            return text
        names = []
        if self.resolve_files is not None:
            names = [str(f.get("filename") or f.get("id") or "") for f in self.resolve_files(session, file_ids) if isinstance(f, dict)]
            names = [name for name in names if name]
        summary = f"[Attached files: {', '.join(names)}]" if names else "[Attached files]"
        return f"{text}\n\n{summary}" if text else summary

    async def submit(self, owner, session, request_id, question, side_chat_id, after_request_id=None, file_ids=None, *, runtime=None):
        key = (owner, session)
        async with self._lock(key):
            if self.stopping:
                raise SideQuestionError(503, "Server is shutting down")
            if self.admission_check is not None:
                self.admission_check()
            clean_file_ids = self._clean_file_ids(session, file_ids)
            normalized_question = question.strip() if isinstance(question, str) else ""
            if not normalized_question and not clean_file_ids:
                raise SideQuestionError(400, "Question must contain 1 to 8000 characters or attach files")
            if len(question) > MAX_QUESTION_CHARS:
                raise SideQuestionError(400, "Question must contain 1 to 8000 characters")
            stored_question = question if normalized_question else ""
            document = self._load(key)
            previous = self.store.receipt(*key, request_id)
            if previous is not None:
                if previous != (side_chat_id, receipt_digest(stored_question, clean_file_ids)) or document["side_chat_id"] != side_chat_id:
                    raise SideQuestionError(409, "Request ID belongs to a different or cleared side chat")
                return self.public(document)
            if document["side_chat_id"] != side_chat_id:
                raise SideQuestionError(409, "Side chat was cleared; refresh before sending")
            if any(item["status"] == "running" for item in document["exchanges"]):
                raise SideQuestionError(409, "A side question is already running in this conversation")
            active = self.tasks.get(key)
            if active is not None and not active.done():
                raise SideQuestionError(409, "The previous side question is stopping; retry after it stops")
            if document["last_request_id"] != after_request_id:
                raise SideQuestionError(409, "Side chat changed; refresh before sending")
            exchange = {"request_id": request_id, "question": stored_question, "status": "running",
                        "created_at": side_chat_timestamp(), "updated_at": side_chat_timestamp()}
            if clean_file_ids:
                exchange["file_ids"] = clean_file_ids
            document["exchanges"].append(exchange)
            document["revision"] += 1
            self.store.save(*key, document, receipt=exchange)
            timer = self.timers.pop(key, None)
            if timer is not None:
                timer.cancel()
            task = asyncio.create_task(self._answer(key, side_chat_id, request_id, stored_question, clean_file_ids, runtime),
                                       name="synced-side-question")
            self.tasks[key] = task
            def done(completed):
                if self.tasks.get(key) is completed:
                    self.tasks.pop(key, None)
                if not completed.cancelled():
                    completed.exception()
            task.add_done_callback(done)
            snapshot = self.public(document)
        await self._changed(document)
        return snapshot

    async def _provider_state(self, key, side_chat_id, value):
        async with self._lock(key):
            document = self._load(key)
            if document["side_chat_id"] != side_chat_id:
                raise SideQuestionError(409, "Side chat was cleared")
            document["_provider_state"] = value
            self.store.save(*key, document)

    async def _close_handle(self, handle):
        cleanup = asyncio.create_task(handle.close(), name="synced-side-chat-close")
        self.cleanup_tasks.add(cleanup)
        cancelled = False
        try:
            # Stop, Clear and shutdown can race. Once a native process
            # is ours, repeated cancellation must still join its close.
            while not cleanup.done():
                try:
                    await asyncio.shield(cleanup)
                except asyncio.CancelledError:
                    cancelled = True
                    continue
            cleanup.result()
        finally:
            self.cleanup_tasks.discard(cleanup)
        if cancelled:
            raise asyncio.CancelledError

    async def _answer(self, key, side_chat_id, request_id, question, file_ids=(), runtime=None):
        handle = None
        failed = False
        try:
            document = self._load(key)
            if document["side_chat_id"] != side_chat_id:
                return
            handle = self.handles.get(key)
            if handle is not None and callable(getattr(handle, "needs_rebind", None)) and handle.needs_rebind():
                if self.handles.get(key) is handle:
                    self.handles.pop(key, None)
                stale_handle, handle = handle, None
                await self._close_handle(stale_handle)
                document = self._load(key)
                if document["side_chat_id"] != side_chat_id:
                    return
            if handle is None:
                handle = await self.native_factory(key[1], persisted_state=document.get("_provider_state"),
                    persist_state=lambda value: self._provider_state(key, side_chat_id, value), durable=True)
                self.handles[key] = handle
            history = [{"question": self._history_question_text(key[1], item), "response": item["answer"]}
                       for item in document["exchanges"] if item["status"] == "completed"][-20:]
            ask_kwargs = {"history": history,
                          "on_step": lambda step: self._step(key, side_chat_id, request_id, step)}
            if file_ids:
                ask_kwargs["file_ids"] = tuple(file_ids)
            if runtime:
                ask_kwargs["runtime"] = runtime
            result = await handle.ask(question, **ask_kwargs)
            await self._finish(key, side_chat_id, request_id, "completed", **result)
        except asyncio.CancelledError:
            failed = True
            await self._finish(key, side_chat_id, request_id,
                               "interrupted" if self.stopping else "cancelled",
                               **({"error": "side_question_interrupted"} if self.stopping else {}))
            raise
        except Exception as exc:
            failed = True
            await self._finish(key, side_chat_id, request_id, "failed",
                               error=f"side_question_http_{exc.status_code}" if isinstance(exc, SideQuestionError) else "side_question_failed")
        finally:
            try:
                if failed and handle is not None:
                    if self.handles.get(key) is handle:
                        self.handles.pop(key, None)
                    await self._close_handle(handle)
            finally:
                if self.tasks.get(key) is asyncio.current_task():
                    self.tasks.pop(key, None)
                    if not self.stopping:
                        self.timers[key] = asyncio.get_running_loop().call_later(self.idle_seconds, self._expire, key)

    async def _step(self, key, side_chat_id, request_id, step):
        async with self._lock(key):
            # A step is progress only: a failed write drops it and never delays the answer or its write.
            try:
                document = self._load(key)
                exchange = next((item for item in document["exchanges"] if item["request_id"] == request_id), None)
                if document["side_chat_id"] != side_chat_id or exchange is None or exchange["status"] != "running":
                    return
                steps = exchange.setdefault("steps", [])
                index = next((position for position, item in enumerate(steps) if item["id"] == step["id"]), None)
                if index is None:
                    steps.append(step)
                    del steps[:-MAX_SIDE_STEPS]
                else:
                    steps[index] = step
                document["revision"] += 1
                self.store.save(*key, document)
            except (OSError, sqlite3.Error):
                return
        await self._changed(document)

    async def _finish(self, key, side_chat_id, request_id, status, **result):
        async with self._lock(key):
            document = self._load(key)
            if document["side_chat_id"] != side_chat_id:
                return
            exchange = next((item for item in document["exchanges"] if item["request_id"] == request_id), None)
            if exchange is None or exchange["status"] != "running":
                return
            exchange.update(status=status, updated_at=side_chat_timestamp(), **result)
            document["last_request_id"] = request_id
            document["revision"] += 1
            try:
                self.store.save(*key, document)
            except (OSError, sqlite3.Error):
                self.pending_writes[key] = document
        await self._changed(document)

    def _expire(self, key):
        self.timers.pop(key, None)
        if key in self.tasks:
            return
        handle = self.handles.pop(key, None)
        if handle is not None:
            task = asyncio.create_task(handle.close(), name="synced-side-chat-idle-close")
            self.cleanup_tasks.add(task)
            task.add_done_callback(lambda done: (self.cleanup_tasks.discard(done), None if done.cancelled() else done.exception()))

    async def cancel(self, owner, session, request_id):
        key = (owner, session)
        async with self._lock(key):
            document = self._load(key)
            exchange = next((item for item in document["exchanges"] if item["request_id"] == request_id), None)
            if exchange is None:
                # Stop can overtake submission in transit. Preserve an opaque
                # receipt so the late POST cannot start provider/tool work.
                if self.store.receipt(*key, request_id) is None:
                    self.store.save(*key, document, receipt={"request_id": request_id, "question": ""})
                return self.public(document)
            if exchange["status"] != "running":
                return self.public(document)
            exchange.update(status="cancelled", updated_at=side_chat_timestamp())
            document["last_request_id"] = request_id
            document["revision"] += 1
            try:
                self.store.save(*key, document)
            except (OSError, sqlite3.Error):
                self.pending_writes[key] = document
            task = self.tasks.get(key)
            if task is not None:
                task.cancel()
        if task is not None:
            await asyncio.shield(asyncio.gather(task, return_exceptions=True))
        await self._changed(document)
        return await self.snapshot(*key)

    async def rewind(self, owner, session, side_chat_id, to_request_id, *, expected_revision=None):
        """Truncate the side chat to the exchanges before ``to_request_id`` and rewind provider state.

        Provider rewind runs before mutating SQLite so a provider failure leaves the stored
        conversation completely unchanged.
        """
        key = (owner, session)
        async with self._lock(key):
            if self.stopping:
                raise SideQuestionError(503, "Server is shutting down")
            if self.admission_check is not None:
                self.admission_check()
            document = self._load(key)
            if document["side_chat_id"] != side_chat_id:
                raise SideQuestionError(409, "Side chat was cleared; refresh before rewinding")
            if expected_revision is not None and document["revision"] != expected_revision:
                raise SideQuestionError(409, "Side chat changed; refresh before rewinding")
            if any(item["status"] == "running" for item in document["exchanges"]):
                raise SideQuestionError(409, "Wait for the current side question to finish before rewinding")
            active = self.tasks.get(key)
            if active is not None and not active.done():
                raise SideQuestionError(409, "The previous side question is stopping; retry after it stops")
            target_index = next(
                (index for index, item in enumerate(document["exchanges"]) if item["request_id"] == to_request_id),
                None,
            )
            if target_index is None:
                raise SideQuestionError(409, "That side message is no longer in this conversation")
            surviving = document["exchanges"][:target_index]
            surviving_completed = [item for item in surviving if item["status"] == "completed"]

            timer = self.timers.pop(key, None)
            if timer is not None:
                timer.cancel()
            handle = self.handles.pop(key, None)
            if handle is not None:
                await handle.close()

            current_state = document.get("_provider_state")
            if current_state is None or not surviving_completed:
                next_state = None
            elif self.native_rewind is not None:
                next_state = await self.native_rewind(
                    session,
                    persisted_state=deepcopy(current_state),
                    surviving_completed=deepcopy(surviving_completed),
                )
            else:
                next_state = current_state

            document["exchanges"] = surviving
            document["last_request_id"] = surviving[-1]["request_id"] if surviving else None
            document["_provider_state"] = next_state
            document["revision"] += 1
            self.store.save(*key, document)
            snapshot = self.public(document)
        await self._changed(document)
        return snapshot

    async def clear(self, owner, session, side_chat_id):
        key = (owner, session)
        async with self._lock(key):
            document = self._load(key)
            if document["side_chat_id"] != side_chat_id:
                # A repeated Clear is harmless. A stale device cannot clear a
                # new conversation it has not seen.
                return self.public(document)
            document.update(side_chat_id=uuid.uuid4().hex, exchanges=[], last_request_id=None, _provider_state=None)
            document["revision"] += 1
            try:
                self.store.save(*key, document)
            except (OSError, sqlite3.Error):
                self.pending_writes[key] = document
            task = self.tasks.get(key)
            if task is not None:
                task.cancel()
            handle = self.handles.pop(key, None)
        if task is not None:
            await asyncio.shield(asyncio.gather(task, return_exceptions=True))
        if handle is not None:
            await handle.close()
        await self._changed(document)
        return await self.snapshot(*key)

    async def close(self):
        self.stopping = True
        for timer in self.timers.values():
            timer.cancel()
        self.timers.clear()
        tasks = list(self.tasks.values())
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        handles, self.handles = list(self.handles.values()), {}
        await asyncio.gather(*(handle.close() for handle in handles), return_exceptions=True)
        await asyncio.gather(*self.cleanup_tasks, return_exceptions=True)
        for key in tuple(self.pending_writes):
            with suppress(OSError, sqlite3.Error):
                self._load(key)
        self.store.close()
        # Managed-update retirement can be cancelled before process restart.
        self.stopping = False

    async def close_session(self, session):
        tasks = [task for key, task in self.tasks.items() if key[1] == session]
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        for key, timer in tuple(self.timers.items()):
            if key[1] == session:
                timer.cancel()
                self.timers.pop(key, None)
        handles = [self.handles.pop(key) for key in tuple(self.handles) if key[1] == session]
        await asyncio.gather(*(handle.close() for handle in handles))

    def delete_history(self, session):
        self.store.delete_session(session)
        for key in tuple(self.pending_writes):
            if key[1] == session:
                self.pending_writes.pop(key, None)

    async def store_carried_history(self, owner, session, document):
        """Store a side chat carried over from the earlier chat on a sibling install.

        Its native continuation stays with that install, so the next question
        starts a new one from the exchanges; an answer still running there is
        interrupted here. A side chat with exchanges is never replaced.
        """
        key = (owner, session)
        async with self._lock(key):
            if self._load(key)["exchanges"]:
                return False
            document = {**document, "session_id": session, "_provider_state": None}
            for exchange in document["exchanges"]:
                if exchange["status"] == "running":
                    exchange.update(status="interrupted", error="side_question_interrupted", updated_at=side_chat_timestamp())
            self.store.save(*key, document)
        # A client that opened the empty side chat holds its old side_chat_id.
        await self._changed(document)
        return True


def create_side_question_router(*, authorize, session_exists, runtime: SideQuestions):
    router = APIRouter()

    def guard(request, session_id, request_id=None):
        authorize(request)
        if not IDENTIFIER.fullmatch(session_id) or not session_exists(session_id):
            raise HTTPException(404, "Chat not found")
        if request_id is not None and not IDENTIFIER.fullmatch(request_id):
            raise HTTPException(400, "Invalid side question request ID")
        secret = request.headers.get("x-agentsdock-token") or request.headers.get("x-zenithdock-token") or ""
        return hashlib.sha256(secret.encode()).hexdigest()

    @router.post("/api/sessions/{session_id}/side-questions")
    async def post(session_id: str, request: Request):
        owner = guard(request, session_id)
        async def read_body():
            data = bytearray()
            async for chunk in request.stream():
                if len(data) + len(chunk) > MAX_REQUEST_BYTES:
                    raise HTTPException(413, "Side question request is too large")
                data.extend(chunk)
            return json.loads(data)
        try:
            value = await asyncio.wait_for(read_body(), 10)
        except (ValueError, UnicodeError, RecursionError):
            raise HTTPException(400, "Invalid side question request") from None
        except asyncio.TimeoutError:
            raise HTTPException(408, "Side question request was not received") from None
        if (not isinstance(value, dict) or not {"request_id", "question"} <= set(value)
                or set(value) - {"request_id", "question", "history", "side_chat_id", "after_request_id"}):
            raise HTTPException(400, "Invalid side question fields")
        for field in ("side_chat_id", "after_request_id"):
            if field in value and (not isinstance(value[field], str) or not IDENTIFIER.fullmatch(value[field])):
                raise HTTPException(400, "Invalid side conversation ID")
        if "after_request_id" in value and "side_chat_id" not in value:
            raise HTTPException(400, "Side conversation ID is required")
        request_id, question = value["request_id"], value["question"]
        if not isinstance(request_id, str) or not IDENTIFIER.fullmatch(request_id):
            raise HTTPException(400, "Invalid side question request ID")
        if not isinstance(question, str) or not question.strip() or len(question) > MAX_QUESTION_CHARS:
            raise HTTPException(400, "Question must contain 1 to 8000 characters")
        try:
            question.encode("utf-8")
        except UnicodeEncodeError:
            raise HTTPException(400, "Question must contain valid Unicode text") from None
        try:
            history = history_messages(validate_history(value.get("history", [])))
        except SideQuestionError as exc:
            raise HTTPException(exc.status_code, str(exc)) from None

        async def disconnected():
            while True:
                if (await request.receive()).get("type") == "http.disconnect":
                    return

        watcher = None
        receipt = None
        try:
            receipt = runtime.submit(owner, session_id, request_id, question, history=history,
                                     side_chat_id=value.get("side_chat_id"), after_request_id=value.get("after_request_id"))
            receipt.waiters += 1
            watcher = asyncio.create_task(disconnected())
            done, _ = await asyncio.wait({receipt.task, watcher}, return_when=asyncio.FIRST_COMPLETED)
            if watcher in done:
                raise HTTPException(499, "Side question request disconnected")
            if receipt.cancelled or receipt.task.cancelled():
                raise SideQuestionError(409, "Side question was cancelled")
            result = receipt.task.result()
            return JSONResponse({"request_id": request_id, "session_id": session_id, **result},
                                headers={"Cache-Control": "no-store"})
        except SideQuestionError as exc:
            raise HTTPException(exc.status_code, str(exc)) from None
        finally:
            if watcher is not None:
                watcher.cancel()
                await asyncio.gather(watcher, return_exceptions=True)
            if receipt is not None:
                receipt.waiters -= 1
                if receipt.waiters == 0 and receipt.task is not None and not receipt.task.done():
                    await runtime.cancel(owner, session_id, request_id)

    @router.delete("/api/sessions/{session_id}/side-questions/{request_id}")
    async def delete(session_id: str, request_id: str, request: Request):
        owner = guard(request, session_id, request_id)
        status = await runtime.cancel(owner, session_id, request_id)
        return JSONResponse({"request_id": request_id, "status": status},
                            headers={"Cache-Control": "no-store"})

    @router.delete("/api/sessions/{session_id}/side-chats/{side_chat_id}")
    async def close_side_chat(session_id: str, side_chat_id: str, request: Request):
        owner = guard(request, session_id, side_chat_id)
        await runtime.close_conversation(owner, session_id, side_chat_id)
        return JSONResponse({"side_chat_id": side_chat_id, "status": "closed"}, headers={"Cache-Control": "no-store"})

    def synced_runtime():
        if runtime.synced is None:
            raise HTTPException(503, "Side chat storage is unavailable")
        return runtime.synced

    async def synced_response(operation, *, status_code=200):
        try:
            return JSONResponse(await operation, status_code=status_code, headers={"Cache-Control": "no-store"})
        except SideQuestionError as exc:
            raise HTTPException(exc.status_code, str(exc)) from None
        except (OSError, sqlite3.Error):
            raise HTTPException(503, "Side chat could not be saved; check server storage and retry") from None

    @router.get("/api/sessions/{session_id}/side-chat")
    async def get_synced(session_id: str, request: Request):
        owner = guard(request, session_id)
        return await synced_response(synced_runtime().snapshot(owner, session_id))

    @router.post("/api/sessions/{session_id}/side-chat")
    async def post_synced(session_id: str, request: Request):
        owner = guard(request, session_id)
        async def body():
            data = bytearray()
            async for chunk in request.stream():
                if len(data) + len(chunk) > MAX_REQUEST_BYTES:
                    raise HTTPException(413, "Side question request is too large")
                data.extend(chunk)
            return json.loads(data)
        try:
            value = await asyncio.wait_for(body(), 10)
        except (ValueError, UnicodeError, RecursionError):
            raise HTTPException(400, "Invalid side question request") from None
        except asyncio.TimeoutError:
            raise HTTPException(408, "Side question request was not received") from None
        if (not isinstance(value, dict) or not {"request_id", "question", "side_chat_id"} <= set(value)
                or set(value) - {"request_id", "question", "side_chat_id", "after_request_id", "file_ids"}):
            raise HTTPException(400, "Invalid side question fields")
        for field in ("request_id", "side_chat_id", "after_request_id"):
            if field == "after_request_id" and value.get(field) is None:
                continue
            if not isinstance(value.get(field), str) or not IDENTIFIER.fullmatch(value[field]):
                raise HTTPException(400, "Invalid side conversation ID")
        raw_file_ids = value.get("file_ids")
        file_ids = None
        if raw_file_ids is not None:
            if (not isinstance(raw_file_ids, list) or len(raw_file_ids) > MAX_ATTACHMENT_FILES
                    or not all(isinstance(fid, str) and IDENTIFIER.fullmatch(fid) for fid in raw_file_ids)):
                raise HTTPException(400, "Invalid attachment file IDs")
            file_ids = raw_file_ids
        question = value["question"]
        if not isinstance(question, str) or len(question) > MAX_QUESTION_CHARS:
            raise HTTPException(400, "Question must contain 1 to 8000 characters")
        if not question.strip() and not file_ids:
            raise HTTPException(400, "Question must contain 1 to 8000 characters")
        try:
            question.encode("utf-8")
        except UnicodeEncodeError:
            raise HTTPException(400, "Question must contain valid Unicode text") from None
        return await synced_response(synced_runtime().submit(owner, session_id, value["request_id"], question,
            value["side_chat_id"], value.get("after_request_id"), file_ids=file_ids), status_code=202)

    @router.post("/api/sessions/{session_id}/side-chat/rewind")
    async def rewind_synced(session_id: str, request: Request):
        owner = guard(request, session_id)
        async def body():
            data = bytearray()
            async for chunk in request.stream():
                if len(data) + len(chunk) > MAX_REQUEST_BYTES:
                    raise HTTPException(413, "Side rewind request is too large")
                data.extend(chunk)
            return json.loads(data)
        try:
            value = await asyncio.wait_for(body(), 10)
        except (ValueError, UnicodeError, RecursionError):
            raise HTTPException(400, "Invalid side rewind request") from None
        except asyncio.TimeoutError:
            raise HTTPException(408, "Side rewind request was not received") from None
        if (not isinstance(value, dict) or not {"side_chat_id", "to_request_id"} <= set(value)
                or set(value) - {"side_chat_id", "to_request_id", "expected_revision"}):
            raise HTTPException(400, "Invalid side rewind fields")
        for field in ("side_chat_id", "to_request_id"):
            if not isinstance(value.get(field), str) or not IDENTIFIER.fullmatch(value[field]):
                raise HTTPException(400, "Invalid side rewind ID")
        expected_revision = value.get("expected_revision")
        if expected_revision is not None and (isinstance(expected_revision, bool) or not isinstance(expected_revision, int) or expected_revision < 0):
            raise HTTPException(400, "Invalid side rewind revision")
        return await synced_response(synced_runtime().rewind(
            owner, session_id, value["side_chat_id"], value["to_request_id"], expected_revision=expected_revision,
        ))

    @router.delete("/api/sessions/{session_id}/side-chat/requests/{request_id}")
    async def cancel_synced(session_id: str, request_id: str, request: Request):
        owner = guard(request, session_id, request_id)
        return await synced_response(synced_runtime().cancel(owner, session_id, request_id))

    @router.delete("/api/sessions/{session_id}/side-chat/{side_chat_id}")
    async def clear_synced(session_id: str, side_chat_id: str, request: Request):
        owner = guard(request, session_id, side_chat_id)
        return await synced_response(synced_runtime().clear(owner, session_id, side_chat_id))

    return router
