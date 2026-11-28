"""Exercise the Antigravity CLI's ACP contract through the guarded subprocess, Stop, history, copies and rewind."""
import asyncio
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import sys
import tempfile
import unittest
from unittest.mock import AsyncMock, patch
from uuid import uuid4

import agent_server as server
import gemini_agent_client as gemini
import gemini_history


# An `agy` that speaks ACP over stdio and keeps conversations in the store layout the server reads.
CLI = r'''#!PYTHON
import json, os, sqlite3, sys, threading, uuid
from datetime import datetime, timezone
from pathlib import Path

STORE = Path(os.environ["HOME"]) / ".gemini/antigravity-cli"
LOG = Path(os.environ["HOME"]) / "agy-calls.jsonl"
args = sys.argv[1:]

def log(**fields):
    with LOG.open("a") as f:
        f.write(json.dumps(fields) + "\n")

def db(cid):
    return STORE / "conversations" / (cid + ".db")

if args == ["--version"]:
    print("1.5.19"); sys.exit(0)
if args == ["acp", "--help"]:
    print("  --disable-telemetry  If true, disable telemetry", file=sys.stderr); sys.exit(0)
if args == ["models"]:
    print("Fetching available models...")
    for line in ("gemini-4-argon-high\tGemini 4 Argon (High)", "gemini-4-argon-low\tGemini 4 Argon (Low)",
                 "gemini-4-neon-high\tGemini 4 Neon (High)", "gemini-3.1-pro-high\tGemini 3.1 Pro (High)"):
        print(line)
    sys.exit(0)
if args[:3] == ["conversations", "clean", "--yes"]:
    for cid in args[3:]:
        db(cid).unlink(missing_ok=True)
        log(clean=cid)
    sys.exit(0)
assert args[:2] == ["acp", "--disable-telemetry"], args
log(argv=args, key=os.environ.get("GEMINI_API_KEY"), base=os.environ.get("GOOGLE_GEMINI_BASE_URL"))
lock = threading.Lock()
cancelled = threading.Event()
answers = {}
answered = {}

def send(message):
    with lock:
        sys.stdout.write(json.dumps(message) + "\n"); sys.stdout.flush()

def update(sid, **fields):
    send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": fields}})

def create(cid, cwd):
    (STORE / "conversations").mkdir(parents=True, exist_ok=True)
    con = sqlite3.connect(db(cid))
    con.executescript("CREATE TABLE trajectory_meta (trajectory_id text PRIMARY KEY, cascade_id text);"
                      "CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer, payload text);"
                      "CREATE TABLE executor_metadata (idx integer PRIMARY KEY, data blob);"
                      "CREATE TABLE fixture (cwd text);")
    con.execute("INSERT INTO trajectory_meta VALUES (?, ?)", (str(uuid.uuid4()), cid))
    con.execute("INSERT INTO fixture VALUES (?)", (cwd,))
    con.commit(); con.close()

def record(cid, user, text):
    con = sqlite3.connect(db(cid))
    (n,) = con.execute("SELECT count(*) FROM steps").fetchone()
    con.execute("INSERT INTO steps VALUES (?, ?, ?)", (n, 14 if user else 15, text))
    if user:
        (turns,) = con.execute("SELECT count(*) FROM executor_metadata").fetchone()
        con.execute("INSERT INTO executor_metadata VALUES (?, x'00')", (turns,))
    con.commit(); con.close()

def stored(cid, query):
    con = sqlite3.connect(db(cid))
    try:
        return con.execute(query).fetchall()
    finally:
        con.close()

def prompt(rid, sid, text):
    mode = text.split("[Current user prompt]\n")[-1].splitlines()[0]
    record(sid, True, text)
    usage = {"inputTokens": 15, "outputTokens": 8, "cachedReadTokens": 3, "totalTokens": 23}
    reply = "A"
    if mode == "failure":
        send({"jsonrpc": "2.0", "id": rid, "error": {"code": -32000,
              "message": "The NVIDIA Inference Hub budget for this credential is exhausted. SECRET"}})
        return
    if mode == "thought-tool":
        update(sid, sessionUpdate="agent_thought_chunk", content={"type": "text", "text": "**Plan** read"})
        update(sid, sessionUpdate="agent_thought_chunk", content={"type": "text", "text": "ing it"})
        update(sid, sessionUpdate="tool_call", toolCallId="call_1", name="run_command", title="cat x", kind="execute",
               status="in_progress", rawInput={"CommandLine": "cat x"})
        update(sid, sessionUpdate="tool_call_update", toolCallId="call_1", status="completed",
               rawOutput={"output": "x-content", "exit_code": 0})
    if mode == "wait":
        update(sid, sessionUpdate="tool_call", toolCallId="call_w", name="run_command", status="in_progress",
               rawInput={"CommandLine": "sleep"})
        Path("child.pid").write_text(str(os.getpid()))
        while not cancelled.wait(0.01) and not Path("continue").exists():
            pass
        if cancelled.is_set():
            log(cancelled=sid)
            update(sid, sessionUpdate="tool_call_update", toolCallId="call_w", status="failed", rawOutput={"output": ""})
            send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "cancelled", "usage": usage}})
            return
        update(sid, sessionUpdate="tool_call_update", toolCallId="call_w", status="completed", rawOutput={"output": "", "exit_code": 0})
    if mode == "permission":
        answered["perm"] = threading.Event()
        send({"jsonrpc": "2.0", "id": "perm", "method": "session/request_permission", "params": {
            "sessionId": sid, "toolCall": {"toolCallId": "call_p"},
            "options": [{"optionId": "allow", "kind": "allow_once"}, {"optionId": "deny", "kind": "reject_once"}]}})
        answered["perm"].wait(10)
        reply = "chose " + answers.get("perm", "nothing")
    if mode == "secret":
        key = os.environ["GEMINI_API_KEY"]
        for chunk in (" ", "A", key[:20], key[20:]):
            update(sid, sessionUpdate="agent_message_chunk", content={"type": "text", "text": chunk})
        record(sid, False, " A" + key)
        send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn", "usage": usage}})
        return
    if mode == "context":
        # What a resumed copy knows: whether its file names it, and the prompts it holds.
        reply = json.dumps([stored(sid, "SELECT cascade_id FROM trajectory_meta")[0][0] == sid,
                            stored(sid, "SELECT count(*) FROM steps WHERE step_type = 14")[0][0]])
    update(sid, sessionUpdate="agent_message_chunk", content={"type": "text", "text": reply})
    record(sid, False, reply)
    send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn", "usage": usage}})

for line in sys.stdin:
    message = json.loads(line)
    method, params, rid = message.get("method"), message.get("params") or {}, message.get("id")
    if method is None:
        outcome = message["result"]["outcome"]
        answers[rid] = outcome.get("optionId") or outcome["outcome"]
        answered[rid].set()
        continue
    log(method=method, params=params)
    def reply(result):
        send({"jsonrpc": "2.0", "id": rid, "result": result})
    if method == "initialize":
        reply({"protocolVersion": 1, "agentCapabilities": {"loadSession": True}})
    elif method == "authenticate":
        reply({})
    elif method == "session/new":
        cid = str(uuid.uuid4())
        create(cid, params["cwd"])
        reply({"sessionId": cid})
    elif method in ("session/resume", "session/load"):
        sid = params["sessionId"]
        if not db(sid).exists():
            send({"jsonrpc": "2.0", "id": rid, "error": {"code": -32000, "message": "Conversation not found"}})
            continue
        if method == "session/load":
            for step_type, payload in stored(sid, "SELECT step_type, payload FROM steps ORDER BY idx"):
                kind = "user_message_chunk" if step_type == 14 else "agent_message_chunk"
                update(sid, sessionUpdate=kind, content={"type": "text", "text": payload})
        reply({})
    elif method == "session/list":
        rows = []
        for path in sorted((STORE / "conversations").glob("*.db")):
            cid = path.stem
            first = stored(cid, "SELECT payload FROM steps WHERE step_type = 14 ORDER BY idx LIMIT 1")
            rows.append({"sessionId": cid, "cwd": stored(cid, "SELECT cwd FROM fixture")[0][0],
                         "title": first[0][0][:80] if first else "",
                         "updatedAt": datetime.fromtimestamp(path.stat().st_mtime, timezone.utc).isoformat().replace("+00:00", "Z")})
        reply({"sessions": rows})
    elif method in ("session/set_config_option", "session/set_mode", "session/close"):
        reply({})
    elif method == "session/prompt":
        threading.Thread(target=prompt, args=(rid, params["sessionId"], params["prompt"][0]["text"]), daemon=True).start()
    elif method == "session/cancel":
        cancelled.set()
'''


class GeminiRunnerTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.home = self.root / "home"
        self.home.mkdir()
        self.script = self.root / "agy"
        self.script.write_text(CLI.replace("#!PYTHON", "#!" + sys.executable))
        self.script.chmod(0o700)
        self.sid = "gemini-" + str(uuid4())
        self.session = {"id": self.sid, "backend": "gemini", "cwd": str(self.root),
                        "_gemini_executable": str(self.script), "_gemini_default_model": gemini.DEFAULT_MODEL}
        self.enterContext(patch.dict(os.environ, {"HOME": str(self.home)}))
        self.enterContext(patch.multiple(server, STATE_DIR=self.root / "state", SESSIONS_FILE=self.root / "sessions.json",
                                         CONFIG_ENV_FILE=self.root / "config/config.env", HUB_PROVIDER_INSTALL=None,
                                         AGY_BIN=str(self.script), ACTIVE={}, CURRENT_TURNS={}, BUSY_SESSIONS=set(),
                                         STOPPED_RUNS=set(), STOP_REQUESTS=set(), CROSS_CHAT_AUTHORITY_ROOT=self.root / "authority",
                                         CROSS_CHAT_CAPABILITIES={}, CROSS_CHAT=server.CrossChatStore(self.root / "cross-chat.sqlite"),
                                         QUEUED_TURNS={}, RUN_NOW_TURNS={}))
        self.enterContext(patch.object(server.STORE, "sessions", {self.sid: self.session}))
        await server.CROSS_CHAT.initialize()

    def run_turn(self, prompt, *, standalone=False, run_id=None):
        run_id = run_id or str(uuid4())
        server.BUSY_SESSIONS.add(self.sid)
        server.CURRENT_TURNS[self.sid] = {"run_id": run_id, "backend": "gemini", "prompt": prompt}
        task = asyncio.create_task(server.run_gemini(
            self.sid, run_id, prompt, self.session.copy(), self.root / "manifest.json",
            standalone_provider_context=standalone,
        ))
        return run_id, task

    def events(self, run_id):
        path = server.events_path(self.sid)
        if not path.exists():
            return []
        return [row for row in map(json.loads, path.read_text().splitlines()) if row.get("run_id") == run_id]

    def calls(self, method=None):
        path = self.home / "agy-calls.jsonl"
        rows = [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []
        return [row for row in rows if method is None or row.get("method") == method]

    async def wait_for_tool(self, run_id, task):
        for _ in range(500):
            if task.done():
                await task
                self.fail(str([e.get("message") for e in self.events(run_id) if e["type"] == "error"]))
            if any(e["type"] == "tool_started" for e in self.events(run_id)):
                return
            await asyncio.sleep(.01)
        self.fail("Antigravity test tool did not start")

    async def test_thoughts_text_tools_usage_and_native_resume(self):
        run, task = self.run_turn("thought-tool")
        await task
        events = self.events(run)
        kinds = [e["type"] for e in events]
        self.assertLess(kinds.index("reasoning_summary"), kinds.index("tool_started"))
        thought = next(e for e in events if e["type"] == "reasoning_summary")
        self.assertEqual((thought["text"], thought["phase"], thought["backend"]), ("**Plan** reading it", "summary", "gemini"))
        finished = next(e for e in events if e["type"] == "tool_finished")
        self.assertEqual((finished["output"], finished["exit_code"], finished["tool"]["name"]), ("x-content", 0, "run_command"))
        terminal = events[-1]
        self.assertEqual((terminal["type"], terminal["is_error"], terminal["result_text"]), ("turn_finished", False, "A"))
        self.assertEqual([terminal[k] for k in ("total_tokens", "input_tokens", "output_tokens", "cached_input_tokens")], [23, 15, 8, 3])
        started = next(e for e in events if e["type"] == "process_started")
        self.assertEqual(started["gemini_prompt_count"], 0)
        self.assertEqual(started["argv"][1:], ["acp", "--disable-telemetry", "--dangerously-skip-permissions"])
        native_id = self.session["gemini_session_id"]
        self.assertTrue(gemini_history.conversation_path(self.home, native_id).is_file())
        [launch] = [row for row in self.calls() if "argv" in row]
        self.assertTrue(launch["key"] and launch["base"].startswith("http://127.0.0.1:"))

        run, task = self.run_turn("ok")
        await task
        self.assertEqual(self.calls("session/resume")[-1]["params"]["sessionId"], native_id)
        self.assertEqual(next(e for e in self.events(run) if e["type"] == "process_started")["gemini_prompt_count"], 1)
        run, task = self.run_turn("ok", standalone=True)
        await task
        self.assertNotIn("gemini_prompt_count", next(e for e in self.events(run) if e["type"] == "process_started"))
        self.assertEqual(self.session["gemini_session_id"], native_id)

    async def test_a_chat_whose_conversation_the_cli_lacks_continues_in_a_new_one_with_its_history(self):
        legacy = str(uuid4())
        self.session["gemini_session_id"] = legacy
        run, task = self.run_turn("ok")
        await task
        self.assertFalse(self.events(run)[-1]["is_error"])
        self.assertFalse(self.calls("session/resume"))
        native_id = self.session["gemini_session_id"]
        self.assertNotEqual(native_id, legacy)
        self.assertEqual(next(e for e in self.events(run) if e["type"] == "process_started")["gemini_prompt_count"], 0)
        with closing(sqlite3.connect(gemini_history.conversation_path(self.home, native_id))) as db:
            (prompt,) = db.execute("SELECT payload FROM steps WHERE step_type = 14").fetchone()
        self.assertIn("[AgentsDock memory fork]", prompt)
        run, task = self.run_turn("ok")
        await task
        self.assertEqual(self.calls("session/resume")[-1]["params"]["sessionId"], native_id)

    async def test_permission_model_and_effort_reach_the_cli(self):
        self.session.update(model="gcp/google/gemini-4-argon", effort="high")
        for selected, mode, skip in ((None, "default", True), ("plan", "plan", False),
                                     ("accept_edits", "accept-edits", False), ("default", "default", False)):
            with self.subTest(selected=selected):
                self.session["gemini_permission_mode"] = selected
                run, task = self.run_turn("ok")
                await task
                argv = next(e["argv"] for e in self.events(run) if e["type"] == "process_started")
                self.assertEqual("--dangerously-skip-permissions" in argv, skip)
                self.assertEqual(self.calls("session/set_mode")[-1]["params"]["modeId"], mode)
                options = {row["params"]["configId"]: row["params"]["value"] for row in self.calls("session/set_config_option")[-2:]}
                self.assertEqual(options, {"model": "gemini-4-argon", "thought_level": "high"})

    async def test_an_action_that_asks_is_declined_outside_full_access(self):
        self.session["gemini_permission_mode"] = "default"
        run, task = self.run_turn("permission")
        await task
        self.assertEqual(self.events(run)[-1]["result_text"], "chose deny")

    async def test_a_gateway_token_split_across_chunks_is_redacted(self):
        run, task = self.run_turn("secret")
        await task
        text = [e for e in self.events(run) if e["type"] == "assistant_text"]
        self.assertEqual("".join(e["text"] for e in text), " A[redacted]")
        self.assertEqual(self.events(run)[-1]["result_text"], " A[redacted]")

    async def test_failure_reports_only_the_public_reason_and_keeps_retry(self):
        run, task = self.run_turn("failure")
        await task
        events = self.events(run)
        self.assertTrue(events[-1]["is_error"])
        self.assertIn("budget", events[-1]["message"])
        self.assertNotIn("SECRET", str(events))
        self.assertNotIn(self.sid, server.BUSY_SESSIONS)
        run, task = self.run_turn("ok")
        await task
        self.assertFalse(self.events(run)[-1]["is_error"])

    async def test_stop_cancels_the_turn_natively_and_cancellation_reaps_the_cli(self):
        for cancel in (False, True):
            run, task = self.run_turn("wait")
            try:
                await self.wait_for_tool(run, task)
                guard_pid = server.ACTIVE[self.sid]["pid"]
                cli_pid = int((self.root / "child.pid").read_text())
                if cancel:
                    task.cancel()
                    with self.assertRaises(asyncio.CancelledError):
                        await asyncio.wait_for(task, 8)
                else:
                    stop = await asyncio.wait_for(server.stop_turn(
                        self.sid, schedule_queue=False, cascade_codex_subagents=False, cascade_claude_subagents=False,
                    ), 8)
                    self.assertTrue(stop["stopped"])
                    await asyncio.wait_for(task, 8)
                    self.assertTrue(any(row.get("cancelled") for row in self.calls()))
            finally:
                if not task.done():
                    task.cancel()
                    await asyncio.gather(task, return_exceptions=True)
            events = self.events(run)
            terminal = [e for e in events if e["type"] == "turn_finished"]
            self.assertEqual(len(terminal), 1)
            self.assertTrue(terminal[0]["stopped"])
            self.assertFalse(terminal[0]["is_error"])
            self.assertEqual([e["tool_id"] for e in events if e["type"] in ("tool_started", "tool_finished")], ["call_w"] * 2)
            self.assertNotIn(self.sid, server.ACTIVE)
            self.assertNotIn(self.sid, server.BUSY_SESSIONS)
            for pid in (guard_pid, cli_pid):
                with self.assertRaises(ProcessLookupError):
                    os.kill(pid, 0)

    async def test_helper_authority_requires_exact_gemini_process_and_run(self):
        run = "run_" + uuid4().hex
        grant = await server.issue_cross_chat_capability(self.sid, run, [], actions={"publish"})
        self.assertTrue(grant)
        _, task = self.run_turn("wait", run_id=run)
        try:
            await self.wait_for_tool(run, task)
            [mcp] = self.calls("session/new")[-1]["params"]["mcpServers"]
            self.assertEqual(mcp["name"], gemini.MCP_SERVER_NAME)
            owner = server.ACTIVE[self.sid]["cursor_mcp_owner_token"]
            for token, run_id in (("wrong-owner", run), (owner, "different-run")):
                with self.assertRaises(server.ProviderToolError):
                    await server.provider_tool_capability_snapshot(
                        self.sid, run_id, backend="gemini", cursor_owner_token=token,
                    )
            path, _ = await server.provider_tool_capability_snapshot(
                self.sid, run, backend="gemini", cursor_owner_token=owner,
            )
            self.assertEqual(path, grant)
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)
        with self.assertRaises(server.ProviderToolError):
            await server.provider_tool_capability_snapshot(self.sid, run, backend="gemini", cursor_owner_token=owner)
        self.assertFalse(grant.exists())

    async def test_prebind_stop_does_not_deliver_prompt(self):
        run, task = self.run_turn("wait")
        server.STOPPED_RUNS.add(run)
        await asyncio.wait_for(task, 8)
        self.assertFalse((self.root / "child.pid").exists())
        self.assertTrue(self.events(run)[-1]["stopped"])

    async def test_history_import_and_picker_read_conversations_through_the_cli(self):
        self.session.update(memory_seed="PRIVATE MEMORY", system_prompt="PRIVATE INSTRUCTIONS")
        _, task = self.run_turn("original user message")
        await task
        provider_id = self.session["gemini_session_id"]
        source, items = await asyncio.to_thread(server.gemini_initial_history, provider_id, str(self.root))
        self.assertEqual(source, gemini_history.conversation_path(self.home, provider_id))
        self.assertEqual(items, [{"kind": "user", "text": "original user message"}, {"kind": "assistant", "text": "A"}])
        with (patch.object(server, "other_local_instance_provider_keys", return_value=set()),
              patch.object(server, "local_claude_session_candidates", return_value=[]),
              patch.object(server, "local_codex_session_candidates", return_value=[])):
            listed = await asyncio.to_thread(server.local_session_candidates, 50, set(), include_gemini=True)
            known = await asyncio.to_thread(server.local_session_candidates, 50, {("gemini", provider_id)}, include_gemini=True)
        [candidate] = [c for c in listed if c["backend"] == "gemini"]
        self.assertEqual((candidate["provider_session_id"], candidate["cwd"]), (provider_id, str(self.root)))
        # The CLI's title is the first prompt, which holds this server's context: it is not shown.
        self.assertEqual(candidate["label"], f"Antigravity chat {provider_id[:8]}")
        self.assertFalse([c for c in known if c["backend"] == "gemini"])

    async def test_a_fork_continues_a_copy_of_the_conversation(self):
        self.session.update(title="Parent", folder="General", gemini_permission_mode="plan")
        _, task = self.run_turn("ok")
        await task
        source = self.session["gemini_session_id"]
        store = server.SessionStore()
        store.sessions[self.sid] = self.session
        with patch.object(server, "STORE", store), patch.object(store, "save", AsyncMock()):
            forked = await server.fork_session(self.sid, server.ForkSessionRequest())
            child = store.sessions[forked["session"]["id"]]
        copy = child["gemini_session_id"]
        self.assertNotEqual(copy, source)
        self.assertEqual((child["session_id"], child["gemini_permission_mode"], child.get("memory_seed")), (copy, "plan", None))
        self.assertEqual((gemini_history.prompt_count(self.home, copy), gemini_history.prompt_count(self.home, source)), (1, 1))
        copied = [e for e in map(json.loads, server.events_path(child["id"]).read_text().splitlines()) if e["type"] == "turn_finished"]
        self.assertEqual([e["result_text"] for e in copied], ["A"])

    async def test_a_canvas_question_runs_in_a_copy_that_is_deleted_after_its_answer(self):
        _, task = self.run_turn("ok")
        await task
        source = self.session["gemini_session_id"]
        runtime = {"_executable": str(self.script), "_gemini_models": {gemini.DEFAULT_MODEL: ("Gemini 4 Argon", [])}}
        with patch.object(server, "ensure_runtime_available", AsyncMock(return_value=runtime)):
            answer = await server.CopiedSessionSideChat(self.sid).ask("context", history=[])
        # The copy names itself and holds the chat's prompt and the question.
        self.assertEqual(json.loads(answer["answer"]), [True, 2])
        [copy] = [row["clean"] for row in self.calls() if "clean" in row]
        self.assertNotEqual(copy, source)
        self.assertEqual(self.calls("session/resume")[-1]["params"]["sessionId"], copy)
        self.assertEqual(self.calls("session/set_mode")[-1]["params"]["modeId"], "default")
        self.assertFalse(gemini_history.conversation_path(self.home, copy).exists())
        self.assertFalse((gemini_history.store_dir(self.home) / "brain" / copy).exists())
        self.assertEqual(gemini_history.prompt_count(self.home, source), 1)


