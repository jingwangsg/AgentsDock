"""Server read paths and search-index build over old imported copies of a Claude chat's own content.

One parent chat: a batch holding only a mailbox wake prompt (hidden with its two markers), and a batch
holding a reply the chat showed (hidden) beside a reply it never showed (kept).
"""
import hashlib
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest
from unittest.mock import AsyncMock, patch

import agent_server
from claude_history_repair import ClaudeMetadataRepairCache

PARENT, PROVIDER = "parent-chat", "12345678-1234-4234-8234-123456789abc"
PLAIN_CHAT = "plain-chat"
SHOWN, UNSEEN = "A reply the chat showed.", "A reply never shown."


def _search_db() -> sqlite3.Connection:
    connection = sqlite3.connect(":memory:")
    connection.executescript("""
        CREATE VIRTUAL TABLE history_search USING fts5(
            text, session_id UNINDEXED, event_id UNINDEXED,
            seq UNINDEXED, ts UNINDEXED, role UNINDEXED,
            tokenize='unicode61 remove_diacritics 2'
        );
        CREATE TABLE history_search_state (
            session_id TEXT PRIMARY KEY, inode INTEGER NOT NULL,
            offset INTEGER NOT NULL, mtime_ns INTEGER NOT NULL
        );
        CREATE TABLE history_search_sessions (
            session_id TEXT PRIMARY KEY, active INTEGER NOT NULL
        );
    """)
    return connection


class ImportedOwnContentReadPathTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name) / "projects"
        self.events = Path(temporary.name) / "events.jsonl"
        self.plain_events = Path(temporary.name) / "plain.jsonl"
        transcript = root / "-tmp-project" / f"{PROVIDER}.jsonl"
        transcript.parent.mkdir(parents=True)
        wake = agent_server.CHAT_MAILBOX_WAKE_PROMPT
        records = [{"type": kind, "uuid": f"{letter * 8}-1234-4234-8234-123456789abc", "sessionId": PROVIDER,
                    "timestamp": f"2026-11-29T12:0{index}:00.100Z",
                    "message": {"role": kind, "content": text if kind == "user" else [{"type": "text", "text": text}]}}
                   for index, (kind, letter, text) in enumerate((
                       ("user", "a", wake), ("assistant", "b", SHOWN), ("assistant", "c", UNSEEN)))]
        lines = [json.dumps(record).encode() + b"\n" for record in records]
        transcript.write_bytes(b"".join(lines))
        info = transcript.stat()
        common = {"session_id": PARENT, "backend": "claude"}

        def marker(seq, run, start, end):
            raw = b"".join(lines)
            return {**common, "seq": seq, "run_id": run, "type": "history_imported", "provider_session_id": PROVIDER,
                    "source_path": str(transcript), "_history_sync_checkpoint": {
                        "version": 1, "previous_present": bool(start), "previous_source_offset": start,
                        "previous_source_digest": hashlib.sha256(raw[:start]).hexdigest() if start else "",
                        "cursor": {"version": 1, "backend": "claude", "provider_session_id": PROVIDER,
                                   "source_path": str(transcript), "source_dev": info.st_dev,
                                   "source_ino": info.st_ino, "source_offset": end,
                                   "source_digest": hashlib.sha256(raw[:end]).hexdigest()}}}

        def imported(seq, run, kind, text, record):
            return {**common, "seq": seq, "run_id": run, "type": kind, "imported": True,
                    "prompt" if kind == "turn_started" else "text": text, "ts": record["timestamp"],
                    "provider_origin": {"provider": "claude", "event_id": record["uuid"], "session_id": PROVIDER,
                                        "timestamp": record["timestamp"]}}

        one, two = len(lines[0]), sum(map(len, lines))
        rows = [
            {**common, "seq": 1, "run_id": "run-wake", "type": "turn_started", "prompt": "",
             "purpose": "chat_mailbox_wake", "provider_generated": True,
             "mailbox_wake_id": "mailwake_" + "a" * 32, "mailbox_wake_through_seq": 1,
             "provider_input_sha256": hashlib.sha256(wake.encode()).hexdigest(), "ts": "2026-11-29T12:00:00Z"},
            {**common, "seq": 2, "run_id": "run-wake", "type": "reasoning_summary", "phase": "commentary",
             "text": SHOWN, "provider_message_id": records[1]["uuid"], "ts": "2026-11-29T12:01:00Z"},
            {**common, "seq": 3, "run_id": "run-wake", "type": "provider_session",
             "provider_session_id": PROVIDER, "ts": "2026-11-29T12:01:01Z"},
            {**common, "seq": 4, "run_id": "run-wake", "type": "turn_finished", "exit_code": 0,
             "ts": "2026-11-29T12:01:05Z"},
            marker(5, "import_one", 0, one), imported(6, "import_one", "turn_started", wake, records[0]),
            {**common, "seq": 7, "run_id": "import_one", "type": "turn_finished", "imported": True, "result_text": "",
             "message": "Imported history replay finished."},
            marker(8, "import_two", one, two), imported(9, "import_two", "assistant_text", SHOWN, records[1]),
            imported(10, "import_two", "assistant_text", UNSEEN, records[2]),
            {**common, "seq": 11, "run_id": "import_two", "type": "turn_finished", "imported": True, "result_text": "",
             "message": "Imported history replay finished."},
        ]
        self.events.write_text("".join(json.dumps(row, separators=(",", ":")) + "\n" for row in rows))
        self.plain_events.write_text(json.dumps({
            "session_id": PLAIN_CHAT, "backend": "claude", "seq": 1, "run_id": "run-plain",
            "type": "turn_started", "prompt": "Plain question", "ts": "2026-11-29T12:10:00Z",
        }, separators=(",", ":")) + "\n")
        self.rows = {row["seq"]: row for row in rows}
        self.repair_dirty = set()
        self.search_dirty = set()

        def session_events_path(session_id: str) -> Path:
            return self.plain_events if session_id == PLAIN_CHAT else self.events

        # A fresh cache: nothing is proven until a read or index-build path prepares it, as after a restart.
        for patcher in (patch.dict(agent_server.STORE.sessions, {
                            PARENT: {"id": PARENT, "backend": "claude", "claude_session_id": PROVIDER, "title": "Parent"},
                            PLAIN_CHAT: {"id": PLAIN_CHAT, "backend": "claude", "claude_session_id": "other-prov", "title": "Plain"},
                        }),
                        patch.object(agent_server, "events_path", side_effect=session_events_path),
                        patch.object(agent_server, "CLAUDE_PROJECTS_ROOT", root),
                        patch.object(agent_server, "CLAUDE_METADATA_REPAIR_CACHE", ClaudeMetadataRepairCache()),
                        patch.object(agent_server, "HISTORY_SEARCH_REPAIR_DIRTY", self.repair_dirty),
                        patch.object(agent_server, "HISTORY_SEARCH_DIRTY", self.search_dirty)):
            patcher.start()
            self.addCleanup(patcher.stop)

    async def test_fork_copy_proves_the_parent_before_copying_its_hidden_rows(self):
        # The child's copy carries no import checkpoint, so nothing could hide these rows there later.
        with patch.object(agent_server, "append_imported_events", new_callable=AsyncMock,
                          side_effect=lambda _session_id, imported: len(imported)) as append_imported:
            await agent_server.copy_fork_history(PARENT, "child-chat")
        copied = {payload["original_seq"]: payload for _kind, payload in append_imported.await_args.args[1]}
        self.assertEqual((copied[6]["prompt"], copied[6].get("provider_history_repair")), ("", "source_proven_import"))
        self.assertEqual((copied[9]["text"], copied[9].get("metadata_only")), ("", True))
        self.assertEqual((copied[10]["text"], copied[10].get("metadata_only")), (UNSEEN, None))
        # A cloned metadata-only batch terminal in the child fork must never become a search hit.
        self.assertTrue(copied[7].get("metadata_only"))
        self.assertIsNone(agent_server.history_search_event_record(
            {"type": "turn_finished", "session_id": "child-chat", **copied[7]},
            expected_session_id="child-chat",
        ))

    def test_search_and_client_egress_leave_out_hidden_rows(self):
        agent_server.prepare_claude_history_metadata_repair(PARENT)
        indexed = {seq for seq, row in self.rows.items()
                   if agent_server.history_search_event_record(row, expected_session_id=PARENT)}
        # Native rows, the reply never shown and the terminal of the batch that keeps it remain findable.
        self.assertEqual(indexed, {2, 10, 11})
        safe = {seq: agent_server.client_safe_event(row) for seq, row in self.rows.items()}
        self.assertEqual(safe[6]["prompt"], "")
        self.assertNotIn("_agentsdock_imported_prompt_hidden", safe[6])
        self.assertEqual((safe[9]["text"], safe[9]["metadata_only"]), ("", True))
        self.assertTrue(safe[5]["metadata_only"] and safe[7]["metadata_only"])
        for seq in (8, 10, 11):
            self.assertNotIn("metadata_only", safe[seq])

    def test_cold_search_index_build_prepares_claude_proof_and_omits_hidden_rows(self):
        connection = _search_db()
        self.addCleanup(connection.close)
        prepared_sessions = []
        real_prepare = agent_server.prepare_claude_history_metadata_repair

        def spy_prepare(session_id: str, *args, **kwargs):
            prepared_sessions.append(session_id)
            return real_prepare(session_id, *args, **kwargs)

        with patch.object(agent_server, "prepare_claude_history_metadata_repair", side_effect=spy_prepare):
            sessions_count, events_count = agent_server.sync_history_search_index(
                connection, {PARENT, PLAIN_CHAT}, {PARENT, PLAIN_CHAT},
            )
        self.assertEqual(sessions_count, 2)
        self.assertEqual(events_count, 4)
        # Only the chat with imported rows prepares its Claude proof; plain chats are untouched.
        self.assertEqual(prepared_sessions, [PARENT])
        self.assertNotIn(PARENT, self.repair_dirty)
        indexed = {int(seq): text for seq, text in connection.execute(
            "SELECT seq, text FROM history_search WHERE session_id = ?", (PARENT,),
        ).fetchall()}
        self.assertEqual(set(indexed), {2, 10, 11})
        for text in indexed.values():
            self.assertNotIn(agent_server.CHAT_MAILBOX_WAKE_PROMPT, text)
        self.assertEqual(indexed[2], SHOWN)
        self.assertEqual(indexed[10], UNSEEN)
        # Re-running sync on the already-indexed DB is a no-op.
        self.assertEqual(agent_server.sync_history_search_index(connection, {PARENT}, {PARENT}), (0, 0))

    def test_dirty_search_index_rebuild_refreshes_evicted_claude_proof(self):
        connection = _search_db()
        self.addCleanup(connection.close)
        stamp = self.events.stat()
        # Simulate a stale FTS row indexed before the proof ran, after the proof cache was evicted.
        connection.execute(
            "INSERT INTO history_search VALUES (?,?,?,?,?,?)",
            (agent_server.CHAT_MAILBOX_WAKE_PROMPT, PARENT, "6", 6, None, "user"),
        )
        connection.execute(
            "INSERT INTO history_search_state VALUES (?,?,?,?)",
            (PARENT, stamp.st_ino, stamp.st_size, stamp.st_mtime_ns),
        )
        connection.commit()
        self.repair_dirty.add(PARENT)
        sessions_count, events_count = agent_server.sync_history_search_index(connection, {PARENT}, {PARENT})
        self.assertEqual((sessions_count, events_count), (1, 3))
        self.assertNotIn(PARENT, self.repair_dirty)
        indexed_seqs = {int(seq) for (seq,) in connection.execute(
            "SELECT seq FROM history_search WHERE session_id = ?", (PARENT,),
        ).fetchall()}
        self.assertEqual(indexed_seqs, {2, 10, 11})

    def test_upgrading_from_v8_search_index_rebuilds_and_prunes_hidden_rows(self):
        db_path = self.events.parent / "history_search.sqlite3"
        stamp = self.events.stat()
        seed = sqlite3.connect(str(db_path))
        try:
            seed.executescript("""
                CREATE VIRTUAL TABLE history_search USING fts5(
                    text, session_id UNINDEXED, event_id UNINDEXED,
                    seq UNINDEXED, ts UNINDEXED, role UNINDEXED,
                    tokenize='unicode61 remove_diacritics 2'
                );
                CREATE TABLE history_search_state (
                    session_id TEXT PRIMARY KEY, inode INTEGER NOT NULL,
                    offset INTEGER NOT NULL, mtime_ns INTEGER NOT NULL
                );
                CREATE TABLE history_search_meta (
                    key TEXT PRIMARY KEY, value TEXT NOT NULL
                );
                CREATE TABLE history_search_sessions (
                    session_id TEXT PRIMARY KEY, active INTEGER NOT NULL
                );
            """)
            # Pre-fix v8 index already at EOF with hidden wake (seq 6) and duplicate imported reply (seq 9).
            seed.execute("INSERT INTO history_search_meta VALUES ('index_version', '8')")
            seed.execute("INSERT INTO history_search_sessions VALUES (?, 1)", (PARENT,))
            seed.execute(
                "INSERT INTO history_search_state VALUES (?,?,?,?)",
                (PARENT, stamp.st_ino, stamp.st_size, stamp.st_mtime_ns),
            )
            seed.executemany(
                "INSERT INTO history_search VALUES (?,?,?,?,?,?)",
                [
                    (SHOWN, PARENT, "2", 2, "2026-11-29T12:01:00Z", "assistant"),
                    (agent_server.CHAT_MAILBOX_WAKE_PROMPT, PARENT, "6", 6, "2026-11-29T12:00:00.100Z", "user"),
                    (SHOWN, PARENT, "9", 9, "2026-11-29T12:01:00.100Z", "assistant"),
                    (UNSEEN, PARENT, "10", 10, "2026-11-29T12:02:00.100Z", "assistant"),
                ],
            )
            seed.commit()
        finally:
            seed.close()

        with patch.object(agent_server, "HISTORY_SEARCH_DB", db_path), \
                patch.object(agent_server, "STATE_DIR", db_path.parent):
            # Opening or syncing an upgraded v8 DB must migrate, rebuild from byte 0, and drop hidden copies.
            sessions_count, events_count = agent_server.run_history_search_sync({PARENT}, {PARENT}, prune=True)
            self.assertEqual((sessions_count, events_count), (1, 3))
            self.assertEqual(
                agent_server.search_all_timelines(agent_server.CHAT_MAILBOX_WAKE_PROMPT, eligible_session_ids={PARENT})["results"],
                [],
            )
            shown_hits = agent_server.search_all_timelines(SHOWN, eligible_session_ids={PARENT})["results"]
            self.assertEqual([(hit["seq"], hit["match_count"]) for hit in shown_hits], [(2, 1)])
            unseen_hits = agent_server.search_all_timelines(UNSEEN, eligible_session_ids={PARENT})["results"]
            self.assertEqual([(hit["seq"], hit["match_count"]) for hit in unseen_hits], [(10, 1)])

        verify = sqlite3.connect(str(db_path))
        try:
            version = verify.execute(
                "SELECT value FROM history_search_meta WHERE key = 'index_version'"
            ).fetchone()[0]
            indexed_seqs = {int(seq) for (seq,) in verify.execute(
                "SELECT seq FROM history_search WHERE session_id = ?", (PARENT,),
            ).fetchall()}
        finally:
            verify.close()
        self.assertEqual(version, agent_server.HISTORY_SEARCH_INDEX_VERSION)
        self.assertEqual(indexed_seqs, {2, 10, 11})

    async def test_timeline_pages_leave_out_hidden_rows(self):
        for page_mode in (None, "semantic"):
            with self.subTest(page_mode=page_mode):
                page = await agent_server.get_session(PARENT, page_mode=page_mode, prefetch=True)
                shown = {event["seq"]: str(event.get("prompt") or event.get("text") or "")
                         for event in page["events"] if event.get("imported") and not event.get("metadata_only")}
                self.assertEqual({seq: text for seq, text in shown.items() if text}, {10: UNSEEN})

    async def test_export_leaves_out_hidden_rows(self):
        body = (await agent_server.export_session(PARENT, format="markdown")).body.decode()
        self.assertIn(UNSEEN, body)
        self.assertNotIn(SHOWN, body)
        self.assertNotIn(agent_server.CHAT_MAILBOX_WAKE_PROMPT, body)


if __name__ == "__main__":
    unittest.main()
