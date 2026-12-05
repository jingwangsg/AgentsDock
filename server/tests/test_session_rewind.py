"""POST /api/sessions/{id}/rewind and the workspace checkpoint restore guard."""
import asyncio
import json
import tempfile
import unittest
from collections import OrderedDict
from pathlib import Path
from unittest.mock import AsyncMock, Mock, patch

import agent_server as server
import cursor_history
from claude_sdk_client import ClaudeSDKSupervisorManager
from tests.test_claude_sdk_client import FakeFactory
from tests.test_cursor_local_import import CursorFixture, cursor_provider_envelope, store_conversation


# A Claude auto-compaction row: it has no parent, so the resumed chain stops here.
COMPACTION_BOUNDARY = {"type": "system", "subtype": "compact_boundary", "uuid": "boundary-uuid", "parentUuid": None,
                       "timestamp": "2026-09-08T10:03:30Z"}


def rewind_request(**overrides):
    payload = {"to_run_id": "third", "expected_latest_seq": 10, "confirmed": True}
    payload.update(overrides)
    return server.RewindSessionRequest(**payload)


class RewindFixture(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        self._temp = tempfile.TemporaryDirectory()
        self.state = Path(self._temp.name) / "state"
        self.sessions: dict[str, dict] = {}
        self._patches = [
            patch.object(server, "STATE_DIR", self.state),
            patch.object(server, "CODE_DIFFS_ROOT", self.state / "code_diffs"),
            patch.object(server, "EVENT_SEQ_CACHE", {}),
            patch.object(server, "EVENT_SEQ_LOCK", asyncio.Lock()),
            patch.object(server, "EVENT_SEQ_REPAIR_LOCKS", {}),
            patch.object(server, "EVENT_DELIVERY_LOCKS", {}),
            patch.object(server, "ACTIVE", {}),
            patch.object(server, "BUSY_SESSIONS", set()),
            patch.object(server, "QUEUED_TURNS", {}),
            patch.object(server, "SESSION_TURN_TASKS", {}),
            patch.object(server, "SERVER_MAINTENANCE_SESSIONS", set()),
            patch.object(server, "CODEX_THREAD_SESSION_INDEX", {}),
            patch.object(server, "ABANDONED_FORK_PROVIDER_THREADS", set()),
            patch.object(server, "ABANDONED_FORK_THREADS_FILE", self.state / "abandoned-forks.json"),
            patch.object(server, "broadcast_provider_runtime_changed", new=AsyncMock()),
            patch.object(server, "prepare_codex_login_turn", new=AsyncMock()),
            patch.object(server, "REWIND_ADMISSION_RETRY_SECONDS", 0),
            patch.object(server, "ensure_dirs", return_value=None),
            # The rewound message's row is looked up in the transcript; never scan this machine's.
            patch.object(server, "CLAUDE_PROJECTS_ROOT", self.state / "claude-projects"),
            patch.object(server.STORE, "sessions", self.sessions),
            patch.object(server.STORE, "save", new=AsyncMock()),
            patch.object(server.HUB, "broadcast", new=AsyncMock()),
        ]
        for item in self._patches:
            item.start()
        self.addCleanup(self._temp.cleanup)
        for item in reversed(self._patches):
            self.addCleanup(item.stop)

    def events(self):
        return [
            {"seq": 1, "id": "e1", "type": "turn_started", "run_id": "first", "ts": "2026-09-08T10:00:00Z", "prompt": "Earlier question"},
            {"seq": 2, "id": "e2", "type": "reasoning_summary", "phase": "commentary", "run_id": "first", "ts": "2026-09-08T10:00:30Z", "text": "Completed answer"},
            {"seq": 3, "id": "e3", "type": "turn_finished", "run_id": "first", "ts": "2026-09-08T10:01:00Z", "exit_code": 0, "result_text": "Completed answer",
             "provider_thread_id": "thread-1", "provider_turn_id": "turn-1"},
            {"seq": 4, "id": "e4", "type": "turn_started", "run_id": "second", "ts": "2026-09-08T10:02:00Z", "prompt": "Second question"},
            {"seq": 5, "id": "e5", "type": "assistant_text", "run_id": "second", "ts": "2026-09-08T10:02:30Z", "text": "Second answer"},
            {"seq": 6, "id": "e6", "type": "turn_finished", "run_id": "second", "ts": "2026-09-08T10:03:00Z", "exit_code": 0, "result_text": "Second answer",
             "provider_thread_id": "thread-1", "provider_turn_id": "turn-2"},
            {"seq": 7, "id": "e7", "type": "code_diff", "run_id": "second", "ts": "2026-09-08T10:03:01Z", "checkpoint_commit": "a" * 40},
            {"seq": 8, "id": "e8", "type": "turn_started", "run_id": "third", "ts": "2026-09-08T10:04:00Z", "prompt": "Third question"},
            {"seq": 9, "id": "e9", "type": "assistant_text", "run_id": "third", "ts": "2026-09-08T10:04:30Z", "text": "Third answer"},
            {"seq": 10, "id": "e10", "type": "turn_finished", "run_id": "third", "ts": "2026-09-08T10:05:00Z", "exit_code": 0, "result_text": "Third answer",
             "provider_thread_id": "thread-1", "provider_turn_id": "turn-3"},
        ]

    def chat(self, backend: str = "claude", **overrides) -> dict:
        sess = {
            "id": "chat", "backend": backend, "cwd": self._temp.name, "title": "Chat",
            "claude_session_id": "claude-parent", "codex_thread_id": "thread-1", "created_at": "2026-09-08T10:00:00Z",
            "latest_event_seq": 10, "latest_event_type": "turn_finished",
            "latest_agent_event_seq": 10, "last_read_agent_event_seq": 10,
        }
        sess.update(overrides)
        self.sessions["chat"] = sess
        path = server.events_path("chat")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("".join(json.dumps({"session_id": "chat", **event}) + "\n" for event in self.events()), encoding="utf-8")
        return sess

    def stored_events(self) -> list[dict]:
        return [json.loads(line) for line in server.events_path("chat").read_text(encoding="utf-8").splitlines() if line.strip()]

    def claude_transcript(self, *records):
        native = {"type": "assistant", "uuid": "second-uuid", "timestamp": "2026-09-08T10:02:40Z",
                  "message": {"content": [{"type": "text", "text": "Second answer"}]}}
        older = {**native, "uuid": "first-uuid", "timestamp": "2026-09-08T10:00:40Z", "message": {"content": [{"type": "text", "text": "Completed answer"}]}}
        return patch.multiple(
            server,
            claude_resume_file_for_cwd=Mock(return_value=Mock(is_file=Mock(return_value=True))),
            bounded_jsonl_events=Mock(return_value=[older, native, *records]),
        )

    async def persisting_bind(self, session_id, thread_id, _sess, **_kwargs):
        await server.STORE.save_provider_session(session_id, thread_id, server.BACKEND_CODEX, codex_instruction_hash="policy-hash")
        return thread_id, "policy-hash"

    async def rewind_with_the_caller_cancelled_after_the_truncation(self, request) -> None:
        truncate = server.truncate_session_events_sync
        loop = asyncio.get_running_loop()

        def truncate_then_cancel_the_caller(*args, **kwargs):
            summary = truncate(*args, **kwargs)
            loop.call_soon_threadsafe(caller.cancel)
            return summary

        with patch.object(server, "truncate_session_events_sync", truncate_then_cancel_the_caller):
            caller = asyncio.create_task(server.rewind_session("chat", request))
            with self.assertRaises(asyncio.CancelledError):
                await caller

    async def assertRewindRejected(self, request, status: int, code: str | None = None):
        with self.assertRaises(server.HTTPException) as raised:
            await server.rewind_session("chat", request)
        self.assertEqual(raised.exception.status_code, status)
        if code is not None:
            self.assertEqual(raised.exception.detail["code"], code)
        return raised.exception


class SessionRewindTests(RewindFixture):
    async def test_claude_rewind_selects_previous_completed_boundary_and_truncates(self) -> None:
        sess = self.chat()
        diff_root = server.code_diffs_dir("chat")
        server.checkpoints_dir("chat").mkdir(parents=True)
        for run_id in ("second", "third"):
            (diff_root / f"{run_id}.patch").write_text("patch")
            (diff_root / f"{run_id}.json").write_text("{}")
            (server.checkpoints_dir("chat") / run_id).write_text("b" * 40)
        server.write_timeline_pin_state_sync("chat", {
            "revision": 3, "updated_at": None, "tombstones": {}, "legacy_imports_closed": False,
            "pins": {
                "message:e2": {"id": "message:e2", "sessionId": "chat", "kind": "message", "eventId": "e2", "title": "kept", "createdAt": 1},
                "message:e9": {"id": "message:e9", "sessionId": "chat", "kind": "message", "eventId": "e9", "title": "gone", "createdAt": 2},
            },
        })

        with self.claude_transcript():
            result = await server.rewind_session("chat", rewind_request())

        self.assertEqual({key: result[key] for key in ("ok", "from_seq", "through_seq", "removed_events", "provider_rewind")},
                         {"ok": True, "from_seq": 8, "through_seq": 10, "removed_events": 3, "provider_rewind": "claude_fork"})
        self.assertEqual(sess["fork_from"], "claude-parent")
        self.assertEqual(sess["fork_resume_session_at"], "second-uuid")
        self.assertEqual(sess["claude_session_id"], "claude-parent")
        stored = self.stored_events()
        self.assertEqual([event["seq"] for event in stored], [1, 2, 3, 4, 5, 6, 7, 10, 11])
        self.assertEqual(stored[-2]["type"], "_event_sequence_checkpoint")
        tombstone = stored[-1]
        self.assertEqual(tombstone["type"], "history_rewound")
        self.assertEqual({key: tombstone[key] for key in ("from_seq", "through_seq", "to_run_id", "removed_events", "provider_rewind")},
                         {"from_seq": 8, "through_seq": 10, "to_run_id": "third", "removed_events": 3, "provider_rewind": "claude_fork"})
        # The tombstone carries the revision it produced; the detail session reports the same.
        self.assertEqual((tombstone["history_revision"], sess["history_revision"], result["session"]["history_revision"]), (1, 1, 1))
        self.assertEqual(server.HUB.broadcast.await_args.args[1]["type"], "history_rewound")
        self.assertEqual(sess["latest_event_seq"], 11)
        self.assertEqual(sess["latest_event_type"], "history_rewound")
        self.assertEqual((sess["latest_agent_event_seq"], sess["latest_agent_event_type"]), (6, "turn_finished"))
        self.assertEqual(sess["last_read_agent_event_seq"], 6)
        self.assertNotIn("active_run", sess)
        self.assertEqual(result["session"]["latest_event_seq"], 11)
        self.assertEqual(sorted(path.name for path in diff_root.iterdir() if path.is_file()), ["second.json", "second.patch"])
        self.assertEqual([path.name for path in server.checkpoints_dir("chat").iterdir()], ["second"])
        pins = server.read_timeline_pin_state_sync("chat")
        self.assertEqual(list(pins["pins"]), ["message:e2"])
        self.assertEqual(pins["revision"], 4)
        self.assertTrue(server.should_bump_session_updated_at("history_rewound", tombstone))
        self.assertTrue(server.is_visible_timeline_event(tombstone, compact=True))

    async def test_claude_rewind_to_first_turn_resets_provider_session(self) -> None:
        sess = self.chat(latest_agent_event_seq=9)
        result = await server.rewind_session("chat", rewind_request(to_run_id="first"))
        self.assertEqual(result["provider_rewind"], "claude_reset")
        self.assertEqual((sess["claude_session_id"], sess["session_id"], sess["fork_from"]), (None, None, None))
        self.assertNotIn("fork_resume_session_at", sess)
        self.assertNotIn("latest_agent_event_seq", sess)
        self.assertEqual(sess["last_read_agent_event_seq"], 0)
        self.assertEqual([(event["seq"], event["type"]) for event in self.stored_events()],
                         [(10, "_event_sequence_checkpoint"), (11, "history_rewound")])

    async def test_claude_provider_failures_leave_history_unchanged(self) -> None:
        self.chat(claude_session_id=None, session_id=None)
        await self.assertRewindRejected(rewind_request(), 409, "rewind_provider_unavailable")
        self.chat()
        duplicate = {"type": "assistant", "uuid": "twin-uuid", "timestamp": "2026-09-08T10:02:50Z",
                     "message": {"content": [{"type": "text", "text": "Second answer"}]}}
        with self.claude_transcript(duplicate):
            await self.assertRewindRejected(rewind_request(), 409, "rewind_boundary_ambiguous")
        with patch.object(server, "claude_completed_fork_boundary", side_effect=OSError("gone")):
            await self.assertRewindRejected(rewind_request(), 409, "rewind_provider_unavailable")
        self.assertEqual(len(self.stored_events()), 10)
        self.assertNotIn("fork_from", self.sessions["chat"])

    async def test_codex_rewind_keeps_source_while_its_child_is_running(self) -> None:
        sess = self.chat(backend="codex")
        child = {"session_id": "chat", "subagent_status": "running"}
        manager = Mock(ready=True, generation=1)
        original = server.events_path("chat").read_bytes()
        with (
            patch.object(server, "CODEX_SUBAGENT_STATE", {"child": child}),
            patch.object(server, "CODEX_SUBAGENT_LIVE_GENERATIONS", {"child": 1}),
            patch.object(server, "CODEX_SUBAGENT_LIVE_MANAGERS", {"child": manager}),
            patch.object(server, "CODEX_APP_SERVER_MANAGER", manager),
            patch.object(server, "fork_codex_thread", new_callable=AsyncMock) as fork,
        ):
            with self.assertRaises(server.HTTPException) as caught:
                await server.rewind_session("chat", rewind_request())
        self.assertEqual(caught.exception.status_code, 409)
        self.assertEqual(caught.exception.detail["code"], "session_busy")
        fork.assert_not_awaited()
        self.assertEqual(sess["codex_thread_id"], "thread-1")
        self.assertEqual(server.events_path("chat").read_bytes(), original)

    async def test_codex_rewind_forks_at_previous_completed_turn_and_rebinds_same_chat(self) -> None:
        sess = self.chat(backend="codex", codex_token_usage={"total_tokens": 5})
        server.CODEX_THREAD_SESSION_INDEX["thread-1"] = "chat"
        order: list[str] = []

        async def fork(*_args, **_kwargs):
            # The real fork journals its thread in the abandoned-fork ledger
            # before returning; save_provider_session refuses a fenced thread.
            self.assertTrue(await server.persist_abandoned_fork_provider_thread("forked-thread"))
            order.append("fork")
            return "forked-thread"

        async def bind(session_id, thread_id, bound_sess, **_kwargs):
            # The chat must already own the fork and the fence must be gone,
            # otherwise the real bind's save_provider_session raises 409.
            self.assertEqual(bound_sess["codex_thread_id"], "forked-thread")
            self.assertNotIn("forked-thread", server.ABANDONED_FORK_PROVIDER_THREADS)
            order.append("bind")
            await server.STORE.save_provider_session(session_id, thread_id, server.BACKEND_CODEX, codex_instruction_hash="policy-hash")
            return thread_id, "policy-hash"

        with patch.object(server, "fork_codex_thread", AsyncMock(side_effect=fork)) as fork_mock, patch.object(
            server, "bind_forked_codex_thread", AsyncMock(side_effect=bind),
        ) as bind_mock:
            result = await server.rewind_session("chat", rewind_request())
        fork_mock.assert_awaited_once_with("thread-1", sess, last_turn_id="turn-2")
        bind_mock.assert_awaited_once_with("chat", "forked-thread", sess, require_goal_support=False, expected_goal=None)
        self.assertEqual(order, ["fork", "bind"])
        self.assertEqual(server.ABANDONED_FORK_PROVIDER_THREADS, set())
        self.assertNotIn("forked-thread", (self.state / "abandoned-forks.json").read_text(encoding="utf-8"))
        self.assertEqual((result["from_seq"], result["through_seq"], result["removed_events"], result["provider_rewind"]), (8, 10, 3, "codex_fork"))
        self.assertEqual((sess["codex_thread_id"], sess["session_id"], sess["codex_instruction_hash"]), ("forked-thread", "forked-thread", "policy-hash"))
        self.assertNotIn("codex_token_usage", sess)
        self.assertEqual(server.CODEX_THREAD_SESSION_INDEX, {"forked-thread": "chat"})
        self.assertEqual([event["seq"] for event in self.stored_events()], [1, 2, 3, 4, 5, 6, 7, 10, 11])
        self.assertEqual(self.stored_events()[-1]["provider_rewind"], "codex_fork")

    def replayed_chat_with_failed_turn(self) -> list[dict]:
        # A chat resumed from Codex's own history: every completed turn is a replay without a native
        # turn id, and the newest turn failed before thread/resume.
        return [
            {"seq": 1, "id": "e1", "type": "history_imported", "run_id": "import_a", "ts": "2026-09-08T10:00:00Z", "imported": True},
            {"seq": 2, "id": "e2", "type": "turn_started", "run_id": "import_a", "ts": "2026-09-08T10:00:01Z", "prompt": "Earlier question", "imported": True},
            {"seq": 3, "id": "e3", "type": "assistant_text", "run_id": "import_a", "ts": "2026-09-08T10:00:30Z", "text": "Earlier answer", "imported": True},
            {"seq": 4, "id": "e4", "type": "turn_finished", "run_id": "import_a", "ts": "2026-09-08T10:01:00Z", "imported": True},
            {"seq": 5, "id": "e5", "type": "turn_started", "run_id": "failed", "ts": "2026-09-08T10:02:00Z", "prompt": "New question"},
            {"seq": 6, "id": "e6", "type": "error", "run_id": "failed", "ts": "2026-09-08T10:02:10Z", "message": "409: another writer"},
            {"seq": 7, "id": "e7", "type": "turn_finished", "run_id": "failed", "ts": "2026-09-08T10:02:10Z", "exit_code": 1, "provider_thread_id": "thread-1"},
        ]

    def write_events(self, events: list[dict]) -> dict:
        sess = self.chat(backend="codex", latest_event_seq=7, latest_agent_event_seq=7, last_read_agent_event_seq=7)
        server.events_path("chat").write_text("".join(json.dumps({"session_id": "chat", **event}) + "\n" for event in events), encoding="utf-8")
        return sess

    async def test_codex_rewind_of_a_turn_that_never_reached_the_thread_leaves_it_bound(self) -> None:
        sess = self.write_events(self.replayed_chat_with_failed_turn())
        with patch.object(server, "fork_codex_thread", AsyncMock()) as fork:
            result = await server.rewind_session("chat", rewind_request(to_run_id="failed", expected_latest_seq=7))
        fork.assert_not_awaited()
        self.assertIsNone(result["provider_rewind"])
        self.assertEqual(sess["codex_thread_id"], "thread-1")
        self.assertEqual([(event["seq"], event["type"]) for event in self.stored_events()],
                         [(1, "history_imported"), (2, "turn_started"), (3, "assistant_text"), (4, "turn_finished"), (7, "_event_sequence_checkpoint"), (8, "history_rewound")])

    async def test_codex_rewind_of_a_delivery_unknown_turn_still_needs_the_fork(self) -> None:
        # The failed turn's turn/start answer was lost, so it may have run on the thread; the fork
        # it then needs has no cutoff in a replayed history.
        events = self.replayed_chat_with_failed_turn()
        events[5]["delivery_unknown"] = True
        sess = self.write_events(events)
        await self.assertRewindRejected(rewind_request(to_run_id="failed", expected_latest_seq=7), 409, "rewind_provider_unavailable")
        self.assertEqual(sess["codex_thread_id"], "thread-1")

    def standalone_job_run(self, run_id: str, seq: int, provider: dict) -> list[dict]:
        job = {"purpose": "scheduled_job", "job_id": "job-1", "provider_context_mode": "standalone"}
        return [
            {"seq": seq, "id": f"e{seq}", "type": "turn_started", "run_id": run_id, "ts": "2026-09-08T10:03:30Z", "prompt": "Check the training run", **job},
            {"seq": seq + 1, "id": f"e{seq + 1}", "type": "turn_finished", "run_id": run_id, "ts": "2026-09-08T10:03:40Z", "exit_code": 0,
             "result_text": "Still running", **job, **provider},
        ]

    async def test_a_standalone_scheduled_run_before_the_edit_is_not_the_codex_cutoff(self) -> None:
        # The chat's scheduled job ran on its own thread between the second turn and the edited one;
        # the fork still has to happen at the chat thread's own last completed turn.
        base = self.events()
        events = [*base[:7], *self.standalone_job_run("job", 8, {"provider_thread_id": "job-thread", "provider_turn_id": "job-turn"}),
                  *[{**event, "seq": event["seq"] + 2, "id": f"e{event['seq'] + 2}"} for event in base[7:10]]]
        sess = self.write_events(events)
        sess.update(latest_event_seq=12, latest_agent_event_seq=12, last_read_agent_event_seq=12)
        server.CODEX_THREAD_SESSION_INDEX["thread-1"] = "chat"
        with patch.object(server, "fork_codex_thread", AsyncMock(return_value="forked-thread")) as fork, patch.object(
            server, "bind_forked_codex_thread", AsyncMock(side_effect=self.persisting_bind),
        ):
            result = await server.rewind_session("chat", rewind_request(expected_latest_seq=12))
        fork.assert_awaited_once_with("thread-1", sess, last_turn_id="turn-2")
        self.assertEqual(result["provider_rewind"], "codex_fork")

    async def test_removing_only_a_standalone_scheduled_run_leaves_the_codex_thread_alone(self) -> None:
        events = [*self.events()[:7], *self.standalone_job_run("job", 8, {"provider_thread_id": "job-thread", "provider_turn_id": "job-turn"})]
        sess = self.write_events(events)
        sess.update(latest_event_seq=9, latest_agent_event_seq=9, last_read_agent_event_seq=9)
        with patch.object(server, "fork_codex_thread", AsyncMock()) as fork:
            result = await server.rewind_session("chat", rewind_request(to_run_id="job", expected_latest_seq=9))
        fork.assert_not_awaited()
        self.assertIsNone(result["provider_rewind"])
        self.assertEqual(sess["codex_thread_id"], "thread-1")

    async def test_codex_rewind_forks_at_the_imported_native_turn_when_history_was_resumed(self) -> None:
        # Resumed history: the earlier turns are imported rows with the native id in provider_origin,
        # and the import's synthetic terminal has none. Editing the first real turn after it must fork
        # at the imported turn's id. The standalone job rows pin that the scan skips them, as the old
        # terminal lookup did.
        origin = {"provider": "codex", "session_id": "thread-1"}
        events = [
            {"seq": 1, "id": "e1", "type": "history_imported", "run_id": "import_a", "ts": "2026-09-08T10:00:00Z", "imported": True},
            {"seq": 2, "id": "e2", "type": "turn_started", "run_id": "import_a", "ts": "2026-09-08T10:00:01Z", "prompt": "Earlier question",
             "imported": True, "provider_origin": {**origin, "kind": "user", "turn_id": "imp-turn"}},
            {"seq": 3, "id": "e3", "type": "assistant_text", "run_id": "import_a", "ts": "2026-09-08T10:00:30Z", "text": "Earlier answer",
             "imported": True, "provider_origin": {**origin, "kind": "assistant", "turn_id": "imp-turn"}},
            {"seq": 4, "id": "e4", "type": "turn_finished", "run_id": "import_a", "ts": "2026-09-08T10:01:00Z", "imported": True},
            *self.standalone_job_run("job", 5, {"provider_thread_id": "job-thread", "provider_turn_id": "job-turn"}),
            {"seq": 7, "id": "e7", "type": "turn_started", "run_id": "edited", "ts": "2026-09-08T10:05:00Z", "prompt": "New question"},
            {"seq": 8, "id": "e8", "type": "assistant_text", "run_id": "edited", "ts": "2026-09-08T10:05:20Z", "text": "New answer"},
            {"seq": 9, "id": "e9", "type": "turn_finished", "run_id": "edited", "ts": "2026-09-08T10:05:30Z", "exit_code": 0,
             "provider_thread_id": "thread-1", "provider_turn_id": "new-turn"},
        ]
        sess = self.write_events(events)
        sess.update(latest_event_seq=9, latest_agent_event_seq=9, last_read_agent_event_seq=9)
        server.CODEX_THREAD_SESSION_INDEX["thread-1"] = "chat"
        with patch.object(server, "fork_codex_thread", AsyncMock(return_value="forked-thread")) as fork, patch.object(
            server, "bind_forked_codex_thread", AsyncMock(side_effect=self.persisting_bind),
        ):
            result = await server.rewind_session("chat", rewind_request(to_run_id="edited", expected_latest_seq=9))
        fork.assert_awaited_once_with("thread-1", sess, last_turn_id="imp-turn")
        self.assertEqual(result["provider_rewind"], "codex_fork")

    def test_codex_rewind_boundary_ignores_metadata_only_replay_rows(self) -> None:
        # A native-replay repair batch appended after newer real turns names an older turn; the
        # newest real completed turn stays the cutoff, as it did when only terminals were read.
        replay = {"type": "turn_started", "run_id": "import_b", "imported": True, "metadata_only": True, "prompt": "",
                  "provider_origin": {"provider": "codex", "session_id": "thread-1", "turn_id": "turn-1"}}
        prefix = [*self.events()[:10], {**replay, "seq": 11, "id": "e11"}]
        self.assertEqual(server.codex_rewind_fork_boundary(prefix, {"thread-1"}), "turn-3")

    async def test_a_standalone_scheduled_run_before_the_edit_is_not_the_claude_cutoff(self) -> None:
        base = self.events()
        events = [*base[:7], *self.standalone_job_run("job", 8, {"provider_session_id": "job-session"}),
                  *[{**event, "seq": event["seq"] + 2, "id": f"e{event['seq'] + 2}"} for event in base[7:10]]]
        sess = self.chat(latest_event_seq=12, latest_agent_event_seq=12, last_read_agent_event_seq=12)
        server.events_path("chat").write_text("".join(json.dumps({"session_id": "chat", **event}) + "\n" for event in events), encoding="utf-8")
        with self.claude_transcript():
            result = await server.rewind_session("chat", rewind_request(expected_latest_seq=12))
        self.assertEqual(result["provider_rewind"], "claude_fork")
        self.assertEqual(sess["fork_resume_session_at"], "second-uuid")

    def events_with_mailbox_wake_before_the_edit(self, provider: dict) -> list[dict]:
        # A mailbox wake turn read peer mail in the chat's own provider session between the second
        # turn and the edited one. Mail it marked read is never listed again, so a rewind that keeps
        # the turn in the timeline must keep it in the provider history too.
        wake = {"purpose": "chat_mailbox_wake", "provider_context_mode": "chat"}
        base = self.events()
        return [
            *base[:7],
            {"seq": 8, "id": "e8", "type": "turn_started", "run_id": "wake", "ts": "2026-09-08T10:03:30Z", "prompt": "", **wake},
            {"seq": 9, "id": "e9", "type": "turn_finished", "run_id": "wake", "ts": "2026-09-08T10:03:40Z", "exit_code": 0,
             "result_text": "Mail answer", **wake, **provider},
            *[{**event, "seq": event["seq"] + 2, "id": f"e{event['seq'] + 2}"} for event in base[7:10]],
        ]

    async def test_a_mailbox_wake_turn_before_the_edit_is_the_claude_cutoff(self) -> None:
        events = self.events_with_mailbox_wake_before_the_edit({"provider_session_id": "claude-parent"})
        sess = self.chat(latest_event_seq=12, latest_agent_event_seq=12, last_read_agent_event_seq=12)
        server.events_path("chat").write_text("".join(json.dumps({"session_id": "chat", **event}) + "\n" for event in events), encoding="utf-8")
        wake_reply = {"type": "assistant", "uuid": "wake-uuid", "timestamp": "2026-09-08T10:03:38Z",
                      "message": {"content": [{"type": "text", "text": "Mail answer"}]}}
        # The transcript has no row for the edited message, so the cutoff falls back to the last
        # completed reply.
        with self.claude_transcript(wake_reply):
            result = await server.rewind_session("chat", rewind_request(expected_latest_seq=12))
        self.assertEqual(result["provider_rewind"], "claude_fork")
        self.assertEqual(sess["fork_resume_session_at"], "wake-uuid")

    async def test_a_mailbox_wake_turn_before_the_edit_is_the_codex_cutoff(self) -> None:
        sess = self.write_events(self.events_with_mailbox_wake_before_the_edit(
            {"provider_thread_id": "thread-1", "provider_turn_id": "wake-turn"}))
        sess.update(latest_event_seq=12, latest_agent_event_seq=12, last_read_agent_event_seq=12)
        server.CODEX_THREAD_SESSION_INDEX["thread-1"] = "chat"
        with patch.object(server, "fork_codex_thread", AsyncMock(return_value="forked-thread")) as fork, patch.object(
            server, "bind_forked_codex_thread", AsyncMock(side_effect=self.persisting_bind),
        ):
            result = await server.rewind_session("chat", rewind_request(expected_latest_seq=12))
        fork.assert_awaited_once_with("thread-1", sess, last_turn_id="wake-turn")
        self.assertEqual(result["provider_rewind"], "codex_fork")

    async def test_codex_rewind_to_first_turn_resets_provider_thread(self) -> None:
        sess = self.chat(backend="codex", codex_instruction_hash="policy-hash", codex_instruction_version=3)
        server.CODEX_THREAD_SESSION_INDEX["thread-1"] = "chat"
        with patch.object(server, "fork_codex_thread", AsyncMock()) as fork:
            result = await server.rewind_session("chat", rewind_request(to_run_id="first"))
        fork.assert_not_awaited()
        self.assertEqual(result["provider_rewind"], "codex_reset")
        self.assertEqual((sess["codex_thread_id"], sess["session_id"]), (None, None))
        self.assertNotIn("codex_instruction_hash", sess)
        self.assertNotIn("codex_instruction_version", sess)
        self.assertEqual(server.CODEX_THREAD_SESSION_INDEX, {})
        self.assertEqual([(event["seq"], event["type"]) for event in self.stored_events()],
                         [(10, "_event_sequence_checkpoint"), (11, "history_rewound")])

    async def test_codex_provider_failures_leave_history_unchanged(self) -> None:
        self.chat(backend="codex", codex_thread_id="rotated-thread")
        with patch.object(server, "fork_codex_thread", AsyncMock()) as fork:
            await self.assertRewindRejected(rewind_request(), 409, "rewind_provider_unavailable")
        fork.assert_not_awaited()

        sess = self.chat(backend="codex")
        server.CODEX_THREAD_SESSION_INDEX["thread-1"] = "chat"
        with patch.object(server, "fork_codex_thread", AsyncMock(side_effect=RuntimeError("provider down"))), patch.object(server.logger, "warning") as warning:
            await self.assertRewindRejected(rewind_request(), 409, "rewind_provider_unavailable")
        # The client gets a generic message; the log keeps the cause.
        self.assertIn("provider down", str(warning.call_args))

        retire = AsyncMock(return_value=True)

        async def failing_bind(session_id, thread_id, *_args, **_kwargs):
            await server.STORE.save_provider_session(session_id, thread_id, server.BACKEND_CODEX)
            raise RuntimeError("bind failed")

        with patch.object(server, "fork_codex_thread", AsyncMock(return_value="forked-thread")), patch.object(
            server, "bind_forked_codex_thread", AsyncMock(side_effect=failing_bind),
        ), patch.object(server, "retire_or_record_failed_codex_fork", retire):
            await self.assertRewindRejected(rewind_request(), 409, "rewind_provider_unavailable")
        retire.assert_awaited_once_with("forked-thread")
        self.assertEqual((sess["codex_thread_id"], sess["session_id"]), ("thread-1", "thread-1"))
        self.assertEqual(server.CODEX_THREAD_SESSION_INDEX.get("thread-1"), "chat")

        # The fence could not be released: fail closed before binding.
        retire.reset_mock()
        with patch.object(server, "fork_codex_thread", AsyncMock(return_value="forked-thread")), patch.object(
            server, "forget_abandoned_fork_provider_thread", AsyncMock(return_value=False),
        ), patch.object(server, "bind_forked_codex_thread", AsyncMock()) as bind, patch.object(
            server, "retire_or_record_failed_codex_fork", retire,
        ):
            await self.assertRewindRejected(rewind_request(), 409, "rewind_provider_unavailable")
        bind.assert_not_awaited()
        retire.assert_awaited_once_with("forked-thread")
        self.assertEqual((sess["codex_thread_id"], sess["session_id"]), ("thread-1", "thread-1"))
        self.assertEqual(len(self.stored_events()), 10)

    async def test_a_repeated_rewind_for_the_already_removed_turn_replays_its_result(self) -> None:
        # The client's first request timed out on a slow hub tunnel after the server had rewound;
        # its retry names a turn that is gone, and must not be told the turn vanished.
        self.chat(backend="codex")
        server.CODEX_THREAD_SESSION_INDEX["thread-1"] = "chat"

        async def fork(*_args, **_kwargs):
            self.assertTrue(await server.persist_abandoned_fork_provider_thread("forked-thread"))
            return "forked-thread"

        with patch.object(server, "fork_codex_thread", AsyncMock(side_effect=fork)), patch.object(
            server, "bind_forked_codex_thread", AsyncMock(side_effect=self.persisting_bind),
        ):
            first = await server.rewind_session("chat", rewind_request())
        self.assertEqual([event["seq"] for event in self.stored_events()], [1, 2, 3, 4, 5, 6, 7, 10, 11])

        second = await server.rewind_session("chat", rewind_request(to_seq=8, expected_latest_seq=11))
        self.assertTrue(second["replayed"])
        self.assertEqual(
            (second["from_seq"], second["through_seq"], second["removed_events"], second["provider_rewind"]),
            (first["from_seq"], first["through_seq"], first["removed_events"], "codex_fork"),
        )
        # No second tombstone and no provider work: the history is as the first rewind left it.
        self.assertEqual([event["seq"] for event in self.stored_events()], [1, 2, 3, 4, 5, 6, 7, 10, 11])
        # A different edited-message seq is not that rewind.
        await self.assertRewindRejected(rewind_request(to_seq=9, expected_latest_seq=11), 409, "rewind_target_not_found")

        # Once a turn ran after the rewind the removed turn is genuinely gone.
        with server.events_path("chat").open("a", encoding="utf-8") as stream:
            stream.write(json.dumps({"session_id": "chat", "seq": 12, "id": "e12", "type": "turn_started", "run_id": "fourth",
                                     "ts": "2026-09-08T10:06:00Z", "prompt": "Later question"}) + "\n")
        await self.assertRewindRejected(rewind_request(expected_latest_seq=12), 409, "rewind_target_not_found")

    async def test_rewind_admission_rejections(self) -> None:
        self.chat()
        await self.assertRewindRejected(rewind_request(confirmed=False), 400, "rewind_confirmation_required")
        await self.assertRewindRejected(rewind_request(expected_latest_seq=None), 428, "latest_seq_required")
        stale = await self.assertRewindRejected(rewind_request(expected_latest_seq=9), 409, "stale_latest_seq")
        self.assertEqual(stale.detail["latest_seq"], 10)
        self.assertIn("latest_seq from GET /api/sessions/{id}", stale.detail["message"])
        await self.assertRewindRejected(rewind_request(to_run_id="missing"), 409, "rewind_target_not_found")
        server.BUSY_SESSIONS.add("chat")
        await self.assertRewindRejected(rewind_request(), 409, "session_busy")
        server.BUSY_SESSIONS.clear()
        server.QUEUED_TURNS["chat"] = [{"id": "queued"}]
        await self.assertRewindRejected(rewind_request(), 409, "turn_queue_not_empty")
        server.QUEUED_TURNS.clear()
        self.chat(backend="opencode")
        await self.assertRewindRejected(rewind_request(), 409, "rewind_unsupported_backend")
        self.chat()
        path = server.events_path("chat")
        path.write_text(path.read_text(encoding="utf-8").replace('"run_id": "third", "ts": "2026-09-08T10:04:00Z"',
                                                                 '"run_id": "third", "ts": "2026-09-08T10:04:00Z", "secure_peer_envelope_id": "env-1"'), encoding="utf-8")
        await self.assertRewindRejected(rewind_request(), 409, "rewind_cross_chat_history")
        with self.assertRaises(server.HTTPException) as missing:
            await server.rewind_session("absent", rewind_request())
        self.assertEqual(missing.exception.status_code, 404)
        self.assertEqual(len(self.stored_events()), 10)

    async def test_expected_latest_seq_is_the_durable_file_tail_not_session_metadata(self) -> None:
        # Provider status rows and turn checkpoints can sit above
        # sessions.json's latest_event_seq; the client saw them, so the file
        # tail is the value it must echo back.
        self.chat(latest_event_seq=8)
        await self.assertRewindRejected(rewind_request(expected_latest_seq=8), 409, "stale_latest_seq")
        result = await server.rewind_session("chat", rewind_request(to_run_id="first", expected_latest_seq=10))
        self.assertEqual((result["from_seq"], result["through_seq"]), (1, 10))

    async def test_codex_admission_wait_is_retried_then_succeeds(self) -> None:
        sess = self.chat(backend="codex")
        waiting = server.TransientAdmissionWait(409, "Refreshing Codex sign-in. Wait, then retry.")
        fork = AsyncMock(side_effect=[waiting, waiting, "forked-thread"])
        with patch.object(server, "fork_codex_thread", fork), patch.object(
            server, "bind_forked_codex_thread", AsyncMock(side_effect=self.persisting_bind),
        ):
            result = await server.rewind_session("chat", rewind_request())
        self.assertEqual(result["provider_rewind"], "codex_fork")
        self.assertEqual(fork.await_count, 3)
        self.assertEqual(server.prepare_codex_login_turn.await_count, 3)
        self.assertEqual(sess["codex_thread_id"], "forked-thread")

    async def test_codex_admission_wait_beyond_budget_is_a_busy_409(self) -> None:
        self.chat(backend="codex")
        waiting = server.TransientAdmissionWait(409, "Refreshing Codex sign-in. Wait, then retry.")
        with patch.object(server, "fork_codex_thread", AsyncMock(side_effect=waiting)) as fork, patch.object(
            server, "bind_forked_codex_thread", AsyncMock(),
        ) as bind:
            busy = await self.assertRewindRejected(rewind_request(), 409, "rewind_provider_busy")
        self.assertEqual(busy.detail, {
            "code": "rewind_provider_busy",
            "message": "Refreshing Codex sign-in. Wait, then retry.",
            "retry_after_seconds": 5,
        })
        self.assertEqual(fork.await_count, server.REWIND_ADMISSION_RETRY_ATTEMPTS)
        bind.assert_not_awaited()
        self.assertEqual(len(self.stored_events()), 10)
        self.assertEqual(self.sessions["chat"]["codex_thread_id"], "thread-1")

    async def test_codex_admission_wait_during_bind_retires_fork_and_retries(self) -> None:
        sess = self.chat(backend="codex")
        waiting = server.TransientAdmissionWait(409, "Refreshing Codex sign-in. Wait, then retry.")
        retire = AsyncMock(return_value=True)
        attempts: list[str] = []

        async def bind_waits_once(session_id, thread_id, bound_sess, **kwargs):
            attempts.append(thread_id)
            if len(attempts) == 1:
                raise waiting
            return await self.persisting_bind(session_id, thread_id, bound_sess, **kwargs)

        with patch.object(server, "fork_codex_thread", AsyncMock(return_value="forked-thread")) as fork, patch.object(
            server, "bind_forked_codex_thread", AsyncMock(side_effect=bind_waits_once),
        ), patch.object(server, "retire_or_record_failed_codex_fork", retire):
            result = await server.rewind_session("chat", rewind_request())
        self.assertEqual(result["provider_rewind"], "codex_fork")
        self.assertEqual(fork.await_count, 2)
        retire.assert_awaited_once_with("forked-thread")
        self.assertEqual((sess["codex_thread_id"], sess["session_id"]), ("forked-thread", "forked-thread"))
        self.assertEqual(server.CODEX_THREAD_SESSION_INDEX, {"forked-thread": "chat"})

    async def test_successive_codex_rewinds_accept_cutoffs_from_ancestor_threads(self) -> None:
        # This chat already lives on thread-1 after an earlier fork; run
        # "first" completed on the ancestor thread-0.
        sess = self.chat(backend="codex", codex_thread_lineage=["thread-0"])
        path = server.events_path("chat")
        events = [{"session_id": "chat", **event} for event in self.events()]
        events[2]["provider_thread_id"] = "thread-0"
        path.write_text("".join(json.dumps(event) + "\n" for event in events), encoding="utf-8")
        fork = AsyncMock(side_effect=["thread-2", "thread-3"])
        with patch.object(server, "fork_codex_thread", fork), patch.object(
            server, "bind_forked_codex_thread", AsyncMock(side_effect=self.persisting_bind),
        ):
            first = await server.rewind_session("chat", rewind_request(to_run_id="third"))
            self.assertEqual(fork.await_args_list[-1].args[0], "thread-1")
            self.assertEqual(fork.await_args_list[-1].kwargs, {"last_turn_id": "turn-2"})
            self.assertEqual(sess["codex_thread_lineage"], ["thread-0", "thread-1"])
            latest = server.last_event_seq_from_file(path)
            second = await server.rewind_session("chat", rewind_request(to_run_id="second", expected_latest_seq=latest))
        self.assertEqual((first["provider_rewind"], second["provider_rewind"]), ("codex_fork", "codex_fork"))
        # The second cutoff is turn-1, recorded on ancestor thread-0, forked
        # from the current thread-2 because forks keep ancestor turn ids.
        self.assertEqual(fork.await_args_list[-1].args[0], "thread-2")
        self.assertEqual(fork.await_args_list[-1].kwargs, {"last_turn_id": "turn-1"})
        self.assertEqual(sess["codex_thread_id"], "thread-3")
        self.assertEqual(sess["codex_thread_lineage"], ["thread-0", "thread-1", "thread-2"])
        self.assertEqual([event["seq"] for event in self.stored_events()], [1, 2, 3, 11, 12])
        # A reset forgets the lineage along with the thread.
        latest = server.last_event_seq_from_file(path)
        with patch.object(server, "fork_codex_thread", AsyncMock()) as reset_fork:
            reset = await server.rewind_session("chat", rewind_request(to_run_id="first", expected_latest_seq=latest))
        reset_fork.assert_not_awaited()
        self.assertEqual(reset["provider_rewind"], "codex_reset")
        self.assertNotIn("codex_thread_lineage", sess)


class CursorRewindTests(CursorFixture, RewindFixture):
    """A Cursor conversation is a store that keeps every earlier root; a rewind resumes a copy from one."""

    # What a fork's memory names before a rewind: every turn of the parent.
    SEED = "[AgentsDock memory fork]\nUser:\nEarlier question\nUser:\nSecond question\nUser:\nThird question"

    def setUp(self) -> None:
        RewindFixture.setUp(self)
        CursorFixture.setUp(self)
        # Per run id: fields of its process_started row (no entry: the CLI never started), and of its turn_started row.
        self.started: dict[str, dict] = {}
        self.turns: dict[str, dict] = {}
        self.before_first_turn: list[dict] = []
        # Per run id: fields of the process_started row of the turn's retry, a second start of the CLI.
        self.retried: dict[str, dict] = {}

    def events(self):
        rows = list(self.before_first_turn)
        for event in super().events():
            if event["type"] == "turn_started":
                rows.append({**event, **self.turns.get(event["run_id"], {})})
                if event["run_id"] in self.started:
                    rows.append({"type": "process_started", "run_id": event["run_id"], "backend": "cursor", "ts": event["ts"],
                                 **self.started[event["run_id"]]})
            else:
                if event["type"] == "turn_finished" and event["run_id"] in self.retried:
                    rows.append({"type": "process_started", "run_id": event["run_id"], "backend": "cursor", "ts": event["ts"],
                                 **self.retried[event["run_id"]]})
                rows.append(event)
        return [{**event, "seq": seq, "id": f"e{seq}"} for seq, event in enumerate(rows, 1)]

    def conversation(self, *prompts: str, provider_id: str = "native-cursor", memory: str | None = None) -> dict[int, str]:
        """A store holding these prompts as the server's own builder sends them; the first opens the conversation."""
        directory, _transcript = self.fixture(provider_id)
        return store_conversation(directory, [
            cursor_provider_envelope(prompt, memory=memory, resumed=bool(number)) for number, prompt in enumerate(prompts)
        ])

    def cursor_chat(self, provider_id: str | None = "native-cursor", **overrides) -> dict:
        return self.chat(backend="cursor", cwd=str(self.cwd), cursor_session_id=provider_id, session_id=provider_id,
                         cursor_instruction_hash="policy-hash", cursor_instruction_version=3, **overrides)

    def request(self, run_id: str):
        return rewind_request(to_run_id=run_id, expected_latest_seq=self.stored_events()[-1]["seq"])

    def stores(self) -> set[str]:
        return {path.name for path in self.config.glob("chats/*/*")}

    def next_prompt(self, sess: dict) -> str:
        """What the chat's next turn sends to Cursor."""
        return server.build_cursor_provider_prompt("chat", sess, "Next question", self.state / "manifest.json")[0]

    async def assertChatUnchanged(self, run_id: str, code: str, provider_id: str = "native-cursor") -> None:
        sess = self.cursor_chat(provider_id)
        before, stores = self.stored_events(), self.stores()
        await self.assertRewindRejected(self.request(run_id), 409, code)
        self.assertEqual((sess["cursor_session_id"], sess["session_id"], sess["cursor_instruction_hash"]),
                         (provider_id, provider_id, "policy-hash"))
        self.assertEqual((self.stored_events(), self.stores()), (before, stores))

    async def test_cursor_rewind_resumes_a_copy_from_the_root_the_run_recorded(self) -> None:
        roots = self.conversation("Earlier question", "Second question", "Third question")
        self.started = {"first": {"cursor_root_blob_id": ""}, "second": {"cursor_root_blob_id": roots[4]},
                        "third": {"cursor_root_blob_id": roots[6]}}
        sess = self.cursor_chat()

        result = await server.rewind_session("chat", self.request("third"))

        self.assertEqual({key: result[key] for key in ("from_seq", "removed_events", "provider_rewind")},
                         {"from_seq": 10, "removed_events": 4, "provider_rewind": "cursor_fork"})
        copy_id = sess["cursor_session_id"]
        self.assertEqual((sess["session_id"], self.stores()), (copy_id, {"native-cursor", copy_id}))
        self.assertEqual(cursor_history.latest_root_blob_id(copy_id, str(self.cwd)), roots[6])
        # The conversation the chat left is intact and still resumable outside it.
        self.assertEqual(cursor_history.latest_root_blob_id("native-cursor", str(self.cwd)), roots[8])
        self.assertNotIn("cursor_instruction_hash", sess)
        self.assertNotIn("cursor_instruction_version", sess)
        self.assertEqual((self.stored_events()[-1]["type"], self.stored_events()[-1]["provider_rewind"]), ("history_rewound", "cursor_fork"))

        # The adopted copy holds every root, so an earlier turn's record still resolves in it.
        await server.rewind_session("chat", self.request("second"))
        self.assertNotIn(sess["cursor_session_id"], {"native-cursor", copy_id})
        self.assertEqual(cursor_history.latest_root_blob_id(sess["cursor_session_id"], str(self.cwd)), roots[4])

    def cursor_chat_with_a_cached_goal(self) -> None:
        """A Cursor chat of three turns, and goal state the server cached from its conversation."""
        roots = self.conversation("Earlier question", "Second question", "Third question")
        self.started = {"first": {"cursor_root_blob_id": ""}, "second": {"cursor_root_blob_id": roots[4]},
                        "third": {"cursor_root_blob_id": roots[6]}}
        self.cursor_chat()
        for cache in (server.CURSOR_GOAL_PROJECTIONS, server.CURSOR_GOAL_PENDING):
            cache["chat"] = {"objective": "Earlier goal"}
            self.addCleanup(cache.pop, "chat", None)

    def cached_goal(self) -> tuple:
        return server.CURSOR_GOAL_PROJECTIONS.get("chat"), server.CURSOR_GOAL_PENDING.get("chat")

    async def test_a_cursor_rewind_clears_the_cached_goal_before_its_tombstone(self) -> None:
        self.cursor_chat_with_a_cached_goal()
        cached_at_tombstone = []
        append_event = server.append_event

        async def recording_append_event(session_id, event_type, *args, **kwargs):
            if event_type == "history_rewound":
                cached_at_tombstone.append(self.cached_goal())
            return await append_event(session_id, event_type, *args, **kwargs)

        with patch.object(server, "append_event", recording_append_event):
            await server.rewind_session("chat", self.request("third"))

        self.assertEqual(cached_at_tombstone, [(None, None)])

    async def test_a_cancelled_cursor_rewind_still_clears_the_cached_goal(self) -> None:
        self.cursor_chat_with_a_cached_goal()
        # The rewind itself is cancelled (a server that shuts down) while it prunes the chat's pins, after the timeline was cut.
        with patch.object(server, "timeline_pin_file_call", AsyncMock(side_effect=asyncio.CancelledError)), \
                self.assertRaises(asyncio.CancelledError):
            await server.rewind_session("chat", self.request("third"))

        self.assertEqual(self.cached_goal(), (None, None))

    async def test_a_retried_turn_is_rewound_to_the_root_of_its_first_start(self) -> None:
        roots = self.conversation("Earlier question", "Second question", "Third question")
        self.started = {"first": {"cursor_root_blob_id": ""}, "second": {"cursor_root_blob_id": roots[4]},
                        "third": {"cursor_root_blob_id": roots[6]}}
        # The second turn was retried after the CLI had stored its prompt; the retry recorded that root.
        self.retried = {"second": {"cursor_root_blob_id": roots[5]}}
        sess = self.cursor_chat()
        # The turn after it: the conversation keeps everything both starts added.
        await server.rewind_session("chat", self.request("third"))
        self.assertEqual(cursor_history.latest_root_blob_id(sess["cursor_session_id"], str(self.cwd)), roots[6])
        # The turn itself: the conversation from before its prompt.
        await server.rewind_session("chat", self.request("second"))
        self.assertEqual(cursor_history.latest_root_blob_id(sess["cursor_session_id"], str(self.cwd)), roots[4])

    async def test_cursor_rewind_to_the_run_that_began_the_conversation_starts_a_new_one(self) -> None:
        roots = self.conversation("Earlier question", "Second question", "Third question")
        self.started = {"first": {"cursor_root_blob_id": ""}, "second": {"cursor_root_blob_id": roots[4]},
                        "third": {"cursor_root_blob_id": roots[6]}}
        sess = self.cursor_chat()
        result = await server.rewind_session("chat", self.request("first"))
        self.assertEqual(result["provider_rewind"], "cursor_reset")
        self.assertEqual((sess["cursor_session_id"], sess["session_id"]), (None, None))
        self.assertNotIn("cursor_instruction_hash", sess)
        self.assertEqual(self.stores(), {"native-cursor"})

    async def test_removed_turns_whose_cli_never_started_do_not_decide_the_cursor_conversation(self) -> None:
        roots = self.conversation("Earlier question", "Second question")
        # Only such turns are removed: the conversation already matches what stays.
        self.started = {"first": {"cursor_root_blob_id": ""}, "second": {"cursor_root_blob_id": roots[4]}}
        sess = self.cursor_chat()
        result = await server.rewind_session("chat", self.request("third"))
        self.assertEqual((result["provider_rewind"], sess["cursor_session_id"], sess["cursor_instruction_hash"]),
                         (None, "native-cursor", "policy-hash"))
        self.assertEqual(self.stores(), {"native-cursor"})

        # A later removed run did start: the root it recorded is the conversation before both.
        self.started = {"first": {"cursor_root_blob_id": ""}, "third": {"cursor_root_blob_id": roots[4]}}
        sess = self.cursor_chat()
        result = await server.rewind_session("chat", self.request("second"))
        self.assertEqual(result["provider_rewind"], "cursor_fork")
        self.assertEqual(cursor_history.latest_root_blob_id(sess["cursor_session_id"], str(self.cwd)), roots[4])

    async def test_cursor_rewind_after_cwd_switch_places_rewound_copy_in_new_cwd_bucket(self) -> None:
        import hashlib
        import os

        roots = self.conversation("Earlier question", "Second question", "Third question")
        self.started = {"first": {"cursor_root_blob_id": ""}, "second": {"cursor_root_blob_id": roots[4]},
                        "third": {"cursor_root_blob_id": roots[6]}}
        dir_a = self.cwd
        dir_b = self.root / "workspace-b"
        dir_b.mkdir()
        sess = self.cursor_chat(cursor_session_cwd=os.path.realpath(dir_a))
        sess["cwd"] = str(dir_b)

        result = await server.rewind_session("chat", self.request("third"))

        self.assertEqual(result["provider_rewind"], "cursor_fork")
        copy_id = sess["cursor_session_id"]
        real_b = os.path.realpath(dir_b)
        bucket_b = hashlib.md5(real_b.encode(), usedforsecurity=False).hexdigest()
        copy_dir = self.config / "chats" / bucket_b / copy_id
        self.assertTrue((copy_dir / "store.db").is_file())
        self.assertEqual(json.loads((copy_dir / "meta.json").read_text())["cwd"], real_b)
        self.assertEqual(sess["cursor_session_cwd"], real_b)
        self.assertEqual(cursor_history.latest_root_blob_id(copy_id, str(dir_b)), roots[6])
        self.assertTrue(cursor_history.has_blob(copy_id, str(dir_b), roots[4]))

    async def test_a_rewind_keeps_the_interrupted_sub_agents_only_with_the_conversation_that_started_them(self) -> None:
        cut_off = [{"agent_id": "agent-a", "description": "Scan the server", "kind": "generalPurpose"}]
        roots = self.conversation("Earlier question", "Second question")
        self.started = {"first": {"cursor_root_blob_id": ""}, "second": {"cursor_root_blob_id": roots[4]}}
        # Only a turn whose CLI never started is removed: the chat stays in its conversation.
        sess = self.cursor_chat(
            cursor_interrupted_subagents=cut_off,
            cursor_interrupted_subagents_run_id="run-a",
            cursor_interrupted_subagents_noted_run_id="run-prev",
        )
        await server.rewind_session("chat", self.request("third"))
        self.assertEqual(sess["cursor_interrupted_subagents"], cut_off)
        self.assertEqual(sess["cursor_interrupted_subagents_run_id"], "run-a")
        self.assertEqual(sess["cursor_interrupted_subagents_noted_run_id"], "run-prev")
        # A copy of the conversation, then no conversation: when no interrupted sub-agents exist in the
        # kept prefix, the copy starts clean without stale records.
        for target, provider_rewind in (("second", "cursor_fork"), ("first", "cursor_reset")):
            sess = self.cursor_chat(
                cursor_interrupted_subagents=cut_off,
                cursor_interrupted_subagents_run_id="run-a",
                cursor_interrupted_subagents_noted_run_id="run-prev",
            )
            result = await server.rewind_session("chat", self.request(target))
            self.assertEqual(result["provider_rewind"], provider_rewind)
            self.assertNotIn("cursor_interrupted_subagents", sess)
            self.assertNotIn("cursor_interrupted_subagents_run_id", sess)
            self.assertNotIn("cursor_interrupted_subagents_noted_run_id", sess)

    def _create_subagent_store(
        self,
        agent_id: str,
        call_id: str,
        parent_id: str = "native-cursor",
        transcript_rows: list[dict] | None = None,
    ) -> tuple[Path, Path]:
        import hashlib
        import sqlite3
        real_cwd = str(Path(self.cwd).resolve())
        bucket = self.config / "chats" / hashlib.md5(real_cwd.encode(), usedforsecurity=False).hexdigest()
        store_dir = bucket / agent_id
        store_dir.mkdir(parents=True, exist_ok=True)
        with sqlite3.connect(store_dir / "store.db") as db:
            db.execute("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT)")
            db.execute("CREATE TABLE blobs(id TEXT PRIMARY KEY, data BLOB)")
            db.execute(
                "INSERT INTO meta VALUES ('0', ?)",
                (json.dumps({
                    "agentId": agent_id,
                    "latestRootBlobId": "root-1",
                    "subagentInfo": {
                        "parentAgentId": parent_id,
                        "rootParentAgentId": parent_id,
                        "toolCallId": call_id,
                        "typeName": "generalPurpose",
                    },
                }).encode().hex(),),
            )
            db.execute("INSERT INTO blobs VALUES ('root-1', ?)", (b"payload",))
        transcript = (
            cursor_history.data_root(real_cwd) / "projects" / cursor_history.project_slug(real_cwd)
            / "agent-transcripts" / parent_id / "subagents" / f"{agent_id}.jsonl"
        )
        transcript.parent.mkdir(parents=True, exist_ok=True)
        transcript.write_text(
            "".join(json.dumps(row) + "\n" for row in (transcript_rows or [
                {"role": "user", "message": {"content": [{"type": "text", "text": "<user_query>\nScan\n</user_query>"}]}},
                {"role": "assistant", "message": {"content": [{"type": "tool_use", "name": "Read", "input": {"path": "app.py"}}]}},
            ])),
            encoding="utf-8",
        )
        return store_dir, transcript

    async def test_cursor_fork_copies_and_reparents_interrupted_subagents_for_resume(self) -> None:
        roots = self.conversation("Earlier question", "Second question")
        self.started = {"first": {"cursor_root_blob_id": ""}, "second": {"cursor_root_blob_id": roots[4]}}
        sess = self.cursor_chat()
        # Rewrite the stored event log so Turn 1 (`first`) ended stopped with an open `task` call.
        events = [
            {"seq": 1, "type": "turn_started", "run_id": "first", "backend": "cursor", "prompt": "Earlier question"},
            {"seq": 2, "type": "process_started", "run_id": "first", "backend": "cursor", "cwd": str(self.cwd), "cursor_root_blob_id": ""},
            {"seq": 3, "type": "tool_started", "run_id": "first", "backend": "cursor",
             "tool": {"id": "call-a", "name": "task", "input": {"description": "Scan the server"}}},
            {"seq": 4, "type": "tool_finished", "run_id": "first", "backend": "cursor", "tool_id": "call-a",
             "output": server.CURSOR_TOOL_STOPPED_OUTPUT, "exit_code": 1},
            {"seq": 5, "type": "turn_finished", "run_id": "first", "backend": "cursor", "stopped": True},
            {"seq": 6, "type": "turn_started", "run_id": "second", "backend": "cursor", "prompt": "Second question"},
            {"seq": 7, "type": "process_started", "run_id": "second", "backend": "cursor", "cwd": str(self.cwd), "cursor_root_blob_id": roots[4]},
            {"seq": 8, "type": "turn_finished", "run_id": "second", "backend": "cursor", "exit_code": 0},
        ]
        server.events_path("chat").write_text("".join(json.dumps(e) + "\n" for e in events), encoding="utf-8")
        sess["latest_event_seq"] = 8
        _orig_dir, orig_tx = self._create_subagent_store("agent-orig", "call-a")

        result = await server.rewind_session("chat", self.request("second"))
        self.assertEqual(result["provider_rewind"], "cursor_fork")
        copy_parent_id = sess["cursor_session_id"]
        self.assertNotEqual(copy_parent_id, "native-cursor")
        interrupted = sess.get("cursor_interrupted_subagents")
        self.assertIsInstance(interrupted, list)
        self.assertEqual(len(interrupted), 1)
        copy_sub_id = interrupted[0]["agent_id"]
        self.assertNotEqual(copy_sub_id, "agent-orig")
        self.assertEqual(interrupted[0]["description"], "Scan the server")
        self.assertEqual(interrupted[0]["kind"], "generalPurpose")
        # S3: step text is computed freshly at prompt-build time, never persisted in sessions.json.
        self.assertNotIn("completed_steps", interrupted[0])
        self.assertEqual(
            cursor_history.subagent_progress_summary(copy_sub_id, str(self.cwd))["completed_steps"],
            ["Read: app.py"],
        )
        self.assertEqual(sess["cursor_subagent_aliases"], {"agent-orig": copy_sub_id})

        # Copied store is reparented to the forked parent conversation and keeps its transcript + original intact.
        import hashlib
        import sqlite3
        real_cwd = str(Path(self.cwd).resolve())
        bucket = self.config / "chats" / hashlib.md5(real_cwd.encode(), usedforsecurity=False).hexdigest()
        with sqlite3.connect(bucket / copy_sub_id / "store.db") as db:
            meta = json.loads(bytes.fromhex(db.execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))
        self.assertEqual(meta["agentId"], copy_sub_id)
        self.assertEqual(meta["subagentInfo"]["parentAgentId"], copy_parent_id)
        self.assertEqual(meta["subagentInfo"]["rootParentAgentId"], copy_parent_id)
        self.assertEqual(meta["subagentInfo"]["toolCallId"], "call-a")
        copied_tx = (
            cursor_history.data_root(real_cwd) / "projects" / cursor_history.project_slug(real_cwd)
            / "agent-transcripts" / copy_parent_id / "subagents" / f"{copy_sub_id}.jsonl"
        )
        self.assertTrue(copied_tx.is_file())
        self.assertEqual(copied_tx.read_text(encoding="utf-8"), orig_tx.read_text(encoding="utf-8"))

        # Rewinding further back to Turn 1 (`cursor_reset`) clears both interrupted sub-agents and aliases.
        reset_result = await server.rewind_session("chat", self.request("first"))
        self.assertEqual(reset_result["provider_rewind"], "cursor_reset")
        self.assertNotIn("cursor_interrupted_subagents", sess)
        self.assertNotIn("cursor_subagent_aliases", sess)

    async def test_cursor_fork_preserves_unresumable_interrupted_subagent_without_store(self) -> None:
        roots = self.conversation("Earlier question", "Second question")
        self.started = {"first": {"cursor_root_blob_id": ""}, "second": {"cursor_root_blob_id": roots[4]}}
        sess = self.cursor_chat()
        events = [
            {"seq": 1, "type": "turn_started", "run_id": "first", "backend": "cursor", "prompt": "Earlier question"},
            {"seq": 2, "type": "process_started", "run_id": "first", "backend": "cursor", "cwd": str(self.cwd), "cursor_root_blob_id": ""},
            {"seq": 3, "type": "tool_started", "run_id": "first", "backend": "cursor",
             "tool": {"id": "call-early", "name": "task", "input": {"description": "Early background worker"}}},
            {"seq": 4, "type": "tool_finished", "run_id": "first", "backend": "cursor", "tool_id": "call-early",
             "output": json.dumps({"agentId": "agent-deleted", "isBackground": True}), "exit_code": 0},
            {"seq": 5, "type": "turn_finished", "run_id": "first", "backend": "cursor", "stopped": True},
            {"seq": 6, "type": "turn_started", "run_id": "second", "backend": "cursor", "prompt": "Second question"},
            {"seq": 7, "type": "process_started", "run_id": "second", "backend": "cursor", "cwd": str(self.cwd), "cursor_root_blob_id": roots[4]},
            {"seq": 8, "type": "turn_finished", "run_id": "second", "backend": "cursor", "exit_code": 0},
        ]
        server.events_path("chat").write_text("".join(json.dumps(e) + "\n" for e in events), encoding="utf-8")
        sess["latest_event_seq"] = 8

        result = await server.rewind_session("chat", self.request("second"))
        self.assertEqual(result["provider_rewind"], "cursor_fork")
        self.assertEqual(
            sess.get("cursor_interrupted_subagents"),
            [{"agent_id": "agent-deleted", "description": "Early background worker", "kind": None, "resumable": False}],
        )
        self.assertEqual(sess.get("cursor_interrupted_subagents_run_id"), "first")

    async def test_cursor_fork_rewinds_resumed_subagent_store_and_truncates_transcript(self) -> None:
        """S6: T1 stopped -> T2 resumed sub-agent -> Edit T2 rewinds copied store & truncates transcript to T1."""
        import hashlib
        import sqlite3

        roots = self.conversation("Earlier question", "Second question")
        sess = self.cursor_chat()
        real_cwd = str(Path(self.cwd).resolve())
        bucket = self.config / "chats" / hashlib.md5(real_cwd.encode(), usedforsecurity=False).hexdigest()
        store_dir = bucket / "agent-resumed"
        store_dir.mkdir(parents=True, exist_ok=True)

        # Build a realistic 2-run sub-agent store (Run 0 = T1 interrupted, Run 1 = T2 resumed & completed).
        blobs: dict[str, bytes] = {}

        def add_msg(msg: dict) -> bytes:
            raw = json.dumps(msg).encode("utf-8")
            bid = hashlib.sha256(raw).hexdigest()
            blobs[bid] = raw
            return b"\x0a\x20" + bytes.fromhex(bid)

        def add_root(entries: list[bytes]) -> str:
            raw = b"".join(entries)
            bid = hashlib.sha256(raw).hexdigest()
            blobs[bid] = raw
            return bid

        m_sys = add_msg({"role": "system", "content": "sys"})
        m_u1 = add_msg({"role": "user", "content": [{"type": "text", "text": "<user_query>\nRun 1 work\n</user_query>"}]})
        m_a1 = add_msg({"role": "assistant", "content": [{"type": "tool-call", "toolCallId": "tc-alpha", "toolName": "Read", "args": {"path": "alpha.txt"}}]})
        m_t1 = add_msg({"role": "tool", "content": [{"type": "tool-result", "toolCallId": "tc-alpha", "result": "ok"}]})
        t1_root = add_root([m_sys, m_u1, m_a1, m_t1])
        m_u2 = add_msg({"role": "user", "content": [{"type": "text", "text": "<user_query>\nRun 2 work\n</user_query>"}]})
        m_a2 = add_msg({"role": "assistant", "content": [{"type": "text", "text": "Finished beta.txt"}]})
        t2_root = add_root([m_sys, m_u1, m_a1, m_t1, m_u2, m_a2])

        with sqlite3.connect(store_dir / "store.db") as db:
            db.execute("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT)")
            db.execute("CREATE TABLE blobs(id TEXT PRIMARY KEY, data BLOB)")
            db.execute(
                "INSERT INTO meta VALUES ('0', ?)",
                (json.dumps({
                    "agentId": "agent-resumed",
                    "latestRootBlobId": t2_root,
                    "subagentInfo": {
                        "parentAgentId": "native-cursor",
                        "rootParentAgentId": "native-cursor",
                        "toolCallId": "call-a",
                        "typeName": "generalPurpose",
                    },
                }).encode().hex(),),
            )
            for bid, data in blobs.items():
                db.execute("INSERT INTO blobs VALUES (?, ?)", (bid, data))

        orig_tx = (
            cursor_history.data_root(real_cwd) / "projects" / cursor_history.project_slug(real_cwd)
            / "agent-transcripts" / "native-cursor" / "subagents" / "agent-resumed.jsonl"
        )
        orig_tx.parent.mkdir(parents=True, exist_ok=True)
        orig_tx.write_text(
            "".join(json.dumps(row) + "\n" for row in [
                {"role": "user", "message": {"content": [{"type": "text", "text": "<user_query>\nRun 1 work\n</user_query>"}]}},
                {"role": "assistant", "message": {"content": [{"type": "tool_use", "name": "Read", "input": {"path": "alpha.txt"}}]}},
                {"role": "user", "message": {"content": [{"type": "text", "text": "<user_query>\nRun 2 work\n</user_query>"}]}},
                {"role": "assistant", "message": {"content": [{"type": "tool_use", "name": "Read", "input": {"path": "beta.txt"}}]}},
                {"role": "assistant", "message": {"content": [{"type": "text", "text": "Finished beta.txt"}]}},
            ]),
            encoding="utf-8",
        )

        events = [
            {"seq": 1, "type": "turn_started", "run_id": "first", "backend": "cursor", "prompt": "Earlier question"},
            {"seq": 2, "type": "process_started", "run_id": "first", "backend": "cursor", "cwd": str(self.cwd), "cursor_root_blob_id": ""},
            {"seq": 3, "type": "tool_started", "run_id": "first", "backend": "cursor",
             "tool": {"id": "call-a", "name": "task", "input": {"description": "Read alpha"}}},
            {"seq": 4, "type": "tool_finished", "run_id": "first", "backend": "cursor", "tool_id": "call-a",
             "output": server.CURSOR_TOOL_STOPPED_OUTPUT, "exit_code": 1},
            {"seq": 5, "type": "turn_finished", "run_id": "first", "backend": "cursor", "stopped": True},
            {"seq": 6, "type": "turn_started", "run_id": "second", "backend": "cursor", "prompt": "Second question"},
            {"seq": 7, "type": "process_started", "run_id": "second", "backend": "cursor", "cwd": str(self.cwd), "cursor_root_blob_id": roots[4]},
            {"seq": 8, "type": "tool_started", "run_id": "second", "backend": "cursor",
             "tool": {"id": "call-b", "name": "task", "input": {"description": "Continue", "resume": "agent-resumed"}}},
            {"seq": 9, "type": "tool_finished", "run_id": "second", "backend": "cursor", "tool_id": "call-b", "exit_code": 0, "output": "ok"},
            {"seq": 10, "type": "turn_finished", "run_id": "second", "backend": "cursor", "exit_code": 0},
        ]
        server.events_path("chat").write_text("".join(json.dumps(e) + "\n" for e in events), encoding="utf-8")
        sess["latest_event_seq"] = 10

        result = await server.rewind_session("chat", self.request("second"))
        self.assertEqual(result["provider_rewind"], "cursor_fork")
        copy_parent_id = sess["cursor_session_id"]
        copy_sub_id = sess["cursor_interrupted_subagents"][0]["agent_id"]

        # Copied store must be rewound to t1_root (forgetting deleted T2!).
        with sqlite3.connect(bucket / copy_sub_id / "store.db") as db:
            meta = json.loads(bytes.fromhex(db.execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))
        self.assertEqual(meta["latestRootBlobId"], t1_root)
        # Copied transcript must contain ONLY Run 0 (alpha.txt), NOT deleted T2's Run 1 (beta.txt).
        copied_tx = (
            cursor_history.data_root(real_cwd) / "projects" / cursor_history.project_slug(real_cwd)
            / "agent-transcripts" / copy_parent_id / "subagents" / f"{copy_sub_id}.jsonl"
        )
        copied_text = copied_tx.read_text(encoding="utf-8")
        self.assertIn("alpha.txt", copied_text)
        self.assertNotIn("beta.txt", copied_text)
        progress = cursor_history.subagent_progress_summary(copy_sub_id, str(self.cwd))
        self.assertEqual(progress["completed_steps"], ["Read: alpha.txt"])

    async def test_cursor_fork_rolls_back_copied_subagents_when_truncation_fails(self) -> None:
        roots = self.conversation("Earlier question", "Second question")
        sess = self.cursor_chat()
        events = [
            {"seq": 1, "type": "turn_started", "run_id": "first", "backend": "cursor", "prompt": "Earlier question"},
            {"seq": 2, "type": "process_started", "run_id": "first", "backend": "cursor", "cwd": str(self.cwd), "cursor_root_blob_id": ""},
            {"seq": 3, "type": "tool_started", "run_id": "first", "backend": "cursor",
             "tool": {"id": "call-a", "name": "task", "input": {"description": "Scan the server"}}},
            {"seq": 4, "type": "turn_stopped", "run_id": "first", "backend": "cursor"},
            {"seq": 5, "type": "turn_started", "run_id": "second", "backend": "cursor", "prompt": "Second question"},
            {"seq": 6, "type": "process_started", "run_id": "second", "backend": "cursor", "cwd": str(self.cwd), "cursor_root_blob_id": roots[4]},
            {"seq": 7, "type": "turn_finished", "run_id": "second", "backend": "cursor", "exit_code": 0},
        ]
        server.events_path("chat").write_text("".join(json.dumps(e) + "\n" for e in events), encoding="utf-8")
        sess["latest_event_seq"] = 7
        self._create_subagent_store("agent-orig", "call-a")
        stores_before = self.stores()
        real_cwd = str(Path(self.cwd).resolve())
        transcripts_root = (
            cursor_history.data_root(real_cwd) / "projects" / cursor_history.project_slug(real_cwd) / "agent-transcripts"
        )
        tx_dirs_before = {p.name for p in transcripts_root.iterdir()} if transcripts_root.exists() else set()

        with patch.object(server, "truncate_session_events_sync", side_effect=OSError("disk full")), \
                self.assertRaises(OSError):
            await server.rewind_session("chat", self.request("second"))

        self.assertEqual(self.stores(), stores_before)
        tx_dirs_after = {p.name for p in transcripts_root.iterdir()} if transcripts_root.exists() else set()
        self.assertEqual(tx_dirs_after, tx_dirs_before)
        self.assertEqual(sess["cursor_session_id"], "native-cursor")
        self.assertNotIn("cursor_subagent_aliases", sess)

    async def test_copy_subagent_rollback_on_mid_copyfile_failure_and_locked_store_timeout(self) -> None:
        """S7 + S8 + S10: mid-copy failure leaves zero files/dirs; locked store times out and never fails rewind."""
        import shutil as _shutil
        import sqlite3
        import time as _time

        roots = self.conversation("Earlier question", "Second question")
        sess = self.cursor_chat()
        store_dir, _ = self._create_subagent_store("agent-orig", "call-a")
        real_cwd = str(Path(self.cwd).resolve())
        transcripts_root = (
            cursor_history.data_root(real_cwd) / "projects" / cursor_history.project_slug(real_cwd) / "agent-transcripts"
        )
        tx_dirs_before = {p.name for p in transcripts_root.iterdir()} if transcripts_root.exists() else set()

        # S7: Fail mid-shutil.copyfile after creating partial destination file.
        def failing_copyfile(src, dst, *args, **kwargs):
            Path(dst).write_bytes(b"partial-jsonl")
            raise OSError("ENOSPC")

        with patch.object(cursor_history.shutil, "copyfile", side_effect=failing_copyfile), \
                self.assertRaises(OSError):
            cursor_history.copy_subagent_session("agent-orig", "copy-sub-fail", "copy-parent-fail", str(self.cwd))

        self.assertFalse((store_dir.parent / "copy-sub-fail").exists())
        tx_dirs_after = {p.name for p in transcripts_root.iterdir()} if transcripts_root.exists() else set()
        self.assertEqual(tx_dirs_after, tx_dirs_before)

        # S10 + S8: Exclusive lock on sub-agent store.db aborts copy_subagent_session within timeout and rewind still succeeds.
        events = [
            {"seq": 1, "type": "turn_started", "run_id": "first", "backend": "cursor", "prompt": "Earlier question"},
            {"seq": 2, "type": "process_started", "run_id": "first", "backend": "cursor", "cwd": str(self.cwd), "cursor_root_blob_id": ""},
            {"seq": 3, "type": "tool_started", "run_id": "first", "backend": "cursor",
             "tool": {"id": "call-a", "name": "task", "input": {"description": "Scan the server"}}},
            {"seq": 4, "type": "turn_stopped", "run_id": "first", "backend": "cursor"},
            {"seq": 5, "type": "turn_started", "run_id": "second", "backend": "cursor", "prompt": "Second question"},
            {"seq": 6, "type": "process_started", "run_id": "second", "backend": "cursor", "cwd": str(self.cwd), "cursor_root_blob_id": roots[4]},
            {"seq": 7, "type": "turn_finished", "run_id": "second", "backend": "cursor", "exit_code": 0},
        ]
        server.events_path("chat").write_text("".join(json.dumps(e) + "\n" for e in events), encoding="utf-8")
        sess["latest_event_seq"] = 7

        locker = sqlite3.connect(store_dir / "store.db")
        try:
            locker.execute("BEGIN EXCLUSIVE")
            locker.execute("UPDATE meta SET value = value WHERE key = '0'")
            t0 = _time.monotonic()
            with self.assertRaises(TimeoutError):
                cursor_history.copy_subagent_session(
                    "agent-orig", "copy-sub-locked", "copy-parent-locked", str(self.cwd), timeout_seconds=0.3,
                )
            self.assertLess(_time.monotonic() - t0, 3.0)
            self.assertFalse((store_dir.parent / "copy-sub-locked").exists())

            # Rewind must still succeed gracefully even when sub-agent copy times out (S8 + S10).
            with patch.object(cursor_history, "SQLITE_BACKUP_TIMEOUT_SECONDS", 0.3):
                # Re-point default on copy_subagent_session via wrapper so timeout is fast in test.
                orig_copy_sub = cursor_history.copy_subagent_session
                with patch.object(
                    cursor_history,
                    "copy_subagent_session",
                    side_effect=lambda *a, **kw: orig_copy_sub(*a, **{**kw, "timeout_seconds": 0.3}),
                ):
                    result = await server.rewind_session("chat", self.request("second"))
            self.assertEqual(result["provider_rewind"], "cursor_fork")
            self.assertNotIn("cursor_interrupted_subagents", sess)
        finally:
            locker.rollback()
            locker.close()

    def _create_multi_run_subagent_store(
        self,
        agent_id: str,
        call_id: str,
        runs: list[tuple[str, str]],
        parent_id: str = "native-cursor",
    ) -> Path:
        import hashlib
        import sqlite3
        real_cwd = str(Path(self.cwd).resolve())
        bucket = self.config / "chats" / hashlib.md5(real_cwd.encode(), usedforsecurity=False).hexdigest()
        store_dir = bucket / agent_id
        store_dir.mkdir(parents=True, exist_ok=True)
        blobs: dict[str, bytes] = {}

        def add_msg(payload: dict) -> bytes:
            raw = json.dumps(payload).encode("utf-8")
            bid = hashlib.sha256(raw).hexdigest()
            blobs[bid] = raw
            return b"\x0a\x20" + bytes.fromhex(bid)

        def add_root(entries: list[bytes]) -> str:
            raw = b"".join(entries)
            bid = hashlib.sha256(raw).hexdigest()
            blobs[bid] = raw
            return bid

        entries = [add_msg({"role": "system", "content": "sys"})]
        latest_root = add_root(entries)
        tx_rows: list[dict] = []
        for prompt_text, reply_text in runs:
            entries.append(add_msg({"role": "user", "content": [{"type": "text", "text": f"<user_query>\n{prompt_text}\n</user_query>"}]}))
            entries.append(add_msg({"role": "assistant", "content": [{"type": "text", "text": reply_text}]}))
            latest_root = add_root(entries)
            tx_rows.append({"role": "user", "message": {"content": [{"type": "text", "text": f"<user_query>\n{prompt_text}\n</user_query>"}]}})
            tx_rows.append({"role": "assistant", "message": {"content": [{"type": "text", "text": reply_text}]}})

        with sqlite3.connect(store_dir / "store.db") as db:
            db.execute("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT)")
            db.execute("CREATE TABLE blobs(id TEXT PRIMARY KEY, data BLOB)")
            db.execute(
                "INSERT INTO meta VALUES ('0', ?)",
                (json.dumps({
                    "agentId": agent_id,
                    "latestRootBlobId": latest_root,
                    "subagentInfo": {
                        "parentAgentId": parent_id,
                        "rootParentAgentId": parent_id,
                        "toolCallId": call_id,
                        "typeName": "generalPurpose",
                    },
                }).encode().hex(),),
            )
            for bid, data in blobs.items():
                db.execute("INSERT OR REPLACE INTO blobs VALUES (?, ?)", (bid, data))

        tx = (
            cursor_history.data_root(real_cwd) / "projects" / cursor_history.project_slug(real_cwd)
            / "agent-transcripts" / parent_id / "subagents" / f"{agent_id}.jsonl"
        )
        tx.parent.mkdir(parents=True, exist_ok=True)
        tx.write_text("".join(json.dumps(r) + "\n" for r in tx_rows), encoding="utf-8")
        return store_dir

    async def test_copy_session_and_subagent_copy_succeed_under_concurrent_writer_and_large_store(self) -> None:
        # S3 / Review 3 #4: copy_session (for Edit / side questions) and copy_subagent_session (single-step pages=-1)
        # must succeed swiftly under a frequent concurrent writer on a ~50 MB store without restarting/timing out.
        # On a ~50 MB store (~12,800 pages) with a 2 ms writer, a chunked 100-page backup restarts repeatedly and
        # times out (>2 s / TimeoutError), whereas single-step backup completes in ~0.1-0.3 s.
        import sqlite3
        import threading
        import time as _time

        roots = self.conversation("Earlier question", "Second question")
        self.cursor_chat()
        parent_db = cursor_history.session_directory("native-cursor", str(self.cwd))[0] / "store.db"
        chunk = b"P" * (256 * 1024)
        with sqlite3.connect(parent_db) as db:
            # Pad to ~50 MB (~12,800 SQLite pages) so a 100-page chunked backup cannot finish between 2 ms commits.
            for idx in range(200):
                db.execute("INSERT OR REPLACE INTO blobs VALUES (?, ?)", (f"pad-{idx:03d}", chunk))
            db.commit()

        sub_dir = self._create_multi_run_subagent_store("agent-big", "call-big", [
            ("Run 1 prompt", "Run 1 reply"),
        ])
        with sqlite3.connect(sub_dir / "store.db") as db:
            for idx in range(200):
                db.execute("INSERT OR REPLACE INTO blobs VALUES (?, ?)", (f"subpad-{idx:03d}", chunk))
            db.commit()

        stop = threading.Event()
        writer_commits = [0]

        def busy_writer(db_path: Path) -> None:
            conn = sqlite3.connect(db_path, timeout=5.0)
            try:
                counter = 0
                while not stop.is_set():
                    try:
                        conn.execute("INSERT OR REPLACE INTO blobs VALUES (?, ?)", (f"live-{counter}", b"w" * 128))
                        conn.commit()
                        counter += 1
                        writer_commits[0] += 1
                    except sqlite3.OperationalError:
                        pass
                    _time.sleep(0.002)
            finally:
                conn.close()

        t_parent = threading.Thread(target=busy_writer, args=(parent_db,), daemon=True)
        t_parent.start()
        _time.sleep(0.03)
        try:
            t0 = _time.monotonic()
            copied = cursor_history.copy_session("native-cursor", "copy-concurrent-parent", str(self.cwd), roots[4])
            dt = _time.monotonic() - t0
        finally:
            stop.set()
            t_parent.join(timeout=2.0)
        self.assertTrue((copied[0] / "store.db").is_file())
        self.assertLess(dt, 1.5)
        self.assertGreater(writer_commits[0], 0)

        stop.clear()
        writer_commits[0] = 0
        t_sub = threading.Thread(target=busy_writer, args=(sub_dir / "store.db",), daemon=True)
        t_sub.start()
        _time.sleep(0.03)
        try:
            t0 = _time.monotonic()
            sub_copied = cursor_history.copy_subagent_session(
                "agent-big", "copy-concurrent-sub", "copy-concurrent-parent", str(self.cwd), timeout_seconds=1.5,
            )
            dt_sub = _time.monotonic() - t0
        finally:
            stop.set()
            t_sub.join(timeout=2.0)
        self.assertTrue((sub_copied[0] / "store.db").is_file())
        self.assertLess(dt_sub, 1.5)
        self.assertGreater(writer_commits[0], 0)

    async def test_rewind_skips_subagent_on_ambiguous_prompt_and_dedups_repeated_tool_started(self) -> None:
        # S8a: Removed run shares identical prompt text with kept run -> rewind boundary cannot be determined ->
        # sub-agent is NOT offered on the forked conversation (Edit still succeeds).
        roots = self.conversation("Earlier question", "Second question")
        sess = self.cursor_chat()
        same_prompt = "Continue the exact same task"
        self._create_multi_run_subagent_store("agent-same-prompt", "call-a", [
            (same_prompt, "Run 1 reply"),
            (same_prompt, "Run 2 removed reply"),
        ])
        events = [
            {"seq": 1, "type": "turn_started", "run_id": "first", "backend": "cursor", "prompt": "Earlier question"},
            {"seq": 2, "type": "process_started", "run_id": "first", "backend": "cursor", "cwd": str(self.cwd), "cursor_root_blob_id": ""},
            {"seq": 3, "type": "tool_started", "run_id": "first", "backend": "cursor",
             "tool": {"id": "call-a", "name": "task", "input": {"description": "Same-prompt worker"}}},
            {"seq": 4, "type": "turn_stopped", "run_id": "first", "backend": "cursor"},
            {"seq": 5, "type": "turn_started", "run_id": "second", "backend": "cursor", "prompt": "Second question"},
            {"seq": 6, "type": "process_started", "run_id": "second", "backend": "cursor", "cwd": str(self.cwd), "cursor_root_blob_id": roots[4]},
            {"seq": 7, "type": "tool_started", "run_id": "second", "backend": "cursor",
             "tool": {"id": "call-b", "name": "task", "input": {"description": "Same-prompt worker", "resume": "agent-same-prompt"}}},
            {"seq": 8, "type": "tool_finished", "run_id": "second", "backend": "cursor", "tool_id": "call-b", "exit_code": 0, "output": "done"},
            {"seq": 9, "type": "turn_finished", "run_id": "second", "backend": "cursor", "exit_code": 0},
        ]
        server.events_path("chat").write_text("".join(json.dumps(e) + "\n" for e in events), encoding="utf-8")
        sess["latest_event_seq"] = 9

        result = await server.rewind_session("chat", self.request("second"))
        self.assertEqual(result["provider_rewind"], "cursor_fork")
        self.assertNotIn("cursor_interrupted_subagents", sess)

        # S8b: Repeated tool_started for the same (run_id, call_id) in an earlier run must NOT inflate kept_runs.
        import sqlite3
        roots2 = self.conversation("Earlier question", "Second question", provider_id="native-cursor-2")
        sess2 = self.cursor_chat(provider_id="native-cursor-2")
        sub_dir2 = self._create_multi_run_subagent_store("agent-dup-start", "call-dup", [
            ("Run 1 prompt", "Run 1 reply"),
            ("Run 2 removed prompt", "Run 2 removed reply"),
        ], parent_id="native-cursor-2")
        sub_root_before_run2 = None
        with sqlite3.connect(sub_dir2 / "store.db") as db:
            meta2 = json.loads(bytes.fromhex(db.execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))
            latest2 = meta2["latestRootBlobId"]
        events2 = [
            {"seq": 1, "type": "turn_started", "run_id": "first", "backend": "cursor", "prompt": "Earlier question"},
            {"seq": 2, "type": "process_started", "run_id": "first", "backend": "cursor", "cwd": str(self.cwd), "cursor_root_blob_id": ""},
            {"seq": 3, "type": "tool_started", "run_id": "first", "backend": "cursor",
             "tool": {"id": "call-dup", "name": "task", "input": {"description": "Dup worker"}}},
            # Duplicate tool_started of the same call after reconnect/retry in the same run:
            {"seq": 4, "type": "tool_started", "run_id": "first", "backend": "cursor",
             "tool": {"id": "call-dup", "name": "task", "input": {"description": "Dup worker"}}},
            {"seq": 5, "type": "turn_stopped", "run_id": "first", "backend": "cursor"},
            {"seq": 6, "type": "turn_started", "run_id": "second", "backend": "cursor", "prompt": "Second question"},
            {"seq": 7, "type": "process_started", "run_id": "second", "backend": "cursor", "cwd": str(self.cwd), "cursor_root_blob_id": roots2[4]},
            {"seq": 8, "type": "tool_started", "run_id": "second", "backend": "cursor",
             "tool": {"id": "call-r2", "name": "task", "input": {"description": "Dup worker", "resume": "agent-dup-start"}}},
            {"seq": 9, "type": "tool_finished", "run_id": "second", "backend": "cursor", "tool_id": "call-r2", "exit_code": 0, "output": "done"},
            {"seq": 10, "type": "turn_finished", "run_id": "second", "backend": "cursor", "exit_code": 0},
        ]
        server.events_path("chat").write_text("".join(json.dumps(e) + "\n" for e in events2), encoding="utf-8")
        sess2["latest_event_seq"] = 10

        result2 = await server.rewind_session("chat", self.request("second"))
        self.assertEqual(result2["provider_rewind"], "cursor_fork")
        copied_id = sess2["cursor_interrupted_subagents"][0]["agent_id"]
        with sqlite3.connect(sub_dir2.parent / copied_id / "store.db") as db:
            copied_meta = json.loads(bytes.fromhex(db.execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))
            sub_root_before_run2 = copied_meta["latestRootBlobId"]
        self.assertNotEqual(sub_root_before_run2, latest2)

    async def test_cursor_subagent_edit_rewind_sqlite_jsonl_consistency(self) -> None:
        import hashlib
        import sqlite3

        real_cwd = str(Path(self.cwd).resolve())
        bucket = (
            cursor_history.config_root(real_cwd)
            / "chats"
            / hashlib.md5(real_cwd.encode(), usedforsecurity=False).hexdigest()
        )
        slug = cursor_history.project_slug(real_cwd)
        tx_dir = cursor_history.data_root(real_cwd) / "projects" / slug / "agent-transcripts"

        def build_store(
            agent_id: str,
            parent_id: str,
            call_id: str,
            sql_prompts: list[tuple[str, bool]],
            jsonl_rows: list[dict],
        ) -> tuple[str, Path]:
            store_dir = bucket / agent_id
            store_dir.mkdir(parents=True, exist_ok=True)
            blobs: dict[str, bytes] = {}

            def add_msg(payload: dict) -> bytes:
                raw = json.dumps(payload).encode()
                digest = hashlib.sha256(raw).digest()
                blobs[digest.hex()] = raw
                return digest

            def add_root(refs: list[bytes]) -> str:
                raw = b"".join(b"\x0a\x20" + ref for ref in refs)
                digest = hashlib.sha256(raw).hexdigest()
                blobs[digest] = raw
                return digest

            refs = [add_msg({"role": "system", "content": "subagent"})]
            first_root = ""
            latest_root = ""
            for idx, (prompt_text, as_string) in enumerate(sql_prompts):
                content = prompt_text if as_string else [{"type": "text", "text": prompt_text}]
                refs.append(add_msg({"role": "user", "content": content}))
                refs.append(add_msg({"role": "assistant", "content": [{"type": "text", "text": f"reply-{idx}"}]}))
                latest_root = add_root(refs)
                if idx == 0:
                    first_root = latest_root
            with sqlite3.connect(store_dir / "store.db") as db:
                db.execute("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT)")
                db.execute("CREATE TABLE blobs(id TEXT PRIMARY KEY, data BLOB)")
                db.execute(
                    "INSERT INTO meta VALUES ('0', ?)",
                    (json.dumps({
                        "agentId": agent_id,
                        "latestRootBlobId": latest_root,
                        "subagentInfo": {
                            "parentAgentId": parent_id,
                            "rootParentAgentId": parent_id,
                            "toolCallId": call_id,
                            "typeName": "generalPurpose",
                        },
                    }).encode().hex(),),
                )
                for bid, data in blobs.items():
                    db.execute("INSERT INTO blobs VALUES (?, ?)", (bid, data))
            orig_tx = tx_dir / parent_id / "subagents" / f"{agent_id}.jsonl"
            orig_tx.parent.mkdir(parents=True, exist_ok=True)
            orig_tx.write_text("".join(json.dumps(r) + "\n" for r in jsonl_rows), encoding="utf-8")
            return first_root, orig_tx

        # 1. SQLite has two timestamp-distinguished runs ("Continue"), while JSONL stripped timestamps
        #    so both prompts are identical -> copy_subagent_session must fail closed and roll back,
        #    never producing rewound SQLite + unrewound JSONL leaking Run 2.
        t1_root_ts, _ = build_store(
            "agent-ts-mismatch",
            "native-ts-mismatch",
            "call-ts",
            [
                ("<timestamp>2:21</timestamp>\n<user_query>\nContinue\n</user_query>", False),
                ("<timestamp>2:22</timestamp>\n<user_query>\nContinue\n</user_query>", False),
            ],
            [
                {"role": "user", "message": {"content": [{"type": "text", "text": "<user_query>\nContinue\n</user_query>"}]}},
                {"role": "assistant", "message": {"content": [{"type": "tool_use", "name": "Read", "input": {"path": "kept.txt"}}]}},
                {"role": "user", "message": {"content": [{"type": "text", "text": "<user_query>\nContinue\n</user_query>"}]}},
                {"role": "assistant", "message": {"content": [{"type": "tool_use", "name": "Read", "input": {"path": "leaked_t2.txt"}}]}},
            ],
        )
        needs_rw, root_id = cursor_history.subagent_rewind_root_blob_id("agent-ts-mismatch", str(self.cwd), 1, removed_resumes=1)
        self.assertEqual((needs_rw, root_id), (True, t1_root_ts))
        with self.assertRaises(ValueError):
            cursor_history.copy_subagent_session(
                "agent-ts-mismatch", "copy-ts-fail", "parent-ts-copy", str(self.cwd),
                root_blob_id=root_id, max_transcript_runs=1,
            )
        self.assertFalse((bucket / "copy-ts-fail").exists())
        self.assertFalse((tx_dir / "parent-ts-copy").exists())

        # 2. SQLite has 2 distinct runs, while JSONL lacks Run 2's <user_query> boundary -> fail closed & roll back.
        t1_root_no_cut, _ = build_store(
            "agent-no-cut",
            "native-no-cut",
            "call-nc",
            [
                ("<user_query>\nRun 1\n</user_query>", False),
                ("<user_query>\nRun 2\n</user_query>", False),
            ],
            [
                {"role": "user", "message": {"content": [{"type": "text", "text": "<user_query>\nRun 1\n</user_query>"}]}},
                {"role": "assistant", "message": {"content": [{"type": "tool_use", "name": "Read", "input": {"path": "kept.txt"}}]}},
                {"role": "user", "message": {"content": [{"type": "text", "text": "Plain prompt without tag"}]}},
                {"role": "assistant", "message": {"content": [{"type": "tool_use", "name": "Read", "input": {"path": "leaked_t2.txt"}}]}},
            ],
        )
        with self.assertRaises(ValueError):
            cursor_history.copy_subagent_session(
                "agent-no-cut", "copy-nc-fail", "parent-nc-copy", str(self.cwd),
                root_blob_id=t1_root_no_cut, max_transcript_runs=1,
            )
        self.assertFalse((bucket / "copy-nc-fail").exists())
        self.assertFalse((tx_dir / "parent-nc-copy").exists())

        # 3. SQLite stores string content (not list) while JSONL stores list content with timestamps ->
        #    both agree on run boundary and rewind cleanly to Run 1 only.
        t1_root_str, _ = build_store(
            "agent-str-content",
            "native-str-content",
            "call-str",
            [
                ("<user_query>\nRun 1 str\n</user_query>", True),
                ("<user_query>\nRun 2 str\n</user_query>", True),
            ],
            [
                {"role": "user", "message": {"content": [{"type": "text", "text": "<timestamp>2:21</timestamp>\n<user_query>\nRun 1 str\n</user_query>"}]}},
                {"role": "assistant", "message": {"content": [{"type": "tool_use", "name": "Read", "input": {"path": "kept_str.txt"}}]}},
                {"role": "user", "message": {"content": [{"type": "text", "text": "<timestamp>2:22</timestamp>\n<user_query>\nRun 2 str\n</user_query>"}]}},
                {"role": "assistant", "message": {"content": [{"type": "tool_use", "name": "Read", "input": {"path": "removed_str.txt"}}]}},
            ],
        )
        needs_rw_str, root_str = cursor_history.subagent_rewind_root_blob_id("agent-str-content", str(self.cwd), 1, removed_resumes=1)
        self.assertEqual((needs_rw_str, root_str), (True, t1_root_str))
        copied_paths = cursor_history.copy_subagent_session(
            "agent-str-content", "copy-str-ok", "parent-str-copy", str(self.cwd),
            root_blob_id=root_str, max_transcript_runs=1,
        )
        copied_tx_text = copied_paths[1].read_text(encoding="utf-8")
        self.assertIn("kept_str.txt", copied_tx_text)
        self.assertNotIn("removed_str.txt", copied_tx_text)

    async def test_a_standalone_run_does_not_decide_the_cursor_conversation(self) -> None:
        # A standalone run starts the CLI in a session of its own: the chat's store holds nothing of it.
        roots = self.conversation("Earlier question", "Third question")
        self.turns = {"second": {"provider_context_mode": "standalone"}}
        # The turn after it recorded its root, which is the conversation before the standalone run as well.
        self.started = {"first": {"cursor_root_blob_id": ""}, "second": {}, "third": {"cursor_root_blob_id": roots[4]}}
        sess = self.cursor_chat()
        result = await server.rewind_session("chat", self.request("second"))
        self.assertEqual(result["provider_rewind"], "cursor_fork")
        self.assertEqual(cursor_history.latest_root_blob_id(sess["cursor_session_id"], str(self.cwd)), roots[4])

        # No run of the chat's own conversation is removed: a turn whose CLI never started, then a standalone run.
        self.turns = {"third": {"provider_context_mode": "standalone"}}
        self.started = {"first": {"cursor_root_blob_id": ""}, "third": {}}
        for target in ("third", "second"):
            sess = self.cursor_chat()
            result = await server.rewind_session("chat", self.request(target))
            self.assertEqual((result["provider_rewind"], sess["cursor_session_id"]), (None, "native-cursor"))

    async def test_a_run_without_a_recorded_root_is_found_by_its_prompt_in_the_store(self) -> None:
        roots = self.conversation("Earlier question", "Second question", "Third question")
        self.started = {"first": {}, "second": {}, "third": {}}
        sess = self.cursor_chat()
        result = await server.rewind_session("chat", self.request("third"))
        self.assertEqual(result["provider_rewind"], "cursor_fork")
        self.assertEqual(cursor_history.latest_root_blob_id(sess["cursor_session_id"], str(self.cwd)), roots[6])
        # The first prompt follows the instructions in its message, and no turn is before it.
        result = await server.rewind_session("chat", self.request("first"))
        self.assertEqual((result["provider_rewind"], sess["cursor_session_id"], sess["session_id"]), ("cursor_reset", None, None))

    async def test_the_prompt_a_retry_gave_the_cli_is_not_counted_as_a_turn_of_the_chat(self) -> None:
        # The second turn was retried on its conversation: the store holds one prompt more than the chat has
        # turns. No turn has a recorded root, so each is placed by its prompt.
        stream_ceiling_prompt = (
            f"{server.CURSOR_STREAM_CEILING_CONTINUE_PREFIX}\n"
            "AgentsDock ended the previous Cursor CLI process because this process start reached the per-start "
            "stream byte ceiling (536870913 bytes; limit 536870912 bytes).\n"
            f"{server.CURSOR_STREAM_CEILING_CONTINUE_SUFFIX}"
        )
        for index, retry_prompt in enumerate((*sorted(server.CURSOR_PROVIDER_RETRY_PROMPTS), stream_ceiling_prompt)):
            for variant_idx, stored_prompt in enumerate((retry_prompt, f"\n{retry_prompt}\n")):
                with self.subTest(retry_prompt=retry_prompt[:24], stripped=bool(variant_idx)):
                    provider_id = f"native-cursor-retry-{index}-{variant_idx}"
                    directory, _transcript = self.fixture(provider_id)
                    roots = store_conversation(directory, [
                        cursor_provider_envelope("Earlier question"), cursor_provider_envelope("Second question", resumed=True),
                        stored_prompt, cursor_provider_envelope("Third question", resumed=True),
                    ])
                    self.started = {"first": {}, "second": {}, "third": {}}
                    sess = self.cursor_chat(provider_id=provider_id)
                    # The turn after the retried one keeps what the retry added; the retried turn loses its prompt.
                    for run_id, messages_before in (("third", 8), ("second", 4)):
                        await server.rewind_session("chat", self.request(run_id))
                        self.assertEqual(cursor_history.latest_root_blob_id(sess["cursor_session_id"], str(self.cwd)), roots[messages_before])

    async def test_an_unrecorded_run_that_cannot_be_matched_to_one_message_is_refused(self) -> None:
        self.started = {"first": {}, "second": {}, "third": {}}
        # The store never got the prompt (the turn was stopped first), or holds it twice.
        self.conversation("Earlier question", "Second question", provider_id="stopped-early")
        await self.assertChatUnchanged("third", "rewind_boundary_ambiguous", "stopped-early")
        self.conversation("Earlier question", "Third question", "Third question", provider_id="sent-twice")
        await self.assertChatUnchanged("third", "rewind_boundary_ambiguous", "sent-twice")
        # Two turns of the chat share the prompt: the one message could be either's.
        self.conversation("Earlier question", "Second question", "Third question")
        self.turns = {"second": {"prompt": "Third question"}}
        await self.assertChatUnchanged("third", "rewind_boundary_ambiguous")
        # A turn imported from Cursor's own history was not sent by this server: no store is read for it.
        self.turns = {"third": {"imported": True}}
        self.started = {"first": {}, "second": {}}
        await self.assertChatUnchanged("third", "rewind_boundary_ambiguous", "removed-store")
        # A run row and a turn row that both lack a run id are not each other's.
        self.turns = {"first": {"run_id": None}}
        self.started = {"third": {"run_id": None}}
        await self.assertChatUnchanged("third", "rewind_boundary_ambiguous")

    async def test_a_message_of_another_turn_that_carries_the_prompt_is_not_taken_for_the_turns_own(self) -> None:
        # One turn is shown under a label and was sent as "Third question"; the turn shown as "Third question"
        # was sent with its attachments, so its own message does not end with the prompt.
        attached = "Third question\n\n[Attached files]\n- notes.txt\nUse these local paths directly when needed.\n"
        self.started = {"first": {}, "second": {}, "third": {}}
        # The labelled turn is the first: two stored prompts follow its message, and no turn follows the third.
        self.turns = {"first": {"prompt": "Comment on a heading"}}
        self.conversation("Third question", "Second question", attached, provider_id="label-first")
        await self.assertChatUnchanged("third", "rewind_boundary_ambiguous", "label-first")
        # The labelled turn is the last: two stored prompts precede its message, and no turn precedes the first.
        self.turns = {"first": {"prompt": "Third question"}, "third": {"prompt": "Comment on a heading"}}
        self.conversation(attached, "Second question", "Third question", provider_id="label-last")
        await self.assertChatUnchanged("first", "rewind_boundary_ambiguous", "label-last")

    async def test_cursor_provider_failures_leave_the_chat_unchanged(self) -> None:
        self.conversation("Earlier question", "Second question", "Third question")
        # The recorded root is not in the chat's store (the chat moved to another conversation since).
        self.started = {"first": {"cursor_root_blob_id": ""}, "second": {"cursor_root_blob_id": "ab" * 32},
                        "third": {"cursor_root_blob_id": "cd" * 32}}
        await self.assertChatUnchanged("third", "rewind_provider_unavailable")
        # The store itself is gone, for a recorded and for an unrecorded run.
        await self.assertChatUnchanged("third", "rewind_provider_unavailable", "removed-store")
        self.started = {"first": {}, "second": {}, "third": {}}
        await self.assertChatUnchanged("third", "rewind_provider_unavailable", "removed-store")

    async def test_the_copy_is_removed_when_the_timeline_cannot_be_cut(self) -> None:
        roots = self.conversation("Earlier question", "Second question", "Third question")
        self.started = {"first": {"cursor_root_blob_id": ""}, "second": {"cursor_root_blob_id": roots[4]},
                        "third": {"cursor_root_blob_id": roots[6]}}
        sess = self.cursor_chat()
        before = self.stored_events()
        with patch.object(server, "truncate_session_events_sync", side_effect=OSError("disk full")), self.assertRaises(OSError):
            await server.rewind_session("chat", self.request("third"))
        self.assertEqual((sess["cursor_session_id"], sess["session_id"], self.stores()), ("native-cursor", "native-cursor", {"native-cursor"}))
        self.assertEqual(self.stored_events(), before)

    async def test_a_fork_with_no_turn_of_its_own_gets_its_memory_from_the_rows_that_stay(self) -> None:
        # Every turn was copied from the parent; the fork's memory text names all three.
        self.turns = {run_id: {"forked": True} for run_id in ("first", "second", "third")}
        sess = self.cursor_chat(None, memory_seed=self.SEED, memory_seed_used=False, memory_fork_reason="no native fork")
        self.assertIn("Third question", self.next_prompt(sess))

        result = await server.rewind_session("chat", self.request("second"))

        self.assertEqual((result["provider_rewind"], sess["cursor_session_id"]), (None, None))
        sent = self.next_prompt(sess)
        self.assertIn("[Fork memory context", sent)
        self.assertIn("Earlier question", sent)
        self.assertIn("Completed answer", sent)
        for removed in ("Second question", "Second answer", "Third question"):
            self.assertNotIn(removed, sent)

    async def test_a_fork_rewound_onto_a_parent_row_starts_a_conversation_with_the_rows_that_stay(self) -> None:
        # The fork ran one turn of its own, which began its conversation and used the memory.
        self.conversation("Third question", memory=self.SEED)
        self.turns = {"first": {"forked": True}, "second": {"forked": True}}
        self.started = {"third": {"cursor_root_blob_id": ""}}
        sess = self.cursor_chat(memory_seed=self.SEED, memory_seed_used=True, memory_fork_reason="no native fork")

        result = await server.rewind_session("chat", self.request("second"))

        self.assertEqual((result["provider_rewind"], sess["cursor_session_id"], sess["session_id"]), ("cursor_reset", None, None))
        sent = self.next_prompt(sess)
        self.assertIn("[Fork memory context", sent)
        self.assertIn("Earlier question", sent)
        for removed in ("Second question", "Second answer", "Third question"):
            self.assertNotIn(removed, sent)

    async def test_a_rewind_onto_a_parent_row_discards_the_forks_conversation_without_reading_its_store(self) -> None:
        copied, imported = {"forked": True}, {"forked": True, "imported": True}
        # The parent's rows as a fork copies them, the fork's own third turn, and the chat's session, whose
        # store is absent here: a store read would answer 409.
        for rows, own_turn, provider_id, expected in (
            (imported, {"cursor_root_blob_id": ""}, "removed-store", "cursor_reset"),  # parent imported from Cursor
            (imported, {}, "removed-store", "cursor_reset"),  # and the own turn has no recorded root
            (copied, {}, "removed-store", "cursor_reset"),
            (imported, None, None, None),  # no own turn, so no conversation to discard
        ):
            with self.subTest(rows=rows, own_turn=own_turn):
                self.turns = {"first": rows, "second": rows, **({"third": rows} if own_turn is None else {})}
                self.started = {} if own_turn is None else {"third": own_turn}
                sess = self.cursor_chat(provider_id)
                result = await server.rewind_session("chat", self.request("second"))
                self.assertEqual((result["provider_rewind"], sess["cursor_session_id"], sess["session_id"]), (expected, None, None))
                self.assertEqual([event["run_id"] for event in self.stored_events() if event["type"] == "turn_started"], ["first"])

    async def test_a_fork_rewound_to_its_first_copied_row_is_given_no_memory(self) -> None:
        self.turns = {run_id: {"forked": True} for run_id in ("first", "second", "third")}
        # A file uploaded to the parent before its first message is copied too, and stays: it is not a turn.
        self.before_first_turn = [{"type": "file_uploaded", "forked": True, "ts": "2026-09-08T09:59:00Z"}]
        sess = self.cursor_chat(None, memory_seed=self.SEED, memory_seed_used=False, memory_fork_reason="no native fork")
        self.assertIn("[Fork memory context", self.next_prompt(sess))

        await server.rewind_session("chat", self.request("first"))

        # No row of the parent stays, so there is no history to give: not even an empty memory block.
        sent = self.next_prompt(sess)
        self.assertNotIn("Fork memory", sent)
        self.assertNotIn("memory fork", sent)
        self.assertTrue(sent.endswith("[Current user prompt]\nNext question"))

    async def test_a_fork_rewound_to_its_first_own_turn_gets_the_parents_history_again(self) -> None:
        # That turn ran before roots were recorded; its message opens the conversation and carries the memory.
        self.conversation("Third question", memory=self.SEED)
        self.turns = {"first": {"forked": True}, "second": {"forked": True}}
        self.started = {"third": {}}
        sess = self.cursor_chat(memory_seed=self.SEED, memory_seed_used=True, memory_fork_reason="no native fork")

        result = await server.rewind_session("chat", self.request("third"))

        # A copy resumed from before that message would hold no memory and be sent none.
        self.assertEqual((result["provider_rewind"], sess["cursor_session_id"], sess["session_id"]), ("cursor_reset", None, None))
        self.assertEqual(sess["memory_seed"], self.SEED)
        self.assertIn(self.SEED, self.next_prompt(sess))

    async def test_a_forks_first_own_turn_that_was_retried_still_begins_its_conversation(self) -> None:
        # One row is copied from the parent. The fork's first own turn began its conversation with the memory
        # and was retried once; a second own turn followed. No turn has a recorded root.
        self.turns = {"first": {"forked": True}}
        directory, _transcript = self.fixture("fork-conversation")
        store_conversation(directory, [
            cursor_provider_envelope("Second question", memory=self.SEED), server.CURSOR_PROVIDER_RETRY_PROMPT,
            cursor_provider_envelope("Third question", resumed=True),
        ])
        self.started = {"second": {}, "third": {}}
        sess = self.cursor_chat("fork-conversation", memory_seed=self.SEED, memory_seed_used=True, memory_fork_reason="no native fork")
        # A new conversation starts, with the parent's history again.
        result = await server.rewind_session("chat", self.request("second"))
        self.assertEqual((result["provider_rewind"], sess["cursor_session_id"]), ("cursor_reset", None))
        self.assertIn(self.SEED, self.next_prompt(sess))

    async def test_restore_checkpoint_is_refused_before_a_file_changes_when_the_rewind_would_be(self) -> None:
        # The third turn's prompt never reached the store, and no root was recorded for it.
        self.conversation("Earlier question", "Second question")
        self.started = {"first": {}, "second": {}, "third": {}}
        self.cursor_chat()
        server.checkpoints_dir("chat").mkdir(parents=True)
        for run_id in ("second", "third"):
            (server.checkpoints_dir("chat") / run_id).write_text("c" * 40)
        before = self.stored_events()

        with self.assertRaises(server.HTTPException) as refused:
            async with server.session_checkpoint_restore("chat", "third"):
                self.fail("the restore started")
        # The answer the rewind itself gives.
        self.assertEqual((refused.exception.status_code, refused.exception.detail["code"]), (409, "rewind_boundary_ambiguous"))
        self.assertEqual(self.stored_events(), before)

        async with server.session_checkpoint_restore("chat", "second") as (commit, _objects_dir):
            self.assertEqual(commit, "c" * 40)
        self.assertEqual(self.stored_events()[-1]["type"], "workspace_checkpoint_restored")

    async def test_an_unrecorded_run_of_a_chat_without_a_conversation_leaves_nothing_to_rewind(self) -> None:
        # Every turn started the CLI on an earlier server version and none kept a session: no id was bound.
        self.started = {"first": {}, "second": {}, "third": {}}
        sess = self.cursor_chat(None)
        server.checkpoints_dir("chat").mkdir(parents=True)
        (server.checkpoints_dir("chat") / "second").write_text("c" * 40)
        async with server.session_checkpoint_restore("chat", "second") as (commit, _objects_dir):
            self.assertEqual(commit, "c" * 40)

        result = await server.rewind_session("chat", self.request("second"))

        self.assertEqual((result["provider_rewind"], sess["cursor_session_id"], sess["session_id"]), (None, None, None))
        self.assertEqual([event["run_id"] for event in self.stored_events() if event["type"] == "turn_started"], ["first"])

    async def test_the_capability_lists_cursor_and_antigravity_for_rewind_only(self) -> None:
        with patch.object(server, "tmux_capability", return_value={"available": False}), patch.object(
            server, "runtime_diagnostics_snapshot", return_value={},
        ):
            capability = (await server.health())["capabilities"]["session_rewind_v1"]
        self.assertEqual((capability["supported_backends"], capability["steer_backends"]),
                         (["claude", "codex", "cursor", "gemini"], ["claude"]))


class GeminiGoalRewindTests(RewindFixture):
    def events(self):
        goal = {"objective": "ship it", "status": "active", "set_at": "2026-09-08T10:00:10Z", "run_id": "first"}
        return [
            {"seq": 1, "id": "e1", "type": "turn_started", "run_id": "first", "ts": "2026-09-08T10:00:00Z", "prompt": "/goal ship it"},
            {"seq": 2, "id": "e2", "type": "process_started", "run_id": "first", "backend": "gemini", "ts": "2026-09-08T10:00:01Z",
             "gemini_conversation": "", "gemini_prompt_count": 0},
            {"seq": 3, "id": "e3", "type": "gemini_goal_changed", "ts": "2026-09-08T10:00:10Z", "goal": goal},
            {"seq": 4, "id": "e4", "type": "turn_finished", "run_id": "first", "ts": "2026-09-08T10:01:00Z", "exit_code": 0,
             "result_text": "Working on it."},
            {"seq": 5, "id": "e5", "type": "turn_started", "run_id": "second", "ts": "2026-09-08T10:02:00Z", "prompt": "/goal clear"},
            {"seq": 6, "id": "e6", "type": "process_started", "run_id": "second", "backend": "gemini", "ts": "2026-09-08T10:02:01Z",
             "gemini_conversation": "conversation", "gemini_prompt_count": 1},
            {"seq": 7, "id": "e7", "type": "gemini_goal_changed", "ts": "2026-09-08T10:02:30Z", "goal": {**goal, "status": "cleared"}},
            {"seq": 8, "id": "e8", "type": "turn_finished", "run_id": "second", "ts": "2026-09-08T10:03:00Z", "exit_code": 0,
             "result_text": "Cleared."},
        ]

    async def test_a_copy_keeps_the_goal_of_the_rows_that_stay_and_a_new_conversation_has_none(self) -> None:
        sess = self.chat("gemini", gemini_session_id="conversation", session_id="conversation",
                         gemini_goal={"objective": "ship it", "status": "cleared"},
                         latest_event_seq=8, latest_agent_event_seq=8, last_read_agent_event_seq=8)
        with patch.object(server.gemini_history, "prompt_count", return_value=2), \
                patch.object(server.gemini_history, "copy_conversation", return_value="copy") as copied:
            result = await server.rewind_session("chat", rewind_request(to_run_id="second", expected_latest_seq=8))
        self.assertEqual((result["provider_rewind"], copied.call_args.kwargs["prompts"]), ("gemini_fork", 1))
        self.assertEqual((sess["gemini_session_id"], sess["gemini_goal"]["status"]), ("copy", "active"))
        self.assertEqual((self.stored_events()[-1]["type"], self.stored_events()[-1]["goal"]["status"]), ("gemini_goal_changed", "active"))
        # The run that began the conversation: the next turn starts a new one, which has no goal to end.
        sess["gemini_goal_cancel_pending"] = True
        result = await server.rewind_session("chat", rewind_request(to_run_id="first", expected_latest_seq=self.stored_events()[-1]["seq"]))
        self.assertEqual((result["provider_rewind"], sess["gemini_session_id"], sess["gemini_goal"]), ("gemini_reset", None, None))
        self.assertNotIn("gemini_goal_cancel_pending", sess)
        self.assertEqual((self.stored_events()[-1]["type"], self.stored_events()[-1]["goal"]), ("gemini_goal_changed", None))


class GeminiForkGoalRewindTests(RewindFixture):
    """A fork whose copied turns ("first", "second") come without the parent's goal events; "third" and "fourth" are
    its own, and "third", its first, ended the goal it inherited."""

    def events(self):
        def at(seq):
            return f"2026-09-08T10:{seq:02d}:00Z"
        return [
            {"seq": 1, "id": "e1", "type": "turn_started", "run_id": "first", "ts": at(1), "prompt": "first", "forked": True,
             "gemini_conversation": "", "gemini_prompt_count": 0},
            {"seq": 2, "id": "e2", "type": "turn_finished", "run_id": "first", "ts": at(2), "exit_code": 0, "result_text": "A"},
            {"seq": 3, "id": "e3", "type": "turn_started", "run_id": "second", "ts": at(3), "prompt": "second", "forked": True,
             "gemini_conversation": "parent", "gemini_prompt_count": 1},
            {"seq": 4, "id": "e4", "type": "turn_finished", "run_id": "second", "ts": at(4), "exit_code": 0, "result_text": "A"},
            {"seq": 5, "id": "e5", "type": "turn_started", "run_id": "third", "ts": at(5), "prompt": "third"},
            {"seq": 6, "id": "e6", "type": "process_started", "run_id": "third", "backend": "gemini", "ts": at(6),
             "gemini_conversation": "copy0", "gemini_prompt_count": 2},
            {"seq": 7, "id": "e7", "type": "gemini_goal_changed", "ts": at(7), "goal": None},
            {"seq": 8, "id": "e8", "type": "turn_finished", "run_id": "third", "ts": at(8), "exit_code": 0, "result_text": "A"},
            {"seq": 9, "id": "e9", "type": "turn_started", "run_id": "fourth", "ts": at(9), "prompt": "fourth"},
            {"seq": 10, "id": "e10", "type": "process_started", "run_id": "fourth", "backend": "gemini", "ts": at(10),
             "gemini_conversation": "copy0", "gemini_prompt_count": 4},
            {"seq": 11, "id": "e11", "type": "turn_finished", "run_id": "fourth", "ts": at(11), "exit_code": 0, "result_text": "A"},
        ]

    def fork(self, **overrides) -> dict:
        server.EVENT_SEQ_CACHE.clear()
        return self.chat("gemini", gemini_session_id="copy0", session_id="copy0", gemini_lineage=["parent"],
                         latest_event_seq=11, latest_agent_event_seq=11, last_read_agent_event_seq=11, **overrides)

    async def test_an_edit_ends_a_goal_the_copy_can_carry_from_the_forks_parent(self) -> None:
        # (the parent's goal at the fork, the edited turn, whether the next turn ends a goal first)
        for inherited, target, pending in (("ended", "second", True), ("ended", "third", False),
                                           ("active", "third", True), ("active", "fourth", False)):
            with self.subTest(inherited=inherited, target=target):
                sess = self.fork(gemini_goal_inherited=inherited)
                with patch.object(server.gemini_history, "prompt_count", return_value=5), \
                        patch.object(server.gemini_history, "copy_conversation", return_value="copy1"):
                    result = await server.rewind_session("chat", rewind_request(to_run_id=target, expected_latest_seq=11))
                self.assertEqual((result["provider_rewind"], sess.get("gemini_goal"), sess.get("gemini_goal_cancel_pending", False)),
                                 ("gemini_fork", None, pending))
                # Until a turn ends that goal, an edit of a later turn cuts before the end again.
                self.assertEqual(sess["gemini_goal_inherited"], "active" if pending else inherited)
                # The goal did not change: no event for it.
                self.assertEqual([event["seq"] for event in self.stored_events() if event["type"] == "gemini_goal_changed"],
                                 [7] if target == "fourth" else [])
    async def test_an_edit_of_a_turn_sent_after_an_edit_among_the_copied_turns_ends_the_parents_goal_again(self) -> None:
        # The fork's own goal ends with the cut, while the copy can still carry the parent's: the row says so.
        sess = self.fork(gemini_goal_inherited="ended", gemini_goal={"objective": "own", "status": "active"})
        with patch.object(server.gemini_history, "prompt_count", return_value=5), \
                patch.object(server.gemini_history, "copy_conversation", return_value="copy1"):
            await server.rewind_session("chat", rewind_request(to_run_id="second", expected_latest_seq=11))
        self.assertEqual({key: self.stored_events()[-1].get(key) for key in ("type", "goal", "cancel_pending")},
                         {"type": "gemini_goal_changed", "goal": None, "cancel_pending": True})
        # The turn sent after it, then edited: the cut is before that turn ended the goal.
        sess.pop("gemini_goal_cancel_pending")
        await server.append_event("chat", "turn_started", {"run_id": "fifth", "prompt": "fifth"})
        await server.append_event("chat", "process_started", {"run_id": "fifth", "backend": "gemini",
                                                               "gemini_conversation": "copy1", "gemini_prompt_count": 1})
        await server.append_event("chat", "turn_finished", {"run_id": "fifth", "exit_code": 0, "result_text": "A"})
        with patch.object(server.gemini_history, "prompt_count", return_value=3), \
                patch.object(server.gemini_history, "copy_conversation", return_value="copy2"):
            result = await server.rewind_session("chat", rewind_request(to_run_id="fifth", expected_latest_seq=self.stored_events()[-1]["seq"]))
        self.assertEqual((result["provider_rewind"], sess.get("gemini_goal_cancel_pending")), ("gemini_fork", True))

    async def test_an_edit_of_the_first_turn_starts_a_conversation_with_nothing_of_the_parents(self) -> None:
        sess = self.fork(gemini_goal_inherited="active", gemini_goal_cancel_pending=True)
        result = await server.rewind_session("chat", rewind_request(to_run_id="first", expected_latest_seq=11))
        self.assertEqual(result["provider_rewind"], "gemini_reset")
        self.assertFalse({"gemini_goal_cancel_pending", "gemini_goal_inherited"} & set(sess))


class CheckpointRestoreGuardTests(RewindFixture):
    async def test_guard_requires_idle_writable_chat_with_checkpoint_then_records_restore(self) -> None:
        self.chat()
        with self.assertRaises(server.HTTPException) as missing:
            async with server.session_checkpoint_restore("chat", "second"):
                pass
        self.assertEqual((missing.exception.status_code, missing.exception.detail["code"]), (404, "checkpoint_not_found"))

        server.checkpoints_dir("chat").mkdir(parents=True)
        (server.checkpoints_dir("chat") / "second").write_text("c" * 40 + "\n")
        server.BUSY_SESSIONS.add("chat")
        with self.assertRaises(server.HTTPException) as busy:
            async with server.session_checkpoint_restore("chat", "second"):
                pass
        self.assertEqual((busy.exception.status_code, busy.exception.detail["code"]), (409, "session_busy"))
        server.BUSY_SESSIONS.clear()

        self.sessions["chat"]["archived"] = True
        with self.assertRaises(server.HTTPException) as archived:
            async with server.session_checkpoint_restore("chat", "second"):
                pass
        self.assertEqual((archived.exception.status_code, archived.exception.detail["code"]), (409, "workspace_read_only"))
        self.sessions["chat"]["archived"] = False

        async with server.session_checkpoint_restore("chat", "second") as (commit, objects_dir):
            self.assertEqual(commit, "c" * 40)
            self.assertEqual(objects_dir, server.checkpoint_objects_dir("chat"))
            self.assertEqual(len(self.stored_events()), 10)
        recorded = self.stored_events()[-1]
        self.assertEqual((recorded["type"], recorded["run_id"], recorded["checkpoint_commit"]), ("workspace_checkpoint_restored", "second", "c" * 40))

    async def test_restore_is_refused_before_a_file_changes_when_the_rewind_would_remove_a_delivery(self) -> None:
        # The app rewinds to the restored turn next; that rewind refuses rows of a delivery that ran in the chat.
        for backend in ("claude", "codex", "cursor", "gemini"):
            with self.subTest(backend=backend):
                self.chat(backend)
                path = server.events_path("chat")
                path.write_text(path.read_text(encoding="utf-8").replace(
                    '"run_id": "third", "ts": "2026-09-08T10:04:00Z"',
                    '"run_id": "third", "ts": "2026-09-08T10:04:00Z", "secure_peer_envelope_id": "env-1"'), encoding="utf-8")
                server.checkpoints_dir("chat").mkdir(parents=True, exist_ok=True)
                (server.checkpoints_dir("chat") / "second").write_text("c" * 40)
                before = self.stored_events()
                with self.assertRaises(server.HTTPException) as refused:
                    async with server.session_checkpoint_restore("chat", "second"):
                        self.fail("the restore started")
                # The answer the rewind itself gives.
                self.assertEqual((refused.exception.status_code, refused.exception.detail["code"]), (409, "rewind_cross_chat_history"))
                self.assertEqual(self.stored_events(), before)

    async def test_guard_does_not_record_a_failed_restore(self) -> None:
        self.chat()
        server.checkpoints_dir("chat").mkdir(parents=True)
        (server.checkpoints_dir("chat") / "second").write_text("c" * 40)
        with self.assertRaises(RuntimeError):
            async with server.session_checkpoint_restore("chat", "second"):
                raise RuntimeError("git failed")
        self.assertEqual(len(self.stored_events()), 10)


class RewindEditTests(RewindFixture):
    async def test_claude_rewind_evicts_the_chats_connected_sdk_process(self) -> None:
        # A connected process keeps the options it started with; only a new one
        # can resume at the cutoff.
        self.chat()
        manager = Mock(evict=AsyncMock(return_value=True))
        with self.claude_transcript(), patch.object(server, "CLAUDE_SDK_MANAGER", manager):
            result = await server.rewind_session("chat", rewind_request())
        self.assertEqual(result["provider_rewind"], "claude_fork")
        manager.evict.assert_awaited_once_with("chat", force=True)

    async def test_a_claude_rewind_retires_a_process_that_a_read_still_holds(self) -> None:
        # A side question or a usage read can hold an idle chat's process. Left
        # connected, it would run the next turn without the fork the rewind set up.
        self.chat()
        factory = FakeFactory()
        manager = ClaudeSDKSupervisorManager(client_factory=factory, max_clients=4, idle_ttl_seconds=None)
        self.addAsyncCleanup(manager.close_all)
        await manager.get_server_info("chat", options={}, configuration_key="same")
        manager._pins["chat"] = 1  # stands in for a usage read in flight
        with self.claude_transcript(), patch.object(server, "CLAUDE_SDK_MANAGER", manager):
            result = await server.rewind_session("chat", rewind_request())
        self.assertEqual(result["provider_rewind"], "claude_fork")
        self.assertTrue(factory.clients[0].disconnected)

    def chat_with_background_tasks(self, receipts: list[dict]) -> dict:
        def started(run_id: str, task_id: str) -> dict:
            raw = {"type": "system", "subtype": "task_started", "task_id": task_id, "task_type": "local_agent"}
            return {"id": f"started-{run_id}-{task_id}", "type": "raw_event", "run_id": run_id, "backend": "claude",
                    "ts": "2026-09-08T10:02:10Z", "raw": json.dumps(raw)}
        # events()[7] is the "third" turn_started that rewind_request targets.
        kept, removed = self.events()[:7], self.events()[7:]
        events = [*kept[:4], started("second", "kept-agent"), *kept[4:], removed[0],
                  started("third", "removed-agent"), started("third", "kept-agent"), *removed[1:]]
        for seq, event in enumerate(events, start=1):
            event["seq"] = seq
        sess = self.chat(latest_event_seq=len(events), latest_agent_event_seq=len(events),
                         last_read_agent_event_seq=len(events))
        server.events_path("chat").write_text(
            "".join(json.dumps({"session_id": "chat", **event}) + "\n" for event in events), encoding="utf-8")
        sess[server.CLAUDE_BACKGROUND_SESSION_FIELD] = {
            "version": 1, "provider_session_id": "claude-parent", "reconciliation_id": "reconcile_1",
            "tasks": receipts, "overflow_count": 0,
        }
        return sess

    async def test_a_claude_rewind_forgets_the_background_tasks_of_the_removed_turns(self) -> None:
        # The fork keeps the history before the cutoff. A task only the removed turns started is not
        # in it, and the rewind retires the process that tracked the others (2026-10-08).
        receipt = {"task_type": "local_agent", "owner_run_id": "third", "provider_session_id": "claude-parent"}
        sess = self.chat_with_background_tasks([
            {**receipt, "task_id": "kept-agent", "status": "running"},
            {**receipt, "task_id": "removed-agent", "status": "running"},
            {**receipt, "task_id": "unlogged-agent", "status": "completed"},
        ])
        with self.claude_transcript():
            result = await server.rewind_session("chat", rewind_request(expected_latest_seq=13))
        self.assertEqual(result["provider_rewind"], "claude_fork")
        pending = sess[server.CLAUDE_BACKGROUND_SESSION_FIELD]
        self.assertEqual([(task["task_id"], task["status"]) for task in pending["tasks"]],
                         [("kept-agent", "tracking_lost"), ("unlogged-agent", "completed")])
        self.assertEqual((pending["provider_session_id"], pending["reconciliation_id"]), ("claude-parent", "reconcile_1"))

    async def test_a_claude_rewind_drops_a_checkpoint_left_with_no_tasks(self) -> None:
        sess = self.chat_with_background_tasks([
            {"task_id": "removed-agent", "task_type": "local_agent", "status": "running", "owner_run_id": "third"},
        ])
        with self.claude_transcript():
            await server.rewind_session("chat", rewind_request(expected_latest_seq=13))
        self.assertNotIn(server.CLAUDE_BACKGROUND_SESSION_FIELD, sess)

    def imported_batch(self) -> list[dict]:
        return [
            {"seq": 1, "id": "e1", "type": "history_imported", "run_id": "import_a", "ts": "2026-09-08T10:00:00Z", "imported": True},
            {"seq": 2, "id": "e2", "type": "turn_started", "run_id": "import_a", "ts": "2026-09-08T09:00:00Z", "prompt": "First", "imported": True},
            {"seq": 3, "id": "e3", "type": "assistant_text", "run_id": "import_a", "ts": "2026-09-08T09:00:30Z", "text": "One", "imported": True},
            {"seq": 4, "id": "e4", "type": "turn_started", "run_id": "import_a", "ts": "2026-09-08T09:01:00Z", "prompt": "Second", "imported": True},
            {"seq": 5, "id": "e5", "type": "assistant_text", "run_id": "import_a", "ts": "2026-09-08T09:01:30Z", "text": "Two", "imported": True},
            {"seq": 6, "id": "e6", "type": "turn_finished", "run_id": "import_a", "ts": "2026-09-08T09:01:30Z", "imported": True},
        ]

    async def test_editing_a_later_imported_message_keeps_the_imported_turns_before_it(self) -> None:
        # Every imported turn shares the import's run id, so the target is the message itself.
        self.chat(backend="codex", latest_event_seq=6, latest_agent_event_seq=6, last_read_agent_event_seq=6)
        server.events_path("chat").write_text("".join(json.dumps({"session_id": "chat", **event}) + "\n" for event in self.imported_batch()), encoding="utf-8")

        result = await server.rewind_session("chat", server.RewindSessionRequest(to_run_id="import_a", to_seq=4, expected_latest_seq=6, confirmed=True))

        self.assertEqual({key: result[key] for key in ("from_seq", "through_seq", "removed_events", "provider_rewind")},
                         {"from_seq": 4, "through_seq": 6, "removed_events": 3, "provider_rewind": "codex_reset"})
        self.assertEqual([event["seq"] for event in self.stored_events() if event["type"] != "_event_sequence_checkpoint"], [1, 2, 3, 7])
        await self.assertRewindRejected(server.RewindSessionRequest(to_run_id="import_a", to_seq=3, expected_latest_seq=7, confirmed=True), 409, "rewind_target_not_found")

    def test_a_fork_binding_is_dropped_once_the_source_session_ran_a_turn_after_the_rewind(self) -> None:
        sess = self.chat(fork_from="claude-parent", fork_resume_session_at="second-uuid")
        # The source session's own turns before the rewind made it resumable; they must not drop the binding.
        events = self.events() + [
            {"seq": 11, "id": "e11", "type": "provider_session", "run_id": "third", "ts": "2026-09-08T10:05:00Z",
             "backend": "claude", "provider_session_id": "claude-parent"},
            {"seq": 12, "id": "e12", "type": "history_rewound", "ts": "2026-09-08T10:06:00Z", "to_run_id": "third"},
            {"seq": 13, "id": "e13", "type": "turn_started", "run_id": "fourth", "ts": "2026-09-08T10:07:00Z", "prompt": "Edited"},
        ]
        path = server.events_path("chat")
        path.write_text("".join(json.dumps({"session_id": "chat", **event}) + "\n" for event in events), encoding="utf-8")
        server.drop_stale_claude_fork_binding("chat", sess)
        self.assertEqual((sess["fork_from"], sess["fork_resume_session_at"]), ("claude-parent", "second-uuid"))
        # The turn ran in the source session itself: the fork never happened.
        ran = {"seq": 14, "id": "e14", "type": "provider_session", "run_id": "fourth", "ts": "2026-09-08T10:07:05Z",
               "backend": "claude", "provider_session_id": "claude-parent"}
        path.write_text(path.read_text(encoding="utf-8") + json.dumps({"session_id": "chat", **ran}) + "\n", encoding="utf-8")
        server.drop_stale_claude_fork_binding("chat", sess)
        self.assertIsNone(sess["fork_from"])
        self.assertNotIn("fork_resume_session_at", sess)

    def test_a_fork_cutoff_is_dropped_once_the_source_session_was_compacted_behind_it(self) -> None:
        sess = self.chat(fork_from="claude-parent", fork_resume_session_at="second-uuid")
        with self.claude_transcript():
            server.drop_stale_claude_fork_binding("chat", sess)
        self.assertEqual((sess["fork_from"], sess["fork_resume_session_at"]), ("claude-parent", "second-uuid"))
        # Claude compacted after the cutoff: the CLI cannot resume there, so the fork takes the full history.
        with self.claude_transcript(COMPACTION_BOUNDARY):
            server.drop_stale_claude_fork_binding("chat", sess)
        self.assertEqual(sess["fork_from"], "claude-parent")
        self.assertNotIn("fork_resume_session_at", sess)

    async def test_rewind_records_the_removal_of_a_queued_message_the_removed_turn_had_become(self) -> None:
        sess = self.chat(latest_event_seq=11)
        events = self.events()
        third_started, third_text, third_finished = events[7:]
        events[7:] = [
            {"seq": 8, "id": "e8q", "type": "turn_queued", "queued_id": "queued-1", "ts": "2026-09-08T10:03:30Z",
             "prompt": "Third question", "file_ids": [], "backend": "claude"},
            {**third_started, "seq": 9, "queued_id": "queued-1"},
            {**third_text, "seq": 10},
            {**third_finished, "seq": 11},
        ]
        server.events_path("chat").write_text("".join(json.dumps({"session_id": "chat", **event}) + "\n" for event in events), encoding="utf-8")
        with self.claude_transcript():
            await server.rewind_session("chat", rewind_request(expected_latest_seq=11))
        stored = self.stored_events()
        self.assertEqual([event["type"] for event in stored[-2:]], ["history_rewound", "turn_unqueued"])
        self.assertEqual(stored[-1]["queued_id"], "queued-1")
        # The restart scan must not rebuild it as pending.
        self.assertEqual(server.scan_queued_turns_from_events([("chat", sess)]), {})
        # Nor when the request was cancelled once the rows were gone.
        sess = self.chat(latest_event_seq=11)
        server.EVENT_SEQ_CACHE.clear()
        server.events_path("chat").write_text("".join(json.dumps({"session_id": "chat", **event}) + "\n" for event in events), encoding="utf-8")
        with self.claude_transcript():
            await self.rewind_with_the_caller_cancelled_after_the_truncation(rewind_request(expected_latest_seq=11))
        self.assertEqual([event["type"] for event in self.stored_events()[-2:]], ["history_rewound", "turn_unqueued"])
        self.assertEqual(server.scan_queued_turns_from_events([("chat", sess)]), {})

    async def test_claude_rewind_refuses_a_cutoff_behind_a_compaction(self) -> None:
        sess = self.chat()
        with self.claude_transcript(COMPACTION_BOUNDARY):
            raised = await self.assertRewindRejected(rewind_request(), 409, "rewind_boundary_ambiguous")
        self.assertIn("compacted", raised.detail["message"])
        self.assertEqual([event["seq"] for event in self.stored_events()], list(range(1, 11)))
        self.assertIsNone(sess.get("fork_from"))
        self.assertNotIn("fork_resume_session_at", sess)

    # The second reply as Claude wrote it before Stop: the server recorded no completed turn for it, so it is not a fork terminal.
    BEFORE_THIRD = {"type": "assistant", "uuid": "before-third-uuid", "timestamp": "2026-09-08T10:03:40Z",
                    "message": {"content": [{"type": "text", "text": "Second answer, interrupted"}]}}

    def third_message_row(self, **overrides) -> dict:
        row = {"type": "user", "uuid": "third-uuid", "parentUuid": "before-third-uuid", "timestamp": "2026-09-08T10:04:02Z",
               "message": {"role": "user", "content": "Third question"}}
        row.update(overrides)
        return row

    async def test_claude_rewind_forks_at_the_row_the_message_continued_from_when_the_turn_before_it_was_stopped(self) -> None:
        # Every turn since the first was stopped, and Claude compacted after the first reply: the
        # last completed reply is behind the compaction, but the message itself is after it.
        sess = self.chat()
        events = self.events()
        events[5] = {**events[5], "exit_code": None, "result_text": "", "stopped": True}
        server.events_path("chat").write_text("".join(json.dumps({"session_id": "chat", **event}) + "\n" for event in events), encoding="utf-8")
        with self.claude_transcript(COMPACTION_BOUNDARY, self.BEFORE_THIRD, self.third_message_row()):
            result = await server.rewind_session("chat", rewind_request())
        self.assertEqual(result["provider_rewind"], "claude_fork")
        self.assertEqual((sess["fork_from"], sess["fork_resume_session_at"]), ("claude-parent", "before-third-uuid"))
        self.assertEqual([event["seq"] for event in self.stored_events()], [1, 2, 3, 4, 5, 6, 7, 10, 11])

    async def test_claude_rewind_refuses_a_message_sent_before_a_compaction(self) -> None:
        sess = self.chat()
        # The message continued from the completed second reply, and Claude compacted during its turn.
        with self.claude_transcript(self.third_message_row(parentUuid="second-uuid"),
                                    {**COMPACTION_BOUNDARY, "timestamp": "2026-09-08T10:04:30Z"}):
            raised = await self.assertRewindRejected(rewind_request(), 409, "rewind_boundary_ambiguous")
        self.assertIn("compacted", raised.detail["message"])
        self.assertEqual([event["seq"] for event in self.stored_events()], list(range(1, 11)))
        self.assertNotIn("fork_resume_session_at", sess)

    async def test_a_message_behind_a_compaction_is_refused_even_when_no_completed_reply_survives(self) -> None:
        # Before, nothing completed meant a fresh Claude session; a known fork point behind a compaction now refuses like any other.
        sess = self.chat()
        events = self.events()
        for index in (2, 5):
            events[index] = {**events[index], "exit_code": None, "result_text": "", "stopped": True}
        server.events_path("chat").write_text("".join(json.dumps({"session_id": "chat", **event}) + "\n" for event in events), encoding="utf-8")
        with self.claude_transcript(self.BEFORE_THIRD, self.third_message_row(), {**COMPACTION_BOUNDARY, "timestamp": "2026-09-08T10:04:30Z"}):
            raised = await self.assertRewindRejected(rewind_request(), 409, "rewind_boundary_ambiguous")
        self.assertIn("compacted", raised.detail["message"])
        self.assertEqual(sess["claude_session_id"], "claude-parent")
        self.assertEqual([event["seq"] for event in self.stored_events()], list(range(1, 11)))

    async def test_a_later_message_with_the_same_prefix_does_not_stand_in_for_the_rewound_message(self) -> None:
        # The third message's own row is missing (a prefixed prompt); a fourth message starts with the same text.
        sess = self.chat(latest_event_seq=11, latest_agent_event_seq=11, last_read_agent_event_seq=11)
        events = self.events() + [
            {"seq": 11, "id": "e11", "type": "turn_started", "run_id": "fourth", "ts": "2026-09-08T10:06:00Z", "prompt": "Third question?"},
        ]
        server.events_path("chat").write_text("".join(json.dumps({"session_id": "chat", **event}) + "\n" for event in events), encoding="utf-8")
        fourth = self.third_message_row(uuid="fourth-uuid", parentUuid="third-reply", timestamp="2026-09-08T10:06:01Z",
                                        message={"role": "user", "content": "Third question?"})
        with self.claude_transcript(fourth):
            result = await server.rewind_session("chat", rewind_request(expected_latest_seq=11))
        self.assertEqual(result["provider_rewind"], "claude_fork")
        self.assertEqual(sess["fork_resume_session_at"], "second-uuid")

    async def test_an_unreadable_transcript_resets_when_no_completed_reply_survives_and_refuses_otherwise(self) -> None:
        sess = self.chat()
        events = self.events()
        for index in (2, 5):
            events[index] = {**events[index], "exit_code": None, "result_text": "", "stopped": True}
        server.events_path("chat").write_text("".join(json.dumps({"session_id": "chat", **event}) + "\n" for event in events), encoding="utf-8")
        oversized = patch.object(server, "claude_rewound_message_boundary", side_effect=ValueError("transcript exceeds the import limit"))
        with oversized:
            result = await server.rewind_session("chat", rewind_request())
        self.assertEqual(result["provider_rewind"], "claude_reset")
        self.assertIsNone(sess["claude_session_id"])
        self.chat()
        with oversized:
            await self.assertRewindRejected(rewind_request(), 409, "rewind_provider_unavailable")

    async def test_the_rewound_message_row_is_the_first_main_chain_user_row_written_after_the_turn_started(self) -> None:
        sess = self.chat()
        rows = [
            self.third_message_row(uuid="earlier-twin", parentUuid="earlier-parent", timestamp="2026-09-08T10:00:10Z"),
            self.BEFORE_THIRD,
            self.third_message_row(uuid="side", parentUuid="side-parent", isSidechain=True),
            self.third_message_row(uuid="summary", parentUuid="summary-parent", isCompactSummary=True),
            self.third_message_row(uuid="result", parentUuid="result-parent",
                                   message={"role": "user", "content": [{"type": "tool_result", "content": "Third question"}]}),
            # The match; the attachment list the server appends after the prompt must not defeat it.
            self.third_message_row(message={"role": "user", "content": "Third question\n\n[Attached files]\n- /tmp/a.png\n"}),
        ]
        with self.claude_transcript(*rows):
            result = await server.rewind_session("chat", rewind_request())
        self.assertEqual(result["provider_rewind"], "claude_fork")
        self.assertEqual(sess["fork_resume_session_at"], "before-third-uuid")


class SteerRewindTests(RewindFixture):
    """Rewinding to a steer (a message sent while Claude worked), as native /rewind does."""

    def steered_chat(self, backend: str = "claude", steers: tuple[str, ...] = ("Also check the logs",)) -> tuple[dict, list[int], int]:
        """The third turn takes each steer during a tool call, then finishes; returns the steer seqs and the latest seq."""
        events = self.events()[:7] + [
            {"seq": 8, "id": "e8", "type": "turn_started", "run_id": "third", "ts": "2026-09-08T10:04:00Z", "prompt": "Third question"},
            {"seq": 9, "id": "e9", "type": "tool_started", "run_id": "third", "ts": "2026-09-08T10:04:05Z"},
        ]
        steer_seqs = []
        for index, prompt in enumerate(steers):
            seq = len(events) + 1
            steer_seqs.append(seq + 1)
            events += [
                {"seq": seq, "id": f"e{seq}", "type": "turn_queued", "queued_id": f"queued-{index}", "ts": "2026-09-08T10:04:10Z",
                 "prompt": prompt, "request_prompt": prompt, "file_ids": [], "backend": backend},
                {"seq": seq + 1, "id": f"e{seq + 1}", "type": "turn_steered", "run_id": "third", "ts": "2026-09-08T10:04:10Z",
                 "queued_id": f"queued-{index}", "prompt": prompt, "backend": backend, "native_steer": True, "provider_user_authored": True},
            ]
        seq = len(events) + 1
        events += [
            {"seq": seq, "id": f"e{seq}", "type": "tool_finished", "run_id": "third", "ts": "2026-09-08T10:04:20Z"},
            {"seq": seq + 1, "id": f"e{seq + 1}", "type": "turn_finished", "run_id": "third", "ts": "2026-09-08T10:05:00Z",
             "exit_code": 0, "result_text": "Third answer"},
        ]
        latest = seq + 1
        sess = self.chat(backend, latest_event_seq=latest, latest_agent_event_seq=latest, last_read_agent_event_seq=latest)
        server.events_path("chat").write_text("".join(json.dumps({"session_id": "chat", **event}) + "\n" for event in events), encoding="utf-8")
        return sess, steer_seqs, latest

    def stored_seqs(self) -> list[int]:
        return [event["seq"] for event in self.stored_events() if event["type"] != "_event_sequence_checkpoint"]

    @staticmethod
    def queued_command_row(uuid: str, parent: str, prompt: str) -> dict:
        # How Claude Code records a steer that waited for the tool call to return.
        return {"type": "attachment", "uuid": uuid, "parentUuid": parent, "timestamp": "2026-09-08T10:04:19.600Z",
                "attachment": {"type": "queued_command", "prompt": prompt, "commandMode": "prompt"}}

    TOOL_RESULT = {"type": "user", "uuid": "tool-result-uuid", "parentUuid": "tool-use-uuid", "timestamp": "2026-09-08T10:04:19.500Z",
                   "message": {"role": "user", "content": [{"type": "tool_result", "content": "done"}]}}

    async def test_a_steer_rewind_forks_before_the_steer_and_keeps_the_runs_earlier_work(self) -> None:
        sess, [steer_seq], latest = self.steered_chat()
        with self.claude_transcript(self.TOOL_RESULT, self.queued_command_row("steer-uuid", "tool-result-uuid", "Also check the logs")):
            result = await server.rewind_session("chat", rewind_request(to_seq=steer_seq, expected_latest_seq=latest))
        self.assertEqual(result["provider_rewind"], "claude_fork")
        self.assertEqual((sess["fork_from"], sess["fork_resume_session_at"]), ("claude-parent", "tool-result-uuid"))
        # The run's start, its tool call and the steer's queued row stay; the steer and everything after it go.
        self.assertEqual(self.stored_seqs()[:steer_seq], list(range(1, steer_seq)) + [latest + 1])
        stored = self.stored_events()
        self.assertEqual([event["type"] for event in stored[-2:]], ["history_rewound", "turn_unqueued"])
        self.assertEqual((stored[-2]["from_seq"], stored[-2]["to_run_id"]), (steer_seq, "third"))
        # The kept turn_queued row must not come back as a pending message after a restart.
        self.assertEqual(server.scan_queued_turns_from_events([("chat", sess)]), {})

    async def test_rewinding_to_the_second_of_two_steers_keeps_the_first(self) -> None:
        sess, [_, second], latest = self.steered_chat(steers=("Also", "Also check the logs"))
        rows = (self.TOOL_RESULT,
                self.queued_command_row("first-steer-uuid", "tool-result-uuid", "Also"),
                self.queued_command_row("second-steer-uuid", "first-steer-uuid", "Also check the logs"))
        with self.claude_transcript(*rows):
            await server.rewind_session("chat", rewind_request(to_seq=second, expected_latest_seq=latest))
        self.assertEqual(sess["fork_resume_session_at"], "first-steer-uuid")
        self.assertEqual(self.stored_seqs()[:second], list(range(1, second)) + [latest + 1])

    async def test_a_steer_whose_text_starts_a_later_steer_forks_at_its_own_row(self) -> None:
        # "Also" is a prefix of the second steer's text, which must not count as a second match.
        sess, [first, _], latest = self.steered_chat(steers=("Also", "Also check the logs"))
        rows = (self.TOOL_RESULT,
                self.queued_command_row("first-steer-uuid", "tool-result-uuid", "Also"),
                self.queued_command_row("second-steer-uuid", "first-steer-uuid", "Also check the logs"))
        with self.claude_transcript(*rows):
            await server.rewind_session("chat", rewind_request(to_seq=first, expected_latest_seq=latest))
        self.assertEqual(sess["fork_resume_session_at"], "tool-result-uuid")

    async def test_a_steer_with_attached_files_matches_the_row_carrying_their_list(self) -> None:
        sess, [steer_seq], latest = self.steered_chat()
        # build_user_provider_prompt's text for a steer with one attached file.
        sent = "Also check the logs\n\n[Attached files]\n- /tmp/a.png\nUse these local paths directly when needed.\n"
        with self.claude_transcript(self.TOOL_RESULT, self.queued_command_row("steer-uuid", "tool-result-uuid", sent)):
            await server.rewind_session("chat", rewind_request(to_seq=steer_seq, expected_latest_seq=latest))
        self.assertEqual(sess["fork_resume_session_at"], "tool-result-uuid")

    async def test_a_steer_with_chat_chips_matches_the_row_carrying_their_routes(self) -> None:
        sess, [steer_seq], latest = self.steered_chat()
        # chat_reference_routes_block's text after a steer's prompt.
        sent = ('Also check the logs\n\n[AgentsDock @chat routes]\n"@Other" #1: route_id=route_' + "a" * 32
                + " alias=chat1\n[End AgentsDock @chat routes]")
        with self.claude_transcript(self.TOOL_RESULT, self.queued_command_row("steer-uuid", "tool-result-uuid", sent)):
            await server.rewind_session("chat", rewind_request(to_seq=steer_seq, expected_latest_seq=latest))
        self.assertEqual(sess["fork_resume_session_at"], "tool-result-uuid")

    async def test_a_steer_whose_row_is_missing_or_ambiguous_leaves_the_chat_unchanged(self) -> None:
        for rows in [
            (self.TOOL_RESULT,),
            # The same text sent twice: either row could be this steer.
            (self.TOOL_RESULT,
             self.queued_command_row("twin-1", "tool-result-uuid", "Also check the logs"),
             self.queued_command_row("twin-2", "twin-1", "Also check the logs")),
        ]:
            sess, [steer_seq], latest = self.steered_chat()
            with self.claude_transcript(*rows):
                await self.assertRewindRejected(rewind_request(to_seq=steer_seq, expected_latest_seq=latest), 409, "rewind_boundary_ambiguous")
            # No reset and no fallback to the previous completed reply.
            self.assertEqual(sess["claude_session_id"], "claude-parent")
            self.assertNotIn("fork_resume_session_at", sess)
            self.assertEqual(self.stored_seqs(), list(range(1, latest + 1)))

    async def test_a_codex_steer_is_refused(self) -> None:
        _, [steer_seq], latest = self.steered_chat(backend="codex")
        await self.assertRewindRejected(rewind_request(to_seq=steer_seq, expected_latest_seq=latest), 409, "rewind_steer_unsupported")
        self.assertEqual(self.stored_seqs(), list(range(1, latest + 1)))

    async def test_a_restart_after_a_steer_rewind_does_not_stop_the_kept_run(self) -> None:
        # The steered run keeps its start and tool call but has no terminal row. A server killed
        # before the tombstone's metadata flush still reports that tool call as the latest event.
        sess, [steer_seq], latest = self.steered_chat()
        with self.claude_transcript(self.TOOL_RESULT, self.queued_command_row("steer-uuid", "tool-result-uuid", "Also check the logs")):
            await server.rewind_session("chat", rewind_request(to_seq=steer_seq, expected_latest_seq=latest))
        self.assertIsNone(server.abandoned_turn_after_restart("chat", {**sess, "latest_event_type": "tool_started"}))


if __name__ == "__main__":
    unittest.main()


class RewindOutputsTests(RewindFixture):
    """Canvases and published files follow the rewound history."""

    def setUp(self) -> None:
        super().setUp()
        files_patch = patch.object(server, "FILES_ROOT", self.state / "files")
        files_patch.start()
        self.addCleanup(files_patch.stop)

    def canvas_dir(self) -> Path:
        directory = self.state / "canvases" / "chat"
        directory.mkdir(parents=True, exist_ok=True)
        return directory

    def snapshot(self, run_id: str, **canvases: str) -> Path:
        directory = server.canvas_checkpoints_dir("chat") / run_id
        directory.mkdir(parents=True, exist_ok=True)
        for name, source in canvases.items():
            (directory / f"{name}.canvas.tsx").write_text(source)
        return directory

    def publish_artifact(self) -> Path:
        artifact_dir = self.state / "files" / "art_0123456789abcdef"
        artifact_dir.mkdir(parents=True)
        (artifact_dir / "plot.png").write_bytes(b"png")
        (artifact_dir / "meta.json").write_text(json.dumps({"id": "art_0123456789abcdef", "session_id": "chat", "kind": "artifact"}))
        with server.events_path("chat").open("a", encoding="utf-8") as stream:
            stream.write(json.dumps({"session_id": "chat", "seq": 11, "id": "e11", "type": "artifact_created", "run_id": "third",
                                     "ts": "2026-09-08T10:05:30Z", "artifact": {"id": "art_0123456789abcdef", "filename": "plot.png"}}) + "\n")
        return artifact_dir

    def test_snapshot_starts_with_the_first_canvas_and_records_empty_turns_after(self) -> None:
        server.snapshot_session_canvases_sync("chat", "first")
        self.assertFalse(server.canvas_checkpoints_dir("chat").exists())
        directory = self.canvas_dir()
        (directory / "board.canvas.tsx").write_text("v2")
        (directory / "board.canvas.data.json").write_text("{}")
        server.snapshot_session_canvases_sync("chat", "second")
        self.assertEqual([path.name for path in (server.canvas_checkpoints_dir("chat") / "second").iterdir()], ["board.canvas.tsx"])
        (directory / "board.canvas.tsx").unlink()
        server.snapshot_session_canvases_sync("chat", "third")
        self.assertEqual(list((server.canvas_checkpoints_dir("chat") / "third").iterdir()), [])
        with patch.object(server, "CODE_DIFF_CHECKPOINT_MAX_PER_SESSION", 1):
            server.snapshot_session_canvases_sync("chat", "fourth")
        self.assertEqual(sorted(path.name for path in server.canvas_checkpoints_dir("chat").iterdir()), ["fourth"])

    async def test_rewind_restores_canvases_and_deletes_published_files(self) -> None:
        sess = self.chat(latest_event_seq=11)
        self.snapshot("second", board="v2")
        self.snapshot("third", board="v3", extra="extra")
        directory = self.canvas_dir()
        (directory / "board.canvas.tsx").write_text("v3")
        (directory / "board.canvas.data.json").write_text('{"kept": true}')
        # Comment threads are the user's, like UI state: kept with a surviving canvas, gone with a removed one.
        (directory / "board.canvas.comments.json").write_text('{"threads": []}')
        (directory / "extra.canvas.tsx").write_text("extra")
        (directory / "extra.canvas.data.json").write_text("{}")
        (directory / ".extra.canvas.build.json").write_text("{}")
        (directory / "extra.canvas.comments.json").write_text('{"threads": []}')
        artifact_dir = self.publish_artifact()

        with self.claude_transcript():
            result = await server.rewind_session("chat", rewind_request(expected_latest_seq=11))

        self.assertEqual(result["provider_rewind"], "claude_fork")
        self.assertEqual((directory / "board.canvas.tsx").read_text(), "v2")
        self.assertEqual((directory / "board.canvas.data.json").read_text(), '{"kept": true}')
        self.assertEqual(sorted(path.name for path in directory.iterdir()), ["board.canvas.comments.json", "board.canvas.data.json", "board.canvas.tsx"])
        self.assertFalse(artifact_dir.exists())
        self.assertEqual(sorted(path.name for path in server.canvas_checkpoints_dir("chat").iterdir()), ["second"])
        tombstone = self.stored_events()[-1]
        self.assertEqual(tombstone["type"], "history_rewound")
        self.assertEqual(tombstone["outputs_reverted"], {"canvases": 2, "artifacts": 1})
        self.assertEqual(sess["latest_event_type"], "history_rewound")

    async def test_rewind_before_the_first_canvas_removes_every_canvas(self) -> None:
        self.chat()
        self.snapshot("third", board="v3")
        directory = self.canvas_dir()
        (directory / "board.canvas.tsx").write_text("v3")

        with self.claude_transcript():
            await server.rewind_session("chat", rewind_request())

        self.assertEqual(list(directory.iterdir()), [])
        self.assertEqual(self.stored_events()[-1]["outputs_reverted"], {"canvases": 1, "artifacts": 0})

    async def test_rewind_leaves_untracked_canvases_alone(self) -> None:
        self.chat()
        directory = self.canvas_dir()
        (directory / "board.canvas.tsx").write_text("legacy")

        with self.claude_transcript():
            await server.rewind_session("chat", rewind_request())

        self.assertEqual((directory / "board.canvas.tsx").read_text(), "legacy")
        self.assertEqual(self.stored_events()[-1]["outputs_reverted"], {"canvases": 0, "artifacts": 0})


class MailboxRewindTests(RewindFixture):
    """A chat that exchanges passive mail with a peer; mail rows lie before and after the edited turn.

    Every mail row is written by the server's own send, read and receipt code on a real mailbox ledger.
    """

    PAIR = "pair_" + "1" * 32
    # Named by what each message is when the chat is rewound to its third turn.
    RECEIVED_BEFORE_READ_AFTER = "handoff_" + "1" * 32
    SENT_BEFORE_READ_AFTER = "handoff_" + "2" * 32
    RECEIVED_AND_READ_AFTER = "handoff_" + "3" * 32
    SENT_AFTER = "handoff_" + "4" * 32
    SENT_AFTER_TO_ANOTHER_SERVER = "handoff_" + "5" * 32
    UNREAD = "handoff_" + "6" * 32

    def events(self):
        return super().events()[:7]

    async def asyncSetUp(self) -> None:
        ledger = server.CrossChatStore(Path(self._temp.name) / "cross-chat.sqlite3")
        await ledger.initialize()
        for item in (patch.object(server, "CROSS_CHAT", ledger), patch.object(server, "CROSS_CHAT_EVENT_TYPE_CACHE", OrderedDict()),
                     patch.object(server, "CHAT_MAILBOX_PENDING", set()), patch.object(server, "CROSS_SERVER_ROUTES", {})):
            item.start()
            self.addCleanup(item.stop)

    def append_rows(self, *rows: dict) -> None:
        """Turn rows the fixture writes itself, after the rows the server appended."""
        seq = self.stored_events()[-1]["seq"]
        with server.events_path("chat").open("a", encoding="utf-8") as stream:
            for offset, row in enumerate(rows, 1):
                stream.write(json.dumps({"session_id": "chat", **row, "seq": seq + offset, "id": f"e{seq + offset}"}) + "\n")
        # The server's next append reads the tail again.
        server.EVENT_SEQ_CACHE.pop("chat", None)

    async def mail(self, message_id: str, source: str, target: str, run_id: str) -> None:
        record, _created = await server.CROSS_CHAT.create_instruction(
            envelope_id=message_id, source_session_id=source, source_run_id=run_id, target_session_id=target,
            body=f"Synthetic request {message_id[-1]}", idempotency_key=message_id, authorization_kind="configured_route",
            authorization_route_id="route_" + ("a" if source == "chat" else "b") * 32, authorization_pair_id=self.PAIR,
            initial_status="stored",
        )
        await server.publish_chat_mailbox_message(record)

    async def read(self, reader: str, sender: str, run_id: str) -> list[str]:
        """What `chats read --sender` does for one run."""
        page = await server.CROSS_CHAT.mailbox_call(
            "read_sender", target_session_id=reader, source_session_id=sender, reader_run_id=run_id,
            request_id=f"read-by-{run_id}", allowed_pair_ids=[self.PAIR], now=server.now_iso(),
        )
        for row in page["messages"]:
            await server.publish_chat_mailbox_read(row)
        return [row["message_id"] for row in page["messages"]]

    async def unread(self) -> list[str]:
        """What `chats inbox` offers the chat's agent."""
        page = await server.CROSS_CHAT.mailbox_call("list_messages", "chat", None, [self.PAIR], unread_only=True)
        return [row["message_id"] for row in page["messages"]]

    async def wake_row(self) -> dict:
        def operation():
            with server.CROSS_CHAT._transaction() as connection:
                return dict(connection.execute("SELECT * FROM chat_mailbox_wakes WHERE target_session_id='chat'").fetchone())
        return await server.CROSS_CHAT._call(operation)

    def mail_rows(self, session_id: str = "chat", after_seq: int = 0) -> list[tuple[str, str]]:
        return [(event["type"].removeprefix("chat_conversation_message_"), event["cross_chat_envelope_id"])
                for event in server.iter_session_events(session_id)
                if event.get("delivery_mode") == "mailbox" and event["seq"] > after_seq]

    async def mailed_chat(self, backend: str = "claude", *, third_started: dict | None = None, **overrides) -> dict:
        """Turns "first" and "second" stay; "third" and a mailbox wake turn after it are removed by a rewind to "third"."""
        sess = self.chat(backend, latest_event_seq=7, latest_agent_event_seq=6, last_read_agent_event_seq=6, **overrides)
        self.sessions["peer"] = {"id": "peer", "backend": "claude", "title": "Peer", "created_at": "2026-09-08T10:00:00Z"}
        server.events_path("peer").parent.mkdir(parents=True)
        await self.mail(self.RECEIVED_BEFORE_READ_AFTER, "peer", "chat", "peer-run")
        await self.mail(self.SENT_BEFORE_READ_AFTER, "chat", "peer", "second")
        started, text, finished = RewindFixture.events(self)[7:]
        self.append_rows(started, *([third_started] if third_started else []), text, finished)
        self.assertEqual(await self.read("peer", "chat", "peer-run"), [self.SENT_BEFORE_READ_AFTER])
        await self.mail(self.RECEIVED_AND_READ_AFTER, "peer", "chat", "peer-run")
        # The idle chat is woken once for its two unread messages; the wake turn reads them and sends two.
        wake = {"run_id": "wake", "purpose": "chat_mailbox_wake", "provider_context_mode": "chat"}
        claim = await server.CROSS_CHAT.mailbox_call("claim_wake", "chat", [self.PAIR], now=server.now_iso())
        self.append_rows({"type": "turn_started", "ts": "2026-09-08T10:06:00Z", "prompt": "", **wake})
        self.assertTrue(await server.CROSS_CHAT.mailbox_call(
            "admit_wake", "chat", claim["claim_id"], "wake", [self.PAIR], now=server.now_iso()))
        self.assertEqual(await self.read("chat", "peer", "wake"), [self.RECEIVED_BEFORE_READ_AFTER, self.RECEIVED_AND_READ_AFTER])
        await self.mail(self.SENT_AFTER, "chat", "peer", "wake")
        item, _created = await server.CROSS_CHAT.cross_server_call("enqueue", {
            "id": self.SENT_AFTER_TO_ANOTHER_SERVER, "message_id": self.SENT_AFTER_TO_ANOTHER_SERVER, "kind": "mail",
            "pair_id": "pair_" + "2" * 32, "route_id": "route_" + "c" * 32, "source_session_id": "chat", "source_title": "Chat",
            "source_run_id": "wake", "idempotency_key": "to-another-server", "target_server_identity": "srv-remote",
            "target_session_id": "sess_remote", "body": "Synthetic request 5", "reply_to_message_id": None,
        })
        await server.append_cross_chat_event_once(
            "chat", server.cross_server_message_record(item), "chat_conversation_message_registered", "stored",
            "Agent mail queued for a chat on another server.", run_id="wake",
        )
        self.append_rows({"type": "turn_finished", "ts": "2026-09-08T10:07:00Z", "exit_code": 0, "result_text": "Mail answer",
                          "provider_thread_id": "thread-1", "provider_turn_id": "wake-turn", **wake})
        await self.mail(self.UNREAD, "peer", "chat", "peer-run")
        self.assertEqual(self.mail_rows(), [
            ("received", self.RECEIVED_BEFORE_READ_AFTER), ("registered", self.SENT_BEFORE_READ_AFTER),
            ("read", self.SENT_BEFORE_READ_AFTER), ("received", self.RECEIVED_AND_READ_AFTER),
            ("read", self.RECEIVED_BEFORE_READ_AFTER), ("read", self.RECEIVED_AND_READ_AFTER),
            ("registered", self.SENT_AFTER), ("registered", self.SENT_AFTER_TO_ANOTHER_SERVER), ("received", self.UNREAD),
        ])
        return sess

    def request(self):
        return rewind_request(expected_latest_seq=self.stored_events()[-1]["seq"])

    def assertMailAfterRewind(self, sess: dict, result: dict) -> None:
        """The timeline follows the ledger: unread mail and the receipts of the cards that stay are recorded again."""
        stored = self.stored_events()
        tombstone = next(event for event in stored if event["type"] == "history_rewound")
        self.assertEqual((result["read_mail_removed"], tombstone["read_mail_removed"]), (2, 2))
        self.assertEqual(self.mail_rows(), [
            ("received", self.RECEIVED_BEFORE_READ_AFTER), ("registered", self.SENT_BEFORE_READ_AFTER),
            ("read", self.SENT_BEFORE_READ_AFTER), ("read", self.RECEIVED_BEFORE_READ_AFTER), ("received", self.UNREAD),
        ])
        self.assertEqual([event["type"] for event in stored if event["seq"] < tombstone["seq"] and event.get("delivery_mode")],
                         ["chat_conversation_message_received", "chat_conversation_message_registered"])
        self.assertEqual(sess["rewound_mail_ids"], [self.RECEIVED_AND_READ_AFTER, self.SENT_AFTER, self.SENT_AFTER_TO_ANOTHER_SERVER])

    async def test_a_claude_rewind_past_mail_keeps_unread_mail_and_drops_the_cards_of_read_and_sent_mail(self) -> None:
        sess = await self.mailed_chat()
        # The unread message arrived a day before the rewind.
        path = server.events_path("chat")
        *lines, last = path.read_text(encoding="utf-8").splitlines(keepends=True)
        unread_row = {**json.loads(last), "ts": "2026-09-07T09:00:00Z"}
        self.assertEqual((unread_row["type"], unread_row["cross_chat_envelope_id"]), ("chat_conversation_message_received", self.UNREAD))
        path.write_text("".join(lines) + json.dumps(unread_row) + "\n", encoding="utf-8")
        with self.claude_transcript():
            result = await server.rewind_session("chat", self.request())
        self.assertEqual((result["provider_rewind"], result["from_seq"], sess["fork_resume_session_at"]), ("claude_fork", 10, "second-uuid"))
        self.assertMailAfterRewind(sess, result)
        # The card is the row that was removed, under a new sequence number, event id and date. An old date
        # would date the chat back in the list, which follows its newest row.
        again = self.stored_events()[-1]
        unchanged = lambda event: {key: value for key, value in event.items() if key not in ("seq", "id", "ts")}
        self.assertEqual(unchanged(again), {**unchanged(unread_row), "restored_by_rewind": True})
        self.assertGreater(again["seq"], unread_row["seq"])
        self.assertNotEqual(again["id"], unread_row["id"])
        self.assertEqual((sess["updated_at"], sess["latest_event_at"]), (again["ts"], again["ts"]))
        self.assertGreaterEqual(again["ts"], next(event["ts"] for event in self.stored_events() if event["type"] == "history_rewound"))
        # Saved with the truncation, so a restart cannot bring a removed card back.
        self.assertTrue(any(call.kwargs.get("durable") for call in server.STORE.save.await_args_list))

    async def test_a_codex_rewind_past_mail_rows(self) -> None:
        sess = await self.mailed_chat("codex")
        server.CODEX_THREAD_SESSION_INDEX["thread-1"] = "chat"
        with patch.object(server, "fork_codex_thread", AsyncMock(return_value="forked-thread")) as fork, patch.object(
            server, "bind_forked_codex_thread", AsyncMock(side_effect=self.persisting_bind),
        ):
            result = await server.rewind_session("chat", self.request())
        fork.assert_awaited_once_with("thread-1", sess, last_turn_id="turn-2")
        self.assertEqual(result["provider_rewind"], "codex_fork")
        self.assertMailAfterRewind(sess, result)

    async def test_mail_that_arrives_while_the_provider_is_rewound_keeps_its_card(self) -> None:
        # The rows to remove are read before the Codex fork, which can take seconds; the truncation
        # also removes a row appended meanwhile, and reports it.
        late = "handoff_" + "7" * 32
        sess = await self.mailed_chat("codex")
        server.CODEX_THREAD_SESSION_INDEX["thread-1"] = "chat"

        async def fork(*_args, **_kwargs):
            await self.mail(late, "peer", "chat", "peer-run")
            return "forked-thread"

        with patch.object(server, "fork_codex_thread", AsyncMock(side_effect=fork)), patch.object(
            server, "bind_forked_codex_thread", AsyncMock(side_effect=self.persisting_bind),
        ):
            await server.rewind_session("chat", self.request())
        self.assertEqual(self.mail_rows()[-2:], [("received", self.UNREAD), ("received", late)])
        self.assertNotIn(late, sess["rewound_mail_ids"])
        self.assertEqual(await self.unread(), [self.UNREAD, late])

    async def test_a_cursor_rewind_past_mail_rows(self) -> None:
        sess = await self.mailed_chat("cursor", cursor_session_id="native-cursor", third_started={
            "type": "process_started", "run_id": "third", "backend": "cursor", "ts": "2026-09-08T10:04:01Z", "cursor_root_blob_id": "root"})
        with patch.object(cursor_history, "has_blob", return_value=True), \
                patch.object(cursor_history, "copy_session", return_value=[self.state / "copy"]) as copied:
            result = await server.rewind_session("chat", self.request())
        self.assertEqual((result["provider_rewind"], copied.call_args.args[3]), ("cursor_fork", "root"))
        self.assertMailAfterRewind(sess, result)

    async def test_an_antigravity_rewind_past_mail_rows(self) -> None:
        sess = await self.mailed_chat("gemini", gemini_session_id="conversation", third_started={
            "type": "process_started", "run_id": "third", "backend": "gemini", "ts": "2026-09-08T10:04:01Z",
            "gemini_conversation": "conversation", "gemini_prompt_count": 2})
        with patch.object(server.gemini_history, "prompt_count", return_value=4), \
                patch.object(server.gemini_history, "copy_conversation", return_value="copy") as copied:
            result = await server.rewind_session("chat", self.request())
        self.assertEqual((result["provider_rewind"], copied.call_args.kwargs["prompts"]), ("gemini_fork", 2))
        self.assertMailAfterRewind(sess, result)

    async def test_unread_mail_is_still_offered_and_read_mail_is_not_after_a_rewind(self) -> None:
        sess = await self.mailed_chat()
        self.assertEqual(await self.unread(), [self.UNREAD])
        wake_before = await self.wake_row()
        self.assertEqual((wake_before["state"], wake_before["run_id"]), ("admitted", "wake"))
        with self.claude_transcript():
            await server.rewind_session("chat", self.request())
        # The ledger is as it was: the read mail stays read, the unread message is in the inbox, and the wake the
        # removed turn used is neither released nor due again for the mail it covered.
        self.assertEqual(await self.unread(), [self.UNREAD])
        self.assertEqual(await self.wake_row(), wake_before)
        self.assertIn("chat", server.CHAT_MAILBOX_PENDING)
        claim = await server.CROSS_CHAT.mailbox_call("claim_wake", "chat", [self.PAIR], now=server.now_iso())
        newest = await server.CROSS_CHAT.mailbox_call("list_messages", "chat", None, [self.PAIR], unread_only=True)
        self.assertEqual(claim["through_seq"], newest["messages"][0]["mailbox_seq"])
        self.assertEqual(server.scan_queued_turns_from_events([("chat", sess)]), {})
        # The agent's next read gets the unread message only, and its receipt joins the card recorded after the rewind.
        self.assertEqual(await self.read("chat", "peer", "after-rewind"), [self.UNREAD])
        self.assertEqual(self.mail_rows()[-2:], [("received", self.UNREAD), ("read", self.UNREAD)])
        self.assertEqual(await self.unread(), [])

    async def test_a_caller_that_goes_away_after_the_truncation_does_not_leave_mail_hidden(self) -> None:
        sess = await self.mailed_chat()
        with self.claude_transcript():
            await self.rewind_with_the_caller_cancelled_after_the_truncation(self.request())
        # The rows are gone, so what follows their removal is done as well: the tombstone the apps drop them on,
        # the unread card, and the receipts of the two cards that stay.
        stored = self.stored_events()
        tombstone = next(event for event in stored if event["type"] == "history_rewound")
        self.assertEqual((tombstone["from_seq"], tombstone["read_mail_removed"]), (10, 2))
        self.assertEqual([(event["type"].removeprefix("chat_conversation_message_"), event["cross_chat_envelope_id"])
                          for event in stored if event["seq"] > tombstone["seq"]],
                         [("read", self.SENT_BEFORE_READ_AFTER), ("read", self.RECEIVED_BEFORE_READ_AFTER), ("received", self.UNREAD)])
        self.assertEqual(sess["rewound_mail_ids"], [self.RECEIVED_AND_READ_AFTER, self.SENT_AFTER, self.SENT_AFTER_TO_ANOTHER_SERVER])
        # The agent's read of the unread message is recorded on its card.
        self.assertEqual(await self.read("chat", "peer", "after-rewind"), [self.UNREAD])
        self.assertEqual(self.mail_rows()[-1], ("read", self.UNREAD))

    async def test_restore_checkpoint_is_not_refused_over_mail_rows(self) -> None:
        await self.mailed_chat()
        server.checkpoints_dir("chat").mkdir(parents=True)
        (server.checkpoints_dir("chat") / "third").write_text("c" * 40)
        async with server.session_checkpoint_restore("chat", "third") as (commit, _objects_dir):
            self.assertEqual(commit, "c" * 40)
        self.assertEqual(self.stored_events()[-1]["type"], "workspace_checkpoint_restored")

    async def test_a_later_rewind_does_not_count_the_read_mail_of_an_earlier_one_again(self) -> None:
        sess = await self.mailed_chat()
        with self.claude_transcript():
            await server.rewind_session("chat", self.request())
            # Further back: the range now holds the receipt recorded again for the card that had stayed. Its
            # message was read in a turn the first rewind removed, and left the conversation then.
            result = await server.rewind_session("chat", rewind_request(to_run_id="second", expected_latest_seq=self.stored_events()[-1]["seq"]))
        self.assertEqual((result["from_seq"], result["read_mail_removed"], sess["fork_resume_session_at"]), (4, 0, "first-uuid"))
        self.assertEqual(self.mail_rows(), [("received", self.UNREAD)])
        self.assertEqual(sess["rewound_mail_ids"], sorted([
            self.RECEIVED_BEFORE_READ_AFTER, self.SENT_BEFORE_READ_AFTER, self.RECEIVED_AND_READ_AFTER, self.SENT_AFTER,
            self.SENT_AFTER_TO_ANOTHER_SERVER,
        ]))
        self.assertEqual(await self.unread(), [self.UNREAD])

    async def test_a_receipt_after_the_rewind_adds_no_row_for_a_card_the_rewind_removed(self) -> None:
        await self.mailed_chat()
        with self.claude_transcript():
            await server.rewind_session("chat", self.request())
        latest = self.stored_events()[-1]["seq"]
        peer_latest = list(server.iter_session_events("peer"))[-1]["seq"]
        # The peer reads the mail the removed turn sent, the hub brings a receipt from another server, and the
        # user deletes a message the removed turn had read.
        self.assertEqual(await self.read("peer", "chat", "peer-late"), [self.SENT_AFTER])
        await server.accept_cross_server_receipt(self.SENT_AFTER_TO_ANOTHER_SERVER, "2026-09-08T10:09:00Z")
        await server.delete_chat_mailbox_message("chat", self.RECEIVED_AND_READ_AFTER)
        self.assertEqual(self.stored_events()[-1]["seq"], latest)
        # The peer's own timeline, which kept its cards, gets both rows.
        self.assertEqual(self.mail_rows("peer", peer_latest),
                         [("read", self.SENT_AFTER), ("deleted", self.RECEIVED_AND_READ_AFTER)])
        # A card that stayed still gets its rows.
        await server.delete_chat_mailbox_message("chat", self.RECEIVED_BEFORE_READ_AFTER)
        self.assertEqual(self.mail_rows()[-1], ("deleted", self.RECEIVED_BEFORE_READ_AFTER))

    async def test_a_restart_after_the_rewind_neither_adds_nor_loses_a_mail_row(self) -> None:
        await self.mailed_chat()
        with self.claude_transcript():
            await server.rewind_session("chat", self.request())
        rows = {session_id: self.mail_rows(session_id) for session_id in ("chat", "peer")}
        # A new process: no remembered rows, no pending set, and the startup replay of the mailbox ledger.
        reopened = server.CrossChatStore(server.CROSS_CHAT.path)
        await reopened.initialize()
        with patch.object(server, "CROSS_CHAT", reopened), patch.object(server, "CROSS_CHAT_EVENT_TYPE_CACHE", OrderedDict()), \
                patch.object(server, "CHAT_MAILBOX_PENDING", set()):
            self.assertEqual(await reopened.mailbox_call("recover_wakes"), 0)
            await server.reconcile_cross_chat_handoffs()
            self.assertEqual({session_id: self.mail_rows(session_id) for session_id in ("chat", "peer")}, rows)
            self.assertEqual(server.CHAT_MAILBOX_PENDING, {"chat", "peer"})
            self.assertEqual(await self.unread(), [self.UNREAD])
            # A receipt that arrives only now is judged by the saved chat, not by rows a scan no longer finds.
            self.assertEqual(await self.read("peer", "chat", "peer-late"), [self.SENT_AFTER])
            self.assertEqual(self.mail_rows(), rows["chat"])

    async def test_rows_of_a_delivery_that_runs_in_the_chat_still_refuse_the_rewind(self) -> None:
        # Their ledgers read the chat's rows back by these ids after a restart; passive mail's ledger does not.
        for row in (
            {"type": "turn_queued", "purpose": "cross_chat_handoff_delivery", "cross_chat_envelope_id": "handoff_direct"},
            {"type": "chat_conversation_message_started", "conversation_mode": "async_route_v1", "cross_chat_envelope_id": "handoff_direct"},
            {"type": "turn_started", "run_id": "leg", "cross_chat_exchange_id": "exchange-1", "cross_chat_exchange_leg_id": "leg-1"},
            {"type": "cross_chat_exchange_leg_delivered", "exchange_id": "exchange-1", "exchange_leg_id": "leg-1"},
            {"type": "turn_started", "run_id": "team", "secure_peer_envelope_id": "env-1"},
        ):
            with self.subTest(row=row["type"], keys=sorted(set(row) & set(server.REWIND_FOREIGN_IDENTITY_KEYS))):
                self.chat(latest_event_seq=7)
                self.append_rows(*RewindFixture.events(self)[7:], {"ts": "2026-09-08T10:06:00Z", **row})
                before = self.stored_events()
                refused = await self.assertRewindRejected(self.request(), 409, "rewind_cross_chat_history")
                self.assertEqual(refused.detail["message"], (
                    "Turns after that point hold a direct cross-chat delivery, an ask/wait exchange or a Team Network "
                    "delivery, whose records refer to those turns. They cannot be rewound."
                ))
                self.assertEqual(self.stored_events(), before)
