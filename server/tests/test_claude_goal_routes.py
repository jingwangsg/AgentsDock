"""Production goal routes with isolated store/transport; no live provider I/O."""
from __future__ import annotations

import ast
import asyncio
from contextlib import suppress
import json
from pathlib import Path
import re
import tempfile
import time
from types import SimpleNamespace
from typing import Any
import unittest
from unittest.mock import AsyncMock

from fastapi import FastAPI, HTTPException
import httpx
from pydantic import BaseModel, Field

from claude_goals import ClaudeGoalProjection
from claude_sdk_client import ClaudeSDKSupervisorError


def load_routes():
    names = {"refresh_claude_goal", "require_claude_goal_session", "mark_claude_goal_cleared",
             "start_claude_goal_command", "force_send_goal_command", "put_claude_goal", "delete_claude_goal"}
    source = (Path(__file__).resolve().parents[1] / "agent_server.py")
    tree = ast.parse(source.read_text(), filename=str(source))
    selected = [node for node in tree.body
                if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name in names
                or isinstance(node, ast.ClassDef) and node.name == "ClaudeGoalRequest"
                or isinstance(node, ast.Assign) and any(
                    isinstance(target, ast.Name) and target.id == "CLAUDE_GOAL_CLEARED_ANSWER" for target in node.targets)]
    ns = {
        "__name__": __name__, "app": FastAPI(), "Any": Any, "Path": Path,
        "asyncio": asyncio, "BaseModel": BaseModel, "Field": Field, "re": re, "time": time,
        "HTTPException": HTTPException, "ClaudeSDKSupervisorError": ClaudeSDKSupervisorError,
        "ClaudeGoalProjection": ClaudeGoalProjection,
        "BACKEND_CLAUDE": "claude", "DEFAULT_BACKEND": "claude",
        "CLAUDE_TRANSPORT": "agent-sdk", "CLAUDE_TRANSPORT_PRINT": "print",
        "CLAUDE_TRANSPORT_AGENT_SDK": "agent-sdk",
        "CLAUDE_SDK_INTERACTIVE_CLIENT_CAPABILITY": "claude-sdk-interactive-v1",
        "claude_sdk_dependency_available": lambda: True,
        "TurnRequest": lambda **kwargs: SimpleNamespace(**kwargs),
        "SkillSelection": lambda **kwargs: SimpleNamespace(**kwargs),
        "claude_provider_id_for_session": lambda session: session.get("claude_session_id"),
        "STORE": SimpleNamespace(sessions={"chat": {"backend": "claude"}}),
        "append_event": AsyncMock(),
        "CLAUDE_GOAL_PROJECTIONS": {}, "CLAUDE_GOAL_PATHS": {}, "CLAUDE_GOAL_LOCKS": {},
        "CLAUDE_GOAL_PENDING": {}, "ACTIVE": {}, "ACTIVE_LOCK": asyncio.Lock(),
        "CURRENT_TURNS": {}, "STEERING_WAIT_TASKS": {}, "SCHEDULED_JOB_STOP_HOLDS": set(),
        "QUEUED_TURNS": {}, "QUEUE_START_TASKS": {}, "QUEUE_LOCK": asyncio.Lock(), "suppress": suppress,
        "queue_promotion_owner_locked": lambda session_id: None,
        "run_queued_turn_now": AsyncMock(return_value={"ok": True}),
        "stop_turn": AsyncMock(return_value={"ok": True}), "unqueue_turn": AsyncMock(),
        "claude_live_background_task_count": lambda session_id: 0,
        "ensure_session_not_deleting": lambda session_id: None,
        "start_turn": AsyncMock(return_value={"run_id": "new-run"}),
    }
    lifecycle_lock = asyncio.Lock()
    ns["session_lifecycle_lock"] = lambda session_id: lifecycle_lock
    inventory = SimpleNamespace(revision="inventory-revision", records=[
        SimpleNamespace(public={"invocation": "/goal", "id": "opaque-native-goal"})])
    ns["discover_session_provider_commands"] = AsyncMock(return_value=(
        {"support": {"available": True}}, inventory))
    ns["claude_runtime_snapshot"] = AsyncMock(return_value={"available": True, "goal": None})
    ns["claude_sdk_manager"] = AsyncMock(return_value=SimpleNamespace(
        clear_goal=AsyncMock(return_value=({"result": "Goal cleared: Reply STAGE2", "local_command": "goal"}, "generation-1"))))
    exec(compile(ast.fix_missing_locations(ast.Module(body=selected, type_ignores=[])), str(source), "exec"), ns)
    return ns


class ClaudeGoalRouteTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.ns = load_routes()
        self.client = httpx.AsyncClient(transport=httpx.ASGITransport(app=self.ns["app"]), base_url="http://isolated")

    async def asyncTearDown(self):
        await self.client.aclose()

    async def test_set_dispatches_only_validated_native_goal(self):
        response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "  Reply DONE  "})
        self.assertEqual(response.status_code, 200, response.text)
        call = self.ns["start_turn"].await_args
        self.assertEqual(call.args[0], "chat")
        self.assertEqual(call.args[1].prompt, "/goal Reply DONE")
        self.assertEqual(call.args[1].skill_selection.id, "opaque-native-goal")
        self.assertEqual(call.args[1].skill_selection.revision, "inventory-revision")
        self.assertTrue(call.kwargs["queue_if_busy"])
        self.ns["run_queued_turn_now"].assert_not_awaited()

    async def test_busy_set_force_sends_the_queued_goal_and_binds_its_promoted_run(self):
        self.ns["ACTIVE"]["chat"] = {"transport": "agent-sdk", "run_id": "working-run"}
        self.ns["start_turn"].return_value = {"queued": True, "queued_id": "goal-row"}

        async def promoted_run_admitted():
            self.ns["ACTIVE"]["chat"] = {"transport": "agent-sdk", "run_id": "goal-run"}
            self.ns["CURRENT_TURNS"]["chat"] = {"run_id": "goal-run", "queued_id": "goal-row"}

        async def force_send(session_id, queued_id):
            self.ns["STEERING_WAIT_TASKS"][session_id] = (
                queued_id, 0.0, asyncio.create_task(promoted_run_admitted()))
            return {"ok": True, "queued_id": queued_id, "interrupted": True}
        self.ns["run_queued_turn_now"].side_effect = force_send
        response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "Reply DONE"})
        self.assertEqual(response.status_code, 200, response.text)
        self.ns["run_queued_turn_now"].assert_awaited_once_with("chat", "goal-row")
        self.assertEqual(self.ns["CLAUDE_GOAL_PENDING"]["chat"]["run_id"], "goal-run")

    async def test_deferred_force_send_stops_the_starting_turn_unless_claude_runs_background_tasks(self):
        self.ns["ACTIVE"]["chat"] = {"transport": "agent-sdk", "run_id": "starting-run"}
        self.ns["CURRENT_TURNS"]["chat"] = {"run_id": "starting-run"}
        self.ns["QUEUED_TURNS"]["chat"] = [{"queued_id": "goal-row"}]
        self.ns["start_turn"].return_value = {"queued": True, "queued_id": "goal-row"}
        self.ns["run_queued_turn_now"].return_value = {"ok": False, "deferred": True, "queued_id": "goal-row"}
        # The turn's CLI is still starting, so Force Send did not interrupt it and put the command back at the head
        # of the queue: the turn is stopped without waiting for its CLI, with the queue left running, so the command
        # runs next.
        response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "Reply DONE"})
        self.assertEqual(response.status_code, 200, response.text)
        self.ns["run_queued_turn_now"].assert_awaited_once_with("chat", "goal-row")
        self.ns["stop_turn"].assert_awaited_once_with(
            "chat", expected_run_id="starting-run", require_provider_turn_ready=False,
            cascade_claude_subagents=False, pause_queued_turns_on_stop=False, preserve_subagent_work=True)
        # The command has not started yet, so the request binds no run as the goal's pending one.
        self.assertEqual(self.ns["CLAUDE_GOAL_PENDING"], {})
        # A turn the queue started while Force Send ran is not stopped: the stop names the run seen before it.
        self.ns["stop_turn"].reset_mock()

        async def deferred_after_the_turn_changed(session_id, queued_id):
            self.ns["CURRENT_TURNS"]["chat"] = {"run_id": "earlier-run"}
            return {"ok": False, "deferred": True, "queued_id": queued_id}
        self.ns["run_queued_turn_now"].side_effect = deferred_after_the_turn_changed
        self.ns["CURRENT_TURNS"]["chat"] = {"run_id": "starting-run"}
        response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "Reply DONE"})
        self.assertEqual(response.status_code, 200, response.text)
        self.assertEqual(self.ns["stop_turn"].await_args.kwargs["expected_run_id"], "starting-run")
        self.ns["run_queued_turn_now"].side_effect = None
        self.ns["CURRENT_TURNS"]["chat"] = {"run_id": "starting-run"}
        # A foreground Agent may not appear in the SDK's background task count.
        self.ns["stop_turn"].reset_mock()
        self.ns["run_queued_turn_now"].return_value["subagents_preserved"] = True
        response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "Reply DONE"})
        self.assertEqual(response.status_code, 200, response.text)
        self.ns["stop_turn"].assert_not_awaited()
        self.ns["run_queued_turn_now"].return_value.pop("subagents_preserved")
        self.ns["claude_live_background_task_count"] = lambda session_id: 2
        response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "Reply DONE"})
        self.assertEqual(response.status_code, 200, response.text)
        self.ns["stop_turn"].assert_not_awaited()
        self.ns["unqueue_turn"].assert_not_awaited()

    async def test_a_deferred_goal_that_is_not_next_in_the_queue_leaves_the_turn_running(self):
        self.ns["CURRENT_TURNS"]["chat"] = {"run_id": "starting-run"}
        self.ns["start_turn"].return_value = {"queued": True, "queued_id": "goal-row"}
        self.ns["run_queued_turn_now"].return_value = {"ok": False, "deferred": True, "queued_id": "goal-row"}
        # A stop would start the earlier message or nothing (a paused row): the command keeps its place.
        for queue in ([{"queued_id": "earlier"}, {"queued_id": "goal-row"}],
                      [{"queued_id": "goal-row", "_paused_after_stop": True}]):
            self.ns["QUEUED_TURNS"]["chat"] = queue
            response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "Reply DONE"})
            self.assertEqual(response.status_code, 200, response.text)
        # So would a stop while the queue is starting an earlier message it already took from the queue.
        self.ns["QUEUED_TURNS"]["chat"] = [{"queued_id": "goal-row"}]
        self.ns["queue_promotion_owner_locked"] = lambda session_id: {"queued_id": "earlier"}
        response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "Reply DONE"})
        self.assertEqual(response.status_code, 200, response.text)
        self.ns["queue_promotion_owner_locked"] = lambda session_id: None
        # A turn admitted without a run yet cannot be stopped by its run.
        self.ns["CURRENT_TURNS"]["chat"] = {}
        self.ns["QUEUED_TURNS"]["chat"] = [{"queued_id": "goal-row"}]
        response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "Reply DONE"})
        self.assertEqual(response.status_code, 200, response.text)
        self.ns["stop_turn"].assert_not_awaited()
        self.ns["unqueue_turn"].assert_not_awaited()

    async def test_a_request_cancelled_during_the_stop_leaves_the_command_queued_and_the_stop_finishes(self):
        self.ns["CURRENT_TURNS"]["chat"] = {"run_id": "starting-run"}
        self.ns["QUEUED_TURNS"]["chat"] = [{"queued_id": "goal-row"}]
        self.ns["run_queued_turn_now"].return_value = {"ok": False, "deferred": True, "queued_id": "goal-row"}
        stopping, release, stopped = asyncio.Event(), asyncio.Event(), asyncio.Event()

        async def slow_stop(session_id, **kwargs):
            stopping.set()
            await release.wait()
            stopped.set()
        self.ns["stop_turn"].side_effect = slow_stop
        request = asyncio.create_task(self.ns["force_send_goal_command"]("chat", "goal-row"))
        await stopping.wait()
        request.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await request
        # The turn ends as stopped, so the command stays queued to run next.
        release.set()
        await asyncio.wait_for(stopped.wait(), 5)
        self.ns["unqueue_turn"].assert_not_awaited()
        # Cancelled before the stop began, the command was not sent and leaves the queue.
        async with self.ns["QUEUE_LOCK"]:
            request = asyncio.create_task(self.ns["force_send_goal_command"]("chat", "goal-row"))
            await asyncio.sleep(0.05)
            request.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await request
        self.ns["unqueue_turn"].assert_awaited_once_with("chat", "goal-row")

    async def test_a_goal_the_queue_started_first_binds_its_run_and_an_unsent_one_leaves_the_queue(self):
        self.ns["start_turn"].return_value = {"queued": True, "queued_id": "goal-row"}
        # The running turn ended first, and the queue started the command itself.
        self.ns["run_queued_turn_now"].side_effect = HTTPException(404, "queued turn not found")
        self.ns["ACTIVE"]["chat"] = {"transport": "agent-sdk", "run_id": "goal-run"}
        self.ns["CURRENT_TURNS"]["chat"] = {"run_id": "goal-run", "queued_id": "goal-row"}
        response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "Reply DONE"})
        self.assertEqual(response.status_code, 200, response.text)
        self.assertEqual(self.ns["CLAUDE_GOAL_PENDING"]["chat"]["run_id"], "goal-run")
        self.ns["unqueue_turn"].assert_not_awaited()
        # A command Force Send could not send leaves the queue, so it does not run later unasked.
        self.ns["CLAUDE_GOAL_PENDING"].clear()
        self.ns["ACTIVE"]["chat"] = {"transport": "agent-sdk", "run_id": "working-run"}
        self.ns["CURRENT_TURNS"]["chat"] = {"run_id": "working-run"}
        self.ns["QUEUED_TURNS"]["chat"] = [{"queued_id": "goal-row"}]
        self.ns["run_queued_turn_now"].side_effect = HTTPException(409, "Another Force Send is already being applied")
        response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "Reply DONE"})
        self.assertEqual(response.status_code, 409, response.text)
        self.ns["unqueue_turn"].assert_awaited_once_with("chat", "goal-row")
        self.assertEqual(self.ns["CLAUDE_GOAL_PENDING"], {})
        # So does a command whose 404 came from a queue start that was then cancelled.
        self.ns["unqueue_turn"].reset_mock()
        cancelled_start = asyncio.create_task(asyncio.sleep(60))
        cancelled_start.cancel()
        self.ns["QUEUE_START_TASKS"]["chat"] = cancelled_start
        self.ns["run_queued_turn_now"].side_effect = HTTPException(404, "queued turn not found")
        response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "Reply DONE"})
        self.assertEqual(response.status_code, 404, response.text)
        self.ns["unqueue_turn"].assert_awaited_once_with("chat", "goal-row")

    async def test_unavailable_goal_command_and_busy_start_leave_no_pending_goal(self):
        self.ns["discover_session_provider_commands"].return_value = (
            {"support": {"available": True}}, SimpleNamespace(records=[]))
        response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "Reply DONE"})
        self.assertEqual(response.status_code, 409)
        self.ns["start_turn"].assert_not_awaited()
        self.assertEqual(self.ns["CLAUDE_GOAL_PENDING"], {})

    async def test_busy_start_clears_only_its_pending_operation(self):
        pending = {"run_id": "accepted-elsewhere", "previous_set_at": None}
        self.ns["CLAUDE_GOAL_PENDING"]["chat"] = pending
        self.ns["start_turn"].side_effect = HTTPException(409, "busy")
        response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "Reply DONE"})
        self.assertEqual(response.status_code, 409)
        self.assertIs(self.ns["CLAUDE_GOAL_PENDING"]["chat"], pending)

    async def test_starting_status_belongs_to_admitted_run_only(self):
        async def accepted(*args, **kwargs):
            self.ns["ACTIVE"]["chat"] = {"run_id": "accepted-run"}
            return {"run_id": "accepted-run"}
        self.ns["start_turn"].side_effect = accepted
        response = await self.client.put("/api/sessions/chat/claude/goal", json={"condition": "Reply DONE"})
        self.assertEqual(response.status_code, 200)
        self.assertEqual(self.ns["CLAUDE_GOAL_PENDING"]["chat"]["run_id"], "accepted-run")

    async def test_incomplete_native_scan_never_exposes_stale_goal_then_notifies_when_known(self):
        provider = "8a865fcc-fc32-4373-9524-7cc8e62cfbc2"
        self.ns["STORE"].sessions["chat"]["claude_session_id"] = provider
        row = {"type": "attachment", "sessionId": provider, "isSidechain": False,
               "uuid": "f55e0276-7267-4a35-a728-c042e61c961d", "timestamp": "2026-09-22T23:45:34.051Z",
               "attachment": {"type": "goal_status", "sentinel": True, "met": False, "condition": "Finish"}}
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "native.jsonl"
            path.write_text(json.dumps(row) + "\n" + '{}\n' * 1_400_000)
            self.ns["find_claude_history"] = lambda sid: path
            first = await self.ns["refresh_claude_goal"]("chat")
            self.assertIsNone(first)
            self.assertFalse(self.ns["CLAUDE_GOAL_PROJECTIONS"]["chat"].caught_up)
            self.ns["append_event"].assert_not_awaited()
            goal = await self.ns["refresh_claude_goal"]("chat")
            self.assertEqual(goal["status"], "active")
            self.ns["append_event"].assert_awaited_once_with("chat", "claude_goal_changed", {})

    async def test_live_clear_targets_exact_active_sdk_run_without_new_turn(self):
        self.ns["ACTIVE"]["chat"] = {"transport": "agent-sdk", "run_id": "exact-active-run"}
        response = await self.client.delete("/api/sessions/chat/claude/goal")
        self.assertEqual(response.status_code, 200, response.text)
        manager = self.ns["claude_sdk_manager"].return_value
        manager.clear_goal.assert_awaited_once_with("chat", run_id="exact-active-run")
        self.ns["start_turn"].assert_not_awaited()

    async def test_clear_answer_ends_the_projected_goal_and_other_answers_leave_it(self):
        # The transcript still says active (a fresh process did not restore the goal, or the
        # clear record was never written); Claude's answer to the clear decides the bar.
        projection = ClaudeGoalProjection("provider-session")
        projection.consume({"type": "attachment", "sessionId": "provider-session", "isSidechain": False,
                            "uuid": "0b8d2d6e-7a3b-4b2e-9a37-2a2fd1ec9c11", "timestamp": "2026-10-09T15:48:41.345Z",
                            "attachment": {"type": "goal_status", "condition": "Finish yam v2", "met": False, "sentinel": True}})
        self.ns["CLAUDE_GOAL_PROJECTIONS"]["chat"] = projection
        self.ns["ACTIVE"]["chat"] = {"transport": "agent-sdk", "run_id": "exact-active-run"}
        manager = self.ns["claude_sdk_manager"].return_value
        manager.clear_goal.return_value = ({"result": "No goal set", "local_command": "goal"}, "generation-1")
        response = await self.client.delete("/api/sessions/chat/claude/goal")
        self.assertEqual(response.status_code, 200, response.text)
        self.assertEqual(projection.goal["status"], "cleared")
        self.ns["append_event"].assert_awaited_once_with("chat", "claude_goal_changed", {})
        # A native set newer than the answer starts over; any other answer leaves the projection alone.
        projection.consume({"type": "attachment", "sessionId": "provider-session", "isSidechain": False,
                            "uuid": "4f1c0d7e-0d1f-4c1a-8f6e-1c7e8a2b9d20", "timestamp": "2999-01-01T00:00:00.000Z",
                            "attachment": {"type": "goal_status", "condition": "Finish yam v2", "met": False, "sentinel": True}})
        manager.clear_goal.return_value = ({"result": "Goal active: Finish yam v2", "local_command": "goal"}, "generation-1")
        await self.client.delete("/api/sessions/chat/claude/goal")
        self.assertEqual(projection.goal["status"], "active")

    async def test_idle_clear_uses_native_command_and_invalid_sessions_never_send(self):
        response = await self.client.delete("/api/sessions/chat/claude/goal")
        self.assertEqual(response.status_code, 200, response.text)
        self.assertEqual(self.ns["start_turn"].await_args.args[1].prompt, "/goal clear")
        self.ns["start_turn"].reset_mock()
        self.ns["STORE"].sessions["chat"]["backend"] = "codex"
        response = await self.client.delete("/api/sessions/chat/claude/goal")
        self.assertEqual(response.status_code, 400)
        response = await self.client.put("/api/sessions/missing/claude/goal", json={"condition": "x"})
        self.assertEqual(response.status_code, 404)
        self.ns["start_turn"].assert_not_awaited()


if __name__ == "__main__":
    unittest.main()
