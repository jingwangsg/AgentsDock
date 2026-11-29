"""Server read paths over old imported copies of a Claude chat's own content.

One parent chat: a batch holding only a mailbox wake prompt (hidden with its two markers), and a batch
holding a reply the chat showed (hidden) beside a reply it never showed (kept).
"""
import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import AsyncMock, patch

import agent_server
from claude_history_repair import ClaudeMetadataRepairCache

PARENT, PROVIDER = "parent-chat", "12345678-1234-4234-8234-123456789abc"
SHOWN, UNSEEN = "A reply the chat showed.", "A reply never shown."


class ImportedOwnContentReadPathTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root, events = Path(temporary.name) / "projects", Path(temporary.name) / "events.jsonl"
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
             "purpose": "chat_mailbox_wake", "provider_input_sha256": hashlib.sha256(wake.encode()).hexdigest()},
            {**common, "seq": 2, "run_id": "run-wake", "type": "reasoning_summary", "phase": "commentary",
             "text": SHOWN, "provider_message_id": records[1]["uuid"]},
            {**common, "seq": 3, "run_id": "run-wake", "type": "turn_finished", "exit_code": 0},
            marker(4, "import_one", 0, one), imported(5, "import_one", "turn_started", wake, records[0]),
            {**common, "seq": 6, "run_id": "import_one", "type": "turn_finished", "imported": True, "result_text": "",
             "message": "Imported history replay finished."},
            marker(7, "import_two", one, two), imported(8, "import_two", "assistant_text", SHOWN, records[1]),
            imported(9, "import_two", "assistant_text", UNSEEN, records[2]),
            {**common, "seq": 10, "run_id": "import_two", "type": "turn_finished", "imported": True, "result_text": "",
             "message": "Imported history replay finished."},
        ]
        events.write_text("".join(json.dumps(row) + "\n" for row in rows))
        self.rows = {row["seq"]: row for row in rows}
        # A fresh cache: nothing is proven until a read path prepares it, as after a restart.
        for patcher in (patch.dict(agent_server.STORE.sessions, {PARENT: {
                            "id": PARENT, "backend": "claude", "claude_session_id": PROVIDER, "title": "Parent"}}),
                        patch.object(agent_server, "events_path", return_value=events),
                        patch.object(agent_server, "CLAUDE_PROJECTS_ROOT", root),
                        patch.object(agent_server, "CLAUDE_METADATA_REPAIR_CACHE", ClaudeMetadataRepairCache())):
            patcher.start()
            self.addCleanup(patcher.stop)

    async def test_fork_copy_proves_the_parent_before_copying_its_hidden_rows(self):
        # The child's copy carries no import checkpoint, so nothing could hide these rows there later.
        with patch.object(agent_server, "append_imported_events", new_callable=AsyncMock,
                          side_effect=lambda _session_id, imported: len(imported)) as append_imported:
            await agent_server.copy_fork_history(PARENT, "child-chat")
        copied = {payload["original_seq"]: payload for _kind, payload in append_imported.await_args.args[1]}
        self.assertEqual((copied[5]["prompt"], copied[5].get("provider_history_repair")), ("", "source_proven_import"))
        self.assertEqual((copied[8]["text"], copied[8].get("metadata_only")), ("", True))
        self.assertEqual((copied[9]["text"], copied[9].get("metadata_only")), (UNSEEN, None))

    def test_search_and_client_egress_leave_out_hidden_rows(self):
        agent_server.prepare_claude_history_metadata_repair(PARENT)
        indexed = {seq for seq, row in self.rows.items()
                   if agent_server.history_search_event_record(row, expected_session_id=PARENT)}
        # Native rows, the reply never shown and the terminal of the batch that keeps it remain findable.
        self.assertEqual(indexed, {2, 9, 10})
        safe = {seq: agent_server.client_safe_event(row) for seq, row in self.rows.items()}
        self.assertEqual(safe[5]["prompt"], "")
        self.assertNotIn("_agentsdock_imported_prompt_hidden", safe[5])
        self.assertEqual((safe[8]["text"], safe[8]["metadata_only"]), ("", True))
        self.assertTrue(safe[4]["metadata_only"] and safe[6]["metadata_only"])
        for seq in (7, 9, 10):
            self.assertNotIn("metadata_only", safe[seq])

    async def test_timeline_pages_leave_out_hidden_rows(self):
        for page_mode in (None, "semantic"):
            with self.subTest(page_mode=page_mode):
                page = await agent_server.get_session(PARENT, page_mode=page_mode, prefetch=True)
                shown = {event["seq"]: str(event.get("prompt") or event.get("text") or "")
                         for event in page["events"] if event.get("imported") and not event.get("metadata_only")}
                self.assertEqual({seq: text for seq, text in shown.items() if text}, {9: UNSEEN})

    async def test_export_leaves_out_hidden_rows(self):
        body = (await agent_server.export_session(PARENT, format="markdown")).body.decode()
        self.assertIn(UNSEEN, body)
        self.assertNotIn(SHOWN, body)
        self.assertNotIn(agent_server.CHAT_MAILBOX_WAKE_PROMPT, body)


if __name__ == "__main__":
    unittest.main()
