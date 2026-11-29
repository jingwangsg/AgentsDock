"""Standalone scheduled jobs start a new chat for every run, like Codex cron.

Regression for a standalone job that never ran while its parent chat held a
days-long goal: the per-chat busy check deferred it every minute and posted a
DEFERRED card each time. A run chat is archived when the run ends only if the
job archives successful runs, as Codex's "Archive successful runs".
"""
import asyncio
import json
import os
import unittest
from collections import deque
from pathlib import Path
from unittest.mock import AsyncMock, Mock, patch

import agent_server


PARENT = "sess_parent_goal"


def parent_session() -> dict:
    return {
        "id": PARENT,
        "title": "Training goal",
        "folder": "Research",
        "cwd": "/tmp/work",
        "backend": agent_server.BACKEND_CODEX,
        "model": "gpt-5.6-sol",
        "effort": "high",
        "system_prompt": "Be brief.",
        "archived": False,
    }


def due_job(job_id: str, context_mode: str) -> dict:
    return {
        "id": job_id,
        "session_id": PARENT,
        "title": f"Monitor {context_mode}",
        "prompt": "Check the training run.",
        "schedule_kind": "interval",
        "interval_seconds": 1800,
        "timezone": "UTC",
        "enabled": True,
        "loop": True,
        "run_count": 0,
        "next_run_at": 1.0,
        "scheduled_run_at": 1.0,
        "context_mode": context_mode,
        "backend": agent_server.BACKEND_CODEX,
        "_revision": agent_server.new_job_revision(),
    }


class SchedulerBusyParentTests(unittest.IsolatedAsyncioTestCase):
    async def test_busy_parent_runs_standalone_and_silently_defers_chat_job(self) -> None:
        store = agent_server.JobStore()
        store.jobs = {
            "job_standalone": due_job("job_standalone", "standalone"),
            "job_chat": due_job("job_chat", "chat"),
        }
        iterations = 0

        async def one_iteration(_delay: float) -> None:
            nonlocal iterations
            iterations += 1
            if iterations > 1:
                raise asyncio.CancelledError

        events = AsyncMock()
        with (
            patch.object(agent_server.STORE, "sessions", {PARENT: parent_session()}),
            patch.object(agent_server, "BUSY_SESSIONS", {PARENT}),
            patch.object(agent_server, "SERVER_MAINTENANCE_SESSIONS", set()),
            patch.object(agent_server, "managed_server_update_scheduled_job_blocker", return_value=None),
            patch.object(agent_server, "turn_start_blocker", AsyncMock(return_value=None)),
            patch.object(agent_server, "host_pressure_snapshot", return_value={"available_mem_mb": 65536}),
            patch.object(agent_server, "JOB_DEFER_EVENT_MIN_SECONDS", 0),
            patch.object(agent_server.time, "time", return_value=2.0),
            patch.object(agent_server.asyncio, "sleep", side_effect=one_iteration),
            patch.object(store, "save", new_callable=AsyncMock),
            patch.object(store, "run_job", new_callable=AsyncMock) as run_job,
            patch.object(agent_server, "append_event", events),
        ):
            with self.assertRaises(asyncio.CancelledError):
                await store.scheduler_loop()

        run_job.assert_awaited_once_with("job_standalone")
        chat_job = store.jobs["job_chat"]
        self.assertEqual(chat_job["last_defer_reason"], agent_server.JOB_CHAT_BUSY_DETAIL)
        self.assertEqual(chat_job["scheduled_run_at"], 1.0)
        self.assertNotIn("job_deferred", [call.args[1] for call in events.await_args_list])


