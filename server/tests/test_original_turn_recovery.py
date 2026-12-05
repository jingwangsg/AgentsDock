import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, patch

import agent_server as server


class OriginalTurnRecoveryTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "events.jsonl"
        self.session = {"id": "s", "backend": "cursor", "cursor_session_id": "native", "cwd": directory.name}
        self.start = {"seq": 1, "type": "turn_started", "run_id": "original", "backend": "cursor",
                      "restart_resume_client_capabilities": []}
        self.stop = {"seq": 5, "type": "turn_stopped", "run_id": "original", "backend": "cursor",
                     "recovered_after_restart": True,
                     "restart_resume_binding": {"server": "host", "native_id": "native", "cwd": directory.name}}
        self.enterContext(patch.object(server, "events_path", return_value=self.path))

    def candidate(self, *events, session=None):
        self.path.write_text("".join(json.dumps(e) + "\n" for e in events))
        return server.restart_resume_boundary("s", self.session if session is None else session, "host")

    def test_authentic_boundary_matches_only_original_native_context(self):
        found = self.candidate(self.start, self.stop)
        self.assertEqual((found["run_id"], found["seq"]), ("original", 5))
        legacy_start = {k: v for k, v in self.start.items() if k != "restart_resume_client_capabilities"}
        self.assertIsNone(self.candidate(legacy_start, self.stop))
        self.assertIsNone(self.candidate(self.start, {"type": "assistant_text", "phase": "final_answer",
                                                    "run_id": "original"}, self.stop))
        for change in ({"archived": True}, {"cursor_session_id": "other"}, {"cwd": "/other"},
                       {"backend": "codex"}, {"_stop_recovery_through_seq": 1}, {"codex_needs_user_action": True},
                       {"gemini_goal": {"status": "paused"}}, {"scheduled_job_run": {"job_id": "job"}}):
            with self.subTest(change=change):
                self.assertIsNone(self.candidate(self.start, self.stop, session=self.session | change))
        for change in ({"forced_restart": True}, {"recovered_after_restart": False}, {"imported": True},
                       {"type": "turn_finished"}, {"restart_resume_binding": {}},
                       {"restart_resume_binding": self.stop["restart_resume_binding"] | {"server": "another"}}):
            with self.subTest(change=change):
                self.assertIsNone(self.candidate(self.start, self.stop | change))

    def test_user_work_and_newer_activity_supersede_the_marker(self):
        for change in ({"type": "turn_queued"}, {"type": "history_rewound"}, self.start | {"run_id": "new"}):
            with self.subTest(change=change):
                self.assertIsNone(self.candidate(self.start, self.stop, change))
        for field in ("job_id", "shared_chat_id", "chat_references", "team_references", "cross_chat_envelope_id"):
            with self.subTest(field=field):
                self.assertIsNone(self.candidate(self.start | {field: "grant"}, self.stop))

    def test_unresolved_approval_or_input_is_never_answered_by_recovery(self):
        req = {"type": "claude_interaction_requested", "interaction": {"id": "approval"}}
        self.assertIsNone(self.candidate(self.start, req, self.stop))
        self.assertIsNotNone(self.candidate(self.start, req, {"type": "claude_interaction_resolved",
                                                              "interaction_id": "approval"}, self.stop))

    def test_repeat_crash_requires_prior_progress_and_preserves_only_transport_hints(self):
        earlier = self.start | {"purpose": server.RESTART_RESUME_PURPOSE, "resumed_from_run_id": "older",
                                "restart_resume_client_capabilities": ["bogus", server.CODEX_INTERACTIVE_CLIENT_CAPABILITY]}
        self.assertIsNone(self.candidate(earlier, self.stop))
        candidate = self.candidate(earlier, {"type": "tool_finished", "run_id": "original"}, self.stop)
        self.assertEqual(candidate["client_capabilities"], [server.CODEX_INTERACTIVE_CLIENT_CAPABILITY])

    def test_live_original_writer_and_missing_provider_store_block_restart(self):
        with patch.object(server, "provider_child_process_exists", return_value=True), \
             patch.object(server, "provider_child_process_start_identity", return_value="same-start"), \
             patch.object(server.cursor_history, "latest_root_blob_id", return_value="root") as root:
            binding = {"writer": {"host": server.socket.gethostname(), "pid": 1234, "start": "same-start"}}
            self.assertFalse(server.restart_resume_native_available(self.session, binding))
            root.assert_not_called()
            binding["writer"]["start"] = "reused-pid"
            self.assertTrue(server.restart_resume_native_available(self.session, binding))
            root.return_value = ""
            self.assertFalse(server.restart_resume_native_available(self.session, {}))

    def test_private_binding_is_redacted_and_provider_fallback_is_disabled_only_for_recovery(self):
        public = server.client_safe_event(self.stop)
        self.assertTrue(public["local_resume_enrolled"])
        self.assertNotIn("restart_resume_binding", public)
        self.assertIn("restart_resume_binding", self.stop)
        with patch.dict(server.RUN_METADATA, {"resumed": {"purpose": server.RESTART_RESUME_PURPOSE}}):
            with self.assertRaisesRegex(RuntimeError, "Original workspace"):
                server.require_original_restart_context("resumed", self.session, None, self.session["cwd"])
            server.require_original_restart_context("ordinary", self.session, None, self.session["cwd"])

    async def test_idle_only_admission_and_second_observation(self):
        self.candidate(self.start, self.stop)
        admitted = []
        async def accept(sid, req, **options):
            self.assertFalse(options["queue_if_busy"])
            self.assertEqual(req.display_prompt, "")
            self.assertEqual(req.purpose, server.RESTART_RESUME_PURPOSE)
            self.assertNotEqual(req.prompt, self.start.get("prompt"))
            admitted.append(options["restart_resume"]["run_id"])
            with self.path.open("a") as f:
                f.write(json.dumps(self.start | {"seq": 6, "run_id": "replacement"}) + "\n")
        self.enterContext(patch.object(server.STORE, "sessions", {"s": self.session}))
        self.enterContext(patch.object(server, "server_identity", return_value="host"))
        self.enterContext(patch.object(server, "restart_resume_native_available", return_value=True))
        self.enterContext(patch.object(server, "wait_for_queue_recovery_admission", AsyncMock()))
        self.enterContext(patch.object(server, "_start_turn_locked", side_effect=accept))
        with patch.dict(server.QUEUED_TURNS, {"s": [{"queued_id": "human"}]}):
            await server.resume_interrupted_turns_after_start()
        self.assertEqual(admitted, [])
        await server.resume_interrupted_turns_after_start()
        await server.resume_interrupted_turns_after_start()
        self.assertEqual(admitted, ["original"])
