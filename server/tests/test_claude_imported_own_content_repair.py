"""Old imported copies of a chat's own content, proven from import checkpoint ranges only.

Synthetic transcript and event log, no server import. The shapes follow the repaired chat: mailbox wake
prompts and a reply imported again, beside a reply that was never shown and must stay visible.
"""
import copy
import hashlib
import json
import os
from pathlib import Path
import re
import tempfile
import unittest
from unittest.mock import patch

import claude_history_repair as repair
from tests.test_claude_history_repair import load_server_repair

PROVIDER, CHAT = "provider-one", "chat-one"
WAKE = "Unread peer mail is available in this chat. Read the inbox and reply when useful."
# A delivery's provider input. Its timeline row shows only the body; the import compacted the blank lines.
SENT = "[AgentsDock delivery kind=reply leg=1/1 from=Sender]\nThe delivered body.\n\n\n[End delivery]\n"
SHOWN_REPLY, UNSEEN_REPLY = "A reply the chat showed.", "A reply written while no run was open."
NOTHING = (frozenset(), frozenset(), frozenset())
ALL = {10, 11, 12, 13, 21, 23}  # Seqs the repair hides in the fixture below.


def encode(rows):
    return b"".join(json.dumps(row).encode() + b"\n" for row in rows)


def normalize(source):
    """The import's user text: agent_server.compact_import_text of the message."""
    content = (source.get("message") or {}).get("content")
    if source.get("type") != "user" or not isinstance(content, str):
        return None
    return re.sub(r"\n{3,}", "\n\n", content.strip())


def source_record(kind, uuid, text, timestamp):
    return {"type": kind, "uuid": uuid, "sessionId": PROVIDER, "timestamp": timestamp,
            "message": {"role": kind, "content": text if kind == "user" else [{"type": "text", "text": text}]}}


def imported_row(seq, run, kind, text, source):
    return {"session_id": CHAT, "backend": "claude", "seq": seq, "run_id": run, "type": kind, "imported": True,
            "prompt" if kind == "turn_started" else "text": text, "ts": source["timestamp"],
            "provider_origin": {"provider": "claude", "event_id": source["uuid"], "session_id": source["sessionId"],
                                "timestamp": source["timestamp"]}}


class ImportedOwnContentRepairTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = load_server_repair(None)

    def project(self, row):
        """The server's projection of one stored row, as every read path applies it."""
        self.server["CLAUDE_METADATA_REPAIR_CACHE"] = self.cache
        return self.server["project_legacy_imported_provider_event"](row, CHAT)

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.source, self.events = self.root / f"{PROVIDER}.jsonl", self.root / "events.jsonl"
        self.cache = repair.ClaudeMetadataRepairCache()
        # Claude left an empty line before the first range, as in the repaired chat's transcript: the
        # earlier whole-transcript proofs stop at it and hide nothing.
        self.prefix = encode([{"type": "progress", "data": "x" * 1000}] * 20) + b"\n"
        self.batches = {
            "import_one": [source_record("user", "wake-one", WAKE, "2026-11-29T12:01:55.441Z"),
                           source_record("user", "delivery", SENT, "2026-11-29T12:05:00.100Z")],
            "import_two": [source_record("assistant", "shown-reply", SHOWN_REPLY, "2026-11-29T15:35:40.659Z"),
                           source_record("assistant", "unseen-reply", UNSEEN_REPLY, "2026-11-29T15:39:36.818Z"),
                           source_record("user", "wake-two", WAKE, "2026-11-29T15:40:17.828Z")],
        }
        native = {"session_id": CHAT, "backend": "claude"}
        self.native = [
            {**native, "seq": 1, "run_id": "run-wake", "type": "turn_started", "prompt": "",
             "purpose": "chat_mailbox_wake", "provider_input_sha256": hashlib.sha256(WAKE.encode()).hexdigest()},
            {**native, "seq": 2, "run_id": "run-wake", "type": "turn_finished", "exit_code": 0},
            {**native, "seq": 3, "run_id": "run-delivery", "type": "turn_started", "prompt": "The delivered body.",
             "provider_input_text_sha256": hashlib.sha256(" ".join(SENT.split()).encode()).hexdigest()},
            {**native, "seq": 4, "run_id": "run-reply", "type": "reasoning_summary", "phase": "commentary",
             "text": SHOWN_REPLY, "provider_message_id": "shown-reply"},
        ]
        one, two = self.batches["import_one"], self.batches["import_two"]
        self.wake = imported_row(11, "import_one", "turn_started", WAKE, one[0])
        self.delivery = imported_row(12, "import_one", "turn_started", normalize(one[1]), one[1])
        self.shown = imported_row(21, "import_two", "assistant_text", SHOWN_REPLY, two[0])
        self.unseen = imported_row(22, "import_two", "assistant_text", UNSEEN_REPLY, two[1])
        self.wake_two = imported_row(23, "import_two", "turn_started", WAKE, two[2])
        self.markers = {run: {"session_id": CHAT, "backend": "claude", "seq": seq, "run_id": run,
                              "type": "history_imported", "provider_session_id": PROVIDER, "source_path": str(self.source)}
                        for run, seq in (("import_one", 10), ("import_two", 20))}
        self.terminals = {run: {"session_id": CHAT, "backend": "claude", "seq": seq, "run_id": run,
                                "type": "turn_finished", "imported": True}
                          for run, seq in (("import_one", 13), ("import_two", 24))}
        self.write()

    def rows(self):
        return [self.markers["import_one"], self.wake, self.delivery, self.terminals["import_one"],
                self.markers["import_two"], self.shown, self.unseen, self.wake_two, self.terminals["import_two"]]

    def write(self):
        """The transcript, then the event log whose checkpoints cover each batch's byte range."""
        raw, self.ranges = self.prefix, []
        for batch in self.batches.values():
            self.ranges.append((len(raw), len(raw) + len(encode(batch))))
            raw += encode(batch)
        self.source.write_bytes(raw)
        info = self.source.stat()
        for marker, (start, end) in zip(self.markers.values(), self.ranges):
            marker["_history_sync_checkpoint"] = {
                "version": 1, "previous_present": True, "previous_source_offset": start,
                "previous_source_digest": hashlib.sha256(raw[:start]).hexdigest(), "caught_up": True,
                "cursor": {"version": 1, "backend": "claude", "provider_session_id": PROVIDER,
                           "source_path": str(self.source), "source_dev": info.st_dev, "source_ino": info.st_ino,
                           "source_offset": end, "source_digest": hashlib.sha256(raw[:end]).hexdigest()}}
        self.write_events()

    def write_events(self):
        self.events.write_bytes(encode([*self.native, *self.rows()]))

    def prepare(self):
        return self.cache.prepare(CHAT, PROVIDER, self.events, self.root, normalize, normalize_full_user=normalize)

    def hidden(self):
        """Seqs of the imported rows the repair hides or turns into metadata."""
        return {row["seq"] for row in self.rows()
                if self.cache.is_hidden(CHAT, row) or self.cache.project_event(CHAT, row) is not None}

    def test_each_class_is_hidden_and_a_reply_never_shown_stays_visible(self):
        self.assertTrue(self.prepare())
        # Wake prompts by the raw hash, the delivery by the normalized one; the shown reply by its uuid; the
        # first batch is all hidden, so are its two markers. The second batch keeps the reply never shown.
        self.assertEqual(self.hidden(), ALL)
        for row in (self.wake, self.delivery, self.wake_two):
            projected = self.project(row)
            self.assertEqual((projected["prompt"], projected["provider_history_repair"]), ("", "source_proven_import"))
            self.assertTrue(projected["_agentsdock_imported_prompt_hidden"])
        projected = self.project(self.shown)
        self.assertEqual((projected["text"], projected["metadata_only"], projected["provider_history_repair"]),
                         ("", True, "source_proven_assistant_replay"))
        for row in (self.markers["import_one"], self.terminals["import_one"]):
            self.assertEqual({key: self.project(row)[key] for key in ("imported", "metadata_only")},
                             {"imported": True, "metadata_only": True})
        for row in (self.unseen, self.markers["import_two"], self.terminals["import_two"]):
            self.assertIs(self.project(row), row)

    def test_transcript_over_the_old_whole_file_limit_is_read_only_in_its_checkpoint_ranges(self):
        size = self.source.stat().st_size
        reads, real = [], repair._append_only_records

        def spy(path, identity, start, end):
            reads.append((Path(path).name, start, end))
            return real(path, identity, start, end)

        for events_over_limit in (False, True):
            with self.subTest(events_over_limit=events_over_limit):
                self.cache, reads[:] = repair.ClaudeMetadataRepairCache(), []
                with patch.object(repair, "MAX_BYTES", size - 1), \
                        patch.object(repair, "MAX_EVENTS_BYTES", 1024 if events_over_limit else repair.MAX_EVENTS_BYTES), \
                        patch.object(repair, "_append_only_records", side_effect=spy):
                    self.prepare()
                self.assertEqual(self.hidden(), ALL)
                # The transcript prefix before the first range, which the old proof read whole, is not read.
                self.assertEqual([read[1:] for read in reads if read[0] == self.source.name], self.ranges)
                self.assertEqual(self.ranges[0][0], len(self.prefix))
        total = sum(end - start for start, end in self.ranges)
        for bound, hidden in ((total, ALL), (total - 1, set())):
            with self.subTest(range_bound=bound):
                self.cache = repair.ClaudeMetadataRepairCache()
                with patch.object(repair, "MAX_BYTES", size - 1), patch.object(repair, "MAX_CHECKPOINT_RANGE_BYTES", bound):
                    self.prepare()
                self.assertEqual(self.hidden(), hidden)
        with patch.object(repair, "MAX_LEDGER_BYTES", self.events.stat().st_size - 1):
            self.cache = repair.ClaudeMetadataRepairCache()
            self.prepare()
        self.assertEqual(self.hidden(), set())

    def test_unprovable_rows_stay_visible(self):
        def move_wake_before_its_range():
            self.prefix += encode([self.batches["import_one"].pop(0)])

        def checkpoint(run):
            return self.markers[run]["_history_sync_checkpoint"]

        cases = [
            # Source record evidence.
            ("source outside its batch range", move_wake_before_its_range, None, {12, 21, 23}),
            ("source text differs", lambda: self.batches["import_one"][0]["message"].update(content=WAKE + " Also this."),
             None, {12, 21, 23}),
            ("source twice in the range", lambda: self.batches["import_one"].append(self.batches["import_one"][0]),
             None, {12, 21, 23}),
            ("source timestamp differs", lambda: self.wake["provider_origin"].update(timestamp="2026-11-29T12:01:56Z"),
             None, {12, 21, 23}),
            ("source is a sidechain row", lambda: self.batches["import_two"][0].update(isSidechain=True),
             None, {10, 11, 12, 13, 23}),
            ("origin in another provider session", lambda: self.wake["provider_origin"].update(session_id="other"),
             None, {12, 21, 23}),
            # A person typed AgentsDock's own text: the quote stays the user's.
            ("source typed in a client", lambda: self.batches["import_one"][0].update(clientUserMessageId="typed"),
             None, {12, 21, 23}),
            ("row marked as typed by the user", lambda: self.wake.update(provider_user_authored=True), None, {12, 21, 23}),
            # Native evidence.
            ("no native turn sent this text", lambda: self.native[0].update(provider_input_sha256="0" * 64),
             None, {12, 21}),
            ("delivery hash in the raw form", lambda: self.native[2].update(
                provider_input_sha256=self.native[2].pop("provider_input_text_sha256")), None, {11, 21, 23}),
            ("reply shown only by an imported row", lambda: self.native[3].update(imported=True),
             None, {10, 11, 12, 13, 23}),
            ("reply id on a private reasoning row", lambda: self.native[3].pop("phase"), None, {10, 11, 12, 13, 23}),
            # Checkpoint evidence: that batch stays as stored.
            ("checkpoint of another file generation", None,
             lambda: checkpoint("import_one")["cursor"].update(source_ino=1), {21, 23}),
            ("checkpoint without its previous digest", None,
             lambda: checkpoint("import_two").update(previous_source_digest=""), {10, 11, 12, 13}),
            ("batch without its terminal", None, lambda: self.terminals["import_two"].update(imported=False),
             {10, 11, 12, 13}),
            # A range that cannot be proven hides nothing at all.
            ("range starts inside a record", None,
             lambda: checkpoint("import_one").update(previous_source_offset=self.ranges[0][0] + 1), set()),
            ("range ends inside a record", None,
             lambda: checkpoint("import_two")["cursor"].update(source_offset=self.ranges[1][1] - 1), set()),
        ]
        for name, before_write, after_write, hidden in cases:
            with self.subTest(name):
                self.setUp()
                if before_write:
                    before_write()
                self.write()
                if after_write:
                    after_write()
                    self.write_events()
                self.prepare()
                self.assertEqual(self.hidden(), hidden)

    def test_copies_are_identified_by_hash_or_uuid_not_by_their_native_run(self):
        # The earlier wake and reply proofs also need a completed native run whose interval holds the source
        # time and, for a reply, the same text. The sent-input hash or the Claude record uuid, with the row's
        # own source record in its checkpoint range, already identifies these copies.
        def split_reply():
            self.native[3]["text"] = "A reply"
            self.native.append({**self.native[3], "seq": 5, "text": "the chat showed."})

        def decorated_reply():
            self.batches["import_two"][0]["message"]["content"][0]["text"] = "\u2705 " + SHOWN_REPLY
            self.shown["text"] = "\u2705 " + SHOWN_REPLY

        cases = [
            ("reply run stopped", lambda: self.native.append({"session_id": CHAT, "backend": "claude", "seq": 5,
                                                              "run_id": "run-reply", "type": "turn_finished",
                                                              "stopped": True})),
            ("reply split over two native rows", split_reply),
            ("reply decorated in the transcript", decorated_reply),
            ("wake run never finished", lambda: self.native.pop(1)),
            ("wake recorded before its native turn", lambda: self.native[0].update(ts="2026-11-29T13:00:00Z")),
        ]
        for name, mutate in cases:
            with self.subTest(name):
                self.setUp()
                mutate()
                self.write()
                self.prepare()
                self.assertEqual(self.hidden(), ALL)

    def test_open_chat_appends_keep_the_proof_and_a_replaced_or_truncated_transcript_hides_nothing(self):
        real = repair._append_only_records

        def during_read(change):
            def reader(path, identity, start, end):
                for index, item in enumerate(real(path, identity, start, end)):
                    if index == 0 and Path(path).name == self.source.name:
                        change()
                    yield item
            return reader

        def append():
            with self.source.open("ab") as stream:
                stream.write(encode([source_record("user", "later", "A later message.", "2026-11-29T16:00:00Z")]))

        def replace():
            os.replace(self.source, self.root / "moved.jsonl")
            self.source.write_bytes((self.root / "moved.jsonl").read_bytes())

        def truncate():
            os.truncate(self.source, self.ranges[0][0])

        for change, hidden in ((append, ALL), (replace, set()), (truncate, set())):
            with self.subTest(change=change.__name__):
                self.setUp()
                with patch.object(repair, "_append_only_records", side_effect=during_read(change)):
                    self.prepare()
                self.assertEqual(self.hidden(), hidden)

    def test_removing_the_repair_restores_the_display_and_no_data_changes(self):
        def state():
            return [(path.read_bytes(), path.stat().st_size, path.stat().st_mtime_ns, path.stat().st_ino)
                    for path in (self.events, self.source)]

        before, rows = state(), copy.deepcopy(self.rows())
        self.prepare()
        self.assertEqual(self.hidden(), ALL)
        projected = [self.project(row) for row in self.rows()]
        self.assertNotEqual(projected, rows)
        self.assertEqual((state(), self.rows()), (before, rows))
        # Without the repair (the code reverted), the same files show every stored row as stored.
        self.cache = repair.ClaudeMetadataRepairCache()
        with patch.object(repair, "_prove_imported_own_content", return_value=NOTHING):
            self.prepare()
        self.assertEqual(self.hidden(), set())
        self.assertEqual([self.project(row) for row in self.rows()], rows)
        self.assertEqual(state(), before)


if __name__ == "__main__":
    unittest.main()
