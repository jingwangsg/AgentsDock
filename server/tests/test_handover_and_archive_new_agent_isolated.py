import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, patch

from fastapi import HTTPException
from starlette.requests import Request

import agent_server


def _provider_request(token: str, path: str = "/api/agent/cross-chat/inbox/read") -> Request:
    scope = {
        "type": "http",
        "method": "POST",
        "path": path,
        "headers": [(b"x-agentsdock-provider-capability", token.encode("utf-8"))],
        "query_string": b"",
        "client": ("127.0.0.1", 12345),
        "server": ("127.0.0.1", 7850),
    }
    return Request(scope)


class NewAgentHandoverAndArchiveTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self.enterContext(patch.object(agent_server, "SERVER_SHUTTING_DOWN", False))
        self.enterContext(patch.dict(agent_server.PENDING_HANDOVER_ARCHIVES, clear=True))
        self.temporary = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary.name)
        self.original_state_dir = agent_server.STATE_DIR
        self.original_agent_token = agent_server.AGENT_TOKEN
        self.original_cross_chat = agent_server.CROSS_CHAT
        self.original_authority_root = agent_server.CROSS_CHAT_AUTHORITY_ROOT
        self.original_sessions = dict(agent_server.STORE.sessions)
        self.original_store_save = agent_server.STORE.save
        self.original_active = dict(agent_server.ACTIVE)
        self.original_busy = set(agent_server.BUSY_SESSIONS)
        self.original_current_turns = dict(agent_server.CURRENT_TURNS)
        self.original_steering = set(agent_server.STEERING_SESSIONS)
        self.original_queued_turns = dict(agent_server.QUEUED_TURNS)
        self.original_run_now_turns = dict(agent_server.RUN_NOW_TURNS)
        self.original_session_locks = agent_server.SESSION_LIFECYCLE_LOCKS
        self.original_mailbox_pending = set(agent_server.CHAT_MAILBOX_PENDING)

        agent_server.STATE_DIR = self.root
        agent_server.AGENT_TOKEN = "test-admin-token"
        agent_server.CROSS_CHAT = agent_server.CrossChatStore(self.root / "cross-chat.sqlite3")
        await agent_server.CROSS_CHAT.initialize()
        agent_server.CROSS_CHAT_AUTHORITY_ROOT = self.root / "authority"
        agent_server.STORE.save = AsyncMock()
        agent_server.ACTIVE.clear()
        agent_server.BUSY_SESSIONS.clear()
        agent_server.CURRENT_TURNS.clear()
        agent_server.STEERING_SESSIONS.clear()
        agent_server.QUEUED_TURNS.clear()
        agent_server.RUN_NOW_TURNS.clear()
        agent_server.CHAT_MAILBOX_PENDING.clear()
        agent_server.SESSION_LIFECYCLE_LOCKS = {}
        agent_server.STORE.sessions = {
            "sess_main000000000000": {
                "id": "sess_main000000000000",
                "title": "Main Chat",
                "backend": "codex",
                "archived": False,
                "provider_cross_chat_routes": [],
            },
            "sess_worker0000000000": {
                "id": "sess_worker0000000000",
                "title": "Research Worker",
                "backend": "claude",
                "archived": False,
                "provider_cross_chat_routes": [],
            },
            "sess_plain00000000000": {
                "id": "sess_plain00000000000",
                "title": "Plain Worker",
                "backend": "claude",
                "archived": False,
                "provider_cross_chat_routes": [],
            },
        }

    async def asyncTearDown(self) -> None:
        agent_server.CROSS_CHAT_CAPABILITIES.clear()
        agent_server.STATE_DIR = self.original_state_dir
        agent_server.AGENT_TOKEN = self.original_agent_token
        agent_server.CROSS_CHAT = self.original_cross_chat
        agent_server.CROSS_CHAT_AUTHORITY_ROOT = self.original_authority_root
        agent_server.STORE.sessions = self.original_sessions
        agent_server.STORE.save = self.original_store_save
        agent_server.ACTIVE.clear()
        agent_server.ACTIVE.update(self.original_active)
        agent_server.BUSY_SESSIONS.clear()
        agent_server.BUSY_SESSIONS.update(self.original_busy)
        agent_server.CURRENT_TURNS.clear()
        agent_server.CURRENT_TURNS.update(self.original_current_turns)
        agent_server.STEERING_SESSIONS.clear()
        agent_server.STEERING_SESSIONS.update(self.original_steering)
        agent_server.QUEUED_TURNS.clear()
        agent_server.QUEUED_TURNS.update(self.original_queued_turns)
        agent_server.RUN_NOW_TURNS.clear()
        agent_server.RUN_NOW_TURNS.update(self.original_run_now_turns)
        agent_server.CHAT_MAILBOX_PENDING.clear()
        agent_server.CHAT_MAILBOX_PENDING.update(self.original_mailbox_pending)
        agent_server.SESSION_LIFECYCLE_LOCKS = self.original_session_locks
        self.temporary.cleanup()

    async def _issue(
        self,
        session_id: str,
        run_id: str,
        *,
        user_turn: bool,
        handover_archive_allowed: bool,
    ) -> str:
        agent_server.CURRENT_TURNS[session_id] = {"run_id": run_id}
        routes = list(agent_server.provider_cross_chat_routes(agent_server.STORE.sessions[session_id]))
        authority = await agent_server.issue_cross_chat_capability(
            session_id,
            run_id,
            [],
            source_user_instruction="Delegate task",
            source_is_user_turn=user_turn,
            source_handover_archive_allowed=handover_archive_allowed,
            actions={"agent_cross_chat_routes", "chat_title", "publish"},
            provider_route_snapshot=routes,
            async_route_v1=True,
            chat_routes_live=True,
        )
        return str(json.loads(authority.read_text())["provider_capability"])

    async def _running_handover(self):
        owner, target = "sess_main000000000000", "sess_worker0000000000"
        await agent_server.persist_provider_cross_chat_pair_grants(
            owner, [target], admission_id="grant_admission_" + "e" * 32,
            event_type="turn_started", handover_archive_targets={target: "new_agent"},
        )
        for sid in (owner, target):
            agent_server.STORE.sessions[sid].pop(agent_server.PENDING_PROVIDER_CROSS_CHAT_GRANT_KEY, None)
        route, = agent_server.provider_cross_chat_routes(agent_server.STORE.sessions[owner])
        token = await self._issue(owner, "run_owner", user_turn=False, handover_archive_allowed=True)
        agent_server.BUSY_SESSIONS.add(target)
        agent_server.CURRENT_TURNS[target] = {"run_id": "run_worker"}
        agent_server.ACTIVE[target] = {"run_id": "run_worker"}
        request = _provider_request(token, path="/api/agent/cross-chat/chat-action")
        action = agent_server.ProviderChatActionRequest(action="archive", route_id=route["route_id"])
        return owner, target, route, request, action

    async def _finish_worker(self, target, run_id="run_worker", **fields):
        return await agent_server.finalize_owned_turn_finished(
            target, run_id, stopped=bool(fields.get("stopped")),
            payload={"run_id": run_id, "backend": "claude", "exit_code": 0, "result_text": "Done", **fields},
        )

    async def test_archive_waits_for_the_requested_turn_and_emits_one_receipt(self):
        owner, target, route, request, action = await self._running_handover()
        with patch.object(agent_server, "append_durable_event", AsyncMock()) as receipt:
            for _ in range(2):
                response = await agent_server.apply_provider_chat_action(action, request)
                self.assertTrue(response["ok"])
                self.assertTrue(response["deferred"])
                self.assertFalse(response["chat"]["archived"])
                self.assertEqual(response["route_id"], route["route_id"])
            receipt.assert_not_awaited()
            self.assertFalse(agent_server.STORE.sessions[target]["archived"])
            self.assertIn(target, agent_server.BUSY_SESSIONS)
            self.assertNotIn(target, agent_server.STOP_REQUESTS)
            self.assertTrue(await self._finish_worker(target))
            self.assertFalse(await self._finish_worker(target))
            self.assertTrue(agent_server.STORE.sessions[target]["archived"])
            receipt.assert_awaited_once()
            self.assertEqual(receipt.await_args.args[:2], (owner, "agent_handoff_chat_archived"))
            self.assertEqual(receipt.await_args.args[2]["route_id"], route["route_id"])

    async def test_handover_grant_alone_never_archives_the_target(self):
        _, target, *_ = await self._running_handover()
        await self._finish_worker(target)
        self.assertFalse(agent_server.STORE.sessions[target]["archived"])

    async def test_deferred_archive_requires_success_without_stop_error_or_new_work(self):
        for fields in ({"stopped": True}, {"exit_code": 1}, {"is_error": True}, {"delivery_unknown": True}):
            with self.subTest(fields=fields):
                _, target, _, request, action = await self._running_handover()
                await agent_server.apply_provider_chat_action(action, request)
                await self._finish_worker(target, **fields)
                self.assertFalse(agent_server.STORE.sessions[target]["archived"])
                self.assertNotIn(target, agent_server.PENDING_HANDOVER_ARCHIVES)

    async def test_server_shutdown_does_not_apply_a_deferred_archive(self):
        _, target, _, request, action = await self._running_handover()
        await agent_server.apply_provider_chat_action(action, request)
        with patch.object(agent_server, "SERVER_SHUTTING_DOWN", True):
            await self._finish_worker(target)
        self.assertFalse(agent_server.STORE.sessions[target]["archived"])
        self.assertNotIn(target, agent_server.PENDING_HANDOVER_ARCHIVES)

    async def test_deferred_archive_does_not_follow_a_replacement_turn(self):
        _, target, _, request, action = await self._running_handover()
        await agent_server.apply_provider_chat_action(action, request)
        agent_server.CURRENT_TURNS[target]["run_id"] = "run_new"
        agent_server.ACTIVE[target]["run_id"] = "run_new"
        await agent_server.append_event(target, "turn_started", {"run_id": "run_new", "prompt": "More work"})
        self.assertFalse(await self._finish_worker(target))
        self.assertTrue(await self._finish_worker(target, "run_new"))
        self.assertFalse(agent_server.STORE.sessions[target]["archived"])

    async def test_revoking_then_granting_again_does_not_restore_the_pending_archive(self):
        owner, target, _, request, action = await self._running_handover()
        await agent_server.apply_provider_chat_action(action, request)
        await agent_server.update_session(target, agent_server.UpdateSessionRequest(handover_and_archive=False))
        await agent_server.persist_provider_cross_chat_pair_grants(
            owner, [target], admission_id="grant_admission_" + "d" * 32,
            event_type="turn_started", handover_archive_targets={target: "new_agent"},
        )
        for sid in (owner, target):
            agent_server.STORE.sessions[sid].pop(agent_server.PENDING_PROVIDER_CROSS_CHAT_GRANT_KEY, None)
        await self._finish_worker(target)
        self.assertFalse(agent_server.STORE.sessions[target]["archived"])

    async def test_queue_blocks_both_archive_request_and_completion(self):
        _, target, _, request, action = await self._running_handover()
        agent_server.QUEUED_TURNS[target] = [{"queued_id": "q1"}]
        with self.assertRaises(HTTPException) as blocked:
            await agent_server.apply_provider_chat_action(action, request)
        self.assertEqual(blocked.exception.status_code, 409)
        self.assertNotIn(target, agent_server.PENDING_HANDOVER_ARCHIVES)
        agent_server.QUEUED_TURNS.pop(target)
        await agent_server.apply_provider_chat_action(action, request)
        agent_server.QUEUED_TURNS[target] = [{"queued_id": "q2"}]
        with patch.object(agent_server, "schedule_next_queued_turn") as drain:
            await self._finish_worker(target)
            drain.assert_called_once_with(target)
        self.assertFalse(agent_server.STORE.sessions[target]["archived"])

    async def test_unread_reply_blocks_both_archive_request_and_completion(self):
        owner, target, route, request, action = await self._running_handover()
        await agent_server.apply_provider_chat_action(action, request)
        await agent_server.CROSS_CHAT.create_instruction(
            envelope_id="env_last_report", source_session_id=target, source_run_id="run_worker",
            target_session_id=owner, body="Additional findings", source_user_instruction="",
            idempotency_key="idem_last_report", authorization_kind="configured_route",
            authorization_route_id=route["paired_route_id"], authorization_pair_id=route["pair_id"],
            initial_status="stored",
        )
        with self.assertRaises(HTTPException) as blocked:
            await agent_server.apply_provider_chat_action(action, request)
        self.assertEqual(blocked.exception.status_code, 409)
        await self._finish_worker(target)
        self.assertFalse(agent_server.STORE.sessions[target]["archived"])

    async def test_chat_reference_mode_validation_and_route_block_stripping(self) -> None:
        with self.assertRaises(ValueError):
            agent_server.ChatReference(
                session_id="sess_worker0000000000",
                display_title_snapshot="New agent",
                source_text_start=0,
                source_text_end=10,
                action="route",
                grant_intent=True,
                handover_archive_mode="new_agent",
            )

        ref = agent_server.ChatReference(
            session_id="sess_worker0000000000",
            display_title_snapshot="New agent",
            source_text_start=0,
            source_text_end=10,
            action="route",
            grant_intent=True,
            handover_archive=True,
            handover_archive_mode="new_agent",
        )
        await agent_server.persist_provider_cross_chat_pair_grants(
            "sess_main000000000000",
            ["sess_worker0000000000"],
            admission_id="grant_admission_" + "a" * 32,
            event_type="turn_started",
            handover_archive_targets=agent_server.local_route_hint_handover_archive_modes([ref]),
        )
        for sid in ("sess_main000000000000", "sess_worker0000000000"):
            agent_server.STORE.sessions[sid].pop(agent_server.PENDING_PROVIDER_CROSS_CHAT_GRANT_KEY, None)

        prompt = "@New agent investigate the bug and report back."
        block = agent_server.chat_reference_routes_block("sess_main000000000000", prompt, [ref])
        self.assertIn("handover_and_archive=true", block)
        self.assertEqual(agent_server.strip_chat_reference_routes_block(prompt + block), prompt)

    async def test_new_agent_handover_notice_uses_shared_template_and_supports_cancel_revocation(self) -> None:
        custom_template = (
            "Absorb {{chat}} ({{session_id}}), mirror oversized outputs to "
            "artifacts/handover/{{session_id}}/, verify artifacts, then archive."
        )
        await agent_server.put_handover_template(
            agent_server.HandoverTemplateRequest(template=custom_template)
        )

        # Pair main -> worker WITH handover_and_archive_mode="new_agent", and main -> plain WITHOUT it
        await agent_server.persist_provider_cross_chat_pair_grants(
            "sess_main000000000000",
            ["sess_worker0000000000"],
            admission_id="grant_admission_" + "b" * 32,
            event_type="turn_started",
            handover_archive_targets={"sess_worker0000000000": "new_agent"},
        )
        for sid in ("sess_main000000000000", "sess_worker0000000000"):
            agent_server.STORE.sessions[sid].pop(agent_server.PENDING_PROVIDER_CROSS_CHAT_GRANT_KEY, None)
        await agent_server.persist_provider_cross_chat_pair_grants(
            "sess_main000000000000",
            ["sess_plain00000000000"],
            admission_id="grant_admission_" + "c" * 32,
            event_type="turn_started",
        )
        for sid in ("sess_main000000000000", "sess_plain00000000000"):
            agent_server.STORE.sessions[sid].pop(agent_server.PENDING_PROVIDER_CROSS_CHAT_GRANT_KEY, None)

        main_routes = agent_server.provider_cross_chat_routes(agent_server.STORE.sessions["sess_main000000000000"])
        worker_routes = agent_server.provider_cross_chat_routes(agent_server.STORE.sessions["sess_worker0000000000"])
        forward = next(r for r in main_routes if r["target_session_id"] == "sess_worker0000000000")
        reverse = next(r for r in worker_routes if r["target_session_id"] == "sess_main000000000000")
        self.assertTrue(forward.get("handover_and_archive"))
        self.assertEqual(forward.get("handover_and_archive_mode"), "new_agent")
        self.assertNotIn("handover_and_archive", reverse)

        # public_session projects handover_and_archive=True on worker, False on plain and main
        self.assertTrue(agent_server.public_session(agent_server.STORE.sessions["sess_worker0000000000"], summary=True)["handover_and_archive"])
        self.assertFalse(agent_server.public_session(agent_server.STORE.sessions["sess_plain00000000000"], summary=True)["handover_and_archive"])
        self.assertFalse(agent_server.public_session(agent_server.STORE.sessions["sess_main000000000000"], summary=True)["handover_and_archive"])

        # Worker sends a report to main chat's mailbox
        await agent_server.CROSS_CHAT.create_instruction(
            envelope_id="env_worker_report_1",
            source_session_id="sess_worker0000000000",
            source_run_id="run_worker_1",
            target_session_id="sess_main000000000000",
            body="Task complete. Attached Canvas and summary Markdown.",
            source_user_instruction="",
            idempotency_key="idem_worker_1",
            authorization_kind="configured_route",
            authorization_route_id=reverse["route_id"],
            authorization_pair_id=forward["pair_id"],
            initial_status="stored",
        )

        # Main reads inbox on a mail wake -> receives handover_and_archive_notice reusing shared template
        wake_token = await self._issue(
            "sess_main000000000000",
            "run_main_wake_1",
            user_turn=False,
            handover_archive_allowed=True,
        )
        with patch.object(agent_server, "publish_chat_mailbox_read", AsyncMock()):
            read_resp = await agent_server.read_provider_chat_mailbox(
                agent_server.ChatMailboxReadRequest(
                    source_session_id="sess_worker0000000000",
                    request_id="req_main_read_1",
                ),
                _provider_request(wake_token),
            )
        self.assertEqual(len(read_resp["reply_routes"]), 1)
        self.assertTrue(read_resp["reply_routes"][0].get("handover_and_archive"))
        self.assertEqual(read_resp["reply_routes"][0].get("handover_and_archive_mode"), "new_agent")
        notice = read_resp.get("handover_and_archive_notice", "")
        self.assertIn(forward["route_id"], notice)
        self.assertIn("First evaluate whether this agent has actually completed", notice)
        self.assertIn("do NOT archive", notice)
        self.assertIn("artifacts/handover/sess_worker0000000000/", notice)
        self.assertIn("@Research Worker", notice)

        # User cancels handover & archive via PATCH /api/sessions/{id} { handover_and_archive: False }
        with patch.object(agent_server, "broadcast_session_summary", AsyncMock()) as broadcast:
            patched = await agent_server.update_session(
                "sess_worker0000000000",
                agent_server.UpdateSessionRequest(handover_and_archive=False),
            )
        self.assertFalse(patched["session"]["handover_and_archive"])
        broadcast.assert_awaited()

        # Even the ALREADY-RUNNING wake turn can no longer archive the worker!
        with self.assertRaises(HTTPException) as exc_revoked:
            await agent_server.apply_provider_chat_action(
                agent_server.ProviderChatActionRequest(action="archive", route_id=forward["route_id"]),
                _provider_request(wake_token, path="/api/agent/cross-chat/chat-action"),
            )
        self.assertEqual(exc_revoked.exception.status_code, 403)

        # And a subsequent mailbox read no longer carries handover_and_archive_notice
        with patch.object(agent_server, "publish_chat_mailbox_read", AsyncMock()):
            read_after = await agent_server.read_provider_chat_mailbox(
                agent_server.ChatMailboxReadRequest(
                    source_session_id="sess_worker0000000000",
                    request_id="req_main_read_2",
                ),
                _provider_request(wake_token),
            )
        self.assertNotIn("handover_and_archive_notice", read_after)
        self.assertNotIn("handover_and_archive", read_after["reply_routes"][0])

    async def test_chats_new_never_grants_handover_and_archive(self) -> None:
        # Agent calling chats new on a user turn creates a paired chat WITHOUT handover_and_archive
        user_token = await self._issue(
            "sess_main000000000000",
            "run_main_user_1",
            user_turn=True,
            handover_archive_allowed=True,
        )
        created_id = "sess_agentnew00000000"
        async def fake_create_session(req):
            sess = {
                "id": created_id,
                "title": req.title or "Sub Agent",
                "backend": req.backend or "claude",
                "archived": False,
                "provider_cross_chat_routes": [],
            }
            agent_server.STORE.sessions[created_id] = sess
            return {"session": agent_server.public_session(sess)}

        with patch.object(agent_server, "create_session", AsyncMock(side_effect=fake_create_session)):
            created = await agent_server.create_provider_chat(
                agent_server.ProviderNewChatRequest(title="Agent Created Subchat"),
                _provider_request(user_token, path="/api/agent/cross-chat/chats"),
            )
        self.assertEqual(created["chat"]["chat_id"], created_id)
        self.assertNotIn("handover_and_archive", created["route"])
        main_routes = agent_server.provider_cross_chat_routes(agent_server.STORE.sessions["sess_main000000000000"])
        route = next(r for r in main_routes if r["target_session_id"] == created_id)
        self.assertNotIn("handover_and_archive", route)
        self.assertFalse(agent_server.public_session(agent_server.STORE.sessions[created_id], summary=True)["handover_and_archive"])

    async def test_mailbox_wake_passes_exact_wake_prompt_for_handover_routes(self) -> None:
        # Regression: maybe_start_chat_mailbox_locked must keep exact CHAT_MAILBOX_WAKE_PROMPT
        # so _start_turn_locked's internal idle admission fence never rejects wakes for
        # handover_and_archive routes (400: mailbox wake requires internal idle admission).
        await agent_server.persist_provider_cross_chat_pair_grants(
            "sess_main000000000000",
            ["sess_worker0000000000"],
            admission_id="grant_admission_" + "d" * 32,
            event_type="turn_started",
            handover_archive_targets={"sess_worker0000000000": "new_agent"},
        )
        for sid in ("sess_main000000000000", "sess_worker0000000000"):
            agent_server.STORE.sessions[sid].pop(agent_server.PENDING_PROVIDER_CROSS_CHAT_GRANT_KEY, None)
        main_routes = agent_server.provider_cross_chat_routes(agent_server.STORE.sessions["sess_main000000000000"])
        forward = next(r for r in main_routes if r["target_session_id"] == "sess_worker0000000000")
        worker_routes = agent_server.provider_cross_chat_routes(agent_server.STORE.sessions["sess_worker0000000000"])
        reverse = next(r for r in worker_routes if r["target_session_id"] == "sess_main000000000000")
        await agent_server.CROSS_CHAT.create_instruction(
            envelope_id="env_worker_wake_check_1",
            source_session_id="sess_worker0000000000",
            source_run_id="run_worker_wake_1",
            target_session_id="sess_main000000000000",
            body="Task complete.",
            source_user_instruction="",
            idempotency_key="idem_worker_wake_check_1",
            authorization_kind="configured_route",
            authorization_route_id=reverse["route_id"],
            authorization_pair_id=forward["pair_id"],
            initial_status="stored",
        )

        agent_server.CHAT_MAILBOX_PENDING.add("sess_main000000000000")
        captured: list[tuple[str, str, dict | None]] = []

        async def fake_start_turn(session_id, req, **kwargs):
            # Reproduce the exact _start_turn_locked admission guard on req.prompt!
            if req.prompt != agent_server.CHAT_MAILBOX_WAKE_PROMPT or req.display_prompt != "":
                raise HTTPException(status_code=400, detail="mailbox wake requires internal idle admission")
            captured.append((session_id, req.prompt, kwargs.get("mailbox_wake_claim")))

        with (
            patch.object(agent_server, "AGENT_TOKEN", "test-token"),
            patch.object(agent_server, "_start_turn_locked", AsyncMock(side_effect=fake_start_turn)),
        ):
            started = await agent_server.maybe_start_chat_mailbox_locked("sess_main000000000000")

        self.assertTrue(started)
        self.assertEqual(len(captured), 1)
        self.assertEqual(captured[0][0], "sess_main000000000000")
        self.assertEqual(captured[0][1], agent_server.CHAT_MAILBOX_WAKE_PROMPT)
        self.assertIsNotNone(captured[0][2])
        self.assertTrue(forward["handover_and_archive"])

    async def test_queued_turn_routes_block_respects_live_handover_revocation_and_owner_lifecycle_broadcasts(self) -> None:
        ref = agent_server.ChatReference(
            session_id="sess_worker0000000000",
            display_title_snapshot="New agent",
            source_text_start=0,
            source_text_end=10,
            action="route",
            grant_intent=True,
            handover_archive=True,
            handover_archive_mode="new_agent",
        )
        await agent_server.persist_provider_cross_chat_pair_grants(
            "sess_main000000000000",
            ["sess_worker0000000000"],
            admission_id="grant_admission_" + "e" * 32,
            event_type="turn_started",
            handover_archive_targets={"sess_worker0000000000": "new_agent"},
        )
        for sid in ("sess_main000000000000", "sess_worker0000000000"):
            agent_server.STORE.sessions[sid].pop(agent_server.PENDING_PROVIDER_CROSS_CHAT_GRANT_KEY, None)

        # Capture a frozen snapshot while handover_and_archive is still active (simulating a queued turn)
        frozen_snapshot = agent_server.provider_cross_chat_route_snapshot_for_authority(
            agent_server.provider_cross_chat_routes(agent_server.STORE.sessions["sess_main000000000000"]),
            [ref],
            source_session_id="sess_main000000000000",
        )
        self.assertEqual(len(frozen_snapshot), 1)
        self.assertTrue(frozen_snapshot[0].get("handover_and_archive"))
        listed_before = await agent_server.list_sessions(summary=True)
        by_id_before = {item["id"]: item for item in listed_before["sessions"]}
        self.assertTrue(by_id_before["sess_worker0000000000"]["handover_and_archive"])
        self.assertFalse(by_id_before["sess_plain00000000000"]["handover_and_archive"])

        # User clicks Cancel handover & archive before the queued turn starts
        await agent_server.update_session(
            "sess_worker0000000000",
            agent_server.UpdateSessionRequest(handover_and_archive=False),
        )
        prompt = "@New agent run the check"
        block = agent_server.chat_reference_routes_block(
            "sess_main000000000000",
            prompt,
            [ref],
            snapshot=frozen_snapshot,
            live=True,
        )
        self.assertNotIn("handover_and_archive=true", block)

        # Guest revocation clears source_handover_archive_allowed too
        await self._issue(
            "sess_main000000000000",
            "run_guest_revoke",
            user_turn=True,
            handover_archive_allowed=True,
        )
        cap_record = next(
            rec for rec in agent_server.CROSS_CHAT_CAPABILITIES.values()
            if rec.get("source_run_id") == "run_guest_revoke"
        )
        self.assertTrue(cap_record["source_handover_archive_allowed"])
        await agent_server.revoke_run_chat_routes_for_guest("sess_main000000000000", "run_guest_revoke")
        self.assertFalse(cap_record["source_handover_archive_allowed"])

        # Re-mark handover_and_archive and archive the OWNER chat:
        # target summary must be broadcast and unarchiving owner must NOT restore the flag!
        await agent_server.persist_provider_cross_chat_pair_grants(
            "sess_main000000000000",
            ["sess_worker0000000000"],
            admission_id="grant_admission_" + "f" * 32,
            event_type="turn_started",
            handover_archive_targets={"sess_worker0000000000": "new_agent"},
        )
        for sid in ("sess_main000000000000", "sess_worker0000000000"):
            agent_server.STORE.sessions[sid].pop(agent_server.PENDING_PROVIDER_CROSS_CHAT_GRANT_KEY, None)
        self.assertTrue(
            agent_server.public_session(agent_server.STORE.sessions["sess_worker0000000000"], summary=True)[
                "handover_and_archive"
            ]
        )

        broadcast_ids: list[str] = []

        async def record_broadcast(sess: dict) -> None:
            broadcast_ids.append(str(sess.get("id") or ""))

        with patch.object(agent_server, "broadcast_session_summary", AsyncMock(side_effect=record_broadcast)):
            await agent_server.update_session(
                "sess_main000000000000",
                agent_server.UpdateSessionRequest(archived=True),
            )
        self.assertIn("sess_worker0000000000", broadcast_ids)
        self.assertFalse(
            agent_server.public_session(agent_server.STORE.sessions["sess_worker0000000000"], summary=True)[
                "handover_and_archive"
            ]
        )
        await agent_server.update_session(
            "sess_main000000000000",
            agent_server.UpdateSessionRequest(archived=False),
        )
        self.assertFalse(
            agent_server.public_session(agent_server.STORE.sessions["sess_worker0000000000"], summary=True)[
                "handover_and_archive"
            ]
        )

        # Deleting a handover route also broadcasts session_summary to the affected target
        await agent_server.persist_provider_cross_chat_pair_grants(
            "sess_main000000000000",
            ["sess_worker0000000000"],
            admission_id="grant_admission_" + "9" * 32,
            event_type="turn_started",
            handover_archive_targets={"sess_worker0000000000": "new_agent"},
        )
        for sid in ("sess_main000000000000", "sess_worker0000000000"):
            agent_server.STORE.sessions[sid].pop(agent_server.PENDING_PROVIDER_CROSS_CHAT_GRANT_KEY, None)
        main_route = next(
            r for r in agent_server.provider_cross_chat_routes(agent_server.STORE.sessions["sess_main000000000000"])
            if r["target_session_id"] == "sess_worker0000000000"
        )
        broadcast_ids.clear()
        with (
            patch.object(agent_server, "broadcast_session_summary", AsyncMock(side_effect=record_broadcast)),
            patch.object(agent_server, "append_agent_handoff_route_audit", AsyncMock()),
        ):
            await agent_server.delete_agent_handoff_route(
                "sess_main000000000000",
                main_route["route_id"],
                expected_revision=main_route["revision"],
            )
        self.assertIn("sess_worker0000000000", broadcast_ids)
        self.assertFalse(
            agent_server.public_session(agent_server.STORE.sessions["sess_worker0000000000"], summary=True)[
                "handover_and_archive"
            ]
        )


if __name__ == "__main__":
    unittest.main()