class StandaloneRunChatTests(unittest.IsolatedAsyncioTestCase):
    async def test_standalone_run_starts_a_new_chat_with_parent_settings(self) -> None:
        store = agent_server.JobStore()
        store.jobs = {"job_standalone": due_job("job_standalone", "standalone")}
        sessions = {PARENT: parent_session()}
        start_turn = AsyncMock(return_value={"run_id": "run_standalone"})
        events = AsyncMock()
        with (
            patch.object(agent_server.STORE, "sessions", sessions),
            patch.object(agent_server.STORE, "save", new_callable=AsyncMock),
            patch.object(agent_server, "BUSY_SESSIONS", {PARENT}),
            patch.object(agent_server, "start_turn", start_turn),
            patch.object(agent_server, "append_event", events),
            patch.object(store, "save", new_callable=AsyncMock),
        ):
            result = await store.run_job("job_standalone")

        self.assertEqual(result["run_id"], "run_standalone")
        run_chat_id = start_turn.await_args.args[0]
        self.assertNotEqual(run_chat_id, PARENT)
        self.assertEqual(start_turn.await_args.kwargs["scheduled_job_owner_session_id"], PARENT)
        self.assertEqual(start_turn.await_args.kwargs["provider_context_mode"], "chat")
        run_chat = sessions[run_chat_id]
        self.assertEqual(
            {key: run_chat[key] for key in ("title", "folder", "cwd", "backend", "model", "effort", "system_prompt")},
            {
                "title": "Monitor standalone",
                "folder": "Research",
                "cwd": "/tmp/work",
                "backend": agent_server.BACKEND_CODEX,
                "model": "gpt-5.6-sol",
                "effort": "high",
                "system_prompt": "Be brief.",
            },
        )
        marker = {"job_id": "job_standalone", "session_id": PARENT}
        self.assertEqual(run_chat["scheduled_job_run"], marker)
        self.assertEqual(agent_server.public_session(run_chat, summary=True)["scheduled_job_run"], marker)
        self.assertNotIn("scheduled_job_run", agent_server.public_session(sessions[PARENT], summary=True))
        ran = [call.args for call in events.await_args_list if call.args[1] == "job_ran"]
        self.assertEqual(len(ran), 1)
        self.assertEqual(ran[0][0], PARENT)
        self.assertEqual(ran[0][2]["run_session_id"], run_chat_id)
        self.assertEqual(ran[0][2]["run_id"], "run_standalone")

    async def test_idle_gemini_parent_passes_its_permissions_to_the_new_run_chat(self) -> None:
        store = agent_server.JobStore()
        store.jobs = {"job_standalone": {**due_job("job_standalone", "standalone"), "backend": None}}
        sessions = {PARENT: {
            **parent_session(), "backend": "gemini", "model": None, "effort": None,
            "gemini_permission_mode": "plan",
        }}
        start_turn = AsyncMock(return_value={"run_id": "run_standalone"})
        events = AsyncMock()
        with (
            patch.object(agent_server.STORE, "sessions", sessions),
            patch.object(agent_server.STORE, "save", new_callable=AsyncMock),
            patch.object(agent_server, "BUSY_SESSIONS", set()),
            patch.object(agent_server, "start_turn", start_turn),
            patch.object(agent_server, "append_event", events),
            patch.object(store, "save", new_callable=AsyncMock),
        ):
            result = await store.run_job("job_standalone")

        self.assertEqual(result["run_id"], "run_standalone")
        run_chat_id = start_turn.await_args.args[0]
        self.assertEqual(set(sessions), {PARENT, run_chat_id})
        self.assertEqual(sessions[run_chat_id]["gemini_permission_mode"], "plan")
        self.assertEqual(start_turn.await_args.kwargs["provider_context_mode"], "chat")
        ran = [call.args for call in events.await_args_list if call.args[1] == "job_ran"]
        self.assertEqual(len(ran), 1)
        self.assertEqual(ran[0][2]["run_session_id"], run_chat_id)
        self.assertEqual(ran[0][2]["backend"], "gemini")
        self.assertEqual(ran[0][2]["message"], "Scheduled job ran in a new chat: Monitor standalone")

    async def test_cursor_standalone_run_isolates_cross_backend_settings_and_reports_backend(self) -> None:
        store = agent_server.JobStore()
        store.jobs = {
            "job_cursor_standalone": {
                **due_job("job_cursor_standalone", "standalone"),
                "backend": agent_server.BACKEND_CURSOR,
            }
        }
        sessions = {PARENT: parent_session()}
        start_turn = AsyncMock(return_value={"run_id": "run_cursor_standalone"})
        events = AsyncMock()
        with (
            patch.object(agent_server.STORE, "sessions", sessions),
            patch.object(agent_server.STORE, "save", new_callable=AsyncMock),
            patch.object(agent_server, "BUSY_SESSIONS", set()),
            patch.object(agent_server, "start_turn", start_turn),
            patch.object(agent_server, "append_event", events),
            patch.object(store, "save", new_callable=AsyncMock),
        ):
            result = await store.run_job("job_cursor_standalone")

        self.assertEqual(result["run_id"], "run_cursor_standalone")
        run_chat_id = start_turn.await_args.args[0]
        run_chat = sessions[run_chat_id]
        self.assertEqual(run_chat["backend"], agent_server.BACKEND_CURSOR)
        self.assertIsNone(run_chat["model"])
        self.assertIsNone(run_chat["effort"])
        self.assertEqual(run_chat["cwd"], "/tmp/work")
        self.assertEqual(run_chat["system_prompt"], "Be brief.")
        ran = [call.args for call in events.await_args_list if call.args[1] == "job_ran"]
        self.assertEqual(len(ran), 1)
        self.assertEqual(ran[0][2]["backend"], agent_server.BACKEND_CURSOR)
        self.assertEqual(ran[0][2]["run_session_id"], run_chat_id)

    async def test_failed_admission_deletes_the_empty_run_chat(self) -> None:
        store = agent_server.JobStore()
        store.jobs = {"job_standalone": due_job("job_standalone", "standalone")}
        sessions = {PARENT: parent_session()}
        failure = agent_server.HTTPException(status_code=503, detail="runtime unavailable")
        delete_session = AsyncMock()
        with (
            patch.object(agent_server.STORE, "sessions", sessions),
            patch.object(agent_server.STORE, "save", new_callable=AsyncMock),
            patch.object(agent_server, "BUSY_SESSIONS", {PARENT}),
            patch.object(agent_server, "start_turn", AsyncMock(side_effect=failure)),
            patch.object(agent_server, "delete_session", delete_session),
            patch.object(agent_server, "append_event", new_callable=AsyncMock),
            patch.object(store, "save", new_callable=AsyncMock),
        ):
            with self.assertRaises(agent_server.HTTPException):
                await store.run_job("job_standalone")

        run_chat_ids = [sid for sid in sessions if sid != PARENT]
        self.assertEqual(len(run_chat_ids), 1)
        delete_session.assert_awaited_once_with(run_chat_ids[0])

    async def test_admission_checks_the_dispatch_revision_against_the_owner(self) -> None:
        run_chat = {**parent_session(), "id": "sess_run", "scheduled_job_run": {"job_id": "job_standalone", "session_id": PARENT}}

        class Stop(Exception):
            pass

        assert_revision = AsyncMock()
        with (
            patch.object(agent_server.STORE, "sessions", {PARENT: parent_session(), "sess_run": run_chat}),
            patch.object(agent_server.JOBS, "assert_dispatch_revision", assert_revision),
            patch.object(agent_server, "validate_scheduled_job_chat_references", side_effect=Stop),
        ):
            with self.assertRaises(Stop):
                await agent_server._start_turn_locked(
                    "sess_run",
                    agent_server.TurnRequest(
                        prompt="Check the training run.",
                        purpose="scheduled_job",
                        job_id="job_standalone",
                        job_title="Monitor standalone",
                    ),
                    queue_if_busy=False,
                    scheduled_job_owner_session_id=PARENT,
                    scheduled_job_chat_references=True,
                    scheduled_job_revision="job_rev_test",
                )
        assert_revision.assert_awaited_once_with("job_standalone", PARENT, "job_rev_test")


