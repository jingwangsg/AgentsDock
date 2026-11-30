"""Comprehensive unit and multi-server integration tests for Group Chats.

Covers all 6 acceptance scenarios from group-chat-design-review.md plus
protocol, isolation, idempotency, capability negotiation, and WS catch-up.
"""
from __future__ import annotations

import asyncio
import importlib.util
import json
import os
import sys
import tempfile
import unittest
from contextlib import suppress
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import httpx
from fastapi.testclient import TestClient

SERVER_DIR = Path(__file__).resolve().parent.parent
if str(SERVER_DIR) not in sys.path:
    sys.path.insert(0, str(SERVER_DIR))

import group_chats  # noqa: E402


async def wait_until(predicate, *, timeout: float = 5.0, interval: float = 0.02) -> None:
    deadline = asyncio.get_running_loop().time() + timeout
    while asyncio.get_running_loop().time() < deadline:
        result = predicate()
        if asyncio.iscoroutine(result):
            result = await result
        if result:
            return
        await asyncio.sleep(interval)
    raise AssertionError("Timed out waiting for condition")


class FakeTargetServer:
    """In-memory fake target server with full durable GroupChatDB target semantics."""

    def __init__(self, server_identity: str, server_name: str, db_dir: Path) -> None:
        self.server_identity = server_identity
        self.server_name = server_name
        self.members: dict[str, dict] = {}
        self.exec_sessions: dict[str, dict] = {}
        self.private_active_runs: dict[str, str] = {}
        self.private_queued: dict[str, list[str]] = {}
        self.private_mailbox_suppressed: set[str] = set()
        self.private_job_hold: set[str] = set()
        self.admit_calls: list[dict] = []
        self.cancel_calls: list[dict] = []
        self.drop_next_submit_ack: bool = False
        self.offline: bool = False
        self.host_manager_override: group_chats.GroupChatManager | None = None
        self.response_handler = None  # async (exec_sid, dispatch_id, prompt, display_prompt) -> None
        self.live_runs: dict[str, tuple[str, asyncio.Task]] = {}  # exec_sid -> (run_id, task)

        async def _noop(*args, **kwargs):
            return None

        self.manager = group_chats.GroupChatManager(
            db_path=db_dir / f"{server_identity}.db",
            local_server_identity=lambda: self.server_identity,
            local_server_name=lambda: self.server_name,
            resolve_member_metadata=self._resolve_local,
            submit_remote_dispatch=_noop,
            get_remote_dispatch=_noop,
            cancel_remote_dispatch=_noop,
            retire_remote_context=_noop,
            ensure_local_exec_session=self._ensure_exec,
            admit_local_exec_turn=self._admit_turn,
            cancel_local_exec_turn=self._cancel_turn,
            inspect_local_exec_turn_finished=self._inspect_finished,
            is_local_exec_turn_live=self._is_live,
            retire_local_exec_session=self._retire_exec,
            broadcast_group_summary=_noop,
            broadcast_group_deleted=_noop,
            broadcast_group_event=_noop,
            coalesce_delay_seconds=0.02,
        )

    def add_member(self, session_id: str, title: str, backend: str = "claude", *, private_secret: str = "") -> None:
        self.members[session_id] = {
            "server_identity": self.server_identity,
            "server_name": self.server_name,
            "session_id": session_id,
            "title": title,
            "backend": backend,
            "private_secret": private_secret,
        }

    async def _resolve_local(self, srv: str, sid: str) -> dict:
        if sid not in self.members:
            raise group_chats.GroupChatError("member not found", 404)
        return dict(self.members[sid])

    async def _ensure_exec(self, home_srv: str, group_id: str, member_sid: str, membership_id: str, group_title: str) -> str:
        if member_sid not in self.members:
            raise group_chats.GroupChatError("member not found", 404)
        for exec_sid, meta in self.exec_sessions.items():
            if (meta["home_srv"], meta["group_id"], meta["member_sid"], meta["membership_id"]) == (
                home_srv, group_id, member_sid, membership_id
            ):
                return exec_sid
        exec_sid = f"gctx_{len(self.exec_sessions) + 1}_{member_sid}_{membership_id[-4:]}"
        self.exec_sessions[exec_sid] = {
            "home_srv": home_srv,
            "group_id": group_id,
            "member_sid": member_sid,
            "membership_id": membership_id,
            "provider_history": [],  # Isolated provider thread, ZERO private_secret!
            "retired": False,
        }
        return exec_sid

    async def _admit_turn(self, exec_sid: str, dispatch_id: str, prompt: str, display_prompt: str) -> dict:
        run_id = f"run_{dispatch_id[-8:]}"
        self.admit_calls.append({
            "exec_sid": exec_sid,
            "dispatch_id": dispatch_id,
            "run_id": run_id,
            "prompt": prompt,
            "display_prompt": display_prompt,
        })
        self.exec_sessions[exec_sid]["provider_history"].append(prompt)

        async def _runner():
            owner = self.host_manager_override or self.manager
            await owner.on_exec_turn_started(exec_sid, run_id=run_id, dispatch_id=dispatch_id)
            if self.response_handler is not None:
                reply = await self.response_handler(self, exec_sid, dispatch_id, run_id, prompt)
            else:
                reply = f"Ack from {self.server_name}:{exec_sid}"
            if reply is not None:
                await owner.on_exec_turn_finished(exec_sid, {
                    "run_id": run_id,
                    "group_dispatch_id": dispatch_id,
                    "result_text": reply,
                    "exit_code": 0,
                    "is_error": False,
                })

        task = asyncio.create_task(_runner())
        self.live_runs[exec_sid] = (run_id, task)
        return {"run_id": run_id, "queued_id": None}

    async def _cancel_turn(self, exec_sid: str, queued_id: str | None, run_id: str | None) -> dict:
        self.cancel_calls.append({"exec_sid": exec_sid, "queued_id": queued_id, "run_id": run_id})
        live = self.live_runs.get(exec_sid)
        if live and (not run_id or live[0] == run_id):
            live[1].cancel()
            with suppress(asyncio.CancelledError, Exception):
                await live[1]
            owner = self.host_manager_override or self.manager
            await owner.on_exec_turn_stopped(exec_sid, run_id=live[0])
            return {"cancelled": True}
        return {"cancelled": True}

    async def _inspect_finished(self, exec_sid: str, run_id: str):
        return None

    async def _is_live(self, exec_sid: str, run_id: str | None, queued_id: str | None) -> bool:
        live = self.live_runs.get(exec_sid)
        return bool(live and not live[1].done())

    async def _retire_exec(self, exec_sid: str) -> None:
        if exec_sid in self.exec_sessions:
            self.exec_sessions[exec_sid]["retired"] = True

    async def close(self) -> None:
        for _, task in list(self.live_runs.values()):
            task.cancel()
        await self.manager.shutdown()


class GroupChatProtocolUnitTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.root = Path(self.tmpdir.name)
        self.srv_a = FakeTargetServer("srv-a", "Remote A", self.root)
        self.srv_b = FakeTargetServer("srv-b", "Remote B", self.root)
        self.srv_hub_local = FakeTargetServer("srv-hub", "Hub", self.root)
        self.targets = {
            "srv-hub": self.srv_hub_local,
            "srv-a": self.srv_a,
            "srv-b": self.srv_b,
        }
        self.summaries: list[dict] = []
        self.deleted: list[str] = []
        self.stream_packets: list[tuple[str, dict]] = []
        self.host = self._build_host()

    def _build_host(self) -> group_chats.GroupChatManager:
        async def resolve_meta(srv: str, sid: str) -> dict:
            target = self.targets.get(srv)
            if target is None or target.offline:
                raise group_chats.GroupChatError("target server is unreachable", 409)
            return await target._resolve_local(srv, sid)

        async def submit_remote(srv: str, payload: dict) -> dict:
            target = self.targets[srv]
            if target.offline:
                raise ConnectionError("remote offline")
            receipt = await target.manager.accept_target_dispatch(payload)
            if target.drop_next_submit_ack:
                target.drop_next_submit_ack = False
                raise TimeoutError("simulated lost ACK after target accepted")
            return receipt

        async def get_remote(srv: str, dispatch_id: str) -> dict | None:
            target = self.targets[srv]
            if target.offline:
                raise ConnectionError("remote offline")
            return await target.manager.get_target_dispatch(dispatch_id)

        async def cancel_remote(srv: str, dispatch_id: str) -> dict | None:
            target = self.targets[srv]
            if target.offline:
                raise ConnectionError("remote offline")
            return await target.manager.cancel_target_dispatch(dispatch_id)

        async def retire_remote(srv: str, payload: dict) -> None:
            target = self.targets[srv]
            if not target.offline:
                await target.manager.retire_target_context(payload)

        async def on_summary(group: dict) -> None:
            self.summaries.append(group)

        async def on_deleted(group_id: str) -> None:
            self.deleted.append(group_id)

        async def on_event(group_id: str, packet: dict) -> None:
            self.stream_packets.append((group_id, packet))

        mgr = group_chats.GroupChatManager(
            db_path=self.root / "hub.db",
            local_server_identity=lambda: "srv-hub",
            local_server_name=lambda: "Hub",
            resolve_member_metadata=resolve_meta,
            submit_remote_dispatch=submit_remote,
            get_remote_dispatch=get_remote,
            cancel_remote_dispatch=cancel_remote,
            retire_remote_context=retire_remote,
            ensure_local_exec_session=self.srv_hub_local._ensure_exec,
            admit_local_exec_turn=self.srv_hub_local._admit_turn,
            cancel_local_exec_turn=self.srv_hub_local._cancel_turn,
            inspect_local_exec_turn_finished=self.srv_hub_local._inspect_finished,
            is_local_exec_turn_live=self.srv_hub_local._is_live,
            retire_local_exec_session=self.srv_hub_local._retire_exec,
            broadcast_group_summary=on_summary,
            broadcast_group_deleted=on_deleted,
            broadcast_group_event=on_event,
            coalesce_delay_seconds=0.02,
        )
        self.srv_hub_local.host_manager_override = mgr
        return mgr

    async def asyncTearDown(self) -> None:
        await self.host.shutdown()
        for target in self.targets.values():
            await target.close()
        self.tmpdir.cleanup()

    # ------------------------------------------------------------------
    # Structured no_reply vs legitimate PASS
    # ------------------------------------------------------------------
    async def test_structured_no_reply_preserves_legitimate_pass(self) -> None:
        self.assertTrue(group_chats.is_structured_no_reply('{"agentsdock_group_action":"no_reply"}'))
        self.assertTrue(group_chats.is_structured_no_reply('```json\n{"agentsdock_group_action": "no_reply"}\n```'))
        self.assertFalse(group_chats.is_structured_no_reply("PASS"))
        self.assertFalse(group_chats.is_structured_no_reply("[PASS]"))
        self.assertFalse(group_chats.is_structured_no_reply("NO_REPLY"))
        self.assertFalse(group_chats.is_structured_no_reply('{"agentsdock_group_action":"no_reply","extra":1}'))

    # ------------------------------------------------------------------
    # Acceptance Case 1: Hub proxy from A invites B, no duplicate joins/creations
    # ------------------------------------------------------------------
    async def test_case1_cross_server_hub_hosts_a_and_b_without_duplicates(self) -> None:
        self.srv_a.add_member("sess_a1", "Alpha A")
        self.srv_b.add_member("sess_b1", "Beta B")

        group = await self.host.create_group(
            title="Cross-Server Squad",
            folder="Research",
            entry_server_identity="srv-a",
            members=[
                {"server_identity": "srv-a", "session_id": "sess_a1"},
                {"server_identity": "srv-a", "session_id": "sess_a1"},  # duplicate ignored
            ],
        )
        self.assertEqual(group["home_server_identity"], "srv-hub")
        self.assertEqual(group["entry_server_identity"], "srv-a")
        self.assertEqual(group["folder"], "Research")
        self.assertEqual(group["member_count"], 1)

        # Idempotent add_members via explicit @ chip on send_user_message
        res = await self.host.send_user_message(
            group["id"],
            text="Hello @Beta B and @Alpha A",
            add_members=[
                {"server_identity": "srv-a", "session_id": "sess_a1"},
                {"server_identity": "srv-b", "session_id": "sess_b1"},
                {"server_identity": "srv-b", "session_id": "sess_b1"},
            ],
            client_request_id="req-msg-1",
        )
        self.assertEqual(len(res["added_members"]), 1)
        self.assertEqual(res["group"]["member_count"], 2)

        # Retry with same client_request_id deduplicates message
        res2 = await self.host.send_user_message(
            group["id"],
            text="Hello @Beta B and @Alpha A",
            client_request_id="req-msg-1",
        )
        self.assertTrue(res2["deduplicated"])
        self.assertEqual(res2["event"]["seq"], res["event"]["seq"])

        # Idempotent new-agent creation ledger prevents duplicate creations on retry
        await self.host.record_idempotent_agent_creation(
            "create-req-1",
            server_identity="srv-b",
            payload_hash="hash-1",
            session={"id": "sess_b2", "title": "New B"},
        )
        cached = await self.host.get_idempotent_agent_creation(
            "create-req-1", server_identity="srv-b", payload_hash="hash-1"
        )
        self.assertEqual(cached["id"], "sess_b2")
        with self.assertRaises(group_chats.GroupChatError) as ctx:
            await self.host.get_idempotent_agent_creation(
                "create-req-1", server_identity="srv-b", payload_hash="different-hash"
            )
        self.assertEqual(ctx.exception.status_code, 409)

    # ------------------------------------------------------------------
    # Acceptance Case 2: Privacy isolation (separate provider context & zero cross-leak)
    # ------------------------------------------------------------------
    async def test_case2_isolated_execution_context_prevents_private_and_cross_group_leak(self) -> None:
        self.srv_a.add_member("sess_a1", "Alpha A", private_secret="SECRET_MARKER_ALPHA_999")
        self.srv_b.add_member("sess_b1", "Beta B", private_secret="SECRET_MARKER_BETA_888")

        async def responder(srv: FakeTargetServer, exec_sid: str, dispatch_id: str, run_id: str, prompt: str) -> str:
            # Verify isolated exec context has ZERO access to private_secret and is not the member's 1-on-1 id
            self.assertNotEqual(exec_sid, "sess_a1")
            self.assertNotEqual(exec_sid, "sess_b1")
            self.assertNotIn("SECRET_MARKER_ALPHA_999", prompt)
            self.assertNotIn("SECRET_MARKER_BETA_888", prompt)
            if "relay" in prompt.lower() or "peer follow-up" in prompt.lower():
                return '{"agentsdock_group_action":"no_reply"}'
            return f"PASS from {srv.server_name}"

        self.srv_a.response_handler = responder
        self.srv_b.response_handler = responder

        g1 = await self.host.create_group(
            title="Group One",
            members=[
                {"server_identity": "srv-a", "session_id": "sess_a1"},
                {"server_identity": "srv-b", "session_id": "sess_b1"},
            ],
            max_relay_rounds=0,
        )
        g2 = await self.host.create_group(
            title="Group Two",
            members=[{"server_identity": "srv-a", "session_id": "sess_a1"}],
            max_relay_rounds=0,
        )

        await self.host.send_user_message(g1["id"], text="Group1 unique topic G1_TOKEN")
        await self.host.send_user_message(g2["id"], text="Group2 unique topic G2_TOKEN")

        await wait_until(lambda: self._agent_reply_count(g1["id"]) == 2)
        await wait_until(lambda: self._agent_reply_count(g2["id"]) == 1)

        # Verify Group 1 and Group 2 got completely distinct isolated exec contexts on srv_a!
        a_execs = [m for m in self.srv_a.exec_sessions.values() if m["member_sid"] == "sess_a1"]
        self.assertEqual(len(a_execs), 2)
        g1_hist = "\n".join(next(m["provider_history"] for m in a_execs if m["group_id"] == g1["id"]))
        g2_hist = "\n".join(next(m["provider_history"] for m in a_execs if m["group_id"] == g2["id"]))
        self.assertIn("G1_TOKEN", g1_hist)
        self.assertNotIn("G2_TOKEN", g1_hist)
        self.assertIn("G2_TOKEN", g2_hist)
        self.assertNotIn("G1_TOKEN", g2_hist)

        # Verify legitimate "PASS from ..." replies were NOT swallowed!
        snap = await self.host.get_group(g1["id"])
        agent_texts = [e["text"] for e in snap["events"] if e["type"] == "group_agent_message"]
        self.assertEqual(sorted(agent_texts), ["PASS from Remote A", "PASS from Remote B"])

    # ------------------------------------------------------------------
    # Acceptance Case 3: Group Stop cancels ONLY group dispatch, never private chat
    # ------------------------------------------------------------------
    async def test_case3_group_stop_leaves_private_chat_untouched(self) -> None:
        self.srv_a.add_member("sess_a1", "Alpha A")
        self.srv_a.private_active_runs["sess_a1"] = "private_run_active_1"
        self.srv_a.private_queued["sess_a1"] = ["private_q_1"]

        started = asyncio.Event()
        release = asyncio.Event()

        async def slow_responder(srv, exec_sid, dispatch_id, run_id, prompt):
            started.set()
            await release.wait()
            return "Should never post after Stop"

        self.srv_a.response_handler = slow_responder

        g = await self.host.create_group(
            title="Stop Test",
            members=[{"server_identity": "srv-a", "session_id": "sess_a1"}],
        )
        await self.host.send_user_message(g["id"], text="Start slow task")
        await asyncio.wait_for(started.wait(), timeout=3.0)

        stop_res = await self.host.stop_group(g["id"])
        self.assertEqual(stop_res["cancelled_count"], 1)
        # Verify cancel targeted ONLY the isolated exec session, NEVER sess_a1!
        self.assertEqual(len(self.srv_a.cancel_calls), 1)
        self.assertNotEqual(self.srv_a.cancel_calls[0]["exec_sid"], "sess_a1")
        # Private chat state completely untouched
        self.assertEqual(self.srv_a.private_active_runs["sess_a1"], "private_run_active_1")
        self.assertEqual(self.srv_a.private_queued["sess_a1"], ["private_q_1"])
        self.assertNotIn("sess_a1", self.srv_a.private_mailbox_suppressed)
        self.assertNotIn("sess_a1", self.srv_a.private_job_hold)
        # Zero agent messages posted
        snap = await self.host.get_group(g["id"])
        self.assertEqual([e for e in snap["events"] if e["type"] == "group_agent_message"], [])

    # ------------------------------------------------------------------
    # Acceptance Case 4: Kick, late reply, offline pending cancel, rejoin without backfill
    # ------------------------------------------------------------------
    async def test_case4_kick_rejoin_late_reply_and_offline_cancel(self) -> None:
        self.srv_a.add_member("sess_a1", "Alpha A")
        self.srv_b.add_member("sess_b1", "Beta B")

        a_wave1_started = asyncio.Event()
        a_wave1_release = asyncio.Event()

        async def a_responder(srv, exec_sid, dispatch_id, run_id, prompt):
            if "WAVE_1" in prompt:
                a_wave1_started.set()
                await a_wave1_release.wait()
                return "LATE_WAVE1_FROM_KICKED_A"
            return f"A saw: {prompt.splitlines()[-1]}"

        async def b_responder(srv, exec_sid, dispatch_id, run_id, prompt):
            return '{"agentsdock_group_action":"no_reply"}' if "peer follow-up" in prompt.lower() else "B_ACK"

        self.srv_a.response_handler = a_responder
        self.srv_b.response_handler = b_responder

        g = await self.host.create_group(
            title="Membership Epochs",
            members=[
                {"server_identity": "srv-a", "session_id": "sess_a1"},
                {"server_identity": "srv-b", "session_id": "sess_b1"},
            ],
            max_relay_rounds=0,
        )
        await self.host.send_user_message(g["id"], text="WAVE_1")
        await asyncio.wait_for(a_wave1_started.wait(), timeout=3.0)

        # Simulate srv-a briefly offline when kicking A -> pending_cancellations recorded!
        self.srv_a.offline = True
        kick_res = await self.host.remove_member(g["id"], server_identity="srv-a", session_id="sess_a1")
        self.assertEqual(kick_res["group"]["member_count"], 1)
        self.assertEqual(len(kick_res["group"]["pending_cancellations"]), 1)

        # Send WAVE_2 while A is kicked (A must NOT be a recipient)
        await self.host.send_user_message(g["id"], text="WAVE_2_SECRET_WHILE_KICKED")
        await wait_until(lambda: self._agent_reply_count(g["id"]) >= 2)

        # Late reply from kicked A finishes on target; even if reconciled, host MUST drop it!
        self.srv_a.offline = False
        a_wave1_release.set()
        await asyncio.sleep(0.1)

        # Rejoin A with a brand-new membership_id and send WAVE_3
        await self.host.send_user_message(
            g["id"],
            text="WAVE_3_AFTER_REJOIN",
            add_members=[{"server_identity": "srv-a", "session_id": "sess_a1"}],
        )
        await wait_until(lambda: self._agent_reply_count(g["id"]) >= 4)

        snap = await self.host.get_group(g["id"])
        agent_texts = [e["text"] for e in snap["events"] if e["type"] == "group_agent_message"]
        self.assertNotIn("LATE_WAVE1_FROM_KICKED_A", agent_texts)
        # Verify rejoined A's prompt NEVER received WAVE_2_SECRET_WHILE_KICKED!
        rejoined_prompts = [c["prompt"] for c in self.srv_a.admit_calls if "WAVE_3_AFTER_REJOIN" in c["prompt"]]
        self.assertEqual(len(rejoined_prompts), 1)
        self.assertNotIn("WAVE_2_SECRET_WHILE_KICKED", rejoined_prompts[0])

    # ------------------------------------------------------------------
    # Acceptance Case 5: Lost ACK after target accept + restart -> reconcile, 1 reply, 0 reruns
    # ------------------------------------------------------------------
    async def test_case5_lost_ack_and_host_restart_reconciles_without_duplicate(self) -> None:
        self.srv_a.add_member("sess_a1", "Alpha A")
        self.srv_a.response_handler = lambda srv, exec_sid, did, rid, prompt: asyncio.sleep(0.05, result="EXACTLY_ONCE_REPLY")
        # Target accepts the dispatch durably, then drops the HTTP ACK!
        self.srv_a.drop_next_submit_ack = True

        g = await self.host.create_group(
            title="Lost ACK Recovery",
            members=[{"server_identity": "srv-a", "session_id": "sess_a1"}],
            max_relay_rounds=0,
        )
        await self.host.send_user_message(g["id"], text="Run idempotent job")
        # Wait until target received it once
        await wait_until(lambda: len(self.srv_a.admit_calls) == 1)

        # Immediately simulate a Host crash/restart while ACK was lost!
        await self.host.shutdown()
        self.host = self._build_host()
        await self.host.recover_on_startup()

        await wait_until(lambda: self._agent_reply_count(g["id"]) == 1)
        await asyncio.sleep(0.1)

        # Target was called ONCE (never re-executed!), and exactly ONE group reply posted!
        self.assertEqual(len(self.srv_a.admit_calls), 1)
        snap = await self.host.get_group(g["id"])
        replies = [e["text"] for e in snap["events"] if e["type"] == "group_agent_message"]
        self.assertEqual(replies, ["EXACTLY_ONCE_REPLY"])

        # Also verify target dispatch idempotency & 409 conflict directly
        did = self.srv_a.admit_calls[0]["dispatch_id"]
        receipt = await self.srv_a.manager.get_target_dispatch(did)
        self.assertEqual(receipt["status"], "completed")
        with self.assertRaises(group_chats.GroupChatError) as ctx:
            await self.srv_a.manager.accept_target_dispatch({
                "dispatch_id": did,
                "home_server_identity": "srv-hub",
                "group_id": g["id"],
                "group_title": "Lost ACK Recovery",
                "member_session_id": "sess_a1",
                "membership_id": receipt["membership_id"],
                "wave_id": 1,
                "relay_round": 0,
                "prompt": "TAMPERED DIFFERENT PROMPT",
                "display_prompt": "",
            })
        self.assertEqual(ctx.exception.status_code, 409)

    # ------------------------------------------------------------------
    # Acceptance Case 6: relay=0 visibility + 3 fast/slow members wave budget
    # ------------------------------------------------------------------
    async def test_case6_relay_zero_preserves_visibility_and_wave_budget_bounds_three_members(self) -> None:
        self.srv_a.add_member("sess_a1", "Alpha")
        self.srv_b.add_member("sess_b1", "Beta")
        self.srv_hub_local.add_member("sess_h1", "Gamma")

        # Part A: relay=0 -> neither auto-wakes on peer reply, yet Wave 2 delivers peer Wave 1 reply!
        async def relay0_resp(srv, exec_sid, did, rid, prompt):
            if "TURN_1" in prompt:
                return f"FROM_{srv.server_name}_T1"
            return f"FROM_{srv.server_name}_T2"

        self.srv_a.response_handler = relay0_resp
        self.srv_b.response_handler = relay0_resp

        g0 = await self.host.create_group(
            title="Relay Zero",
            members=[
                {"server_identity": "srv-a", "session_id": "sess_a1"},
                {"server_identity": "srv-b", "session_id": "sess_b1"},
            ],
            max_relay_rounds=0,
        )
        await self.host.send_user_message(g0["id"], text="TURN_1")
        await wait_until(lambda: self._agent_reply_count(g0["id"]) == 2)
        await asyncio.sleep(0.1)
        # Still 2 replies (no auto-relay!)
        self.assertEqual(self._agent_reply_count(g0["id"]), 2)

        # Now send TURN_2 -> Alpha MUST see Beta's TURN_1 reply in its TURN_2 prompt!
        await self.host.send_user_message(g0["id"], text="TURN_2")
        await wait_until(lambda: self._agent_reply_count(g0["id"]) == 4)
        a_t2_prompt = next(c["prompt"] for c in self.srv_a.admit_calls if "TURN_2" in c["prompt"])
        self.assertIn("FROM_Remote B_T1", a_t2_prompt)

        # Part B: 3 fast/slow members with max_relay_rounds=1 -> strictly bounded by wave budget!
        async def fast_resp(srv, exec_sid, did, rid, prompt):
            return f"fast_{srv.server_name}_{rid}"

        async def slow_resp(srv, exec_sid, did, rid, prompt):
            await asyncio.sleep(0.08)
            return f"slow_{srv.server_name}_{rid}"

        self.srv_a.response_handler = fast_resp
        self.srv_b.response_handler = fast_resp
        self.srv_hub_local.response_handler = slow_resp

        g3 = await self.host.create_group(
            title="Three Members Bounded",
            members=[
                {"server_identity": "srv-a", "session_id": "sess_a1"},
                {"server_identity": "srv-b", "session_id": "sess_b1"},
                {"server_identity": "srv-hub", "session_id": "sess_h1"},
            ],
            max_relay_rounds=1,
        )
        await self.host.send_user_message(g3["id"], text="Discuss!")
        # Wait until wave settles (all active_members clear and replies finish)
        await wait_until(lambda: self._agent_reply_count(g3["id"]) >= 4, timeout=4.0)
        await asyncio.sleep(0.25)
        snap3 = await self.host.get_group(g3["id"])
        agent_events = [e for e in snap3["events"] if e["type"] == "group_agent_message"]
        round0 = [e for e in agent_events if e["relay_round"] == 0]
        round1 = [e for e in agent_events if e["relay_round"] == 1]
        round2_plus = [e for e in agent_events if e["relay_round"] >= 2]
        self.assertEqual(len(round0), 3)
        self.assertLessEqual(len(round1), 3)  # Bounded by per-(wave, membership, round) AND whole-wave budget!
        self.assertEqual(len(round2_plus), 0)

    def _agent_reply_count(self, group_id: str) -> int:
        row = self.host.db.conn.execute(
            "SELECT COUNT(*) FROM group_events WHERE group_id = ? AND type = 'group_agent_message'",
            (group_id,),
        ).fetchone()
        return int(row[0])


