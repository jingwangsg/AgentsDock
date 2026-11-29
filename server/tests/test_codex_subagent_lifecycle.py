import asyncio
import tempfile
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, patch

import agent_server


class FakeSubagentManager:
    def __init__(self) -> None:
        self.descendants = [
            {
                "id": "child-a",
                "parentThreadId": "parent-thread",
                "preview": "Audit A",
                "status": {"type": "active", "activeFlags": []},
            },
            {
                "id": "child-b",
                "parentThreadId": "child-a",
                "preview": "Audit B",
                "status": {"type": "idle"},
            },
        ]
        self.turn_reads: dict[str, int] = {}
        self.interrupts: list[tuple[str, str]] = []

    def is_thread_loaded(self, _thread_id: str) -> bool:
        return False

    async def list_descendant_threads(self, thread_id: str) -> list[dict[str, object]]:
        assert thread_id == "parent-thread"
        return list(self.descendants)

    async def list_turns(self, thread_id: str, **_kwargs: object) -> list[dict[str, object]]:
        reads = self.turn_reads.get(thread_id, 0)
        self.turn_reads[thread_id] = reads + 1
        if thread_id == "child-a":
            return [{
                "id": "turn-a",
                "status": "inProgress" if reads == 0 else "interrupted",
            }]
        return [{"id": "turn-b", "status": "completed"}]

    async def interrupt_turn(self, thread_id: str, turn_id: str) -> None:
        self.interrupts.append((thread_id, turn_id))


class CodexSubagentLifecycleTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self.previous_sessions = agent_server.STORE.sessions
        self.previous_index = agent_server.CODEX_SUBAGENT_SESSION_INDEX
        self.previous_states = agent_server.CODEX_SUBAGENT_STATE
        self.session = {
            "id": "chat",
            "backend": agent_server.BACKEND_CODEX,
            "codex_thread_id": "parent-thread",
            "session_id": "parent-thread",
        }
        agent_server.STORE.sessions = {"chat": self.session}
        agent_server.CODEX_SUBAGENT_SESSION_INDEX = {}
        agent_server.CODEX_SUBAGENT_STATE = {}
        self.sequence = 0

    async def asyncTearDown(self) -> None:
        agent_server.STORE.sessions = self.previous_sessions
        agent_server.CODEX_SUBAGENT_SESSION_INDEX = self.previous_index
        agent_server.CODEX_SUBAGENT_STATE = self.previous_states

    async def append(self, session_id: str, event_type: str, payload: dict[str, object]) -> dict[str, object]:
        self.sequence += 1
        return {
            "seq": self.sequence,
            "id": f"event-{self.sequence}",
            "session_id": session_id,
            "type": event_type,
            "ts": f"2026-08-02T00:00:00.{self.sequence:06d}Z",
            **payload,
        }

    async def test_current_and_legacy_collaboration_shapes_project_targeted_state(self) -> None:
        with (
            patch.object(agent_server, "append_event", AsyncMock(side_effect=self.append)),
            patch.object(agent_server.STORE, "save", AsyncMock()),
        ):
            await agent_server.project_codex_subagent_item(
                "chat",
                "parent-thread",
                {
                    "type": "collabAgentToolCall",
                    "id": "spawn-tool",
                    "tool": "spawnAgent",
                    "senderThreadId": "parent-thread",
                    "receiverThreadIds": ["child-a"],
                    "status": "completed",
                    "agentsStates": {
                        "child-a": {"status": "running", "message": "Working"},
                    },
                },
                run_id="run-1",
                completed=True,
            )
            await agent_server.project_codex_subagent_item(
                "chat",
                "parent-thread",
                {
                    "type": "collabToolCall",
                    "id": "interrupt-tool",
                    "tool": "interrupt_agent",
                    "senderThreadId": "parent-thread",
                    "receiverThreadId": "child-a",
                    "status": "completed",
                    "agentStatus": "interrupted",
                },
                run_id="run-2",
                completed=True,
            )

        state = agent_server.CODEX_SUBAGENT_STATE["child-a"]
        self.assertEqual(state["subagent_status"], "stopped")
        self.assertEqual(state["subagent_tool_id"], "interrupt-tool")
        self.assertEqual(state["subagent_provider_ref"], "child-a")
        self.assertEqual(self.session["codex_subagents"]["child-a"]["subagent_status"], "stopped")

    async def test_child_usage_and_compaction_never_project_as_parent_lifecycle(self) -> None:
        self.session["codex_token_usage_snapshot"] = {
            "thread_id": "parent-thread",
            "turn_id": "parent-turn",
            "context_tokens": 42_000,
            "context_window": 100_000,
        }
        agent_server.CODEX_SUBAGENT_SESSION_INDEX["child-a"] = "chat"
        append_event = AsyncMock()
        record_usage = AsyncMock()

        with (
            patch.object(agent_server, "append_event", append_event),
            patch.object(agent_server, "record_codex_token_usage", record_usage),
        ):
            await agent_server.project_codex_notification({
                "method": "thread/tokenUsage/updated",
                "params": {
                    "threadId": "child-a",
                    "turnId": "child-turn",
                    "tokenUsage": {
                        "last": {"totalTokens": 91_000},
                        "total": {"totalTokens": 500_000},
                        "modelContextWindow": 100_000,
                    },
                },
            })
            for method in ("item/started", "item/completed"):
                await agent_server.project_codex_notification({
                    "method": method,
                    "params": {
                        "threadId": "child-a",
                        "turnId": "child-turn",
                        "item": {
                            "id": "child-compaction",
                            "type": "contextCompaction",
                        },
                    },
                })

        append_event.assert_not_awaited()
        record_usage.assert_not_awaited()
        self.assertEqual(
            self.session["codex_token_usage_snapshot"]["thread_id"],
            "parent-thread",
        )

    async def test_root_thread_is_never_classified_as_its_own_subagent(self) -> None:
        agent_server.CODEX_SUBAGENT_SESSION_INDEX["parent-thread"] = "chat"
        agent_server.CODEX_SUBAGENT_STATE["parent-thread"] = {
            "session_id": "chat",
            "subagent_id": "parent-thread",
            "backend": agent_server.BACKEND_CODEX,
        }

        self.assertEqual(
            agent_server.codex_session_id_for_thread("parent-thread"),
            "chat",
        )
        self.assertNotIn("parent-thread", agent_server.CODEX_SUBAGENT_SESSION_INDEX)
        self.assertNotIn("parent-thread", agent_server.CODEX_SUBAGENT_STATE)

    async def test_parked_codex_root_is_not_a_child_after_backend_switch(self) -> None:
        self.session.update({
            "backend": agent_server.BACKEND_CLAUDE,
            "session_id": "claude-thread",
            "claude_session_id": "claude-thread",
        })
        agent_server.CODEX_SUBAGENT_SESSION_INDEX["parent-thread"] = "chat"
        agent_server.CODEX_SUBAGENT_STATE["parent-thread"] = {
            "session_id": "chat",
            "subagent_id": "parent-thread",
            "backend": agent_server.BACKEND_CODEX,
        }
        append_event = AsyncMock()

        with patch.object(agent_server, "append_event", append_event):
            await agent_server.project_codex_notification({
                "method": "item/started",
                "params": {
                    "threadId": "parent-thread",
                    "turnId": "codex-turn",
                    "item": {
                        "id": "compact-item",
                        "type": "contextCompaction",
                    },
                },
            })

        append_event.assert_awaited_once()
        self.assertEqual(
            append_event.await_args.args[:2],
            ("chat", "codex_compaction_started"),
        )
        self.assertNotIn("parent-thread", agent_server.CODEX_SUBAGENT_SESSION_INDEX)

    def test_subagent_ownership_snapshot_is_detached_from_live_index(self) -> None:
        agent_server.CODEX_SUBAGENT_SESSION_INDEX["child-a"] = "chat"

        snapshot = agent_server.codex_subagent_ownership_snapshot()
        agent_server.CODEX_SUBAGENT_SESSION_INDEX["child-b"] = "chat"

        self.assertEqual(snapshot, {"child-a": "chat"})
        self.assertEqual(
            agent_server.codex_subagent_ownership_snapshot(),
            {"child-a": "chat", "child-b": "chat"},
        )

    async def test_parent_stop_interrupts_every_active_descendant_and_confirms_state(self) -> None:
        manager = FakeSubagentManager()
        with (
            patch.object(agent_server, "append_event", AsyncMock(side_effect=self.append)),
            patch.object(agent_server.STORE, "save", AsyncMock()),
        ):
            result = await agent_server.stop_codex_descendant_subagents(
                "chat",
                "parent-thread",
                manager=manager,  # type: ignore[arg-type]
            )

        self.assertEqual(manager.interrupts, [("child-a", "turn-a")])
        self.assertEqual(result["requested"], ["child-a"])
        self.assertEqual(result["interrupted"], ["child-a"])
        self.assertEqual(result["pending"], [])
        self.assertEqual(agent_server.CODEX_SUBAGENT_STATE["child-a"]["subagent_status"], "stopped")

    async def test_explicit_stop_leaves_a_native_child_running_when_parent_is_idle(self) -> None:
        manager = FakeSubagentManager()
        with (
            patch.object(agent_server, "ACTIVE", {}),
            patch.object(agent_server, "BUSY_SESSIONS", set()),
            patch.object(agent_server, "CODEX_APP_SERVER_MANAGER", manager),
            patch.object(agent_server, "cancel_codex_interactions", AsyncMock()),
            patch.object(agent_server, "append_event", AsyncMock(side_effect=self.append)),
            patch.object(agent_server.STORE, "save", AsyncMock()),
            patch.object(agent_server, "schedule_next_queued_turn"),
        ):
            await agent_server.run_explicit_stop_operation("chat", asyncio.Event())
            result = await agent_server.run_explicit_stop_operation("chat", asyncio.Event())

        self.assertFalse(result["subagents"]["requested"])
        self.assertEqual(manager.interrupts, [])

    async def test_delete_after_stop_retires_only_the_chats_children_and_releases_update_blockers(self) -> None:
        manager = FakeSubagentManager()
        manager.ready, manager.generation = True, 1
        manager.descendants.extend([
            {"id": "other-root", "parentThreadId": "parent-thread"},
            {"id": "other-child", "parentThreadId": "other-root"},
        ])
        loaded = {"parent-thread", "child-a", "child-b", "other-root", "other-child"}
        # A child spawned inside the app-server can be loaded there even though
        # this transport only recorded the parent subscription.
        manager.is_thread_loaded = lambda thread_id: thread_id != "child-a" and thread_id in loaded
        async def unsubscribe(thread_id: str) -> None:
            loaded.discard(thread_id)
            for thread in manager.descendants:
                if thread["id"] == thread_id:
                    thread["status"] = {"type": "notLoaded"}

        manager.unsubscribe_thread = AsyncMock(side_effect=unsubscribe)
        other = {"id": "other", "backend": "codex", "codex_thread_id": "other-root"}
        agent_server.STORE.sessions["other"] = other
        agent_server.CODEX_SUBAGENT_STATE.update({
            child: {"session_id": owner, "subagent_id": child, "subagent_status": "running", "backend": "codex"}
            for child, owner in (("child-a", "chat"), ("other-child", "other"))
        })
        agent_server.CODEX_SUBAGENT_SESSION_INDEX.update({"child-a": "chat", "other-child": "other"})
        with tempfile.TemporaryDirectory() as temp, patch.multiple(
            agent_server, STATE_DIR=Path(temp), SESSIONS_FILE=Path(temp) / "sessions.json",
            CODEX_APP_SERVER_MANAGER=manager, CODEX_THREAD_SESSION_INDEX={"parent-thread": "chat", "other-root": "other"},
            CODEX_SUBAGENT_LIVE_GENERATIONS={"child-a": 1, "other-child": 1},
            CODEX_SUBAGENT_LIVE_MANAGERS={"child-a": manager, "other-child": manager},
            DELETED_SESSION_TOMBSTONES=set(), SCHEDULED_JOB_STOP_HOLDS=set(),
            ensure_dirs=lambda: None, kill_terminal_session=lambda *_: None,
        ), patch.object(agent_server.JOBS, "delete_for_session", AsyncMock(return_value=0)):
            await agent_server.run_explicit_stop_operation("chat", asyncio.Event())
            self.assertEqual(manager.interrupts, [])
            self.assertIn("Codex subagent child-a", agent_server.active_codex_work_labels())
            result = await agent_server.delete_session("chat")
            self.assertTrue(result["deleted"])
            self.assertEqual(manager.interrupts, [("child-a", "turn-a")])
            self.assertEqual(loaded, {"other-root", "other-child"})
            self.assertNotIn("Codex subagent child-a", agent_server.active_codex_work_labels())
            self.assertIn("Codex subagent other-child", agent_server.active_codex_work_labels())
            for index in (agent_server.CODEX_SUBAGENT_SESSION_INDEX, agent_server.CODEX_SUBAGENT_STATE,
                          agent_server.CODEX_SUBAGENT_LIVE_GENERATIONS, agent_server.CODEX_SUBAGENT_LIVE_MANAGERS):
                self.assertEqual(set(index), {"other-child"})

    async def test_delete_does_not_interrupt_a_child_adopted_during_its_turn_read(self) -> None:
        manager = FakeSubagentManager()
        manager.is_thread_loaded = lambda _: True
        manager.unsubscribe_thread = AsyncMock()

        async def adopt_before_interrupt(thread_id, **_kwargs):
            self.assertEqual(thread_id, "child-a")
            agent_server.STORE.sessions["new"] = {"id": "new", "backend": "codex", "codex_thread_id": thread_id}
            return [{"id": "t", "status": "inProgress"}]

        manager.list_turns = adopt_before_interrupt
        result = await agent_server.stop_codex_descendant_subagents("chat", "parent-thread", manager=manager, unload=True)
        self.assertEqual(result["requested"], [])
        self.assertEqual(manager.interrupts, [])
        manager.unsubscribe_thread.assert_not_awaited()

    async def test_child_notification_during_failed_delete_preserves_ownership_and_retry(self) -> None:
        self.session.update(codex_thread_id=None, session_id=None)
        manager = FakeSubagentManager()
        manager.ready, manager.generation = True, 3
        loaded = {"child-a", "unrelated"}
        running = True

        async def loaded_page(method: str, params: dict) -> dict:
            self.assertEqual(method, "thread/loaded/list")
            return ({"data": ["unrelated"], "nextCursor": "next"} if not params.get("cursor") else
                    {"data": sorted(loaded - {"unrelated"}), "nextCursor": None})

        async def turns(thread_id: str, **_kwargs) -> list[dict]:
            self.assertEqual(thread_id, "child-a")
            return [{"id": "t", "status": "inProgress" if running else "interrupted"}]

        async def interrupt(thread_id: str, turn_id: str) -> None:
            nonlocal running
            self.assertEqual((thread_id, turn_id), ("child-a", "t"))
            running = False

        async def refuse_interrupt(thread_id: str, _turn_id: str) -> None:
            self.assertIn("chat", agent_server.DELETING_SESSIONS)
            await agent_server.project_codex_notification({
                "method": "thread/status/changed", "params": {"threadId": thread_id, "status": {"type": "active"}},
            })
            raise RuntimeError("busy")

        manager.request = loaded_page
        manager.list_turns = turns
        manager.unsubscribe_thread = AsyncMock(side_effect=loaded.discard)
        with tempfile.TemporaryDirectory() as temp, patch.multiple(
            agent_server, STATE_DIR=Path(temp), SESSIONS_FILE=Path(temp) / "sessions.json", CODEX_APP_SERVER_MANAGER=manager,
            CODEX_SUBAGENT_LIVE_GENERATIONS={}, CODEX_SUBAGENT_LIVE_MANAGERS={},
            DELETED_SESSION_TOMBSTONES=set(), ensure_dirs=lambda: None, kill_terminal_session=lambda *_: None,
        ), patch.object(agent_server.JOBS, "delete_for_session", AsyncMock(return_value=0)):
            await self._seed_running_child()
            state = agent_server.CODEX_SUBAGENT_STATE["child-a"]
            with patch.object(manager, "interrupt_turn", new=refuse_interrupt):
                with self.assertRaises(agent_server.HTTPException) as rejected:
                    await agent_server.delete_session("chat")
            self.assertEqual(rejected.exception.status_code, 409)
            self.assertIn("chat", agent_server.STORE.sessions)
            self.assertEqual(agent_server.CODEX_SUBAGENT_SESSION_INDEX.get("child-a"), "chat")
            self.assertIs(agent_server.CODEX_SUBAGENT_STATE["child-a"], state)
            self.assertEqual(agent_server.CODEX_SUBAGENT_LIVE_GENERATIONS["child-a"], 3)
            self.assertIs(agent_server.CODEX_SUBAGENT_LIVE_MANAGERS["child-a"], manager)
            self.assertTrue(agent_server.codex_session_has_live_subagents("chat"))
            self.assertIn("Codex subagent child-a", agent_server.active_codex_work_labels())
            self.assertEqual(agent_server.codex_session_id_for_thread("child-a"), "chat")
            manager.unsubscribe_thread.assert_not_awaited()

            manager.interrupt_turn = interrupt
            self.assertTrue((await agent_server.delete_session("chat"))["deleted"])
        self.assertFalse(running)
        self.assertEqual(loaded, {"unrelated"})
        self.assertNotIn("child-a", agent_server.CODEX_SUBAGENT_STATE)

    async def test_bad_loaded_thread_pages_leave_delete_retryable(self) -> None:
        manager = FakeSubagentManager()
        manager.ready = True
        self.session.update(codex_thread_id=None, session_id=None)
        await self._seed_running_child()
        with tempfile.TemporaryDirectory() as temp, patch.multiple(
            agent_server, STATE_DIR=Path(temp), SESSIONS_FILE=Path(temp) / "sessions.json", CODEX_APP_SERVER_MANAGER=manager,
            DELETED_SESSION_TOMBSTONES=set(), ensure_dirs=lambda: None, kill_terminal_session=lambda *_: None,
        ):
            repeated = {"data": [], "nextCursor": "same"}
            for pages in ([None], [{}], [{"data": "not a list"}], [{"data": [{}]}],
                          [{"data": [""]}], [{"data": [], "nextCursor": 7}], [repeated, repeated]):
                with self.subTest(pages=pages):
                    manager.request = AsyncMock(side_effect=pages)
                    with self.assertRaises(agent_server.HTTPException) as rejected:
                        await agent_server.delete_session("chat")
                    self.assertEqual(rejected.exception.status_code, 409)
                    self.assertIn("chat", agent_server.STORE.sessions)
                    self.assertEqual(manager.request.await_count, len(pages))
                    self.assertEqual(manager.request.await_args_list[0].args, ("thread/loaded/list", {"limit": 100}))

    async def test_discarded_child_state_does_not_change_live_ownership(self) -> None:
        manager = FakeSubagentManager()
        manager.ready, manager.generation = True, 6
        with patch.multiple(agent_server, CODEX_APP_SERVER_MANAGER=manager, CODEX_SUBAGENT_LIVE_GENERATIONS={},
                            CODEX_SUBAGENT_LIVE_MANAGERS={}):
            await self._seed_running_child()
            with patch.object(agent_server, "append_event", AsyncMock(return_value={"discarded": True})):
                for child, status in (("new-child", "running"), ("child-a", "completed")):
                    self.assertIsNone(await agent_server.emit_codex_subagent_state("chat", child, status))
            self.assertEqual(agent_server.CODEX_SUBAGENT_LIVE_GENERATIONS, {"child-a": 6})
            self.assertEqual(agent_server.CODEX_SUBAGENT_LIVE_MANAGERS, {"child-a": manager})
            self.assertEqual(set(agent_server.CODEX_SUBAGENT_SESSION_INDEX), {"child-a"})
            self.assertEqual(agent_server.CODEX_SUBAGENT_STATE["child-a"]["subagent_status"], "running")

    async def test_idle_after_interrupted_turn_preserves_the_child_outcome(self) -> None:
        await self._seed_running_child()
        manager = FakeSubagentManager()
        manager.descendants = [{"id": "child-a", "status": {"type": "idle"}}]
        with (
            patch.object(agent_server, "append_event", AsyncMock(side_effect=self.append)),
            patch.object(agent_server.STORE, "save", AsyncMock()),
        ):
            await agent_server.project_codex_notification({
                "method": "turn/completed", "params": {"threadId": "child-a", "turn": {"status": "interrupted"}},
            })
            await agent_server.project_codex_notification({
                "method": "thread/status/changed", "params": {"threadId": "child-a", "status": {"type": "idle"}},
            })
            await agent_server.reconcile_codex_subagents("chat", manager)

        self.assertEqual(agent_server.build_subagent_snapshot("chat")["subagents"][0]["subagent_status"], "stopped")

    async def test_idle_snapshot_and_activity_are_not_child_turn_outcomes(self) -> None:
        await self._seed_running_child()
        manager = FakeSubagentManager()
        manager.descendants = [{"id": "child-a", "status": {"type": "idle"}}]
        with (
            patch.object(agent_server, "append_event", AsyncMock(side_effect=self.append)),
            patch.object(agent_server.STORE, "save", AsyncMock()),
        ):
            await agent_server.reconcile_codex_subagents("chat", manager)
            self.assertEqual(agent_server.CODEX_SUBAGENT_STATE["child-a"]["subagent_status"], "running")
            for status in ("completed", "failed", "stopped"):
                await agent_server.emit_codex_subagent_state("chat", "child-a", status)
                await agent_server.project_codex_subagent_item(
                    "chat", "parent-thread", {"type": "subAgentActivity", "agentThreadId": "child-a", "kind": "interacted"},
                    run_id=None, completed=True,
                )
                self.assertEqual(agent_server.CODEX_SUBAGENT_STATE["child-a"]["subagent_status"], status)

    async def test_targeted_stop_does_not_touch_sibling(self) -> None:
        manager = FakeSubagentManager()
        with (
            patch.object(agent_server, "append_event", AsyncMock(side_effect=self.append)),
            patch.object(agent_server.STORE, "save", AsyncMock()),
        ):
            result = await agent_server.stop_codex_descendant_subagents(
                "chat",
                "parent-thread",
                manager=manager,  # type: ignore[arg-type]
                target_thread_ids={"child-a"},
            )

        self.assertEqual(manager.interrupts, [("child-a", "turn-a")])
        self.assertNotIn("child-b", manager.turn_reads)
        self.assertEqual(result["interrupted"], ["child-a"])

    async def test_reconciliation_retires_not_loaded_running_child(self) -> None:
        await self._seed_running_child()
        manager = FakeSubagentManager()
        manager.descendants = [{
            "id": "child-a",
            "parentThreadId": "parent-thread",
            "preview": "Audit A",
            "status": {"type": "notLoaded"},
        }]

        async def completed_turns(_thread_id: str, **_kwargs: object) -> list[dict[str, object]]:
            return [{"id": "turn-a", "status": "completed"}]

        manager.list_turns = completed_turns  # type: ignore[method-assign]
        with (
            patch.object(agent_server, "append_event", AsyncMock(side_effect=self.append)),
            patch.object(agent_server.STORE, "save", AsyncMock()),
        ):
            result = await agent_server.reconcile_codex_subagents(
                "chat",
                manager,  # type: ignore[arg-type]
            )

        self.assertEqual(result["reconciled"], 1)
        self.assertEqual(agent_server.CODEX_SUBAGENT_STATE["child-a"]["subagent_status"], "completed")

    async def test_emit_preserves_authoritative_identity_over_generated_preview(self) -> None:
        with (
            patch.object(agent_server, "append_event", AsyncMock(side_effect=self.append)),
            patch.object(agent_server.STORE, "save", AsyncMock()),
        ):
            await agent_server.emit_codex_subagent_state(
                "chat",
                "child-a",
                "running",
                parent_thread_id="parent-thread",
                name="Audit readonly files",
                nickname="Leibniz the 2nd",
                agent_path="/root/readonly_round2",
                activity="Working",
            )
            await agent_server.emit_codex_subagent_state(
                "chat",
                "child-a",
                "completed",
                name="[AgentsDock context] generated wrapper",
                activity="Subagent completed",
            )

        state = agent_server.CODEX_SUBAGENT_STATE["child-a"]
        self.assertEqual(state["subagent_name"], "Leibniz the 2nd")
        self.assertEqual(state["subagent_nickname"], "Leibniz the 2nd")
        self.assertEqual(state["subagent_path"], "/root/readonly_round2")
        self.assertEqual(state["subagent_status"], "completed")
        self.assertEqual(
            self.session["codex_subagents"]["child-a"]["subagent_name"],
            "Leibniz the 2nd",
        )

    async def test_reconciliation_reads_thread_and_spawn_source_identity(self) -> None:
        manager = FakeSubagentManager()
        manager.descendants = [
            {
                "id": "child-a",
                "parentThreadId": "parent-thread",
                "preview": "[AgentsDock context] generated wrapper",
                "agentNickname": "Leibniz the 2nd",
                "agentPath": "/root/readonly_round2",
                "status": {"type": "active", "activeFlags": []},
            },
            {
                "id": "child-b",
                "preview": "Full path",
                "source": {
                    "subagent": {
                        "thread_spawn": {
                            "parent_thread_id": "child-a",
                            "agent_nickname": "Carson the 2nd",
                            "agent_path": "/root/readonly_round2/source_trace",
                        },
                    },
                },
                "status": {"type": "idle"},
            },
        ]

        with (
            patch.object(agent_server, "append_event", AsyncMock(side_effect=self.append)),
            patch.object(agent_server.STORE, "save", AsyncMock()),
        ):
            result = await agent_server.reconcile_codex_subagents(
                "chat",
                manager,  # type: ignore[arg-type]
            )

        self.assertEqual(result["reconciled"], 2)
        child_a = agent_server.CODEX_SUBAGENT_STATE["child-a"]
        self.assertEqual(child_a["subagent_name"], "Leibniz the 2nd")
        self.assertEqual(child_a["subagent_nickname"], "Leibniz the 2nd")
        self.assertEqual(child_a["subagent_path"], "/root/readonly_round2")
        child_b = agent_server.CODEX_SUBAGENT_STATE["child-b"]
        self.assertEqual(child_b["subagent_name"], "Carson the 2nd")
        self.assertEqual(child_b["subagent_nickname"], "Carson the 2nd")
        self.assertEqual(child_b["subagent_path"], "/root/readonly_round2/source_trace")
        self.assertEqual(child_b["subagent_parent_thread_id"], "child-a")

    async def _seed_running_child(self) -> None:
        with (
            patch.object(agent_server, "append_event", AsyncMock(side_effect=self.append)),
            patch.object(agent_server.STORE, "save", AsyncMock()),
        ):
            await agent_server.emit_codex_subagent_state(
                "chat",
                "child-a",
                "running",
                parent_thread_id="parent-thread",
                activity="Working",
            )


if __name__ == "__main__":
    unittest.main()