class GeminiRewindTests(unittest.TestCase):
    def setUp(self):
        self.home = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.source = str(uuid4())
        path = gemini_history.conversation_path(self.home, self.source)
        path.parent.mkdir(parents=True)
        with closing(sqlite3.connect(path)) as db, db:
            db.executescript("CREATE TABLE trajectory_meta (trajectory_id text PRIMARY KEY, cascade_id text);"
                             "CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer);"
                             "CREATE TABLE executor_metadata (idx integer PRIMARY KEY);")
            db.execute("INSERT INTO trajectory_meta VALUES ('t', ?)", (self.source,))
            # Three turns: a prompt, a tool step and an answer each.
            db.executemany("INSERT INTO steps VALUES (?, ?)", [(i, (14, 132, 15)[i % 3]) for i in range(9)])
            db.executemany("INSERT INTO executor_metadata VALUES (?)", [(0,), (1,), (2,)])
        (gemini_history.store_dir(self.home) / "brain" / self.source / "scratch").mkdir(parents=True)

    def test_a_copy_keeps_the_turns_before_the_cut_and_the_source_is_unchanged(self):
        copy = gemini_history.copy_conversation(self.home, self.source, turns=2)
        self.assertEqual(gemini_history.conversation_path(self.home, copy).stat().st_mode & 0o777, 0o600)
        with closing(sqlite3.connect(gemini_history.conversation_path(self.home, copy))) as db:
            self.assertEqual(db.execute("SELECT max(idx) FROM steps").fetchone(), (5,))
            self.assertEqual(db.execute("SELECT count(*) FROM executor_metadata").fetchone(), (2,))
            self.assertEqual(db.execute("SELECT cascade_id FROM trajectory_meta").fetchone(), (copy,))
        self.assertEqual((gemini_history.prompt_count(self.home, copy), gemini_history.prompt_count(self.home, self.source)), (2, 3))
        self.assertTrue((gemini_history.store_dir(self.home) / "brain" / copy / "scratch").is_dir())
        for turns in (0, 3):
            with self.assertRaises(ValueError):
                gemini_history.copy_conversation(self.home, self.source, turns=turns)
        self.assertEqual(sorted(p.stem for p in gemini_history.conversation_path(self.home, copy).parent.glob("*.db")),
                         sorted([self.source, copy]))

    def test_an_unknown_store_layout_is_refused_before_anything_is_copied(self):
        with closing(sqlite3.connect(gemini_history.conversation_path(self.home, self.source))) as db, db:
            db.execute("ALTER TABLE steps RENAME COLUMN step_type TO kind")
        with self.assertRaises(ValueError):
            gemini_history.copy_conversation(self.home, self.source)
        self.assertEqual(len(list(gemini_history.conversation_path(self.home, self.source).parent.glob("*.db"))), 1)

    def test_the_rewind_place_comes_from_the_run_record(self):
        sess = {"gemini_session_id": self.source}
        events = [{"type": "turn_started", "run_id": "a"}, {"type": "process_started", "backend": "gemini", "run_id": "a", "gemini_prompt_count": 0},
                  {"type": "turn_started", "run_id": "b"}, {"type": "process_started", "backend": "gemini", "run_id": "b", "gemini_prompt_count": 2},
                  {"type": "turn_started", "run_id": "c"}, {"type": "process_started", "backend": "gemini", "run_id": "c"}]

        async def place(index):
            return await server.gemini_rewind_turns("chat", sess, events, index)

        with patch.object(server, "runner_env", return_value={"HOME": str(self.home)}):
            self.assertEqual(asyncio.run(place(0)), 0)
            self.assertEqual(asyncio.run(place(2)), 2)
            with self.assertRaises(server.HTTPException) as unrecorded:
                asyncio.run(place(4))
            self.assertEqual(unrecorded.exception.detail["code"], "rewind_boundary_ambiguous")
            events[3]["gemini_prompt_count"] = 3
            with self.assertRaises(server.HTTPException) as moved:
                asyncio.run(place(2))
            self.assertEqual(moved.exception.detail["code"], "rewind_provider_unavailable")


