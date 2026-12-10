import asyncio
from contextlib import contextmanager
import json
import os
from pathlib import Path
import sqlite3
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
from uuid import uuid4

import agent_server as server
import gemini_history


FAKE_RECOVERY_CLI = r'''
import json, os, pathlib, sqlite3, sys, uuid

home = pathlib.Path(os.environ["HOME"])
state_file = pathlib.Path(os.environ["FAKE_STATE"])
log_file = pathlib.Path(os.environ["FAKE_LOG"])

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def update(sid, **fields):
    send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": fields}})

def log_call(method, params):
    with log_file.open("a", encoding="utf-8") as f:
        f.write(json.dumps({"method": method, "params": params}) + "\n")

def db_path(sid):
    return home / ".gemini/antigravity-cli/conversations" / f"{sid}.db"

def ensure_db(sid):
    p = db_path(sid)
    p.parent.mkdir(parents=True, exist_ok=True)
    con = sqlite3.connect(p)
    try:
        con.execute("CREATE TABLE IF NOT EXISTS trajectory_meta (trajectory_id text PRIMARY KEY, cascade_id text)")
        con.execute("CREATE TABLE IF NOT EXISTS steps (idx integer PRIMARY KEY, step_type integer, payload text)")
        con.execute("CREATE TABLE IF NOT EXISTS executor_metadata (idx integer PRIMARY KEY)")
        con.execute("INSERT OR IGNORE INTO trajectory_meta VALUES (?, ?)", (str(uuid.uuid4()), sid))
        con.commit()
    finally:
        con.close()

def record_prompt(sid, text):
    ensure_db(sid)
    con = sqlite3.connect(db_path(sid))
    try:
        (nxt,) = con.execute("SELECT coalesce(max(idx) + 1, 0) FROM steps").fetchone()
        con.execute("INSERT INTO steps VALUES (?, 14, ?)", (nxt, text))
        (ex,) = con.execute("SELECT coalesce(max(idx) + 1, 0) FROM executor_metadata").fetchone()
        con.execute("INSERT INTO executor_metadata VALUES (?)", (ex,))
        con.commit()
    finally:
        con.close()

def next_attempt():
    count = int(state_file.read_text()) if state_file.exists() else 0
    count += 1
    state_file.write_text(str(count))
    return count

for line in sys.stdin:
    msg = json.loads(line)
    method, params, rid = msg.get("method"), msg.get("params") or {}, msg.get("id")
    log_call(method, params)
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}})
    elif method == "authenticate":
        send({"jsonrpc": "2.0", "id": rid, "result": {}})
    elif method == "session/new":
        cid = str(uuid.uuid4())
        ensure_db(cid)
        send({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": cid}})
    elif method == "session/resume":
        ensure_db(params["sessionId"])
        send({"jsonrpc": "2.0", "id": rid, "result": {}})
    elif method in ("session/set_config_option", "session/set_mode"):
        send({"jsonrpc": "2.0", "id": rid, "result": {}})
    elif method == "session/prompt":
        sid = params["sessionId"]
        text = params["prompt"][0]["text"]
        mode = os.environ["FAKE_MODE"]
        attempt = next_attempt()
        record_prompt(sid, text)
        usage = {"inputTokens": 10, "outputTokens": 5, "cachedReadTokens": 0, "totalTokens": 15}
        if mode == "transient_502_then_ok":
            if attempt == 1:
                update(sid, sessionUpdate="tool_call", toolCallId="c1", name="run_command", kind="execute",
                       status="in_progress", rawInput={"CommandLine": "echo step1"})
                update(sid, sessionUpdate="tool_call_update", toolCallId="c1", status="completed",
                       rawOutput={"output": "step1", "exit_code": 0})
                update(sid, sessionUpdate="agent_message_chunk", content={"type": "text", "text": "Waiting for benchmark.\n"})
                update(sid, sessionUpdate="agent_message_chunk", content={
                    "type": "text",
                    "text": "\n⚠ agent executor error: generating and executing: Error 502, Message: NVIDIA Inference Hub is unavailable., Status: , Details: []",
                })
                send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn", "usage": usage}})
            else:
                update(sid, sessionUpdate="agent_message_chunk", content={"type": "text", "text": "Recovered cleanly."})
                send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn", "usage": usage}})
        elif mode == "disconnect_then_ok":
            if attempt == 1:
                sys.exit(1)
            else:
                update(sid, sessionUpdate="agent_message_chunk", content={"type": "text", "text": "Back after disconnect."})
                send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn", "usage": usage}})
        elif mode == "permanent_400":
            update(sid, sessionUpdate="agent_message_chunk", content={
                "type": "text",
                "text": "\n⚠ agent executor error: generating and executing: Error 400, Message: NVIDIA Inference Hub rejected the Gemini request., Status: , Details: []",
            })
            send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn", "usage": usage}})
        elif mode == "always_502_no_progress":
            update(sid, sessionUpdate="agent_message_chunk", content={
                "type": "text",
                "text": "\n⚠ agent executor error: generating and executing: Error 502, Message: NVIDIA Inference Hub is unavailable., Status: , Details: []",
            })
            send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn", "usage": usage}})
        elif mode == "network_issue_then_ok":
            if attempt == 1:
                update(sid, sessionUpdate="agent_message_chunk", content={
                    "type": "text",
                    "text": "\n⚠ There was a network issue connecting to the server, please try again.",
                })
                send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn", "usage": usage}})
            else:
                update(sid, sessionUpdate="agent_message_chunk", content={"type": "text", "text": "Continued after network blip."})
                send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn", "usage": usage}})
        elif mode == "always_network_issue":
            update(sid, sessionUpdate="agent_message_chunk", content={
                "type": "text",
                "text": "\n⚠ There was a network issue connecting to the server, please try again.",
            })
            send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn", "usage": usage}})
'''


class GeminiSelfRecoveryTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.tmp = TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.home = self.root / "home"
        self.home.mkdir()
        self.cli = self.root / "fake_agy.py"
        self.cli.write_text("#!" + sys.executable + "\n" + FAKE_RECOVERY_CLI, encoding="utf-8")
        self.cli.chmod(0o755)
        self.state_file = self.root / "attempt.txt"
        self.log_file = self.root / "calls.jsonl"
        self.sid = f"sess_gemini_recover_{uuid4().hex[:8]}"
        self.session = {
            "id": self.sid,
            "backend": server.BACKEND_GEMINI,
            "cwd": str(self.root),
            "_gemini_executable": str(self.cli),
            "_gemini_default_model": "gemini-4-neon",
            "_gemini_default_effort": "xhigh",
            "_gemini_isolated_app_data": False,
        }
        server.STORE.sessions[self.sid] = dict(self.session)
        self.addCleanup(server.STORE.sessions.pop, self.sid, None)
        self.captured_events: list[dict] = []

        async def fake_append_event(session_id, event_type, payload=None, **kwargs):
            if session_id == self.sid:
                self.captured_events.append({"type": event_type, **(payload or {})})
            return {"seq": len(self.captured_events), "type": event_type, **(payload or {})}

        async def fake_finalize(session_id, run_id, *, stopped=False, payload=None):
            if session_id == self.sid:
                self.captured_events.append({"type": "turn_finished", "stopped": stopped, **(payload or {})})
            server.ACTIVE.pop(session_id, None)
            server.BUSY_SESSIONS.discard(session_id)
            server.CURRENT_TURNS.pop(session_id, None)
            server.STOP_REQUESTS.discard(session_id)
            server.STOPPED_RUNS.discard(run_id)

        self.addCleanup(server.ACTIVE.pop, self.sid, None)
        self.addCleanup(server.BUSY_SESSIONS.discard, self.sid)
        self.addCleanup(server.CURRENT_TURNS.pop, self.sid, None)
        self.addCleanup(server.STOP_REQUESTS.discard, self.sid)

        async def fake_open_access(resources):
            return {"port": 9, "accessToken": "tok-test"}

        async def fake_persist_provider(session_id, run_id, backend, native_id, *, cwd=None, **kwargs):
            if session_id in server.STORE.sessions:
                server.STORE.sessions[session_id]["gemini_session_id"] = native_id
                server.STORE.sessions[session_id]["gemini_session_cwd"] = cwd
            return True

        self.patches = [
            patch.object(Path, "home", return_value=self.home),
            patch.object(server, "append_event", side_effect=fake_append_event),
            patch.object(server, "finalize_owned_turn_finished", side_effect=fake_finalize),
            patch.object(server, "open_gemini_turn_access", side_effect=fake_open_access),
            patch.object(server, "persist_run_provider_session", side_effect=fake_persist_provider),
            patch.object(server, "capture_git_baseline", return_value=None),
            patch.object(server, "collect_manifest", return_value=None),
            patch.object(server, "finish_reasoning_summary_stream", return_value=None),
            patch.object(server, "gemini_reasoning_event", return_value=None),
            patch.object(server, "mark_provider_turn_ready", return_value=None),
            patch.object(server, "turn_slot_is_owned", return_value=True),
            patch.object(server, "gemini_additional_directories", return_value=[]),
            patch.object(server.STORE, "save", return_value=None),
            patch.object(server, "GEMINI_PROVIDER_RETRY_WAITS_SECONDS", (0.01, 0.01)),
        ]
        for p in self.patches:
            p.start()
            self.addCleanup(p.stop)

    def _run_env(self, mode: str):
        return {
            **os.environ,
            "HOME": str(self.home),
            "FAKE_MODE": mode,
            "FAKE_STATE": str(self.state_file),
            "FAKE_LOG": str(self.log_file),
        }

    def _calls(self, method: str) -> list[dict]:
        if not self.log_file.exists():
            return []
        return [
            json.loads(line)["params"]
            for line in self.log_file.read_text(encoding="utf-8").splitlines()
            if json.loads(line)["method"] == method
        ]

    def test_default_turn_timeout_is_unbounded_and_classifier_distinguishes_transient_vs_permanent(self):
        self.assertEqual(server.GEMINI_TURN_TIMEOUT_SECONDS, 0.0)
        self.assertIsNotNone(server.gemini_transient_error_label(
            "Progress update.\n⚠ agent executor error: generating and executing: Error 502, Message: NVIDIA Inference Hub is unavailable., Status: , Details: []",
            require_executor_prefix=True,
        ))
        self.assertIsNotNone(server.gemini_transient_error_label(
            "⚠ agent executor error: generating and executing: Error 429, Message: NVIDIA Inference Hub is rate limited.",
            require_executor_prefix=True,
        ))
        self.assertEqual(
            server.gemini_transient_error_label(
                "Implemented gRPC hooks.\n⚠ There was a network issue connecting to the server, please try again.",
                require_executor_prefix=True,
            ),
            "a network issue connecting to the provider server",
        )
        self.assertEqual(
            server.gemini_transient_error_label(
                "⚠ Our servers are experiencing high traffic right now, please try again in a minute.",
                require_executor_prefix=True,
            ),
            "high provider server traffic",
        )
        self.assertEqual(
            server.gemini_transient_error_label(
                "⚠ Limit of concurrent requests reached (10), try again later.",
                require_executor_prefix=True,
            ),
            "provider concurrent-request rate limiting",
        )
        # Ordinary prose (with or without leading ⚠) must never trigger a retry.
        self.assertIsNone(server.gemini_transient_error_label(
            "I saw Error 502 from NVIDIA Inference Hub earlier and fixed the retry logic.",
            require_executor_prefix=True,
        ))
        self.assertIsNone(server.gemini_transient_error_label(
            "I saw There was a network issue connecting to the server, please try again. in the screenshot.",
            require_executor_prefix=True,
        ))
        self.assertIsNone(server.gemini_transient_error_label(
            "⚠ Note: the CI run hit a timeout earlier and still needs investigation.",
            require_executor_prefix=True,
        ))
        # Permanent errors must never trigger retries.
        for permanent in (
            "⚠ agent executor error: generating and executing: Error 400, Message: NVIDIA Inference Hub rejected the Gemini request.",
            "⚠ agent executor error: generating and executing: Error 422, Message: The NVIDIA Inference Hub budget for this credential is exhausted.",
            "⚠ agent executor error: expected tool step at index 464, got CORTEX_STEP_TYPE_SYSTEM_MESSAGE",
            "⚠ agent executor error: generating and executing: failed to build generate content request: tool call id call_1 not found in map",
        ):
            self.assertIsNone(server.gemini_transient_error_label(permanent, require_executor_prefix=True), permanent)

    async def _run_turn(self, mode: str, prompt: str, *, run_id: str | None = None) -> str:
        run_id = run_id or f"run_{uuid4().hex[:8]}"
        manifest = self.root / "manifest.json"
        server.BUSY_SESSIONS.add(self.sid)
        server.CURRENT_TURNS[self.sid] = {"run_id": run_id, "backend": server.BACKEND_GEMINI, "prompt": prompt}
        with patch.object(server, "agent_runner_env", return_value=self._run_env(mode)):
            await server.run_gemini(self.sid, run_id, prompt, dict(self.session), manifest)
        return run_id

    async def test_transient_executor_502_auto_recovers_and_continues_in_same_run(self):
        await self._run_turn("transient_502_then_ok", "Run GB300 benchmark")
        finished = [e for e in self.captured_events if e["type"] == "turn_finished"]
        self.assertEqual(len(finished), 1)
        self.assertFalse(finished[0]["is_error"])
        self.assertIn("Recovered cleanly.", finished[0]["result_text"])
        self.assertNotIn("agent executor error", finished[0]["result_text"])
        assistant_texts = [e.get("text", "") for e in self.captured_events if e["type"] == "assistant_text"]
        self.assertTrue(any("Waiting for benchmark." in t for t in assistant_texts))
        self.assertTrue(any("Recovered cleanly." in t for t in assistant_texts))
        self.assertFalse(any("agent executor error" in t for t in assistant_texts))
        self.assertFalse([e for e in self.captured_events if e["type"] == "error"])
        notices = [e for e in self.captured_events if e["type"] == "reasoning_summary" and e.get("phase") == "commentary"]
        self.assertEqual(len(notices), 1)
        self.assertIn("502", notices[0]["text"])
        # Second attempt resumed the saved conversation and sent "go on" instead of duplicating the prompt.
        self.assertEqual(len(self._calls("session/resume")), 1)
        prompts = [p["prompt"][0]["text"] for p in self._calls("session/prompt")]
        self.assertEqual(len(prompts), 2)
        self.assertIn("Run GB300 benchmark", prompts[0])
        self.assertTrue(prompts[1].rstrip().endswith("go on"))

    async def test_unexpected_cli_disconnect_auto_recovers_in_same_run(self):
        await self._run_turn("disconnect_then_ok", "Continue edits")
        finished = [e for e in self.captured_events if e["type"] == "turn_finished"]
        self.assertEqual(len(finished), 1)
        self.assertFalse(finished[0]["is_error"])
        self.assertIn("Back after disconnect.", finished[0]["result_text"])
        self.assertEqual(len(self._calls("session/resume")), 1)

    async def test_permanent_executor_400_does_not_retry(self):
        await self._run_turn("permanent_400", "Bad request")
        self.assertEqual(len(self._calls("session/resume")), 0)
        self.assertEqual(len(self._calls("session/prompt")), 1)
        assistant_texts = [e.get("text", "") for e in self.captured_events if e["type"] == "assistant_text"]
        self.assertTrue(any("Error 400" in t for t in assistant_texts))

    async def test_retry_exhaustion_fails_cleanly_after_bounded_retries(self):
        await self._run_turn("always_502_no_progress", "Outage test")
        finished = [e for e in self.captured_events if e["type"] == "turn_finished"]
        self.assertEqual(len(finished), 1)
        self.assertTrue(finished[0]["is_error"])
        self.assertIn("2 retries in a row made no progress", finished[0]["message"])
        self.assertEqual(len(self._calls("session/prompt")), 3)
        assistant_texts = [e.get("text", "") for e in self.captured_events if e["type"] == "assistant_text"]
        self.assertFalse(any("agent executor error" in t for t in assistant_texts))

    async def test_network_issue_banner_auto_recovers_and_bounds_no_progress_retries(self):
        await self._run_turn("network_issue_then_ok", "Implement hybrid engine")
        finished = [e for e in self.captured_events if e["type"] == "turn_finished"]
        self.assertEqual(len(finished), 1)
        self.assertFalse(finished[0]["is_error"])
        self.assertIn("Continued after network blip.", finished[0]["result_text"])
        self.assertNotIn("network issue connecting to the server", finished[0]["result_text"])
        assistant_texts = [e.get("text", "") for e in self.captured_events if e["type"] == "assistant_text"]
        self.assertFalse(any("network issue connecting to the server" in t for t in assistant_texts))
        notices = [e for e in self.captured_events if e["type"] == "reasoning_summary" and e.get("phase") == "commentary"]
        self.assertEqual(len(notices), 1)
        self.assertIn("network issue", notices[0]["text"])
        self.assertEqual(len(self._calls("session/resume")), 1)
        prompts = [p["prompt"][0]["text"] for p in self._calls("session/prompt")]
        self.assertEqual(len(prompts), 2)
        self.assertTrue(prompts[1].rstrip().endswith("go on"))

        # Repeating the standalone network-issue banner without progress must NOT reset the retry counter.
        self.captured_events.clear()
        self.log_file.unlink(missing_ok=True)
        self.state_file.unlink(missing_ok=True)
        await self._run_turn("always_network_issue", "Outage network banner")
        finished2 = [e for e in self.captured_events if e["type"] == "turn_finished"]
        self.assertEqual(len(finished2), 1)
        self.assertTrue(finished2[0]["is_error"])
        self.assertIn("2 retries in a row made no progress", finished2[0]["message"])
        self.assertEqual(len(self._calls("session/prompt")), 3)

    async def test_stop_during_retry_backoff_aborts_immediately(self):
        run_id = f"run_{uuid4().hex[:8]}"
        server.BUSY_SESSIONS.add(self.sid)
        server.CURRENT_TURNS[self.sid] = {"run_id": run_id, "backend": server.BACKEND_GEMINI, "prompt": "Stop me"}
        with patch.object(server, "GEMINI_PROVIDER_RETRY_WAITS_SECONDS", (30.0,)), \
                patch.object(server, "agent_runner_env", return_value=self._run_env("always_502_no_progress")):
            task = asyncio.create_task(
                server.run_gemini(self.sid, run_id, "Stop me", dict(self.session), self.root / "manifest.json")
            )
            deadline = asyncio.get_running_loop().time() + 5.0
            while not any(e["type"] == "reasoning_summary" and e.get("phase") == "commentary" for e in self.captured_events):
                self.assertLess(asyncio.get_running_loop().time(), deadline)
                await asyncio.sleep(0.05)
            server.STOPPED_RUNS.add(run_id)
            await asyncio.wait_for(task, timeout=3.0)
        finished = [e for e in self.captured_events if e["type"] == "turn_finished"]
        self.assertEqual(len(finished), 1)
        self.assertTrue(finished[0]["stopped"])
        self.assertFalse(finished[0]["is_error"])
        self.assertEqual(len(self._calls("session/prompt")), 1)

    async def test_hub_transport_error_and_per_attempt_access_refresh_auto_recover(self):
        import hub_provider_auth

        opened_tokens: list[str] = []
        closed_tokens: list[str] = []
        access_step = 0

        async def flaky_open_access(resources):
            nonlocal access_step
            access_step += 1
            if access_step == 1:
                tok = "tok-attempt-1"
                opened_tokens.append(tok)
                resources.callback(closed_tokens.append, tok)
                return {"port": 91, "accessToken": tok}
            if access_step == 2:
                raise hub_provider_auth.HubTransportError(hub_provider_auth.FAILURE)
            tok = "tok-attempt-3"
            opened_tokens.append(tok)
            resources.callback(closed_tokens.append, tok)
            return {"port": 93, "accessToken": tok}

        with patch.object(server, "open_gemini_turn_access", side_effect=flaky_open_access):
            await self._run_turn("network_issue_then_ok", "Long remote task")

        finished = [e for e in self.captured_events if e["type"] == "turn_finished"]
        self.assertEqual(len(finished), 1)
        self.assertFalse(finished[0]["is_error"])
        self.assertIn("Continued after network blip.", finished[0]["result_text"])
        self.assertEqual(access_step, 3)
        self.assertEqual(opened_tokens, ["tok-attempt-1", "tok-attempt-3"])
        self.assertEqual(closed_tokens, ["tok-attempt-1", "tok-attempt-3"])
        notices = [e for e in self.captured_events if e["type"] == "reasoning_summary" and e.get("phase") == "commentary"]
        self.assertEqual(len(notices), 2)
        self.assertIn("network issue", notices[0]["text"])
        self.assertIn("Hub auth relay disconnect", notices[1]["text"])
        self.assertEqual(len(self._calls("session/resume")), 1)

        # Reachable Hub explicitly denying login (non-transport HubLoginError) must NOT retry.
        self.captured_events.clear()
        deny_calls = 0

        async def denied_open_access(resources):
            nonlocal deny_calls
            deny_calls += 1
            raise hub_provider_auth.HubLoginError("Hub denied credential")

        with patch.object(server, "open_gemini_turn_access", side_effect=denied_open_access):
            await self._run_turn("network_issue_then_ok", "Denied login")
        self.assertEqual(deny_calls, 1)
        finished_denied = [e for e in self.captured_events if e["type"] == "turn_finished"]
        self.assertEqual(len(finished_denied), 1)
        self.assertTrue(finished_denied[0]["is_error"])
        self.assertIn("Hub denied credential", finished_denied[0]["message"])

    def test_public_session_exports_pending_interaction_count_and_clears_when_zero(self):
        sess = {
            "id": "sess_pub_interact",
            "title": "Gemini Chat",
            "backend": server.BACKEND_GEMINI,
            "pending_interaction_count": 1,
            "needs_user_action": True,
        }
        mid = server.public_session(sess, summary=True)
        self.assertEqual(mid["pending_interaction_count"], 1)
        self.assertTrue(mid["needs_user_action"])

        sess["pending_interaction_count"] = 0
        sess["needs_user_action"] = False
        cleared = server.public_session(sess, summary=True)
        self.assertEqual(cleared["pending_interaction_count"], 0)
        self.assertFalse(cleared["needs_user_action"])


if __name__ == "__main__":
    unittest.main()
