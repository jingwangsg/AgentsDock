import asyncio
import json
import tempfile
import unittest
from collections import OrderedDict
from pathlib import Path
from unittest.mock import AsyncMock, patch

from fastapi import HTTPException
from starlette.requests import Request

import agent_server


def _fake_request(token: str, path: str = "/api/agent/cross-chat/chat-action") -> Request:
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


class HandoverMenuIsolatedTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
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
            "sess_target0000000000": {
                "id": "sess_target0000000000",
                "title": "Target Chat",
                "backend": "codex",
                "archived": False,
                "provider_cross_chat_routes": [],
            },
            "sess_source0000000000": {
                "id": "sess_source0000000000",
                "title": "Source Chat",
                "backend": "claude",
                "archived": False,
                "provider_cross_chat_routes": [],
            },
            "sess_other00000000000": {
                "id": "sess_other00000000000",
                "title": "Other Chat",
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
            source_user_instruction="Handover turn",
            source_is_user_turn=user_turn,
            source_handover_archive_allowed=handover_archive_allowed,
            actions={"agent_cross_chat_routes", "chat_title", "publish"},
            provider_route_snapshot=routes,
            async_route_v1=True,
            chat_routes_live=True,
        )
        return str(json.loads(authority.read_text())["provider_capability"])

    async def test_handover_template_preferences_validate_persist_and_reset(self) -> None:
        initial = await agent_server.get_handover_template()
        self.assertIsNone(initial["template"])
        self.assertIn("{{chat}}", initial["default_template"])
        self.assertIn("{{session_id}}", initial["default_template"])
        self.assertIn(".canvas.tsx", initial["default_template"])
        self.assertIn("do not archive until I reply", initial["default_template"])

        with self.assertRaises(HTTPException) as blank:
            await agent_server.put_handover_template(
                agent_server.HandoverTemplateRequest(template="   ")
            )
        self.assertEqual(blank.exception.status_code, 422)

        with self.assertRaises(HTTPException) as missing:
            await agent_server.put_handover_template(
                agent_server.HandoverTemplateRequest(template="Missing chat token {{session_id}}")
            )
        self.assertEqual(missing.exception.status_code, 422)

        with self.assertRaises(ValueError):
            agent_server.HandoverTemplateRequest(
                template="{{chat}} " + ("x" * agent_server.MAX_HANDOVER_TEMPLATE_CHARS)
            )

        custom = "Handover {{chat}} ({{session_id}}) and copy oversized files to artifacts/handover/{{session_id}}/"
        saved = await agent_server.put_handover_template(
            agent_server.HandoverTemplateRequest(template=custom)
        )
        self.assertEqual(saved["template"], custom)
        reloaded = await agent_server.get_handover_template()
        self.assertEqual(reloaded["template"], custom)

        # Corrupted on-disk state (NUL byte or exceeding max length) falls back safely to default
        agent_server.handover_template_file().write_text(
            json.dumps({"template": "{{chat}}\x00bad", "updated_at": "2026-11-30T00:00:00Z"}),
            encoding="utf-8",
        )
        self.assertIsNone(agent_server.read_handover_template_state()["template"])
        agent_server.handover_template_file().write_text(
            json.dumps({
                "template": "{{chat}} " + ("x" * agent_server.MAX_HANDOVER_TEMPLATE_CHARS),
                "updated_at": "2026-11-30T00:00:00Z",
            }),
            encoding="utf-8",
        )
        self.assertIsNone(agent_server.read_handover_template_state()["template"])

        reset = await agent_server.put_handover_template(
            agent_server.HandoverTemplateRequest(template=None)
        )
        self.assertIsNone(reset["template"])
        self.assertIsNone((await agent_server.get_handover_template())["template"])

        # HTTP 401 auth enforcement when AGENT_TOKEN is set
        from fastapi.testclient import TestClient

        # TestClient exits the real lifespan, which sets the process-wide shutdown flag.
        with (
            patch.object(agent_server, "AGENT_TOKEN", "secret-handover-token"),
            patch.object(agent_server, "SERVER_SHUTTING_DOWN", False),
        ):
            with TestClient(agent_server.app) as http_client:
                self.assertEqual(http_client.get("/api/preferences/handover-template").status_code, 401)
                self.assertEqual(
                    http_client.put(
                        "/api/preferences/handover-template",
                        json={"template": "Take over {{chat}}"},
                    ).status_code,
                    401,
                )
                self.assertEqual(
                    http_client.get(
                        "/api/preferences/handover-template",
                        headers={"Authorization": "Bearer secret-handover-token"},
                    ).status_code,
                    200,
                )

        features = agent_server.cross_chat_handoffs_capability()["features"]
        self.assertTrue(features["handover_template"])
        self.assertTrue(features["handover_archive_routes"])

    async def test_chat_reference_handover_archive_validation(self) -> None:
        valid = agent_server.ChatReference(
            session_id="sess_source0000000000",
            display_title_snapshot="Source Chat",
            source_text_start=0,
            source_text_end=12,
            action="route",
            grant_intent=True,
            handover_archive=True,
        )
        self.assertTrue(valid.handover_archive)

        # Cross-server target cannot authorize handover_archive
        with self.assertRaises(ValueError):
            agent_server.ChatReference(
                session_id="sess_source0000000000",
                display_title_snapshot="Source Chat",
                source_text_start=0,
                source_text_end=12,
                action="route",
                grant_intent=True,
                handover_archive=True,
                target_kind="cross_server",
                target_server_identity="srv_remote",
            )

        # Requires grant_intent=True and action="route"
        with self.assertRaises(ValueError):
            agent_server.ChatReference(
                session_id="sess_source0000000000",
                display_title_snapshot="Source Chat",
                source_text_start=0,
                source_text_end=12,
                action="route",
                handover_archive=True,
            )

    async def test_handover_route_archive_on_mail_wake_preconditions_isolation_and_unarchive_revoke(self) -> None:
        # Pair target -> source WITH handover_and_archive=True, and target -> other WITHOUT it
        await agent_server.persist_provider_cross_chat_pair_grants(
            "sess_target0000000000",
            ["sess_source0000000000"],
            admission_id="grant_admission_" + "1" * 32,
            event_type="turn_started",
            handover_archive_targets={"sess_source0000000000"},
        )
        for sid in ("sess_target0000000000", "sess_source0000000000"):
            agent_server.STORE.sessions[sid].pop(agent_server.PENDING_PROVIDER_CROSS_CHAT_GRANT_KEY, None)
        await agent_server.persist_provider_cross_chat_pair_grants(
            "sess_target0000000000",
            ["sess_other00000000000"],
            admission_id="grant_admission_" + "2" * 32,
            event_type="turn_started",
        )
        for sid in ("sess_target0000000000", "sess_other00000000000"):
            agent_server.STORE.sessions[sid].pop(agent_server.PENDING_PROVIDER_CROSS_CHAT_GRANT_KEY, None)
        target_routes = agent_server.provider_cross_chat_routes(agent_server.STORE.sessions["sess_target0000000000"])
        source_routes = agent_server.provider_cross_chat_routes(agent_server.STORE.sessions["sess_source0000000000"])
        forward = next(r for r in target_routes if r["target_session_id"] == "sess_source0000000000")
        reverse = next(r for r in source_routes if r["target_session_id"] == "sess_target0000000000")
        other_forward = next(r for r in target_routes if r["target_session_id"] == "sess_other00000000000")
        self.assertTrue(forward.get("handover_and_archive"))
        self.assertFalse(reverse.get("handover_and_archive", False))
        self.assertFalse(other_forward.get("handover_and_archive", False))

        # Mail-wake turn on target: source_is_user_turn=False, source_handover_archive_allowed=True
        wake_token = await self._issue(
            "sess_target0000000000",
            "run_wake_1",
            user_turn=False,
            handover_archive_allowed=True,
        )

        # 1. Unmarked route still gets 403 on mail wake
        with self.assertRaises(HTTPException) as exc_other:
            await agent_server.apply_provider_chat_action(
                agent_server.ProviderChatActionRequest(action="archive", route_id=other_forward["route_id"]),
                _fake_request(wake_token),
            )
        self.assertEqual(exc_other.exception.status_code, 403)

        # 2. Delete and export stay 403 even on handover_and_archive route during mail wake
        for forbidden in ("delete", "export"):
            with self.assertRaises(HTTPException) as exc_forbid:
                await agent_server.apply_provider_chat_action(
                    agent_server.ProviderChatActionRequest(action=forbidden, route_id=forward["route_id"]),
                    _fake_request(wake_token),
                )
            self.assertEqual(exc_forbid.exception.status_code, 403)

        # 3. Reverse route (source -> target) cannot archive target during mail wake
        reverse_wake_token = await self._issue(
            "sess_source0000000000",
            "run_src_wake",
            user_turn=False,
            handover_archive_allowed=True,
        )
        with self.assertRaises(HTTPException) as exc_rev:
            await agent_server.apply_provider_chat_action(
                agent_server.ProviderChatActionRequest(action="archive", route_id=reverse["route_id"]),
                _fake_request(reverse_wake_token),
            )
        self.assertEqual(exc_rev.exception.status_code, 403)
        agent_server.CURRENT_TURNS.pop("sess_source0000000000", None)

        # 4. Preconditions: reject 409 while source is running, queued, or has unread mailbox mail
        agent_server.ACTIVE["sess_source0000000000"] = {"run_id": "run_src_busy"}
        with self.assertRaises(HTTPException) as exc_busy:
            await agent_server.apply_provider_chat_action(
                agent_server.ProviderChatActionRequest(action="archive", route_id=forward["route_id"]),
                _fake_request(wake_token),
            )
        self.assertEqual(exc_busy.exception.status_code, 409, exc_busy.exception.detail)
        agent_server.ACTIVE.pop("sess_source0000000000", None)

        agent_server.QUEUED_TURNS["sess_source0000000000"] = [{"queued_id": "q1"}]
        with self.assertRaises(HTTPException) as exc_queued:
            await agent_server.apply_provider_chat_action(
                agent_server.ProviderChatActionRequest(action="archive", route_id=forward["route_id"]),
                _fake_request(wake_token),
            )
        self.assertEqual(exc_queued.exception.status_code, 409)
        agent_server.QUEUED_TURNS.pop("sess_source0000000000", None)

        # Unread mailbox message from source -> target blocks archive with 409
        await agent_server.CROSS_CHAT.create_instruction(
            envelope_id="env_unread_1",
            source_session_id="sess_source0000000000",
            source_run_id="run_src_send",
            target_session_id="sess_target0000000000",
            body="Still have one more artifact",
            source_user_instruction="",
            idempotency_key="idem_unread_1",
            authorization_kind="configured_route",
            authorization_route_id=reverse["route_id"],
            authorization_pair_id=forward["pair_id"],
            initial_status="stored",
        )
        with self.assertRaises(HTTPException) as exc_unread:
            await agent_server.apply_provider_chat_action(
                agent_server.ProviderChatActionRequest(action="archive", route_id=forward["route_id"]),
                _fake_request(wake_token),
            )
        self.assertEqual(exc_unread.exception.status_code, 409)

        # Once target reads the message, archive succeeds on mail wake and emits durable timeline event!
        await agent_server.CROSS_CHAT.mailbox_call(
            "read_sender",
            target_session_id="sess_target0000000000",
            source_session_id="sess_source0000000000",
            reader_run_id="run_wake_1",
            request_id="req_read_1",
            allowed_pair_ids={forward["pair_id"]},
            now=agent_server.now_iso(),
        )

        emitted: list[tuple[str, str, dict]] = []

        async def capture_event(session_id: str, event_type: str, payload: dict) -> dict:
            emitted.append((session_id, event_type, dict(payload)))
            return {"type": event_type, **payload}

        with patch.object(agent_server, "append_durable_event", AsyncMock(side_effect=capture_event)):
            result = await agent_server.apply_provider_chat_action(
                agent_server.ProviderChatActionRequest(action="archive", route_id=forward["route_id"]),
                _fake_request(wake_token),
            )
        self.assertTrue(result["ok"])
        self.assertTrue(agent_server.STORE.sessions["sess_source0000000000"]["archived"])
        self.assertEqual(len(emitted), 1)
        self.assertEqual(emitted[0][0], "sess_target0000000000")
        self.assertEqual(emitted[0][1], "agent_handoff_chat_archived")
        self.assertTrue(emitted[0][2]["handover_and_archive"])
        self.assertEqual(emitted[0][2]["target_session_id"], "sess_source0000000000")

        # Archiving clears handover_and_archive immediately on the owner route
        routes_after_archive = agent_server.provider_cross_chat_routes(agent_server.STORE.sessions["sess_target0000000000"])
        source_route_after_archive = next(r for r in routes_after_archive if r["route_id"] == forward["route_id"])
        self.assertNotIn("handover_and_archive", source_route_after_archive)

        # Retrying archive on an already-archived target during a mail wake is refused (403) and emits no duplicate event
        with patch.object(agent_server, "append_durable_event", AsyncMock(side_effect=capture_event)):
            with self.assertRaises(HTTPException) as exc_retry_wake:
                await agent_server.apply_provider_chat_action(
                    agent_server.ProviderChatActionRequest(action="archive", route_id=forward["route_id"]),
                    _fake_request(wake_token),
                )
        self.assertEqual(exc_retry_wake.exception.status_code, 403)
        self.assertEqual(len(emitted), 1)

        # Retrying archive on an already-archived target during a user turn is idempotent and does NOT emit a duplicate event
        user_token_retry = await self._issue(
            "sess_target0000000000",
            "run_user_retry_archive",
            user_turn=True,
            handover_archive_allowed=True,
        )
        with patch.object(agent_server, "append_durable_event", AsyncMock(side_effect=capture_event)):
            retry_res = await agent_server.apply_provider_chat_action(
                agent_server.ProviderChatActionRequest(action="archive", route_id=forward["route_id"]),
                _fake_request(user_token_retry),
            )
        self.assertTrue(retry_res["ok"])
        self.assertEqual(len(emitted), 1)

        # 5. Unarchiving the source chat keeps handover_and_archive cleared!
        await agent_server.update_session(
            "sess_source0000000000",
            agent_server.UpdateSessionRequest(archived=False),
        )
        updated_routes = agent_server.provider_cross_chat_routes(agent_server.STORE.sessions["sess_target0000000000"])
        source_route = next(r for r in updated_routes if r["route_id"] == forward["route_id"])
        self.assertNotIn("handover_and_archive", source_route)

        wake_token_2 = await self._issue(
            "sess_target0000000000",
            "run_wake_2",
            user_turn=False,
            handover_archive_allowed=True,
        )
        with self.assertRaises(HTTPException) as exc_revoked:
            await agent_server.apply_provider_chat_action(
                agent_server.ProviderChatActionRequest(action="archive", route_id=forward["route_id"]),
                _fake_request(wake_token_2),
            )
        self.assertEqual(exc_revoked.exception.status_code, 403)


if __name__ == "__main__":
    unittest.main()