class GeminiProtocolTests(unittest.TestCase):
    def test_models_listing_groups_levels_by_family(self):
        text = "Fetching available models...\ngemini-4-argon-high\tGemini 4 Argon (High)\ngemini-4-argon-low\tGemini 4 Argon (Low)\n" \
               "gemini-3.1-pro-high\tGemini 3.1 Pro (High)\nnot a model line\n"
        self.assertEqual(gemini.parse_models(text), {
            "gemini-4-argon": ("Gemini 4 Argon", [("high", "High"), ("low", "Low")]),
            "gemini-3.1-pro": ("Gemini 3.1 Pro", [("high", "High")]),
        })

    def test_a_repeated_or_invalid_tool_update_does_not_start_another_tool(self):
        turn = gemini.AcpTurn()
        started = {"sessionUpdate": "tool_call", "toolCallId": "c1", "name": "read_file", "status": "in_progress", "rawInput": {}}
        self.assertEqual([kind for kind, _ in turn.update(started)], ["tool_started"])
        self.assertEqual(turn.update({**started, "status": "pending"}), [])
        self.assertEqual([kind for kind, _ in turn.update({**started, "status": "completed"})], ["tool_finished"])
        self.assertEqual(turn.update({**started, "status": "completed"}), [])
        self.assertEqual(turn.open_calls(), {})
        with self.assertRaises(ValueError):
            turn.update({**started, "toolCallId": "bad id/"})


if __name__ == "__main__":
    unittest.main()
