import asyncio
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, patch

from fastapi import HTTPException

import agent_server
import cursor_history
from tests.test_cursor_local_import import CursorFixture


class ClaudeSubagentSnapshotTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.previous_state_dir = agent_server.STATE_DIR
        agent_server.STATE_DIR = Path(self.temporary.name)
        agent_server.CLAUDE_SUBAGENT_FOLD_CACHE.clear()
        self.session_id = "claude-chat"

    def tearDown(self) -> None:
        agent_server.CLAUDE_SUBAGENT_FOLD_CACHE.clear()
        agent_server.STATE_DIR = self.previous_state_dir
        self.temporary.cleanup()

    def write_events(self, events: list[dict[str, object]]) -> None:
        path = agent_server.events_path(self.session_id)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("".join(json.dumps(event) + "\n" for event in events), encoding="utf-8")

    def event(self, seq: int, event_type: str, *, run_id: str = "run-1", **fields: object) -> dict[str, object]:
        return {
            "seq": seq,
            "id": f"event-{seq}",
            "session_id": self.session_id,
            "run_id": run_id,
            "type": event_type,
            "ts": f"2026-07-21T00:00:00.{seq:06d}Z",
            **fields,
        }

    def raw(self, seq: int, payload: dict[str, object], *, run_id: str = "run-1") -> dict[str, object]:
        return self.event(
            seq,
            "raw_event",
            run_id=run_id,
            backend="claude",
            raw=json.dumps(payload),
        )

    def test_background_agent_completes_from_a_later_run_without_a_duplicate_state(self) -> None:
        # A queued message released run-1 while its agent ran; the agent's completion
        # and the next run's task receipt arrive under run-2 and must update one state.
        events = [
            self.event(1, "tool_started", tool={"id": "tool-agent", "name": "Agent", "input": {"description": "Seventy second probe", "run_in_background": True}}),
            self.raw(2, {"type": "system", "subtype": "task_started", "task_id": "task-1", "tool_use_id": "tool-agent", "task_type": "local_agent", "description": "Seventy second probe", "is_backgrounded": True}),
            self.event(3, "tool_finished", tool_id="tool-agent", tool={"id": "tool-agent", "name": "Agent", "input": {"run_in_background": True}}, output="Async agent launched successfully.", is_error=False),
            self.event(4, "turn_finished", exit_code=0, result_text="launched"),
            self.event(5, "turn_started", run_id="run-2", prompt="hello?"),
            self.raw(6, {"type": "system", "subtype": "task_progress", "task_id": "task-1", "description": "Running python3"}, run_id="run-2"),
            self.raw(7, {"type": "system", "subtype": "task_notification", "task_id": "task-1", "status": "completed", "summary": "AGENT_DONE"}, run_id="run-2"),
            self.event(8, "claude_background_tasks_reconciled", run_id="run-2", backend="claude", provider_session_id="provider-1", reconciliation_id="r1", overflow_count=0, tasks=[
                {"task_id": "task-1", "task_type": "local_agent", "status": "completed", "owner_run_id": "run-2", "provider_session_id": "provider-1"},
            ]),
            self.event(9, "turn_finished", run_id="run-2", exit_code=0, result_text="collected"),
        ]
        self.write_events(events)
        snapshot = agent_server.build_claude_subagent_snapshot(self.session_id, 20)
        self.assertEqual(snapshot["count"], 1)
        self.assertEqual(snapshot["active_count"], 0)
        [state] = snapshot["subagents"]
        self.assertEqual(state["subagent_name"], "Seventy second probe")
        self.assertEqual(state["subagent_status"], "completed")
        self.assertEqual(state["run_id"], "run-1")
        self.assertEqual(state["subagent_summary"], "AGENT_DONE")
        self.assertIn("Running python3", [entry["text"] for entry in state["subagent_log"]])
        # Before the completion frame the released run leaves the agent running.
        self.write_events(events[:5])
        agent_server.CLAUDE_SUBAGENT_FOLD_CACHE.pop(self.session_id, None)
        live = agent_server.build_claude_subagent_snapshot(self.session_id, 20)
        self.assertEqual(live["active_count"], 1)
        self.assertEqual(live["subagents"][0]["subagent_status"], "running")

    def test_projects_background_agent_lifecycle_without_raw_prompt_or_output(self) -> None:
        prompt_secret = "PROMPT_SECRET_DO_NOT_EXPOSE"
        command_secret = "COMMAND_SECRET_DO_NOT_EXPOSE"
        output_secret = "OUTPUT_SECRET_DO_NOT_EXPOSE"
        events = [
            self.event(1, "tool_started", tool={
                "id": "tool-agent",
                "name": "Agent",
                "input": {
                    "description": "Audit the renderer",
                    "subagent_type": "code-explorer",
                    "run_in_background": True,
                    "prompt": prompt_secret,
                },
            }),
            self.raw(2, {
                "type": "system",
                "subtype": "background_tasks_changed",
                "tasks": [{
                    "task_id": "task-1",
                    "task_type": "local_agent",
                    "description": "Audit the renderer",
                }],
            }),
            self.raw(3, {
                "type": "system",
                "subtype": "task_started",
                "task_id": "task-1",
                "tool_use_id": "tool-agent",
                "task_type": "local_agent",
                "subagent_type": "code-explorer",
                "description": "Audit the renderer",
                "prompt": prompt_secret,
            }),
            self.event(4, "tool_finished", tool_id="tool-agent", tool={
                "id": "tool-agent",
                "name": "Agent",
                "input": {"run_in_background": True},
            }, output=output_secret, is_error=False),
            self.raw(5, {
                "type": "assistant",
                "parent_tool_use_id": "tool-agent",
                "message": {"content": [{
                    "type": "tool_use",
                    "name": "Bash",
                    "input": {"description": "Run timeline tests", "command": command_secret},
                }]},
            }),
            self.raw(6, {
                "type": "assistant",
                "parent_tool_use_id": "tool-agent",
                "message": {"content": [{"type": "text", "text": output_secret}]},
            }),
            self.raw(7, {
                "type": "system",
                "subtype": "task_progress",
                "task_id": "task-1",
                "tool_use_id": "tool-agent",
                "subagent_type": "code-explorer",
                "description": "Reading the inspector",
            }),
            self.raw(8, {
                "type": "system",
                "subtype": "task_notification",
                "task_id": "task-1",
                "tool_use_id": "tool-agent",
                "status": "completed",
                "summary": "Found the state race",
                "output_file": f"/tmp/{output_secret}",
                "output": output_secret,
            }),
            self.event(9, "turn_finished", exit_code=0),
        ]
        self.write_events(events)

        snapshot = agent_server.build_claude_subagent_snapshot(self.session_id)

        self.assertEqual(snapshot["count"], 1)
        self.assertEqual(snapshot["active_count"], 0)
        self.assertEqual(snapshot["latest_seq"], 9)
        subagent = snapshot["subagents"][0]
        self.assertEqual(subagent["subagent_id"], "task-1")
        self.assertEqual(subagent["subagent_tool_id"], "tool-agent")
        self.assertEqual(subagent["subagent_name"], "Audit the renderer")
        self.assertEqual(subagent["subagent_kind"], "code-explorer")
        self.assertEqual(subagent["subagent_status"], "completed")
        self.assertEqual(subagent["subagent_summary"], "Found the state race")
        log = [entry["text"] for entry in subagent["subagent_log"]]
        self.assertIn("Run timeline tests", log)
        self.assertIn("Reading the inspector", log)
        self.assertIn("Found the state race", log)
        serialized = json.dumps(snapshot)
        self.assertNotIn("raw_event", serialized)
        self.assertNotIn(prompt_secret, serialized)
        self.assertNotIn(command_secret, serialized)
        self.assertNotIn(output_secret, serialized)

    def test_a_reconciled_background_shell_is_not_a_subagent(self) -> None:
        events = [
            self.event(1, "turn_started", run_id="run-1", prompt="go"),
            self.event(2, "claude_background_tasks_reconciled", run_id="run-1", backend="claude", provider_session_id="provider-1", reconciliation_id="r1", overflow_count=0, tasks=[
                {"task_id": "shell-1", "task_type": "local_bash", "status": "running", "owner_run_id": "run-1", "provider_session_id": "provider-1"},
                {"task_id": "agent-1", "task_type": "local_agent", "status": "running", "owner_run_id": "run-1", "provider_session_id": "provider-1"},
            ]),
        ]
        self.write_events(events)
        snapshot = agent_server.build_claude_subagent_snapshot(self.session_id, 20)
        # The shell belongs to the header's background-activity chip; only the agent is a subagent row.
        self.assertEqual([state["subagent_id"] for state in snapshot["subagents"]], ["agent-1"])
        self.assertEqual(snapshot["subagents"][0]["subagent_kind"], "local_agent")

        # run-2 adopted both after a Stop and saw only their ends: its receipts carry no task type.
        self.write_events(events + [
            self.event(3, "claude_background_tasks_reconciled", run_id="run-2", backend="claude", provider_session_id="provider-1", reconciliation_id="r2", overflow_count=0, tasks=[
                {"task_id": "shell-1", "task_type": "unknown", "status": "completed", "owner_run_id": "run-2", "provider_session_id": "provider-1"},
                {"task_id": "agent-1", "task_type": "unknown", "status": "completed", "owner_run_id": "run-2", "provider_session_id": "provider-1"},
            ]),
        ])
        snapshot = agent_server.build_claude_subagent_snapshot(self.session_id, 20)
        self.assertEqual([(state["subagent_id"], state["subagent_status"], state["run_id"]) for state in snapshot["subagents"]],
                         [("agent-1", "completed", "run-1")])

    def test_recovers_orphan_progress_and_notification_but_ignores_local_bash(self) -> None:
        events = [
            self.raw(1, {
                "type": "system",
                "subtype": "task_progress",
                "task_id": "orphan-progress",
                "tool_use_id": "orphan-tool",
                "subagent_type": "general-purpose",
                "description": "Inspecting files",
            }),
            self.raw(2, {
                "type": "system",
                "subtype": "task_notification",
                "task_id": "orphan-progress",
                "tool_use_id": "orphan-tool",
                "status": "completed",
                "summary": "Inspection complete",
            }),
            self.event(3, "tool_started", tool={
                "id": "known-agent-tool",
                "name": "Agent",
                "input": {"description": "Recover notification", "run_in_background": True},
            }),
            self.raw(4, {
                "type": "system",
                "subtype": "task_notification",
                "task_id": "notification-only",
                "tool_use_id": "known-agent-tool",
                "status": "failed",
                "summary": "Agent failed safely",
            }),
            self.raw(5, {
                "type": "system",
                "subtype": "task_started",
                "task_id": "bash-task",
                "tool_use_id": "bash-tool",
                "task_type": "local_bash",
                "description": "Background shell",
            }),
            self.raw(6, {
                "type": "system",
                "subtype": "task_progress",
                "task_id": "bash-task",
                "tool_use_id": "bash-tool",
                "description": "Still running shell",
            }),
            self.raw(7, {
                "type": "system",
                "subtype": "task_notification",
                "task_id": "bash-task",
                "tool_use_id": "bash-tool",
                "status": "completed",
                "summary": "Shell complete",
            }),
        ]
        self.write_events(events)

        snapshot = agent_server.build_claude_subagent_snapshot(self.session_id)
        by_id = {item["subagent_id"]: item for item in snapshot["subagents"]}

        self.assertEqual(set(by_id), {"orphan-progress", "notification-only"})
        self.assertEqual(by_id["orphan-progress"]["subagent_status"], "completed")
        self.assertEqual(by_id["notification-only"]["subagent_status"], "failed")
        self.assertEqual(by_id["notification-only"]["subagent_tool_id"], "known-agent-tool")

    def test_native_async_ack_and_task_updates_drive_status_without_exposing_ack_output(self) -> None:
        ack_secret = "NATIVE_ASYNC_ACK_OUTPUT_SECRET"
        events = [
            self.event(1, "tool_started", tool={
                "id": "native-tool",
                "name": "Agent",
                "input": {"description": "Native async agent", "subagent_type": "Explore"},
            }),
            self.raw(2, {
                "type": "system",
                "subtype": "task_started",
                "task_id": "native-task",
                "tool_use_id": "native-tool",
                "task_type": "local_agent",
                "subagent_type": "Explore",
                "description": "Native async agent",
            }),
            self.event(3, "tool_finished", tool_id="native-tool", tool={
                "id": "native-tool", "name": "Agent", "input": {"description": "Native async agent"},
            }, output=ack_secret, is_error=False),
        ]
        self.write_events(events)

        running = agent_server.build_claude_subagent_snapshot(self.session_id)["subagents"][0]
        self.assertEqual(running["subagent_status"], "running")
        self.assertNotIn(ack_secret, json.dumps(running))

        events.append(self.raw(4, {
            "type": "system",
            "subtype": "task_updated",
            "task_id": "native-task",
            "patch": {"status": "pending"},
        }))
        self.write_events(events)
        pending = agent_server.build_claude_subagent_snapshot(self.session_id)["subagents"][0]
        self.assertEqual(pending["subagent_status"], "starting")

        events.append(self.raw(5, {
            "type": "system",
            "subtype": "task_updated",
            "task_id": "native-task",
            "patch": {
                "status": "in_progress",
                "progress": {"summary": "Scanning the repository"},
                "last_tool_name": "Read",
            },
        }))
        self.write_events(events)
        progressing = agent_server.build_claude_subagent_snapshot(self.session_id)["subagents"][0]
        self.assertEqual(progressing["subagent_status"], "running")
        self.assertEqual(progressing["subagent_activity"], "Scanning the repository")

        events.append(self.raw(6, {
            "type": "system",
            "subtype": "task_updated",
            "task_id": "native-task",
            "patch": {"last_tool_name": "Grep"},
        }))
        self.write_events(events)
        using_tool = agent_server.build_claude_subagent_snapshot(self.session_id)["subagents"][0]
        self.assertEqual(using_tool["subagent_activity"], "Using Grep")

        events.append(self.raw(7, {
            "type": "system",
            "subtype": "task_updated",
            "task_id": "native-task",
            "patch": {"status": "killed", "end_time": 1784592454084},
        }))
        self.write_events(events)
        stopped = agent_server.build_claude_subagent_snapshot(self.session_id)["subagents"][0]
        self.assertEqual(stopped["subagent_status"], "stopped")

    def test_parent_terminal_events_preserve_background_agents_after_success(self) -> None:
        events = [
            self.event(1, "tool_started", run_id="run-ok", tool={
                "id": "ok-tool", "name": "Agent", "input": {"description": "Okay agent", "run_in_background": True},
            }),
            self.event(2, "turn_finished", run_id="run-ok", exit_code=0),
            self.raw(3, {
                "type": "system", "subtype": "task_progress", "task_id": "failed-task",
                "subagent_type": "Explore", "description": "Working",
            }, run_id="run-failed"),
            self.event(4, "error", run_id="run-failed", message="parent failed"),
            self.raw(5, {
                "type": "system", "subtype": "background_tasks_changed",
                "tasks": [{"task_id": "stopped-task", "task_type": "local_agent", "description": "Stop me"}],
            }, run_id="run-stopped"),
            self.event(6, "turn_stopped", run_id="run-stopped"),
        ]
        self.write_events(events)

        snapshot = agent_server.build_claude_subagent_snapshot(self.session_id)
        by_run = {item["run_id"]: item for item in snapshot["subagents"]}

        self.assertEqual(by_run["run-ok"]["subagent_status"], "starting")
        self.assertEqual(by_run["run-failed"]["subagent_status"], "failed")
        self.assertEqual(by_run["run-stopped"]["subagent_status"], "stopped")
        self.assertEqual(snapshot["active_count"], 1)

    def test_rejected_parent_wait_does_not_fail_an_agent_moved_to_background(self) -> None:
        self.write_events([
            self.event(1, "tool_started", tool={"id": "call", "name": "Agent", "input": {}}),
            self.raw(2, {"type": "system", "subtype": "task_started", "task_id": "child", "tool_use_id": "call", "task_type": "local_agent"}),
            self.raw(3, {"type": "system", "subtype": "task_updated", "task_id": "child", "patch": {"is_backgrounded": True}}),
            self.event(4, "tool_finished", tool_id="call", is_error=True),
        ])
        snapshot = agent_server.build_claude_subagent_snapshot(self.session_id)
        self.assertEqual([(r["subagent_id"], r["subagent_status"]) for r in snapshot["subagents"]],
                         [("child", "running")])

    def test_incremental_poll_remembers_the_backend_of_a_legacy_task(self) -> None:
        self.write_events([self.event(1, "turn_started", backend="claude")])
        snapshot = lambda: agent_server.build_claude_subagent_snapshot(self.session_id)["subagents"]
        self.assertEqual(snapshot(), [])
        path = agent_server.events_path(self.session_id)
        for event in (
            self.event(2, "tool_started", tool={"id": "kept", "name": "Task", "input": {}}),
            self.event(3, "turn_started", run_id="other", backend="cursor"),
            self.event(4, "tool_started", run_id="other", tool={"id": "foreign", "name": "Task", "input": {}}),
        ):
            with path.open("a") as rows:
                rows.write(json.dumps(event) + "\n")
            self.assertEqual([row["subagent_id"] for row in snapshot()], ["kept"])

    def test_stopped_print_turn_closes_legacy_claude_tasks_without_confusing_cursor_tasks(self) -> None:
        self.write_events([
            self.event(1, "process_started", backend="claude", transport="print"),
            self.event(2, "tool_started", tool={"id": "legacy", "name": "Task", "input": {"run_in_background": True}}),
            self.event(3, "turn_finished", backend="claude", transport="print", stopped=True, exit_code=-15),
            self.event(4, "process_started", run_id="cursor-run", backend="cursor"),
            self.event(5, "tool_started", run_id="cursor-run", tool={"id": "foreign", "name": "Task", "input": {}}),
        ])
        snapshot = agent_server.build_claude_subagent_snapshot(self.session_id)
        self.assertEqual([(r["subagent_id"], r["subagent_status"]) for r in snapshot["subagents"]],
                         [("legacy", "stopped")])

    def test_idle_stop_marker_terminalizes_prior_background_agents(self) -> None:
        events = [
            self.event(1, "tool_started", run_id="run-parent", tool={
                "id": "agent-tool",
                "name": "Agent",
                "input": {
                    "description": "Background worker",
                    "run_in_background": True,
                },
            }),
            self.event(2, "turn_finished", run_id="run-parent", exit_code=0),
            self.event(
                3,
                "claude_subagents_stopped",
                run_ids=["run-parent"],
                subagent_ids=["agent-tool"],
                **{"all": True},
            ),
        ]
        self.write_events(events)

        snapshot = agent_server.build_claude_subagent_snapshot(self.session_id)

        self.assertEqual(snapshot["active_count"], 0)
        self.assertEqual(
            snapshot["subagents"][0]["subagent_status"],
            "stopped",
        )

    async def test_an_agent_that_ends_with_no_run_open_is_recorded_under_the_run_it_started_in(self) -> None:
        # Stop ended run-1 and left its agent running; it finishes while the chat is idle.
        self.write_events([
            self.event(1, "tool_started", tool={"id": "tool-agent", "name": "Agent", "input": {"description": "Long review", "run_in_background": True}}),
            self.raw(2, {"type": "system", "subtype": "task_started", "task_id": "task-1", "tool_use_id": "tool-agent", "task_type": "local_agent", "description": "Long review", "is_backgrounded": True}),
            self.event(3, "claude_background_tasks_reconciled", backend="claude", provider_session_id="provider-1", reconciliation_id="r1", overflow_count=0, tasks=[
                {"task_id": "task-1", "task_type": "local_agent", "status": "running", "owner_run_id": "run-1", "provider_session_id": "provider-1"},
            ]),
            self.event(4, "turn_finished", exit_code=None, stopped=True, result_text=""),
        ])
        self.assertEqual(agent_server.build_claude_subagent_snapshot(self.session_id)["subagents"][0]["subagent_status"], "running")
        appended: list[tuple[str, dict[str, object]]] = []

        async def append_event(session_id: str, event_type: str, payload: dict[str, object]) -> dict[str, object]:
            appended.append((event_type, payload))
            path = agent_server.events_path(session_id)
            with path.open("a", encoding="utf-8") as stream:
                stream.write(json.dumps(self.event(4 + len(appended), event_type, **payload)) + "\n")
            return {}

        with patch.dict(agent_server.STORE.sessions, {self.session_id: {"id": self.session_id, "backend": "claude"}}), \
                patch.object(agent_server, "SESSION_LIFECYCLE_LOCKS", {}), \
                patch.object(agent_server, "append_event", append_event):
            # A shell has no row: nothing is recorded for it.
            await agent_server.record_unowned_claude_task_event(self.session_id, {
                "type": "system", "subtype": "task_notification", "task_id": "shell-1", "status": "completed", "summary": "exit 0",
            })
            self.assertEqual(appended, [])
            await agent_server.record_unowned_claude_task_event(self.session_id, {
                "type": "system", "subtype": "task_notification", "task_id": "task-1", "status": "completed", "summary": "REVIEW_DONE",
            })
        [(event_type, payload)] = appended
        self.assertEqual((event_type, payload["run_id"], payload["backend"]), ("raw_event", "run-1", "claude"))
        snapshot = agent_server.build_claude_subagent_snapshot(self.session_id)
        self.assertEqual(snapshot["active_count"], 0)
        [state] = snapshot["subagents"]
        self.assertEqual((state["subagent_status"], state["subagent_summary"], state["run_id"]), ("completed", "REVIEW_DONE", "run-1"))

    async def test_unowned_wake_records_new_agent_and_its_failure_under_the_source_run(self) -> None:
        self.write_events([self.event(1, "turn_finished", stopped=True, backend="claude")])
        with patch.dict(agent_server.STORE.sessions, {self.session_id: {"backend": "claude"}}):
            await agent_server.record_unowned_claude_task_event(self.session_id, {
                "type": "system", "subtype": "task_started", "task_id": "wake-child", "task_type": "local_agent",
                "tool_use_id": "new-tool", "description": "Check output",
            }, "run-1")
            await agent_server.record_unowned_claude_task_event(self.session_id, {
                "type": "system", "subtype": "task_notification", "task_id": "wake-child",
                "status": "failed", "summary": "The delegated check failed",
            })
        [state] = agent_server.build_claude_subagent_snapshot(self.session_id)["subagents"]
        self.assertEqual((state["run_id"], state["subagent_id"], state["subagent_status"], state["subagent_summary"]),
                         ("run-1", "wake-child", "failed", "The delegated check failed"))

    async def test_a_task_end_is_not_recorded_after_a_rewind_or_for_a_chat_being_deleted(self) -> None:
        self.write_events([
            self.event(1, "tool_started", tool={"id": "tool-agent", "name": "Agent", "input": {"description": "Long review", "run_in_background": True}}),
            self.raw(2, {"type": "system", "subtype": "task_started", "task_id": "task-1", "tool_use_id": "tool-agent", "task_type": "local_agent", "description": "Long review", "is_backgrounded": True}),
            self.event(3, "turn_finished", exit_code=None, stopped=True, result_text=""),
        ])
        ended = {"type": "system", "subtype": "task_notification", "task_id": "task-1", "status": "completed", "summary": "REVIEW_DONE"}
        session = {"id": self.session_id, "backend": "claude", "history_revision": 3}
        append_event = AsyncMock(return_value={})
        with patch.dict(agent_server.STORE.sessions, {self.session_id: session}), \
                patch.object(agent_server, "SESSION_LIFECYCLE_LOCKS", {}), \
                patch.object(agent_server, "append_event", append_event):
            # A rewind holds the chat's lifecycle lock when the frame arrives and removes the agent's turn.
            async with agent_server.session_lifecycle_lock(self.session_id):
                pending = asyncio.create_task(agent_server.record_unowned_claude_task_event(self.session_id, ended))
                await asyncio.sleep(0.05)
                session["history_revision"] = 4
            await asyncio.wait_for(pending, 5)
            append_event.assert_not_awaited()
            with patch.object(agent_server, "DELETING_SESSIONS", {self.session_id}):
                await agent_server.record_unowned_claude_task_event(self.session_id, ended)
            append_event.assert_not_awaited()
            # With its history unchanged the end is recorded.
            await agent_server.record_unowned_claude_task_event(self.session_id, ended)
            append_event.assert_awaited_once()

    def test_claude_rewind_stops_the_background_agents_of_the_process_it_evicts(self) -> None:
        before, after = "Started before the rewind", "Started after the rewind"
        events = [
            self.event(1, "tool_started", tool={"id": "agent-1", "name": "Agent", "input": {"description": before, "run_in_background": True}}),
            self.raw(2, {"type": "system", "subtype": "task_started", "task_id": "task-1", "tool_use_id": "agent-1", "task_type": "local_agent", "description": before, "is_backgrounded": True}),
            # The background agent outlives its turn, so only the rewind can end it.
            self.event(3, "turn_finished", exit_code=0),
            # A history reload rewinds no provider history and leaves the process running.
            self.event(4, "history_rewound", run_id="", reason="history_reload"),
        ]
        self.write_events(events)
        self.assertEqual(agent_server.build_claude_subagent_snapshot(self.session_id)["active_count"], 1)

        events += [
            self.event(5, "history_rewound", run_id="", provider_rewind="claude_fork"),
            # The next process's own agent is not touched.
            self.event(6, "tool_started", run_id="run-2", tool={"id": "agent-2", "name": "Agent", "input": {"description": after, "run_in_background": True}}),
            self.raw(7, {"type": "system", "subtype": "task_started", "task_id": "task-2", "tool_use_id": "agent-2", "task_type": "local_agent", "description": after, "is_backgrounded": True}, run_id="run-2"),
        ]
        self.write_events(events)
        # Fold from the start, as after a server update.
        agent_server.CLAUDE_SUBAGENT_FOLD_CACHE.pop(self.session_id, None)
        snapshot = agent_server.build_claude_subagent_snapshot(self.session_id)

        by_name = {item["subagent_name"]: item for item in snapshot["subagents"]}
        self.assertEqual(by_name[before]["subagent_status"], "stopped")
        self.assertEqual(by_name[before]["subagent_activity"], "Stopped when the chat was rewound")
        self.assertEqual(by_name[after]["subagent_status"], "running")
        self.assertEqual(snapshot["active_count"], 1)

    def test_snapshot_bounds_states_logs_and_endpoint_limit(self) -> None:
        events: list[dict[str, object]] = []
        seq = 0
        for index in range(agent_server.SUBAGENT_SNAPSHOT_STATE_LIMIT + 14):
            seq += 1
            events.append(self.event(seq, "tool_started", run_id=f"run-{index}", tool={
                "id": f"tool-{index}",
                "name": "Agent",
                "input": {"description": f"Agent {index}", "run_in_background": True},
            }))
        for index in range(agent_server.SUBAGENT_SNAPSHOT_LOG_LIMIT + 25):
            seq += 1
            events.append(self.raw(seq, {
                "type": "system",
                "subtype": "task_progress",
                "task_id": "latest-task",
                "tool_use_id": f"tool-{agent_server.SUBAGENT_SNAPSHOT_STATE_LIMIT + 13}",
                "subagent_type": "Explore",
                "description": f"Step {index}",
            }, run_id=f"run-{agent_server.SUBAGENT_SNAPSHOT_STATE_LIMIT + 13}"))
        self.write_events(events)

        snapshot = agent_server.build_claude_subagent_snapshot(self.session_id, limit=5)

        self.assertEqual(snapshot["count"], agent_server.SUBAGENT_SNAPSHOT_STATE_LIMIT)
        self.assertEqual(len(snapshot["subagents"]), 5)
        latest = next(item for item in snapshot["subagents"] if item["subagent_id"] == "latest-task")
        self.assertEqual(len(latest["subagent_log"]), agent_server.SUBAGENT_SNAPSHOT_LOG_LIMIT)
        self.assertEqual(latest["subagent_log"][-1]["text"], f"Step {agent_server.SUBAGENT_SNAPSHOT_LOG_LIMIT + 24}")

    async def test_snapshot_omits_silently_learned_state_without_event_identity(self) -> None:
        session_id = "codex-chat"
        with patch.dict(agent_server.STORE.sessions, {
            session_id: {"id": session_id, "backend": agent_server.BACKEND_CODEX},
        }, clear=True), patch.dict(
            agent_server.CODEX_SUBAGENT_STATE, {}, clear=True
        ), patch.dict(
            agent_server.CODEX_SUBAGENT_SESSION_INDEX, {}, clear=True
        ):
            learned = await agent_server.emit_codex_subagent_state(
                session_id,
                "terminal-child",
                "completed",
                activity="Subagent completed",
                persist_event=False,
            )

            self.assertNotIn("seq", learned or {})
            self.assertNotIn("id", learned or {})
            snapshot = agent_server.build_subagent_snapshot(session_id)

        self.assertEqual(snapshot["count"], 1)
        self.assertEqual(snapshot["active_count"], 0)
        self.assertEqual(snapshot["latest_seq"], 0)
        self.assertEqual(snapshot["subagents"], [])

    def test_sanitized_sdk_lifecycle_completes_background_agent(self) -> None:
        self.write_events([
            self.event(1, "tool_started", tool={
                "id": "agent-tool",
                "name": "Agent",
                "input": {"description": "Review the server", "run_in_background": True},
            }),
            self.event(2, "raw_event", backend=agent_server.BACKEND_CLAUDE, raw=json.dumps({
                "type": "user",
                "tool_use_result": {
                    "status": "async_launched",
                    "isAsync": True,
                    "agentId": "task-1",
                    "task_id": "",
                },
                "message": {"content": [{
                    "type": "tool_result",
                    "tool_use_id": "agent-tool",
                }]},
            })),
            self.event(3, "raw_event", backend=agent_server.BACKEND_CLAUDE, raw=json.dumps({
                "type": "system",
                "subtype": "task_started",
                "task_id": "task-1",
                "tool_use_id": "agent-tool",
                "task_type": "local_agent",
                "description": "Review the server",
            })),
            self.event(4, "raw_event", backend=agent_server.BACKEND_CLAUDE, raw=json.dumps({
                "type": "system",
                "subtype": "task_progress",
                "task_id": "task-1",
                "description": "Running tests",
                "last_tool_name": "Bash",
            })),
            self.event(5, "raw_event", backend=agent_server.BACKEND_CLAUDE, raw=json.dumps({
                "type": "system",
                "subtype": "task_updated",
                "task_id": "task-1",
                "patch": {"status": "completed", "summary": "Review complete"},
            })),
        ])

        snapshot = agent_server.build_claude_subagent_snapshot(self.session_id)

        self.assertEqual(snapshot["active_count"], 0)
        self.assertEqual(len(snapshot["subagents"]), 1)
        self.assertEqual(snapshot["subagents"][0]["subagent_status"], "completed")
        self.assertEqual(
            snapshot["subagents"][0]["subagent_summary"],
            "Review complete",
        )

    async def test_endpoint_offloads_snapshot_and_rejects_unknown_sessions(self) -> None:
        self.write_events([])
        original_offload = agent_server.scan_transcript
        offload = AsyncMock(side_effect=original_offload)
        with patch.dict(agent_server.STORE.sessions, {self.session_id: {"id": self.session_id}}, clear=True), patch.object(
            agent_server,
            "scan_transcript",
            new=offload,
        ):
            response = await agent_server.get_session_subagents(self.session_id, limit=12)
            with self.assertRaises(HTTPException) as raised:
                await agent_server.get_session_subagents("missing", limit=12)

        self.assertEqual(response["subagents"], [])
        self.assertEqual(offload.await_count, 1)
        self.assertIs(offload.await_args.args[0], agent_server.build_subagent_snapshot)
        self.assertEqual(offload.await_args.args[1:], (self.session_id, 12))
        self.assertEqual(raised.exception.status_code, 404)