class StandaloneRunReportTests(unittest.IsolatedAsyncioTestCase):
    @staticmethod
    async def echo_append_event(session_id, event_type, payload=None):
        return {"type": event_type, "session_id": session_id, **(payload or {})}

    def jobs(self, *, archive_successful_runs: bool) -> dict:
        return {"job_standalone": {
            **due_job("job_standalone", "standalone"),
            "archive_successful_runs": archive_successful_runs,
        }}

    def sessions(self) -> dict:
        return {
            PARENT: parent_session(),
            "sess_run": {
                **parent_session(),
                "id": "sess_run",
                "scheduled_job_run": {"job_id": "job_standalone", "session_id": PARENT},
            },
        }

    async def test_finished_run_reports_its_result_to_the_owning_chat(self) -> None:
        appended: list[tuple] = []

        async def record(session_id, event_type, payload=None):
            appended.append((session_id, event_type, dict(payload or {})))
            return {"seq": len(appended), "type": event_type, "session_id": session_id, **(payload or {})}

        terminal = {
            "run_id": "run_standalone",
            "exit_code": 0,
            "result_text": "Training is at step 1200.",
            "purpose": "scheduled_job",
            "job_id": "job_standalone",
            "job_title": "Monitor standalone",
        }
        archive = AsyncMock()
        with (
            patch.object(agent_server.STORE, "sessions", self.sessions()),
            patch.dict(agent_server.JOBS.jobs, self.jobs(archive_successful_runs=False)),
            patch.object(agent_server, "append_event", side_effect=record),
            patch.object(agent_server, "update_session", archive),
            patch.object(agent_server, "refresh_native_session_title", AsyncMock()),
            patch.object(agent_server, "schedule_generated_session_title", Mock()),
            patch.object(agent_server, "finalize_cross_chat_terminal", AsyncMock()),
            patch.object(agent_server, "schedule_model_capacity_resend", Mock()),
        ):
            await agent_server.append_turn_finished_event("sess_run", terminal)
            # A later turn the user sends in the run chat is not the job's run.
            await agent_server.append_turn_finished_event(
                "sess_run", {"run_id": "run_followup", "exit_code": 0, "result_text": "ok"},
            )

        reports = [entry for entry in appended if entry[1] == "job_finished"]
        self.assertEqual(len(reports), 1)
        session_id, _type, payload = reports[0]
        self.assertEqual(session_id, PARENT)
        self.assertEqual(payload["run_session_id"], "sess_run")
        self.assertEqual(payload["run_id"], "run_standalone")
        self.assertEqual(payload["backend"], agent_server.BACKEND_CODEX)
        self.assertEqual(payload["result_text"], "Training is at step 1200.")
        self.assertEqual(agent_server.scheduled_job_run_status({"type": "job_finished", **payload}), "completed")
        # Like a Codex cron run, the run chat stays in the chat list by default.
        archive.assert_not_awaited()

    async def test_completed_run_is_archived_when_the_job_archives_successful_runs(self) -> None:
        terminal = {
            "run_id": "run_standalone",
            "exit_code": 0,
            "result_text": "ok",
            "purpose": "scheduled_job",
            "job_id": "job_standalone",
            "job_title": "Monitor standalone",
        }
        archive = AsyncMock()
        with (
            patch.object(agent_server.STORE, "sessions", self.sessions()),
            patch.dict(agent_server.JOBS.jobs, self.jobs(archive_successful_runs=True)),
            patch.object(agent_server, "read_events", Mock(return_value=[
                {"type": "turn_started", "purpose": "scheduled_job", "run_id": "run_standalone"},
            ])),
            patch.object(agent_server, "append_event", side_effect=self.echo_append_event),
            patch.object(agent_server, "update_session", archive),
            patch.object(agent_server, "refresh_native_session_title", AsyncMock()),
            patch.object(agent_server, "schedule_generated_session_title", Mock()),
            patch.object(agent_server, "finalize_cross_chat_terminal", AsyncMock()),
            patch.object(agent_server, "schedule_model_capacity_resend", Mock()),
        ):
            await agent_server.append_turn_finished_event("sess_run", terminal)
        archive.assert_awaited_once()
        archived_id, archive_request = archive.await_args.args
        self.assertEqual(archived_id, "sess_run")
        self.assertEqual(archive_request.model_dump(exclude_unset=True), {"archived": True})

    async def test_failed_run_or_a_user_message_keeps_the_run_chat(self) -> None:
        cases = {
            "failed": ({"exit_code": 1}, [], set()),
            "steered": ({"exit_code": 0}, [{"type": "turn_steered", "prompt": "and the loss?"}], set()),
            "queued message already ran": ({"exit_code": 0}, [{"type": "turn_queued", "queued_id": "q1"}], set()),
            # Sent after the run's slot was freed, so it started without queueing.
            "user turn started": ({"exit_code": 0}, [{"type": "turn_started", "run_id": "run_user"}], set()),
            "user turn running": ({"exit_code": 0}, [], {"sess_run"}),
        }
        for name, (outcome, run_chat_events, busy) in cases.items():
            with self.subTest(name):
                archive = AsyncMock()
                with (
                    patch.object(agent_server.STORE, "sessions", self.sessions()),
                    patch.dict(agent_server.JOBS.jobs, self.jobs(archive_successful_runs=True)),
                    patch.object(agent_server, "BUSY_SESSIONS", busy),
                    patch.object(agent_server, "read_events", Mock(return_value=run_chat_events)),
                    patch.object(agent_server, "append_event", side_effect=self.echo_append_event),
                    patch.object(agent_server, "update_session", archive),
                    patch.object(agent_server, "refresh_native_session_title", AsyncMock()),
                    patch.object(agent_server, "schedule_generated_session_title", Mock()),
                    patch.object(agent_server, "finalize_cross_chat_terminal", AsyncMock()),
                    patch.object(agent_server, "schedule_model_capacity_resend", Mock()),
                ):
                    await agent_server.append_turn_finished_event("sess_run", {
                        "run_id": "run_standalone",
                        "result_text": "ok",
                        "purpose": "scheduled_job",
                        "job_id": "job_standalone",
                        "job_title": "Monitor standalone",
                        **outcome,
                    })
                archive.assert_not_awaited()

    async def test_a_run_whose_provider_never_started_fails_and_keeps_the_run_chat(self) -> None:
        # 2026-10-29: a standalone Claude job on a server without CLAUDE_CODE_OAUTH_TOKEN
        # was reported COMPLETED and its run chat archived as a successful run: a start
        # failure ends with exit_code None, which counted as completed.
        run_chat = self.sessions()["sess_run"]
        manifest = Path("/tmp/manifest.json")

        async def claude_print() -> None:
            with patch.dict(os.environ, {"CLAUDE_CODE_OAUTH_TOKEN": ""}):
                await agent_server.run_claude_print("sess_run", "run_standalone", "Check.", dict(run_chat), manifest)

        async def claude_sdk() -> None:
            # run_claude's refusals and every Agent SDK start failure end here, a chat-hosted job's included.
            await agent_server.finish_claude_sdk_start_failure(
                "sess_run", "run_standalone", agent_server.CLAUDE_OAUTH_TOKEN_MISSING_MESSAGE,
            )

        async def codex_exec() -> None:
            missing = FileNotFoundError(2, "No such file or directory", "codex")
            with patch.object(agent_server.asyncio, "create_subprocess_exec", AsyncMock(side_effect=missing)):
                await agent_server.run_codex_exec("sess_run", "run_standalone", "Check.", dict(run_chat), manifest)

        for name, start in {"Claude print": claude_print, "Claude SDK": claude_sdk, "Codex exec": codex_exec}.items():
            with self.subTest(name):
                events = AsyncMock(side_effect=self.echo_append_event)
                archive = AsyncMock()
                with (
                    patch.object(agent_server.STORE, "sessions", self.sessions()),
                    patch.dict(agent_server.JOBS.jobs, self.jobs(archive_successful_runs=True)),
                    patch.dict(agent_server.RUN_METADATA, {"run_standalone": {
                        "purpose": "scheduled_job",
                        "job_id": "job_standalone",
                        "job_title": "Monitor standalone",
                    }}),
                    patch.multiple(
                        agent_server,
                        append_event=events,
                        update_session=archive,
                        release_turn_slot=AsyncMock(return_value=True),
                        schedule_next_queued_turn=Mock(),
                        record_runtime_failure=Mock(),
                        capture_git_baseline=AsyncMock(return_value=None),
                        mark_codex_exec_context_usage_unavailable=AsyncMock(),
                        refresh_native_session_title=AsyncMock(),
                        schedule_generated_session_title=Mock(),
                        finalize_cross_chat_terminal=AsyncMock(),
                        schedule_model_capacity_resend=Mock(),
                    ),
                ):
                    await start()

                [terminal] = [call.args[2] for call in events.await_args_list if call.args[1] == "turn_finished"]
                self.assertEqual(agent_server.scheduled_job_run_status({"type": "turn_finished", **terminal}), "failed")
                # The error event before it already shows why; an error-flagged terminal
                # would add a second error row in the apps and hide that reason.
                self.assertFalse(agent_server.timeline_index_is_error({"type": "turn_finished", **terminal}))
                [report] = [call.args[2] for call in events.await_args_list if call.args[1] == "job_finished"]
                self.assertEqual(report["status"], "failed")
                self.assertEqual(agent_server.scheduled_job_run_status({"type": "job_finished", **report}), "failed")
                archive.assert_not_awaited()

    async def test_a_run_that_exited_non_zero_reports_failed_to_the_owning_chat(self) -> None:
        # The apps' job cards read status, not exit_code, from job_finished: such a
        # run showed COMPLETED in the owning chat until the chat was reopened.
        events = AsyncMock(side_effect=self.echo_append_event)
        with (
            patch.object(agent_server.STORE, "sessions", self.sessions()),
            patch.dict(agent_server.JOBS.jobs, self.jobs(archive_successful_runs=False)),
            patch.object(agent_server, "append_event", events),
            patch.object(agent_server, "refresh_native_session_title", AsyncMock()),
            patch.object(agent_server, "schedule_generated_session_title", Mock()),
            patch.object(agent_server, "finalize_cross_chat_terminal", AsyncMock()),
            patch.object(agent_server, "schedule_model_capacity_resend", Mock()),
        ):
            await agent_server.append_turn_finished_event("sess_run", {
                "run_id": "run_standalone",
                "exit_code": 1,
                "result_text": "",
                "purpose": "scheduled_job",
                "job_id": "job_standalone",
                "job_title": "Monitor standalone",
            })

        [report] = [call.args[2] for call in events.await_args_list if call.args[1] == "job_finished"]
        self.assertEqual(report["status"], "failed")

    async def test_finished_run_keeps_the_run_chat_when_a_follow_up_is_queued(self) -> None:
        terminal = {
            "run_id": "run_standalone",
            "exit_code": 0,
            "result_text": "ok",
            "purpose": "scheduled_job",
            "job_id": "job_standalone",
            "job_title": "Monitor standalone",
        }
        archive = AsyncMock()
        with (
            patch.object(agent_server.STORE, "sessions", self.sessions()),
            patch.dict(agent_server.JOBS.jobs, self.jobs(archive_successful_runs=True)),
            patch.object(agent_server, "QUEUED_TURNS", {"sess_run": deque([{"queued_id": "q1", "prompt": "and the loss?"}])}),
            patch.object(agent_server, "append_event", side_effect=self.echo_append_event),
            patch.object(agent_server, "update_session", archive),
            patch.object(agent_server, "refresh_native_session_title", AsyncMock()),
            patch.object(agent_server, "schedule_generated_session_title", Mock()),
            patch.object(agent_server, "finalize_cross_chat_terminal", AsyncMock()),
            patch.object(agent_server, "schedule_model_capacity_resend", Mock()),
        ):
            await agent_server.append_turn_finished_event("sess_run", terminal)
        archive.assert_not_awaited()

    async def test_archive_failure_leaves_the_report_in_place(self) -> None:
        appended: list[tuple] = []

        async def record(session_id, event_type, payload=None):
            appended.append((session_id, event_type, dict(payload or {})))
            return {"seq": len(appended), "type": event_type, "session_id": session_id, **(payload or {})}

        terminal = {
            "run_id": "run_standalone",
            "exit_code": 0,
            "result_text": "ok",
            "purpose": "scheduled_job",
            "job_id": "job_standalone",
            "job_title": "Monitor standalone",
        }
        with (
            patch.object(agent_server.STORE, "sessions", self.sessions()),
            patch.dict(agent_server.JOBS.jobs, self.jobs(archive_successful_runs=True)),
            patch.object(agent_server, "append_event", side_effect=record),
            patch.object(agent_server, "update_session", AsyncMock(side_effect=RuntimeError("disk full"))),
            patch.object(agent_server, "refresh_native_session_title", AsyncMock()),
            patch.object(agent_server, "schedule_generated_session_title", Mock()),
            patch.object(agent_server, "finalize_cross_chat_terminal", AsyncMock()),
            patch.object(agent_server, "schedule_model_capacity_resend", Mock()),
        ):
            await agent_server.append_turn_finished_event("sess_run", terminal)
        self.assertEqual([entry[1] for entry in appended if entry[0] == PARENT], ["job_finished"])

    async def test_stopped_run_closes_the_owning_chat_card_as_stopped(self) -> None:
        sessions = self.sessions()
        archive = AsyncMock()
        with (
            patch.object(agent_server.STORE, "sessions", sessions),
            patch.dict(agent_server.JOBS.jobs, self.jobs(archive_successful_runs=True)),
            patch.object(agent_server, "update_session", archive),
            patch.object(agent_server, "finalize_cross_chat_terminal", AsyncMock()),
        ):
            for session_id in sessions:
                agent_server.ensure_dirs(session_id)
            await agent_server.append_event("sess_run", "turn_stopped", {
                "run_id": "run_standalone",
                "stopped": True,
                "purpose": "scheduled_job",
                "job_id": "job_standalone",
                "job_title": "Monitor standalone",
            })
        parent_events = [
            json.loads(line)
            for line in agent_server.events_path(PARENT).read_text().splitlines()
        ]
        reports = [event for event in parent_events if event["type"] == "job_finished"]
        self.assertEqual(len(reports), 1)
        self.assertTrue(reports[0]["stopped"])
        self.assertEqual(agent_server.scheduled_job_run_status(reports[0]), "stopped")
        # Only a completed run is archived.
        archive.assert_not_awaited()

    async def test_agent_cannot_rename_a_run_chat(self) -> None:
        sessions = self.sessions()
        with (
            patch.object(agent_server.STORE, "sessions", sessions),
            patch.object(agent_server.STORE, "save", new_callable=AsyncMock),
        ):
            with self.assertRaises(agent_server.HTTPException) as raised:
                await agent_server.STORE.adopt_agent_title("sess_run", "HeroRun active-run supervision")
            self.assertTrue(await agent_server.STORE.adopt_agent_title(PARENT, "Training goal, week 2"))
        self.assertEqual(raised.exception.status_code, 409)
        self.assertEqual(sessions["sess_run"]["title"], "Training goal")

    def test_job_summary_keeps_the_run_chat_link(self) -> None:
        landmark = {"key": "job:job_standalone", "job_id": "job_standalone", "start_seq": 1, "end_seq": 2}
        state = agent_server.new_semantic_job_state(landmark)
        for seq, event_type in ((1, "job_ran"), (2, "job_finished")):
            agent_server.add_semantic_job_event(state, {
                "seq": seq,
                "type": event_type,
                "job_id": "job_standalone",
                "run_id": "run_standalone",
                "run_session_id": "sess_run",
            })
        summary = agent_server.semantic_job_summary_event(PARENT, state)
        self.assertEqual(summary["run_session_id"], "sess_run")
        self.assertEqual(summary["job_status"], "completed")


