"""Production Cursor goal routes with isolated store/transport; no live provider I/O."""
from __future__ import annotations

import ast
import asyncio
from contextlib import suppress
from pathlib import Path
import threading
from types import SimpleNamespace
from typing import Any, Literal
import unittest
from unittest.mock import AsyncMock

from fastapi import FastAPI, HTTPException
import httpx
from pydantic import BaseModel, Field

from cursor_goals import CursorGoalProjection


def load_routes():
    names = {
        "cursor_controls_available",
        "_record_cursor_cli_version",
        "cursor_cli_supports_single_turn",
        "cursor_provider_id_for_session",
        "_cursor_active_run_id_locked",
        "_cursor_goal_queued_item_paused_locked",
        "clear_cursor_goal_pending_for_queued_turn",
        "_discard_orphaned_cursor_goal_queue_item",
        "_cursor_goal_queued_pending_alive",
        "clear_cursor_goal_state",
        "refresh_cursor_goal",
        "record_cursor_goal_tool_event",
        "finish_cursor_goal_run",
        "require_cursor_goal_session",
        "start_cursor_goal_turn",
        "put_cursor_goal",
        "delete_cursor_goal",
        "cursor_runtime_snapshot",
        "get_cursor_runtime",
    }
    assign_names = {
        "CURSOR_GOAL_CLEAR_PROMPT",
        "CURSOR_GOAL_CONTINUE_PROMPT",
        "CURSOR_GOAL_RESUME_PROMPT",
    }
    source = Path(__file__).resolve().parents[1] / "agent_server.py"
    tree = ast.parse(source.read_text(), filename=str(source))
    selected = [
        node for node in tree.body
        if (isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name in names)
        or (isinstance(node, ast.ClassDef) and node.name == "CursorGoalRequest")
        or (
            isinstance(node, ast.Assign)
            and any(isinstance(t, ast.Name) and t.id in assign_names for t in node.targets)
        )
    ]
    app = FastAPI()
    ns: dict[str, Any] = {
        "__name__": __name__,
        "app": app,
        "Any": Any,
        "Literal": Literal,
        "Path": Path,
        "asyncio": asyncio,
        "suppress": suppress,
        "BaseModel": BaseModel,
        "Field": Field,
        "HTTPException": HTTPException,
        "CursorGoalProjection": CursorGoalProjection,
        "BACKEND_CURSOR": "cursor",
        "DEFAULT_BACKEND": "claude",
        "DEFAULT_CWD": "/tmp",
        "CURSOR_CLI_VERSION": (2026, 11, 22),
        "RUNTIME_DIAGNOSTICS_LOCK": threading.Lock(),
        "RUNTIME_DIAGNOSTICS": {"cursor": {"status": "ready"}},
        "existing_cwd": lambda value: str(value or "/tmp"),
        "TurnRequest": lambda **kwargs: SimpleNamespace(**kwargs),
        "STORE": SimpleNamespace(sessions={"chat": {"backend": "cursor", "cwd": "/tmp"}}),
        "DELETING_SESSIONS": set(),
        "DELETED_SESSION_TOMBSTONES": set(),
        "append_event": AsyncMock(),
        "CURSOR_GOAL_PROJECTIONS": {},
        "CURSOR_GOAL_LOCKS": {},
        "CURSOR_GOAL_PENDING": {},
        "ACTIVE": {},
        "BUSY_SESSIONS": set(),
        "ACTIVE_LOCK": asyncio.Lock(),
        "QUEUE_LOCK": asyncio.Lock(),
        "CURRENT_TURNS": {},
        "RUN_NOW_TURNS": {},
        "QUEUED_TURNS": {},
        "QUEUE_START_TASKS": {},
        "STEERING_WAIT_TASKS": {},
        "SCHEDULED_JOB_STOP_HOLDS": set(),
        "run_queued_turn_now": AsyncMock(return_value={"ok": True}),
        "stop_turn": AsyncMock(return_value={"stopped": True}),
        "start_turn": AsyncMock(return_value={"run_id": "new-run"}),
        "stop_turn_endpoint": AsyncMock(return_value={"stopped": True}),
    }

    async def default_unqueue(session_id: str, queued_id: str) -> dict[str, Any]:
        items = [
            item for item in (ns["QUEUED_TURNS"].get(session_id) or ())
            if item.get("queued_id") != queued_id
        ]
        if items:
            ns["QUEUED_TURNS"][session_id] = items
        else:
            ns["QUEUED_TURNS"].pop(session_id, None)
        return {"ok": True}

    ns["unqueue_turn"] = AsyncMock(side_effect=default_unqueue)
    exec(
        compile(ast.fix_missing_locations(ast.Module(body=selected, type_ignores=[])), str(source), "exec"),
        ns,
    )
    app.add_api_route("/api/sessions/{session_id}/cursor/runtime", ns["get_cursor_runtime"], methods=["GET"])
    return ns


class CursorGoalRouteTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self.ns = load_routes()
        self.client = httpx.AsyncClient(
            transport=httpx.ASGITransport(app=self.ns["app"]),
            base_url="http://isolated",
        )

    async def asyncTearDown(self) -> None:
        await self.client.aclose()

    async def test_start_goal_dispatches_native_slash_goal_command(self) -> None:
        async def admit(*args, **kwargs):
            # Real start_turn reserves BUSY_SESSIONS + CURRENT_TURNS before
            # run_cursor_process binds ACTIVE asynchronously.
            self.ns["BUSY_SESSIONS"].add("chat")
            self.ns["CURRENT_TURNS"]["chat"] = {"backend": "cursor", "run_id": "run-goal"}
            return {"run_id": "run-goal"}

        self.ns["start_turn"].side_effect = admit
        response = await self.client.put(
            "/api/sessions/chat/cursor/goal",
            json={"objective": "  Fix tests and verify  "},
        )
        self.assertEqual(response.status_code, 200, response.text)
        call = self.ns["start_turn"].await_args
        self.assertEqual(call.args[0], "chat")
        self.assertEqual(call.args[1].prompt, "/goal Fix tests and verify")
        self.assertTrue(call.kwargs["queue_if_busy"])
        self.ns["run_queued_turn_now"].assert_not_awaited()
        data = response.json()
        self.assertTrue(data["available"])
        self.assertEqual(data["status"]["type"], "active")
        self.assertTrue(data["goal_starting"])
        self.assertFalse(data["goal_clearing"])
        self.assertEqual(self.ns["CURSOR_GOAL_PENDING"]["chat"]["run_id"], "run-goal")

    async def test_busy_replace_force_sends_queued_goal_and_binds_promoted_run(self) -> None:
        self.ns["ACTIVE"]["chat"] = {"backend": "cursor", "run_id": "working-run"}
        self.ns["start_turn"].return_value = {"queued": True, "queued_id": "goal-row"}

        async def promote() -> None:
            self.ns["ACTIVE"]["chat"] = {"backend": "cursor", "run_id": "goal-run"}
            self.ns["CURRENT_TURNS"]["chat"] = {"run_id": "goal-run", "queued_id": "goal-row"}

        async def force_send(session_id: str, queued_id: str) -> dict[str, Any]:
            self.ns["STEERING_WAIT_TASKS"][session_id] = (
                queued_id,
                0.0,
                asyncio.create_task(promote()),
            )
            return {"ok": True, "queued_id": queued_id, "interrupted": True}

        self.ns["run_queued_turn_now"].side_effect = force_send
        response = await self.client.put(
            "/api/sessions/chat/cursor/goal",
            json={"objective": "New objective"},
        )
        self.assertEqual(response.status_code, 200, response.text)
        self.ns["run_queued_turn_now"].assert_awaited_once_with("chat", "goal-row")
        self.assertEqual(self.ns["CURSOR_GOAL_PENDING"]["chat"]["run_id"], "goal-run")

    async def test_rejects_empty_or_clear_objective_and_wrong_backend_and_missing_cli(self) -> None:
        empty = await self.client.put("/api/sessions/chat/cursor/goal", json={"objective": "   "})
        self.assertEqual(empty.status_code, 400)
        clear_word = await self.client.put("/api/sessions/chat/cursor/goal", json={"objective": "clear"})
        self.assertEqual(clear_word.status_code, 400)

        self.ns["STORE"].sessions["claude-chat"] = {"backend": "claude", "cwd": "/tmp"}
        wrong = await self.client.put("/api/sessions/claude-chat/cursor/goal", json={"objective": "Do X"})
        self.assertEqual(wrong.status_code, 400)

        missing = await self.client.put("/api/sessions/nope/cursor/goal", json={"objective": "Do X"})
        self.assertEqual(missing.status_code, 404)

        self.ns["RUNTIME_DIAGNOSTICS"]["cursor"] = {"status": "missing"}
        no_cli = await self.client.put("/api/sessions/chat/cursor/goal", json={"objective": "Do X"})
        self.assertEqual(no_cli.status_code, 409)
        self.ns["start_turn"].assert_not_awaited()

    async def test_continue_and_resume_require_matching_persisted_goal_status(self) -> None:
        # No persisted session or active goal -> 409.
        resp = await self.client.put("/api/sessions/chat/cursor/goal", json={"action": "continue"})
        self.assertEqual(resp.status_code, 409)

        # Persisted active goal -> continue sends native continuation prompt.
        self.ns["STORE"].sessions["chat"]["cursor_session_id"] = "sess-1"
        proj = CursorGoalProjection("sess-1")
        proj._stored_goal = {"goal_id": "00000000-0000-4000-8000-000000000001", "objective": "X", "status": "active"}
        proj._stored_root_blob_id = "r1"
        self.ns["CURSOR_GOAL_PROJECTIONS"]["chat"] = proj
        resp = await self.client.put("/api/sessions/chat/cursor/goal", json={"action": "continue"})
        self.assertEqual(resp.status_code, 200, resp.text)
        self.assertEqual(
            self.ns["start_turn"].await_args.args[1].prompt,
            self.ns["CURSOR_GOAL_CONTINUE_PROMPT"],
        )
        self.assertFalse(self.ns["start_turn"].await_args.kwargs["queue_if_busy"])

        # Resume rejected while active, accepted when paused.
        resp_bad = await self.client.put("/api/sessions/chat/cursor/goal", json={"action": "resume"})
        self.assertEqual(resp_bad.status_code, 409)

        proj._stored_goal["status"] = "paused"
        resp_ok = await self.client.put("/api/sessions/chat/cursor/goal", json={"action": "resume"})
        self.assertEqual(resp_ok.status_code, 200, resp_ok.text)
        self.assertEqual(
            self.ns["start_turn"].await_args.args[1].prompt,
            self.ns["CURSOR_GOAL_RESUME_PROMPT"],
        )

    async def test_delete_goal_stops_unpersisted_busy_turn_without_spawning_orphan_clear(self) -> None:
        self.ns["ACTIVE"]["chat"] = {"backend": "cursor", "run_id": "turn-1"}
        proj = CursorGoalProjection("")
        proj.record_tool_event(
            run_id="turn-1",
            provider_session_id="temp-id",
            tool="createGoal",
            args={"objective": "First turn"},
            result={},
        )
        self.ns["CURSOR_GOAL_PROJECTIONS"]["chat"] = proj
        response = await self.client.delete("/api/sessions/chat/cursor/goal")
        self.assertEqual(response.status_code, 200, response.text)
        self.ns["stop_turn_endpoint"].assert_awaited_once_with("chat")
        self.ns["start_turn"].assert_not_awaited()
        self.assertIn("chat", self.ns["SCHEDULED_JOB_STOP_HOLDS"])
        self.assertIsNone(response.json()["goal"])

    async def test_delete_goal_force_sends_clear_prompt_on_persisted_busy_session(self) -> None:
        self.ns["STORE"].sessions["chat"]["cursor_session_id"] = "sess-2"
        self.ns["ACTIVE"]["chat"] = {"backend": "cursor", "run_id": "working-run"}
        self.ns["start_turn"].return_value = {"queued": True, "queued_id": "clear-row"}

        async def promote() -> None:
            self.ns["ACTIVE"]["chat"] = {"backend": "cursor", "run_id": "clear-run"}
            self.ns["CURRENT_TURNS"]["chat"] = {"run_id": "clear-run", "queued_id": "clear-row"}

        async def force_send(session_id: str, queued_id: str) -> dict[str, Any]:
            self.ns["STEERING_WAIT_TASKS"][session_id] = (
                queued_id,
                0.0,
                asyncio.create_task(promote()),
            )
            return {"ok": True, "queued_id": queued_id, "interrupted": True}

        self.ns["run_queued_turn_now"].side_effect = force_send
        response = await self.client.delete("/api/sessions/chat/cursor/goal")
        self.assertEqual(response.status_code, 200, response.text)
        self.assertEqual(
            self.ns["start_turn"].await_args.args[1].prompt,
            self.ns["CURSOR_GOAL_CLEAR_PROMPT"],
        )
        self.ns["run_queued_turn_now"].assert_awaited_once_with("chat", "clear-row")
        self.assertIn("chat", self.ns["SCHEDULED_JOB_STOP_HOLDS"])
        self.assertTrue(response.json()["goal_clearing"])
        self.assertFalse(response.json()["goal_starting"])

    async def test_delete_goal_force_send_tracks_queued_pending_before_promoted_run_binds(self) -> None:
        self.ns["STORE"].sessions["chat"]["cursor_session_id"] = "sess-2"
        self.ns["ACTIVE"]["chat"] = {"backend": "cursor", "run_id": "working-run"}
        self.ns["start_turn"].return_value = {"queued": True, "queued_id": "clear-row"}

        async def force_send(session_id: str, queued_id: str) -> dict[str, Any]:
            # Real Force Send returns ok+queued_id before the promoted run enters CURRENT_TURNS.
            self.ns["RUN_NOW_TURNS"][session_id] = {"queued_id": queued_id}
            return {"ok": True, "queued_id": queued_id, "interrupted": True}

        self.ns["run_queued_turn_now"].side_effect = force_send
        response = await self.client.delete("/api/sessions/chat/cursor/goal")
        self.assertEqual(response.status_code, 200, response.text)
        data = response.json()
        self.assertTrue(data["goal_clearing"])
        self.assertEqual(data["status"]["type"], "active")
        self.assertEqual(self.ns["CURSOR_GOAL_PENDING"]["chat"]["queued_id"], "clear-row")
        # Old interrupted run finishing must NOT drop the promoted Clear pending state.
        await self.ns["finish_cursor_goal_run"]("chat", run_id="working-run")
        self.assertEqual(self.ns["CURSOR_GOAL_PENDING"]["chat"]["queued_id"], "clear-row")

    async def test_live_tool_events_emit_cursor_goal_changed_and_clear_pending(self) -> None:
        self.ns["CURSOR_GOAL_PENDING"]["chat"] = {"run_id": "run-1", "action": "start"}
        goal = await self.ns["record_cursor_goal_tool_event"](
            "chat",
            run_id="run-1",
            provider_id="sess-live",
            tool="createGoal",
            args={"objective": "Verify live projection"},
            result={},
        )
        self.assertEqual(goal["status"], "active")
        self.assertEqual(goal["objective"], "Verify live projection")
        self.assertNotIn("chat", self.ns["CURSOR_GOAL_PENDING"])
        self.ns["append_event"].assert_awaited_with("chat", "cursor_goal_changed", {})

        runtime = await self.client.get("/api/sessions/chat/cursor/runtime")
        self.assertEqual(runtime.status_code, 200)
        self.assertEqual(runtime.json()["goal"]["objective"], "Verify live projection")

    async def test_single_turn_support_reads_runtime_diagnostics_version_fallback(self) -> None:
        self.ns["CURSOR_CLI_VERSION"] = None
        self.ns["RUNTIME_DIAGNOSTICS"]["cursor"] = {"status": "ready", "version": "2026.11.22-e9042b2"}
        self.assertTrue(self.ns["cursor_cli_supports_single_turn"]())
        self.assertEqual(self.ns["CURSOR_CLI_VERSION"], (2026, 11, 22))

    async def test_force_send_failure_discards_orphaned_queue_item_and_hold(self) -> None:
        self.ns["STORE"].sessions["chat"]["cursor_session_id"] = "sess-2"
        self.ns["ACTIVE"]["chat"] = {"backend": "cursor", "run_id": "working-run"}
        self.ns["QUEUED_TURNS"]["chat"] = [{"queued_id": "clear-orphan"}]
        self.ns["start_turn"].return_value = {"queued": True, "queued_id": "clear-orphan"}
        self.ns["run_queued_turn_now"].side_effect = HTTPException(status_code=503, detail="busy")

        response = await self.client.delete("/api/sessions/chat/cursor/goal")
        self.assertEqual(response.status_code, 503)
        self.ns["unqueue_turn"].assert_awaited_once_with("chat", "clear-orphan")
        self.assertNotIn("chat", self.ns["CURSOR_GOAL_PENDING"])
        self.assertNotIn("chat", self.ns["SCHEDULED_JOB_STOP_HOLDS"])

    async def test_force_send_404_recovers_when_queue_item_was_already_promoted(self) -> None:
        self.ns["STORE"].sessions["chat"]["cursor_session_id"] = "sess-2"
        self.ns["ACTIVE"]["chat"] = {"backend": "cursor", "run_id": "working-run"}
        self.ns["start_turn"].return_value = {"queued": True, "queued_id": "clear-promoted"}

        async def promote_then_404(session_id: str, queued_id: str) -> dict[str, Any]:
            self.ns["CURRENT_TURNS"][session_id] = {"backend": "cursor", "run_id": "run-clear", "queued_id": queued_id}
            self.ns["ACTIVE"][session_id] = {"backend": "cursor", "run_id": "run-clear"}
            raise HTTPException(status_code=404, detail="queued turn not found")

        self.ns["run_queued_turn_now"].side_effect = promote_then_404
        response = await self.client.delete("/api/sessions/chat/cursor/goal")
        self.assertEqual(response.status_code, 200, response.text)
        self.assertEqual(self.ns["CURSOR_GOAL_PENDING"]["chat"]["run_id"], "run-clear")
        self.ns["unqueue_turn"].assert_not_awaited()

    async def test_force_send_deferred_stops_pre_init_turn_without_pausing_queue(self) -> None:
        self.ns["STORE"].sessions["chat"]["cursor_session_id"] = "sess-2"
        self.ns["ACTIVE"]["chat"] = {"backend": "cursor", "run_id": "pre-init-run"}
        self.ns["QUEUED_TURNS"]["chat"] = [{"queued_id": "clear-deferred"}]
        self.ns["start_turn"].return_value = {"queued": True, "queued_id": "clear-deferred"}
        self.ns["run_queued_turn_now"].return_value = {"ok": False, "deferred": True}

        response = await self.client.delete("/api/sessions/chat/cursor/goal")
        self.assertEqual(response.status_code, 200, response.text)
        self.ns["stop_turn"].assert_awaited_once_with(
            "chat",
            emit_event=True,
            schedule_queue=True,
            require_provider_turn_ready=False,
            pause_queued_turns_on_stop=False,
            preserve_active_goal=True,
            preserve_subagent_work=True,
        )
        self.assertTrue(response.json()["goal_clearing"])

    async def test_goal_clear_does_not_retry_stop_after_preserving_cursor_workers(self) -> None:
        self.ns["STORE"].sessions["chat"]["cursor_session_id"] = "sess-2"
        self.ns["ACTIVE"]["chat"] = {"backend": "cursor", "run_id": "working-run"}
        self.ns["QUEUED_TURNS"]["chat"] = [{"queued_id": "clear"}]
        self.ns["start_turn"].return_value = {"queued": True, "queued_id": "clear"}
        self.ns["run_queued_turn_now"].return_value = {"ok": False, "deferred": True, "subagents_preserved": True}
        response = await self.client.delete("/api/sessions/chat/cursor/goal")
        self.assertEqual(response.status_code, 200, response.text)
        self.assertTrue(response.json()["goal_clearing"])
        self.ns["stop_turn"].assert_not_awaited()
        self.ns["unqueue_turn"].assert_not_awaited()

    async def test_runtime_snapshot_prunes_stale_pending_from_replaced_run_and_rejects_deleting(self) -> None:
        self.ns["ACTIVE"]["chat"] = {"backend": "cursor", "run_id": "new-run"}
        self.ns["CURSOR_GOAL_PENDING"]["chat"] = {"run_id": "crashed-run", "action": "clear"}
        runtime = await self.client.get("/api/sessions/chat/cursor/runtime")
        self.assertEqual(runtime.status_code, 200)
        self.assertFalse(runtime.json()["goal_clearing"])
        self.assertNotIn("chat", self.ns["CURSOR_GOAL_PENDING"])

        self.ns["DELETING_SESSIONS"].add("chat")
        deleting = await self.client.get("/api/sessions/chat/cursor/runtime")
        self.assertEqual(deleting.status_code, 404)

    async def test_clear_pending_for_queued_turn_only_clears_when_no_longer_live(self) -> None:
        self.ns["ACTIVE"]["chat"] = {"backend": "cursor", "run_id": "goal-run-1"}
        self.ns["CURSOR_GOAL_PENDING"]["chat"] = {
            "queued_id": "goal-q1",
            "run_id": "goal-run-1",
            "action": "start",
        }
        # Live promoted run (active run_id matches pending run_id) must not be cleared.
        cleared = await self.ns["clear_cursor_goal_pending_for_queued_turn"]("chat", "goal-q1")
        self.assertFalse(cleared)
        self.assertIn("chat", self.ns["CURSOR_GOAL_PENDING"])
        self.ns["append_event"].assert_not_awaited()
        self.ns["ACTIVE"].clear()

        self.ns["CURSOR_GOAL_PENDING"]["chat"] = {"queued_id": "goal-q1", "action": "clear"}
        # Already promoted into CURRENT_TURNS must not be cleared even before run_id is visible.
        self.ns["CURRENT_TURNS"]["chat"] = {"backend": "cursor", "run_id": "goal-run-1", "queued_id": "goal-q1"}
        self.assertFalse(await self.ns["clear_cursor_goal_pending_for_queued_turn"]("chat", "goal-q1"))
        self.assertIn("chat", self.ns["CURSOR_GOAL_PENDING"])
        self.ns["CURRENT_TURNS"].clear()

        # Still live in QUEUED_TURNS, RUN_NOW_TURNS, STEERING_WAIT_TASKS,
        # or another task's QUEUE_START_TASKS promotion owner must not be cleared.
        self.ns["QUEUED_TURNS"]["chat"] = [{"queued_id": "goal-q1"}]
        self.assertFalse(await self.ns["clear_cursor_goal_pending_for_queued_turn"]("chat", "goal-q1"))
        self.ns["QUEUED_TURNS"].clear()

        self.ns["RUN_NOW_TURNS"]["chat"] = {"queued_id": "goal-q1"}
        self.assertFalse(await self.ns["clear_cursor_goal_pending_for_queued_turn"]("chat", "goal-q1"))
        self.ns["RUN_NOW_TURNS"].clear()

        pending_task = asyncio.create_task(asyncio.sleep(10))
        try:
            self.ns["STEERING_WAIT_TASKS"]["chat"] = ("goal-q1", 0.0, pending_task)
            self.assertFalse(await self.ns["clear_cursor_goal_pending_for_queued_turn"]("chat", "goal-q1"))
            self.ns["STEERING_WAIT_TASKS"].clear()

            setattr(pending_task, "_agentsdock_queue_promotion_owner", {"queued_id": "goal-q1"})
            self.ns["QUEUE_START_TASKS"]["chat"] = pending_task
            self.assertFalse(await self.ns["clear_cursor_goal_pending_for_queued_turn"]("chat", "goal-q1"))
            self.ns["QUEUE_START_TASKS"].clear()
        finally:
            pending_task.cancel()
            with suppress(asyncio.CancelledError):
                await pending_task

        # Unrelated queued_id must not clear.
        self.assertFalse(await self.ns["clear_cursor_goal_pending_for_queued_turn"]("chat", "other-q2"))
        self.assertIn("chat", self.ns["CURSOR_GOAL_PENDING"])
        self.ns["append_event"].assert_not_awaited()

        # Paused item (after explicit Stop) IS cleared even if a waiter still exists.
        waiter_task = asyncio.create_task(asyncio.sleep(10))
        try:
            self.ns["QUEUED_TURNS"]["chat"] = [{"queued_id": "goal-q1", "_paused_after_stop": True}]
            self.ns["STEERING_WAIT_TASKS"]["chat"] = ("goal-q1", 0.0, waiter_task)
            self.assertTrue(await self.ns["clear_cursor_goal_pending_for_queued_turn"]("chat", "goal-q1"))
            self.assertNotIn("chat", self.ns["CURSOR_GOAL_PENDING"])
            self.ns["append_event"].assert_awaited_once_with("chat", "cursor_goal_changed", {})
        finally:
            waiter_task.cancel()
            with suppress(asyncio.CancelledError):
                await waiter_task
            self.ns["QUEUED_TURNS"].clear()
            self.ns["STEERING_WAIT_TASKS"].clear()

        # Stale run_id (failed pre-commit, no longer active) is cleared when the current
        # promotion task discards it — even while STEERING_WAIT_TASKS still holds the
        # outer waiter task unwinding around release_waiter_fence — and deleting sessions
        # suppress cursor_goal_changed.
        self.ns["append_event"].reset_mock()
        current_task = asyncio.current_task()
        assert current_task is not None
        outer_waiter = asyncio.create_task(asyncio.sleep(10))
        setattr(current_task, "_agentsdock_queue_promotion_owner", {"queued_id": "goal-q2"})
        self.ns["QUEUE_START_TASKS"]["chat"] = current_task
        self.ns["STEERING_WAIT_TASKS"]["chat"] = ("goal-q2", 0.0, outer_waiter)
        self.ns["CURSOR_GOAL_PENDING"]["chat"] = {
            "queued_id": "goal-q2",
            "run_id": "dead-precommit-run",
            "action": "start",
        }
        self.ns["DELETING_SESSIONS"].add("chat")
        try:
            self.assertTrue(await self.ns["clear_cursor_goal_pending_for_queued_turn"]("chat", "goal-q2"))
            self.assertNotIn("chat", self.ns["CURSOR_GOAL_PENDING"])
            self.ns["append_event"].assert_not_awaited()
        finally:
            outer_waiter.cancel()
            with suppress(asyncio.CancelledError):
                await outer_waiter
            self.ns["DELETING_SESSIONS"].discard("chat")
            self.ns["QUEUE_START_TASKS"].clear()
            self.ns["STEERING_WAIT_TASKS"].clear()
            delattr(current_task, "_agentsdock_queue_promotion_owner")

    async def test_discard_orphan_preserves_pending_on_unqueue_failure_and_committed_run_now(self) -> None:
        self.ns["QUEUED_TURNS"]["chat"] = [{"queued_id": "goal-q1"}]
        self.ns["CURSOR_GOAL_PENDING"]["chat"] = {"queued_id": "goal-q1", "action": "clear"}
        self.ns["unqueue_turn"].side_effect = HTTPException(status_code=503, detail="updating")
        await self.ns["_discard_orphaned_cursor_goal_queue_item"]("chat", "goal-q1")
        self.assertEqual(
            self.ns["CURSOR_GOAL_PENDING"].get("chat"),
            {"queued_id": "goal-q1", "action": "clear"},
        )
        self.ns["append_event"].assert_not_awaited()

        # When already committed to RUN_NOW_TURNS (e.g. client disconnected mid-Force Send),
        # discarding orphan must not drop pending state before the turn launches.
        self.ns["QUEUED_TURNS"].clear()
        self.ns["RUN_NOW_TURNS"]["chat"] = {"queued_id": "goal-q1"}
        await self.ns["_discard_orphaned_cursor_goal_queue_item"]("chat", "goal-q1")
        self.assertEqual(
            self.ns["CURSOR_GOAL_PENDING"].get("chat"),
            {"queued_id": "goal-q1", "action": "clear"},
        )
        self.ns["append_event"].assert_not_awaited()

    async def test_start_cursor_goal_turn_does_not_resurrect_after_real_admission_installed_and_cleared(self) -> None:
        async def admit_and_clear_fast(*args, **kwargs):
            pending_payload = kwargs["cursor_goal_pending"]
            # Real _start_turn_locked installs CURSOR_GOAL_PENDING and marks _installed=True;
            # simulate createGoal resolving before start_cursor_goal_turn resumes.
            pending_payload["_installed"] = True
            self.ns["ACTIVE"]["chat"] = {"backend": "cursor", "run_id": "fast-run"}
            return {"run_id": "fast-run"}

        self.ns["start_turn"].side_effect = admit_and_clear_fast
        await self.ns["start_cursor_goal_turn"](
            "chat",
            "/goal Fast goal",
            queue_if_busy=True,
            pending_action="start",
        )
        self.assertNotIn("chat", self.ns["CURSOR_GOAL_PENDING"])

    async def test_clear_pending_for_queued_turn_skips_locks_without_pending_entry(self) -> None:
        class CountingLock:
            def __init__(self) -> None:
                self.acquires = 0
                self._lock = asyncio.Lock()

            async def __aenter__(self) -> None:
                self.acquires += 1
                await self._lock.acquire()

            async def __aexit__(self, *_exc: object) -> None:
                self._lock.release()

        active_lock = CountingLock()
        queue_lock = CountingLock()
        self.ns["ACTIVE_LOCK"] = active_lock
        self.ns["QUEUE_LOCK"] = queue_lock
        self.ns["CURSOR_GOAL_PENDING"].clear()

        coro = self.ns["clear_cursor_goal_pending_for_queued_turn"]("claude-chat", "queued-1")
        try:
            with self.assertRaises(StopIteration) as stopped:
                coro.send(None)
            self.assertFalse(stopped.exception.value)
        finally:
            coro.close()
        self.assertEqual(active_lock.acquires, 0)
        self.assertEqual(queue_lock.acquires, 0)


if __name__ == "__main__":
    unittest.main()