class CursorSubagentSnapshotTests(CursorFixture, unittest.IsolatedAsyncioTestCase):
    """A Cursor chat's `task` tool calls, with each sub-agent's steps read from a store laid out as the CLI's."""

    session_id = "cursor-chat"
    parent_id = "parent-session"

    def setUp(self) -> None:
        super().setUp()
        self.enterContext(patch.object(agent_server, "STATE_DIR", self.root / "state"))
        agent_server.CURSOR_SUBAGENT_FOLD_CACHE.clear()
        self.addCleanup(agent_server.CURSOR_SUBAGENT_FOLD_CACHE.clear)
        self.events: list[dict[str, object]] = []
        self.add("process_started", backend="cursor", cwd=str(self.cwd))

    def add(self, event_type: str, *, run_id: str = "run-1", **fields: object) -> None:
        seq = len(self.events) + 1
        self.events.append({
            "seq": seq, "id": f"event-{seq}", "session_id": self.session_id, "run_id": run_id,
            "type": event_type, "ts": f"2026-07-21T00:00:{seq:02d}Z", **fields,
        })
        path = agent_server.events_path(self.session_id)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("".join(json.dumps(event) + "\n" for event in self.events), encoding="utf-8")

    def start_task(self, call_id: str, description: str, *, run_id: str = "run-1", **tool_input: object) -> None:
        self.add("tool_started", run_id=run_id, tool={"id": call_id, "name": "task", "input": {
            "description": description, "prompt": "PROMPT_SECRET_DO_NOT_EXPOSE", **tool_input,
        }})

    def finish_task(self, call_id: str, output: object, exit_code: int | None = 0, *, run_id: str = "run-1") -> None:
        self.add("tool_finished", run_id=run_id, tool_id=call_id, tool={"id": call_id, "name": "task"},
                 output=output if isinstance(output, str) else json.dumps(output, separators=(",", ":")), exit_code=exit_code)

    def sub_agent(self, agent_id: str, call_id: str, rows: list[dict[str, object]], *, parent: str | None = None) -> Path:
        # The CLI files a working directory under its path with symbolic links resolved.
        cwd = os.path.realpath(self.cwd)
        owner = parent or self.parent_id
        self.fixture(agent_id, cwd=cwd, metadata={"subagentInfo": {
            "parentAgentId": owner, "rootParentAgentId": owner,
            "toolCallId": call_id, "typeName": "generalPurpose",
        }})
        transcript = (self.config / "projects" / cursor_history.project_slug(cwd) / "agent-transcripts"
                      / owner / "subagents" / f"{agent_id}.jsonl")
        transcript.parent.mkdir(parents=True, exist_ok=True)
        transcript.write_text("".join(json.dumps(row) + "\n" for row in rows))
        return transcript

    @staticmethod
    def step(*tools: tuple[str, dict[str, object]], text: str = "") -> dict[str, object]:
        return {"role": "assistant", "message": {"content": [
            *([{"type": "text", "text": text}] if text else []),
            *({"type": "tool_use", "name": name, "input": tool_input} for name, tool_input in tools),
        ]}}

    @staticmethod
    def prompt(text: str, time: str = "2:23") -> dict[str, object]:
        """The row a run of a sub-agent begins with, as the CLI writes it: the call's prompt and its time."""
        return {"role": "user", "message": {"content": [{"type": "text", "text": (
            f"<timestamp>Saturday, Nov 28, 2026, {time} PM (UTC+8)</timestamp>\n<user_query>\n{text}\n</user_query>"
        )}]}}

    # A row of context, which the CLI writes before a prompt when what it describes has changed.
    CONTEXT = {"role": "user", "message": {"content": [{"type": "text", "text": "<available_subagent_types>none</available_subagent_types>"}]}}

    def states(self) -> dict[str, dict[str, object]]:
        snapshot = agent_server.build_cursor_subagent_snapshot(self.session_id)
        return {state["subagent_name"]: state for state in snapshot["subagents"]}

    def rows(self) -> dict[str, tuple[object, ...]]:
        """Each record's state, sub-agent id, answer and steps, by its name."""
        return {name: (state["subagent_status"], state["subagent_provider_ref"], state["subagent_summary"],
                       [entry["text"] for entry in state["subagent_log"]]) for name, state in self.states().items()}

    async def test_running_sub_agents_show_the_steps_the_cli_wrote_and_end_with_their_answer(self) -> None:
        self.start_task("call-a", "Scan the server")
        self.start_task("call-b", "Scan the clients")
        transcript = self.sub_agent("agent-a", "call-a", [
            {"role": "user", "message": {"content": [{"type": "text", "text": "PROMPT_SECRET_DO_NOT_EXPOSE"}]}},
            self.step(
                ("Shell", {"command": "COMMAND_SECRET_DO_NOT_EXPOSE", "description": "List the routes"}),
                text="THOUGHT_SECRET_DO_NOT_EXPOSE",
            ),
        ])
        with transcript.open("a") as rows:
            # A row the CLI is still writing.
            rows.write(json.dumps(self.step(("Read", {"path": str(self.cwd / "server" / "routes.py")})))[:40])

        with patch.dict(agent_server.STORE.sessions, {
            self.session_id: {"id": self.session_id, "backend": agent_server.BACKEND_CURSOR},
        }, clear=True):
            live = await agent_server.get_session_subagents(self.session_id, limit=64)

        self.assertEqual((live["count"], live["active_count"]), (2, 2))
        by_name = {state["subagent_name"]: state for state in live["subagents"]}
        scan = by_name["Scan the server"]
        self.assertEqual(scan["backend"], "cursor")
        self.assertEqual(scan["subagent_status"], "running")
        self.assertEqual(scan["subagent_kind"], "generalPurpose")
        self.assertEqual(scan["subagent_provider_ref"], "agent-a")
        self.assertEqual(scan["subagent_started_at"], "2026-07-21T00:00:02Z")
        self.assertEqual(scan["subagent_activity"], "Shell: List the routes")
        self.assertEqual([entry["text"] for entry in scan["subagent_log"]], ["Starting Scan the server", "Shell: List the routes"])
        # The CLI has not created the second sub-agent's store yet: its call alone shows it running.
        self.assertEqual(by_name["Scan the clients"]["subagent_status"], "running")
        self.assertEqual(by_name["Scan the clients"]["subagent_activity"], "Starting Scan the clients")
        self.assertIsNone(by_name["Scan the clients"]["subagent_provider_ref"])
        self.assertNotIn("SECRET", json.dumps(live))

        with transcript.open("a") as rows:
            rows.write(json.dumps(self.step(("Read", {"path": str(self.cwd / "server" / "routes.py")})))[40:] + "\n" + "".join(
                json.dumps(row) + "\n" for row in [
                    self.step(("Grep", {"pattern": "add_api_route", "path": str(self.cwd)}), ("Glob", {"target_directory": str(self.cwd)})),
                    self.step(text="Found two routes."),
                    {"type": "turn_ended", "status": "success"},
                ]
            ))
        self.finish_task("call-a", "[Earlier tool output truncated by AgentsServer]\nOUTPUT_SECRET_DO_NOT_EXPOSE")
        with patch.object(cursor_history, "store_metadata", wraps=cursor_history.store_metadata) as opened:
            done = self.states()["Scan the server"]

        # Each store's metadata was read at the first snapshot; a poll opens only stores created since.
        opened.assert_not_called()
        self.assertEqual(done["subagent_status"], "completed")
        self.assertEqual(done["subagent_summary"], "Found two routes.")
        self.assertEqual(done["ts"], "2026-07-21T00:00:04Z")
        self.assertEqual(done["seq"], 4)
        self.assertEqual([entry["text"] for entry in done["subagent_log"]], [
            "Starting Scan the server", "Shell: List the routes", "Read: server/routes.py", "Grep: add_api_route",
            "Using Glob", "Subagent completed",
        ])
        self.assertEqual(self.states()["Scan the clients"]["subagent_status"], "running")
        self.assertNotIn("SECRET", json.dumps(self.states()))

    def test_a_stopped_turn_stops_its_sub_agents_and_a_failed_call_fails(self) -> None:
        self.start_task("call-a", "Open at Stop")
        self.start_task("call-b", "Failed before Stop")
        self.start_task("call-c", "Still reported as running")
        self.finish_task("call-b", "Cursor tool did not emit a completion event.", 1)
        # An intermediate status carries no exit code: the call is still open.
        self.finish_task("call-c", "Cursor reports that the underlying task is still running.", None)
        self.finish_task("call-a", agent_server.CURSOR_TOOL_STOPPED_OUTPUT, 1)
        self.add("turn_finished", backend="cursor", exit_code=143, stopped=True)

        states = self.states()

        self.assertEqual({name: state["subagent_status"] for name, state in states.items()}, {
            "Open at Stop": "stopped", "Failed before Stop": "failed", "Still reported as running": "stopped",
        })
        self.assertEqual(states["Open at Stop"]["subagent_activity"], "Parent turn stopped")
        self.assertEqual(states["Failed before Stop"]["subagent_activity"], "Subagent failed")
        self.assertEqual(states["Still reported as running"]["ts"], "2026-07-21T00:00:08Z")

    def test_a_background_sub_agent_ends_with_its_transcript_or_with_its_turn(self) -> None:
        receipt = {"conversationSteps": [], "agentId": "agent-a", "isBackground": True, "durationMs": "212"}
        self.start_task("call-a", "Ends by itself")
        self.start_task("call-b", "Ends with the turn")
        self.start_task("call-c", "Ran in the foreground")
        self.finish_task("call-a", receipt)
        # The reason alone marks work that was left running; a foreground sub-agent's is ..._UNSPECIFIED.
        self.finish_task("call-b", {
            **receipt, "agentId": "agent-b", "isBackground": False, "backgroundReason": "SUBAGENT_BACKGROUND_REASON_QUEUED_FOLLOW_UP",
        })
        self.finish_task("call-c", {
            **receipt, "agentId": "agent-c", "isBackground": False, "backgroundReason": "SUBAGENT_BACKGROUND_REASON_UNSPECIFIED",
        })
        transcript = self.sub_agent("agent-a", "call-a", [self.step(("Shell", {"description": "Wait"}))])

        self.assertEqual({name: state["subagent_status"] for name, state in self.states().items()}, {
            "Ends by itself": "running", "Ends with the turn": "running", "Ran in the foreground": "completed",
        })

        with transcript.open("a") as rows:
            rows.write(json.dumps(self.step(text="Waited.")) + "\n" + json.dumps({"type": "turn_ended", "status": "success"}) + "\n")
        states = self.states()
        self.assertEqual(states["Ends by itself"]["subagent_status"], "completed")
        self.assertEqual(states["Ends by itself"]["subagent_summary"], "Waited.")
        self.assertEqual(states["Ends with the turn"]["subagent_status"], "running")

        self.add("turn_finished", backend="cursor", exit_code=0, stopped=False)
        states = self.states()
        self.assertEqual(states["Ends with the turn"]["subagent_status"], "completed")
        self.assertEqual(states["Ends with the turn"]["subagent_activity"], "Parent turn completed")
        self.assertEqual(states["Ends by itself"]["subagent_activity"], "Subagent completed")

    def test_a_resumed_sub_agent_is_found_by_its_id(self) -> None:
        self.sub_agent("agent-a", "call-of-an-earlier-turn", [
            self.step(("Shell", {"description": "First run"})), self.step(text="Interrupted."),
            {"type": "turn_ended", "status": "success"}, self.step(("Write", {"path": str(self.cwd / "done.txt")})),
        ])
        self.start_task("call-resume", "Resume the scan", resume="agent-a")

        state = self.states()["Resume the scan"]

        self.assertEqual(state["subagent_status"], "running")
        self.assertEqual(state["subagent_provider_ref"], "agent-a")
        self.assertEqual(state["subagent_activity"], "Write: done.txt")

    def test_each_call_of_a_resumed_sub_agent_shows_the_steps_of_its_own_run(self) -> None:
        # One transcript for every run, as the CLI keeps it; the run that a Stop cut off has no end row.
        self.start_task("call-a", "Build the report")
        transcript = self.sub_agent("agent-a", "call-a", [self.prompt("Build it."), self.step(("Shell", {"description": "Wait"}))])
        self.finish_task("call-a", agent_server.CURSOR_TOOL_STOPPED_OUTPUT, 1)
        self.add("turn_finished", backend="cursor", exit_code=143, stopped=True)
        stopped = ("stopped", "agent-a", None, ["Starting Build the report", "Shell: Wait", "Parent turn stopped"])
        self.assertEqual(self.rows(), {"Build the report": stopped})

        # The next turn resumes it: the same id, store and transcript.
        self.add("process_started", run_id="run-2", backend="cursor", cwd=str(self.cwd))
        self.start_task("call-b", "Finish the report", run_id="run-2", resume="agent-a")
        with transcript.open("a") as stream:
            stream.write("".join(json.dumps(row) + "\n" for row in [
                self.CONTEXT, self.prompt("Go on from where you were."), self.step(("Write", {"path": str(self.cwd / "report.txt")})),
            ]))
        for fold in ("continued", "from the log's start"):
            with self.subTest(fold=fold, turn="running"):
                self.assertEqual(self.rows(), {
                    "Build the report": stopped,
                    "Finish the report": ("running", "agent-a", None, ["Starting Finish the report", "Write: report.txt"]),
                })
            # As after a server start: each row is read from its transcript's first row.
            agent_server.CURSOR_SUBAGENT_FOLD_CACHE.clear()

        with transcript.open("a") as stream:
            stream.write(json.dumps(self.step(text="Report written.")) + "\n" + json.dumps({"type": "turn_ended", "status": "success"}) + "\n")
        self.finish_task("call-b", {"conversationSteps": [], "isBackground": False}, run_id="run-2")
        for fold in ("continued", "from the log's start"):
            with self.subTest(fold=fold, turn="ended"):
                # The stopped call keeps its own steps and no answer: the answer is the resumed run's.
                self.assertEqual(self.rows(), {
                    "Build the report": stopped,
                    "Finish the report": ("completed", "agent-a", "Report written.", [
                        "Starting Finish the report", "Write: report.txt", "Subagent completed",
                    ]),
                })
            agent_server.CURSOR_SUBAGENT_FOLD_CACHE.clear()

    def test_a_sub_agent_resumed_twice_keeps_the_run_of_each_call_apart(self) -> None:
        # Three calls ran one sub-agent: the first two were cut off by a Stop, the third finished. The transcript
        # is laid out as the CLI wrote it in such a run (2026.11.22): the step a Stop cut off is written when the
        # sub-agent is resumed, before the resuming call's prompt; both resumes were given the same prompt.
        self.start_task("call-a", "Build the report")
        transcript = self.sub_agent("agent-a", "call-a", [self.prompt("Build it."), self.step(("Write", {"path": "notes.txt"}))])
        self.finish_task("call-a", agent_server.CURSOR_TOOL_STOPPED_OUTPUT, 1)
        self.add("turn_finished", backend="cursor", exit_code=143, stopped=True)

        def row(name: str, *steps: str, state: str = "stopped", answer: str | None = None) -> tuple[object, ...]:
            return (state, "agent-a", answer, [f"Starting {name}", *steps])

        def write(*rows: dict[str, object]) -> None:
            with transcript.open("a") as stream:
                stream.write("".join(json.dumps(row) + "\n" for row in rows))

        def second_and_third_run(snapshots: bool) -> None:
            first = row("Build the report", "Write: notes.txt", "Parent turn stopped")
            self.add("process_started", run_id="run-2", backend="cursor", cwd=str(self.cwd))
            self.start_task("call-b", "Continue the report", run_id="run-2", resume="agent-a")
            if snapshots:
                # The CLI has not written anything for the resume yet.
                self.assertEqual(self.rows(), {"Build the report": first, "Continue the report": row("Continue the report", state="running")})
            write(self.step(("Shell", {"description": "Wait"})), self.prompt("Go on.", "2:31"), self.step(("Read", {"path": "notes.txt"})))
            self.finish_task("call-b", agent_server.CURSOR_TOOL_STOPPED_OUTPUT, 1, run_id="run-2")
            self.add("turn_finished", run_id="run-2", backend="cursor", exit_code=143, stopped=True)
            if snapshots:
                # The first call has the step its Stop cut off; the second call's is not written yet.
                self.assertEqual(self.rows(), {
                    "Build the report": row("Build the report", "Write: notes.txt", "Shell: Wait", "Parent turn stopped"),
                    "Continue the report": row("Continue the report", "Read: notes.txt", "Parent turn stopped"),
                })
            self.add("process_started", run_id="run-3", backend="cursor", cwd=str(self.cwd))
            self.start_task("call-c", "Finish the report", run_id="run-3", resume="agent-a")
            write(
                self.step(("Shell", {"description": "Wait again"})), self.prompt("Go on.", "2:40"),
                self.step(("Write", {"path": "report.txt"})), self.step(text="Report written."), {"type": "turn_ended", "status": "success"},
            )
            self.finish_task("call-c", {"conversationSteps": [], "isBackground": False}, run_id="run-3")

        events, rows_of_the_first_run = list(self.events), transcript.read_text()
        for read in ("at each step", "after the third run", "from the log's start"):
            with self.subTest(read=read):
                # The same history each time; what differs is when the snapshot is read.
                self.events = list(events)
                agent_server.events_path(self.session_id).write_text("".join(json.dumps(event) + "\n" for event in events))
                transcript.write_text(rows_of_the_first_run)
                agent_server.CURSOR_SUBAGENT_FOLD_CACHE.clear()
                if read != "from the log's start":
                    self.assertEqual(self.rows(), {"Build the report": row("Build the report", "Write: notes.txt", "Parent turn stopped")})
                second_and_third_run(snapshots=read == "at each step")
                # Each call has the steps of its own run, and only the third has the answer.
                self.assertEqual(self.rows(), {
                    "Build the report": row("Build the report", "Write: notes.txt", "Shell: Wait", "Parent turn stopped"),
                    "Continue the report": row("Continue the report", "Read: notes.txt", "Shell: Wait again", "Parent turn stopped"),
                    "Finish the report": row("Finish the report", "Write: report.txt", "Subagent completed", state="completed", answer="Report written."),
                })

    def test_a_prompt_the_cli_writes_again_within_a_run_does_not_begin_another_run(self) -> None:
        self.start_task("call-a", "Scan the server")
        self.sub_agent("agent-a", "call-a", [
            self.prompt("Scan it."), self.step(("Read", {"path": "routes.py"})),
            # The shapes seen within one run of 2026.11.22: context and the run's prompt again, and a row without a prompt.
            self.CONTEXT, self.prompt("Scan it."), self.step(("Grep", {"pattern": "add_api_route"})),
            {"role": "user", "message": {"content": [{"type": "text", "text": "Continue."}]}},
            self.step(text="Found two routes."), {"type": "turn_ended", "status": "success"},
        ])
        self.finish_task("call-a", {"conversationSteps": [], "isBackground": False})

        state = self.states()["Scan the server"]

        self.assertEqual(state["subagent_summary"], "Found two routes.")
        self.assertEqual([entry["text"] for entry in state["subagent_log"]], [
            "Starting Scan the server", "Read: routes.py", "Grep: add_api_route", "Subagent completed",
        ])

    def test_a_chat_in_a_directory_reached_through_a_symbolic_link_shows_its_sub_agents_steps(self) -> None:
        link = self.root / "link"
        link.symlink_to(self.cwd)
        self.add("process_started", run_id="run-2", backend="cursor", cwd=str(link))
        self.add("tool_started", run_id="run-2", tool={"id": "call-a", "name": "task", "input": {"description": "Scan the server"}})
        self.sub_agent("agent-a", "call-a", [self.step(("Shell", {"description": "List the routes"}))])

        state = self.states()["Scan the server"]

        self.assertEqual((state["subagent_provider_ref"], state["subagent_activity"]), ("agent-a", "Shell: List the routes"))

    def test_a_repeated_start_of_a_call_leaves_its_sub_agent_as_it_ended(self) -> None:
        # The CLI repeats a call's start after a reconnect, and each CLI start of a retried turn records it again.
        self.start_task("call-a", "Scan the server")
        self.sub_agent("agent-a", "call-a", [self.step(("Read", {"path": "routes.py"})), self.step(text="Found two routes.")])
        self.finish_task("call-a", {"conversationSteps": [], "isBackground": False})
        ended = self.states()["Scan the server"]
        self.assertEqual(ended["subagent_status"], "completed")

        self.start_task("call-a", "Scan the server")
        self.add("process_started", backend="cursor", cwd=str(self.cwd))
        self.start_task("call-a", "Scan the server")

        self.assertEqual(self.states(), {"Scan the server": ended})
        # The same holds when the whole log is folded at once, as after a server start.
        agent_server.CURSOR_SUBAGENT_FOLD_CACHE.clear()
        self.assertEqual(self.states(), {"Scan the server": ended})

    def test_an_ended_sub_agent_is_read_until_its_transcript_was_read_to_the_end(self) -> None:
        self.start_task("call-a", "Store written late")
        self.start_task("call-b", "Transcript unreadable at first")
        late = self.sub_agent("agent-b", "call-b", [])
        late.unlink()
        late.mkdir()
        self.finish_task("call-a", {"conversationSteps": [], "isBackground": False})
        self.finish_task("call-b", {"conversationSteps": [], "isBackground": False})

        # Neither sub-agent's steps can be read at the first snapshot after they ended.
        for state in self.states().values():
            self.assertEqual((state["subagent_status"], state["subagent_summary"], len(state["subagent_log"])), ("completed", None, 2))

        rows = [self.step(("Read", {"path": "routes.py"})), self.step(text="Found two routes."), {"type": "turn_ended", "status": "success"}]
        self.sub_agent("agent-a", "call-a", rows)
        late.rmdir()
        transcript = self.sub_agent("agent-b", "call-b", rows)
        for state in self.states().values():
            self.assertEqual(state["subagent_summary"], "Found two routes.")
            self.assertEqual([entry["text"] for entry in state["subagent_log"]][1:], ["Read: routes.py", "Subagent completed"])

        # Read to its end after the sub-agent ended, a transcript is not opened again.
        with transcript.open("a") as stream:
            stream.write(json.dumps(self.step(text="Written after the end.")) + "\n")
        with patch.object(cursor_history, "subagent_transcripts", wraps=cursor_history.subagent_transcripts) as listed:
            self.assertEqual({state["subagent_summary"] for state in self.states().values()}, {"Found two routes."})
        listed.assert_not_called()

    async def test_a_deleted_chat_drops_its_fold(self) -> None:
        self.start_task("call-a", "Scan the server")
        self.states()
        self.assertIn(self.session_id, agent_server.CURSOR_SUBAGENT_FOLD_CACHE)
        self.assertIn(self.session_id, agent_server.CURSOR_SUBAGENT_FOLD_LOCKS)

        await agent_server.forget_event_seq(self.session_id)

        self.assertNotIn(self.session_id, agent_server.CURSOR_SUBAGENT_FOLD_CACHE)
        self.assertNotIn(self.session_id, agent_server.CURSOR_SUBAGENT_FOLD_LOCKS)

    def test_a_task_tool_outside_a_cursor_run_is_not_a_sub_agent(self) -> None:
        self.add("tool_started", run_id="claude-run", tool={"id": "call-x", "name": "task", "input": {"description": "Not Cursor"}})
        self.start_task("call-a", "Cursor task")
        self.add("turn_finished", backend="cursor", exit_code=0)
        # The run has ended: a later event that reuses its id starts no sub-agent.
        self.start_task("call-late", "After the run")

        self.assertEqual(list(self.states()), ["Cursor task"])
        self.assertEqual(agent_server.build_claude_subagent_snapshot(self.session_id)["subagents"], [])
        with patch.dict(agent_server.STORE.sessions, {
            self.session_id: {"id": self.session_id, "backend": agent_server.BACKEND_CLAUDE},
        }, clear=True):
            self.assertEqual(agent_server.build_subagent_snapshot(self.session_id)["subagents"], [])

    def test_preferred_parent_and_aliases_resolve_copied_subagent_across_edit_and_resume(self) -> None:
        # Original store under parent-1 and copied store under parent-2 share the same tool_call_id (`call-a`).
        self.sub_agent("agent-orig", "call-a", [
            self.prompt("Scan server", "2:21"),
            self.step(("Read", {"path": "orig.py"})),
        ], parent="parent-1")
        self.sub_agent("agent-copy", "call-a", [
            self.prompt("Scan server", "2:21"),
            self.step(("Read", {"path": "orig.py"})),
            self.prompt("Continue 1", "2:22"),
            self.step(("Read", {"path": "part2.py"})),
            self.prompt("Continue after edit", "2:23"),
            self.step(("Read", {"path": "part3.py"})),
            self.step(text="All three parts finished."),
        ], parent="parent-2")

        self.start_task("call-a", "Scan server", run_id="run-1")
        self.add("turn_stopped", run_id="run-1", backend="cursor")
        self.add("process_started", run_id="run-2", backend="cursor", cwd=str(self.cwd))
        self.start_task("call-b", "Continue 1", run_id="run-2", resume="agent-orig")
        self.add("turn_stopped", run_id="run-2", backend="cursor")
        self.add("process_started", run_id="run-3", backend="cursor", cwd=str(self.cwd))
        self.start_task("call-c", "Continue after edit", run_id="run-3", resume="agent-copy")
        self.add("tool_finished", run_id="run-3", tool_id="call-c", exit_code=0)
        self.add("turn_finished", run_id="run-3", backend="cursor", exit_code=0)

        with patch.dict(agent_server.STORE.sessions, {
            self.session_id: {
                "id": self.session_id,
                "backend": agent_server.BACKEND_CURSOR,
                "cursor_session_id": "parent-2",
                "cursor_subagent_aliases": {"agent-orig": "agent-copy"},
            },
        }, clear=True):
            by_name = self.states()

        self.assertEqual(by_name["Scan server"]["subagent_provider_ref"], "agent-copy")
        self.assertEqual(by_name["Continue 1"]["subagent_provider_ref"], "agent-copy")
        self.assertEqual(by_name["Continue after edit"]["subagent_provider_ref"], "agent-copy")
        self.assertEqual(by_name["Scan server"]["subagent_run_index"], 0)
        self.assertEqual(by_name["Continue 1"]["subagent_run_index"], 1)
        self.assertEqual(by_name["Continue after edit"]["subagent_run_index"], 2)
        self.assertIn("Read: orig.py", [e["text"] for e in by_name["Scan server"]["subagent_log"]])
        self.assertIn("Read: part2.py", [e["text"] for e in by_name["Continue 1"]["subagent_log"]])
        self.assertIn("Read: part3.py", [e["text"] for e in by_name["Continue after edit"]["subagent_log"]])
        self.assertEqual(by_name["Continue after edit"]["subagent_summary"], "All three parts finished.")

    def test_stream_ceiling_stopped_foreground_and_background_tasks_stay_stopped_when_resumed_in_same_run(self) -> None:
        self.sub_agent("agent-fg", "call-fg", [
            self.prompt("Foreground worker", "2:21"),
            self.step(("Read", {"path": "a.py"})),
            self.prompt("Finish foreground", "2:22"),
            self.step(text="Foreground finished."),
        ], parent="parent-1")
        self.sub_agent("agent-bg", "call-bg", [
            self.prompt("Background worker", "2:21"),
            self.step(("Read", {"path": "b.py"})),
        ], parent="parent-1")

        self.start_task("call-fg", "Foreground worker", run_id="run-1")
        self.start_task("call-bg", "Background worker", run_id="run-1")
        self.add(
            "tool_finished",
            run_id="run-1",
            tool_id="call-bg",
            exit_code=0,
            output=json.dumps({"agentId": "agent-bg", "isBackground": True, "backgroundReason": "SUBAGENT_BACKGROUND_REASON_AGENT_REQUEST"}),
        )
        # Stream ceiling ended Start 1 of run-1 and emitted CURSOR_TOOL_STOPPED_OUTPUT for both tasks.
        self.add("tool_finished", run_id="run-1", tool_id="call-fg", exit_code=1, output=agent_server.CURSOR_TOOL_STOPPED_OUTPUT)
        self.add("tool_finished", run_id="run-1", tool_id="call-bg", exit_code=1, output=agent_server.CURSOR_TOOL_STOPPED_OUTPUT)
        # Start 2 of the same run resumes agent-fg and finishes cleanly.
        self.start_task("call-fg-resume", "Finish foreground", run_id="run-1", resume="agent-fg")
        self.add("tool_finished", run_id="run-1", tool_id="call-fg-resume", exit_code=0, output="done")
        self.add("turn_finished", run_id="run-1", backend="cursor", exit_code=0)

        by_name = self.states()
        self.assertEqual(by_name["Foreground worker"]["subagent_status"], "stopped")
        self.assertEqual(by_name["Background worker"]["subagent_status"], "stopped")
        self.assertEqual(by_name["Finish foreground"]["subagent_status"], "completed")
        self.assertEqual(by_name["Foreground worker"]["subagent_run_index"], 0)
        self.assertEqual(by_name["Finish foreground"]["subagent_run_index"], 1)

    def test_aborted_turn_ended_marks_stopped_and_resumed_background_task_completes_live(self) -> None:
        tx_path = self.sub_agent("agent-bg", "call-bg-1", [
            self.prompt("Background worker", "2:21"),
            self.step(("Read", {"path": "part1.py"})),
            self.prompt("Continue background worker", "2:22"),
            self.step(("Read", {"path": "part2.py"})),
            self.step(text="Background resume finished."),
        ], parent="parent-1")
        # First run ended with status="aborted" (SIGINT); second run ended with status="success".
        tx_path.write_text(
            "\n".join([
                json.dumps(self.prompt("Background worker", "2:21")),
                json.dumps(self.step(("Read", {"path": "part1.py"}))),
                json.dumps({"type": "turn_ended", "status": "aborted", "error": "User aborted/interrupted manually."}),
                json.dumps(self.prompt("Continue background worker", "2:22")),
                json.dumps(self.step(("Read", {"path": "part2.py"}))),
                json.dumps(self.step(text="Background resume finished.")),
                json.dumps({"type": "turn_ended", "status": "success"}),
            ]) + "\n",
            encoding="utf-8",
        )

        # Turn 1 launched agent-bg in background and was interrupted; Turn 2 resumed it in background
        # and is STILL RUNNING (no turn_finished yet on run-2), yet run 2's turn_ended=success is on disk.
        self.start_task("call-bg-1", "Background worker", run_id="run-1")
        self.add(
            "tool_finished",
            run_id="run-1",
            tool_id="call-bg-1",
            exit_code=0,
            output=json.dumps({"agentId": "agent-bg", "isBackground": True, "backgroundReason": "SUBAGENT_BACKGROUND_REASON_AGENT_REQUEST"}),
        )
        self.add("turn_stopped", run_id="run-1", backend="cursor")
        self.add("process_started", run_id="run-2", backend="cursor", cwd=str(self.cwd))
        self.start_task("call-bg-2", "Continue background worker", run_id="run-2", resume="agent-bg")
        self.add(
            "tool_finished",
            run_id="run-2",
            tool_id="call-bg-2",
            exit_code=0,
            output=json.dumps({"agentId": "agent-bg", "isBackground": True, "backgroundReason": "SUBAGENT_BACKGROUND_REASON_AGENT_REQUEST"}),
        )

        # Also launch an early-aborted background task whose store was deleted by cursor-agent dispose().
        early_tx = tx_path.parent / "agent-early.jsonl"
        early_tx.write_text(
            "\n".join([
                json.dumps(self.prompt("Early worker", "2:23")),
                json.dumps({"type": "turn_ended", "status": "aborted", "error": "User aborted/interrupted manually."}),
            ]) + "\n",
            encoding="utf-8",
        )
        self.start_task("call-early", "Early worker", run_id="run-2")
        self.add(
            "tool_finished",
            run_id="run-2",
            tool_id="call-early",
            exit_code=0,
            output=json.dumps({"agentId": "agent-early", "isBackground": True, "backgroundReason": "SUBAGENT_BACKGROUND_REASON_AGENT_REQUEST"}),
        )

        with patch.dict(agent_server.STORE.sessions, {
            self.session_id: {
                "id": self.session_id,
                "backend": agent_server.BACKEND_CURSOR,
                "cursor_session_id": "parent-1",
            },
        }, clear=True):
            by_name = self.states()

        self.assertEqual(by_name["Background worker"]["subagent_status"], "stopped")
        self.assertEqual(by_name["Continue background worker"]["subagent_status"], "completed")
        self.assertEqual(by_name["Continue background worker"]["subagent_summary"], "Background resume finished.")
        self.assertEqual(by_name["Early worker"]["subagent_provider_ref"], "agent-early")
        self.assertEqual(by_name["Early worker"]["subagent_status"], "stopped")
        self.assertEqual(by_name["Early worker"]["subagent_activity"], "Subagent stopped")

    async def test_bound_chat_subagents_does_not_leak_foreign_session_summary_via_task_resume(self) -> None:
        # Chat B owns parent-b and its subagent agent-b in the same cwd.
        self.sub_agent("agent-b", "call-b", [
            self.prompt("Secret B work", "2:21"),
            self.step(("Read", {"path": "secret_b.py"})),
            self.step(text="FOREIGN_SECRET_SUMMARY_B"),
            {"type": "turn_ended", "status": "success"},
        ], parent="parent-b")
        # Chat A owns parent-a and its own subagent agent-a.
        self.sub_agent("agent-a", "call-a", [
            self.prompt("Own A work", "2:21"),
            self.step(("Read", {"path": "own_a.py"})),
            self.step(text="OWN_SUMMARY_A"),
            {"type": "turn_ended", "status": "success"},
        ], parent="parent-a")

        self.start_task("call-a", "Own worker", run_id="run-1")
        self.finish_task("call-a", {"conversationSteps": [], "isBackground": False}, run_id="run-1")
        self.start_task("call-cross", "Cross resume", run_id="run-1", resume="agent-b")
        self.finish_task("call-cross", {"conversationSteps": [], "isBackground": False}, run_id="run-1")
        # Foreign background Task(resume="agent-b") returning agentId="agent-b" in its receipt must
        # also never leak subagent_provider_ref or transcript content on bound or unbound chats.
        self.start_task("call-cross-bg", "Cross bg resume", run_id="run-1", resume="agent-b")
        self.add(
            "tool_finished",
            run_id="run-1",
            tool_id="call-cross-bg",
            exit_code=0,
            output=json.dumps({
                "agentId": "agent-b",
                "isBackground": True,
                "backgroundReason": "SUBAGENT_BACKGROUND_REASON_AGENT_REQUEST",
            }),
        )

        # Bound chat A must resolve only parent-a's subagent and never read parent-b's transcript.
        with patch.dict(agent_server.STORE.sessions, {
            self.session_id: {
                "id": self.session_id,
                "backend": agent_server.BACKEND_CURSOR,
                "cursor_session_id": "parent-a",
            },
        }, clear=True):
            snapshot = await agent_server.get_session_subagents(self.session_id, limit=64)
        by_name = {item["subagent_name"]: item for item in snapshot["subagents"]}
        self.assertEqual(by_name["Own worker"]["subagent_provider_ref"], "agent-a")
        self.assertEqual(by_name["Own worker"]["subagent_summary"], "OWN_SUMMARY_A")
        self.assertIsNone(by_name["Cross resume"]["subagent_provider_ref"])
        self.assertIsNone(by_name["Cross resume"]["subagent_summary"])
        self.assertIsNone(by_name["Cross bg resume"]["subagent_provider_ref"])
        self.assertIsNone(by_name["Cross bg resume"]["subagent_summary"])
        self.assertNotIn("FOREIGN_SECRET_SUMMARY_B", json.dumps(snapshot))
        self.assertNotIn("secret_b.py", json.dumps(snapshot))

        # Unbound registered chat A also must not leak parent-b's summary or ref via Task.resume.
        agent_server.CURSOR_SUBAGENT_FOLD_CACHE.clear()
        with patch.dict(agent_server.STORE.sessions, {
            self.session_id: {
                "id": self.session_id,
                "backend": agent_server.BACKEND_CURSOR,
                "cursor_session_id": None,
            },
        }, clear=True):
            unbound_snapshot = await agent_server.get_session_subagents(self.session_id, limit=64)
        unbound_by_name = {item["subagent_name"]: item for item in unbound_snapshot["subagents"]}
        self.assertIsNone(unbound_by_name["Cross bg resume"]["subagent_provider_ref"])
        self.assertNotIn("FOREIGN_SECRET_SUMMARY_B", json.dumps(unbound_snapshot))
        self.assertNotIn("secret_b.py", json.dumps(unbound_snapshot))


if __name__ == "__main__":
    unittest.main()