class StandaloneRestartRecoveryTests(unittest.IsolatedAsyncioTestCase):
    async def test_recovery_scans_the_newest_run_chat_for_standalone_jobs(self) -> None:
        store = agent_server.JobStore()
        store.jobs = {
            "job_standalone": due_job("job_standalone", "standalone"),
            "job_chat": due_job("job_chat", "chat"),
        }
        marker = {"job_id": "job_standalone", "session_id": PARENT}
        sessions = {
            PARENT: parent_session(),
            "sess_run_old": {"id": "sess_run_old", "created_at": "2026-10-06T10:00:00Z", "scheduled_job_run": marker},
            "sess_run_new": {"id": "sess_run_new", "created_at": "2026-10-06T10:30:00Z", "scheduled_job_run": marker},
        }
        scan = Mock(return_value={})
        with (
            patch.object(agent_server.STORE, "sessions", sessions),
            patch.object(agent_server, "durable_scheduled_job_admissions", scan),
        ):
            await store.reconcile_admitted_runs_after_restart()
        first, second = [call.args[0] for call in scan.call_args_list]
        # Older servers ran idle-time standalone runs in the parent, so it is scanned first for every job.
        self.assertEqual({job_id: job["session_id"] for job_id, job in first.items()}, {"job_standalone": PARENT, "job_chat": PARENT})
        # Only the standalone job's occurrence can live in a run chat.
        self.assertEqual({job_id: job["session_id"] for job_id, job in second.items()}, {"job_standalone": "sess_run_new"})
        self.assertEqual(store.jobs["job_standalone"]["session_id"], PARENT)

    async def test_recovery_skips_the_run_chats_when_the_parent_admitted_the_run(self) -> None:
        store = agent_server.JobStore()
        job = due_job("job_standalone", "standalone")
        store.jobs = {"job_standalone": job}
        sessions = {
            PARENT: parent_session(),
            "sess_run": {"id": "sess_run", "created_at": "2026-10-06T10:00:00Z", "scheduled_job_run": {"job_id": "job_standalone", "session_id": PARENT}},
        }
        admitted = {"job_standalone": {"job_revision": job["_revision"], "job_scheduled_run_at": 1.0}}
        scan = Mock(return_value=admitted)
        with (
            patch.object(agent_server.STORE, "sessions", sessions),
            patch.object(agent_server, "durable_scheduled_job_admissions", scan),
            patch.object(store, "mark_ran", AsyncMock(return_value=job)) as mark_ran,
        ):
            recovered = await store.reconcile_admitted_runs_after_restart()
        self.assertEqual(recovered, 1)
        self.assertEqual(scan.call_count, 1)
        mark_ran.assert_awaited_once()


if __name__ == "__main__":
    unittest.main()