class AgentServerGroupChatHttpAndWsTests(unittest.TestCase):
    """End-to-end HTTP + WebSocket tests against real agent_server.app with isolated STATE_DIR."""

    @classmethod
    def setUpClass(cls) -> None:
        cls._tmpdir = tempfile.TemporaryDirectory()
        cls._cfgdir = tempfile.TemporaryDirectory()
        keys = (
            "AGENTSDOCK_STATE_DIR",
            "AGENTS_SERVER_CONFIG_DIR",
            "AGENTSDOCK_AGENT_TOKEN",
            "AGENT_TOKEN",
            "DEFAULT_CWD",
        )
        cls._prev_env = {k: os.environ.get(k) for k in keys}
        os.environ["AGENTSDOCK_STATE_DIR"] = cls._tmpdir.name
        os.environ["AGENTS_SERVER_CONFIG_DIR"] = cls._cfgdir.name
        os.environ["AGENTSDOCK_AGENT_TOKEN"] = "test-group-secret-token"
        os.environ["DEFAULT_CWD"] = cls._tmpdir.name

        spec = importlib.util.spec_from_file_location("agent_server_group_test", SERVER_DIR / "agent_server.py")
        assert spec and spec.loader
        mod = importlib.util.module_from_spec(spec)
        sys.modules["agent_server_group_test"] = mod
        spec.loader.exec_module(mod)
        cls.srv = mod
        assert mod.STATE_DIR.resolve() == Path(cls._tmpdir.name).resolve(), (
            f"Expected isolated STATE_DIR={cls._tmpdir.name}, got {mod.STATE_DIR}"
        )
        cls.headers = {"Authorization": "Bearer test-group-secret-token"}
        cls.admin_headers = {"X-AgentsDock-Token": "test-group-secret-token"}

    @classmethod
    def tearDownClass(cls) -> None:
        for k, v in cls._prev_env.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        cls._cfgdir.cleanup()
        cls._tmpdir.cleanup()

    def test_health_capability_purpose_policy_hidden_context_and_ws_catchup(self) -> None:
        srv = self.srv
        # 1. Verify purpose policies deny Jobs, Emergency, Team read/send/mail for group dispatches
        self.assertFalse(srv.provider_turn_may_raise_emergency(group_chats.DISPATCH_PURPOSE))
        self.assertFalse(srv.provider_turn_may_manage_jobs(group_chats.DISPATCH_PURPOSE))
        self.assertFalse(srv.provider_turn_may_read_team(group_chats.DISPATCH_PURPOSE))
        self.assertFalse(srv.provider_turn_may_send_team(group_chats.DISPATCH_PURPOSE))
        self.assertFalse(srv.provider_turn_may_send_team_mail(group_chats.DISPATCH_PURPOSE, "/mail server a hi"))

        async def fake_admit_turn(session_id: str, req) -> dict:
            run_id = f"run_mock_{req.client_request_id[-6:]}"
            await srv.append_event(session_id, "turn_started", {
                "run_id": run_id,
                "purpose": req.purpose,
                "group_dispatch_id": req.client_request_id,
            })
            await srv.append_turn_finished_event(session_id, {
                "run_id": run_id,
                "purpose": req.purpose,
                "group_dispatch_id": req.client_request_id,
                "result_text": f"Mock reply for {session_id[:6]}",
                "exit_code": 0,
                "is_error": False,
            })
            return {"run_id": run_id, "queued": False}

        with patch.object(srv, "admit_turn", side_effect=fake_admit_turn), TestClient(srv.app) as client:
            # 2. Health advertises group_chats_v1
            h = client.get("/api/health", headers=self.headers)
            self.assertEqual(h.status_code, 200)
            cap = h.json()["capabilities"]["group_chats_v1"]
            self.assertTrue(cap["available"])
            self.assertEqual(cap["version"], 1)
            self.assertEqual(cap["dispatch_protocol"], 1)

            # 3. Create real local member session
            c_res = client.post("/api/sessions", headers=self.headers, json={
                "title": "Local Member 1",
                "folder": "General",
                "backend": "claude",
            })
            self.assertEqual(c_res.status_code, 200)
            member_sid = c_res.json()["session"]["id"]

            # 4. Create group chat and send message
            g_res = client.post("/api/group-chats", headers=self.headers, json={
                "title": "Integration Group",
                "folder": "General",
                "members": [{"server_identity": h.json()["server_identity"], "session_id": member_sid}],
                "max_relay_rounds": 0,
            })
            self.assertEqual(g_res.status_code, 200)
            group_id = g_res.json()["group"]["id"]

            m_res = client.post(f"/api/group-chats/{group_id}/messages", headers=self.headers, json={
                "text": "Hello real HTTP group!",
                "client_request_id": "http-msg-1",
            })
            self.assertEqual(m_res.status_code, 200)

            # Poll GET /api/group-chats/{id} until agent reply appears
            detail = None
            for _ in range(50):
                detail = client.get(f"/api/group-chats/{group_id}", headers=self.headers).json()
                if any(e["type"] == "group_agent_message" for e in detail["events"]):
                    break
                import time
                time.sleep(0.05)
            assert detail is not None
            agent_msgs = [e for e in detail["events"] if e["type"] == "group_agent_message"]
            self.assertEqual(len(agent_msgs), 1)
            self.assertIn("Mock reply", agent_msgs[0]["text"])

            # 5. Hidden _group_chat_internal execution session is invisible to public APIs!
            internal_sids = [
                sid for sid, s in srv.STORE.sessions.items()
                if s.get("_group_chat_internal")
            ]
            self.assertEqual(len(internal_sids), 1)
            exec_sid = internal_sids[0]
            self.assertNotEqual(exec_sid, member_sid)
            listed_ids = [s["id"] for s in client.get("/api/sessions", headers=self.headers).json()["sessions"]]
            self.assertIn(member_sid, listed_ids)
            self.assertNotIn(exec_sid, listed_ids)
            searched_ids = [c["id"] for c in client.get("/api/chats/search", headers=self.headers).json()["chats"]]
            self.assertNotIn(exec_sid, searched_ids)
            self.assertEqual(client.get(f"/api/sessions/{exec_sid}", headers=self.headers).status_code, 404)
            self.assertEqual(client.post(f"/api/sessions/{exec_sid}/turns", headers=self.headers, json={"prompt": "hi"}).status_code, 404)
            self.assertEqual(client.post(f"/api/sessions/{exec_sid}/stop", headers=self.headers).status_code, 404)

            # 6. WS /api/group-chats/{id}/events?after=1 catches up missed events cleanly!
            with client.websocket_connect(
                f"/api/group-chats/{group_id}/events?after=1",
                headers=self.headers,
                subprotocols=["agentsdock-events-v1"],
            ) as ws:
                received = []
                while True:
                    pkt = ws.receive_json()
                    received.append(pkt)
                    if pkt["type"] == "group_state":
                        break
                evt_types = [p["event"]["type"] for p in received if p["type"] == "group_event"]
                self.assertIn("group_user_message", evt_types)
                self.assertIn("group_agent_message", evt_types)

            # 7. Legacy remote without group_chats_v1 is rejected with 409
            fake_legacy_end = srv.cross_server_mail.RemoteEnd(
                None, SimpleNamespace(id="r-old", name="Old Box", hidden=False), "srv-old",
                group_chats_supported=False,
            )
            with patch.object(srv.CROSS_SERVER_RELAY, "ends", return_value={
                h.json()["server_identity"]: srv.LOCAL_CROSS_SERVER_END,
                "srv-old": fake_legacy_end,
            }), patch.object(srv.REMOTE_SERVERS, "probe_health", return_value={"capabilities": {}}):
                bad_res = client.post(f"/api/group-chats/{group_id}/members", headers=self.headers, json={
                    "members": [{"server_identity": "srv-old", "session_id": "sess_old_1"}],
                })
                self.assertEqual(bad_res.status_code, 409)
                self.assertIn("group_chats_v1", bad_res.json()["detail"])


if __name__ == "__main__":
    unittest.main()
