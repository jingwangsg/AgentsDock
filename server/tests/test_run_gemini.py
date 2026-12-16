"""Exercise the Antigravity CLI's ACP contract through the guarded subprocess, Stop, history, copies and rewind."""
import asyncio
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import threading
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
if "--gemini-dir" in args and "--app-data-dir" in args:
    STORE = Path(args[args.index("--gemini-dir") + 1]) / args[args.index("--app-data-dir") + 1]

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
log(argv=args, key=os.environ.get("GEMINI_API_KEY"), base=os.environ.get("GOOGLE_GEMINI_BASE_URL"),
    coordinates=sorted(name for name in os.environ if name.startswith("AGENTSDOCK")))
lock = threading.Lock()
cancelled = threading.Event()
answers = {}
answered = {}
steer_lock = threading.Lock()
steer_state = {"rid": None, "sid": None, "notes": []}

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
    mode = text.split("[Current user prompt]\n")[-1].split("Question:\n")[-1].splitlines()[0]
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
    if mode == "steer-wait":
        with steer_lock:
            steer_state["rid"] = rid
            steer_state["sid"] = sid
            steer_state["notes"] = []
        update(sid, sessionUpdate="agent_thought_chunk", content={"type": "text", "text": "Pre-steer thought"})
        update(sid, sessionUpdate="tool_call", toolCallId="call_sw", name="run_command", status="in_progress",
               rawInput={"CommandLine": "sleep"})
        Path("steer_ready").write_text("1")
        while not cancelled.wait(0.01) and not Path("continue").exists():
            pass
        with steer_lock:
            final_rid = steer_state["rid"]
            notes = list(steer_state["notes"])
            steer_state["rid"] = None
            steer_state["sid"] = None
        if cancelled.is_set():
            log(cancelled=sid, steered_notes=notes)
            update(sid, sessionUpdate="tool_call_update", toolCallId="call_sw", status="failed", rawOutput={"output": ""})
            send({"jsonrpc": "2.0", "id": final_rid, "result": {"stopReason": "cancelled", "usage": usage}})
            return
        update(sid, sessionUpdate="tool_call_update", toolCallId="call_sw", status="completed", rawOutput={"output": "ok", "exit_code": 0})
        reply = "steered:" + ",".join(notes)
        update(sid, sessionUpdate="agent_message_chunk", content={"type": "text", "text": reply})
        record(sid, False, reply)
        send({"jsonrpc": "2.0", "id": final_rid, "result": {"stopReason": "end_turn", "usage": usage}})
        return
    if mode == "edit":
        # As the CLI reports a file tool: PascalCase arguments, and the file in ACP's locations.
        update(sid, sessionUpdate="tool_call", toolCallId="call_e", name="write_file", kind="edit", status="pending",
               locations=[{"path": str(Path.cwd() / "notes.txt")}], rawInput={"Path": "notes.txt", "Content": "new content\n"})
        # load-bearing: another size than the committed text. The turn's Git snapshot missed a rewrite of the same size
        # within a second of its baseline (5 of 60 tries, none with another size or after 1.1 s).
        Path("notes.txt").write_text("new content\n")
        update(sid, sessionUpdate="tool_call_update", toolCallId="call_e", status="completed", rawOutput="Wrote notes.txt")
    if mode == "split-texts":
        # A blank item, then two items that a thought splits, all before one tool.
        for kind, text in (("agent_message_chunk", "\n"), ("agent_thought_chunk", "Plan"), ("agent_message_chunk", "First."),
                           ("agent_thought_chunk", "More"), ("agent_message_chunk", "Second.")):
            update(sid, sessionUpdate=kind, content={"type": "text", "text": text})
        update(sid, sessionUpdate="tool_call", toolCallId="call_3", name="run_command", kind="execute",
               status="in_progress", rawInput={"CommandLine": "true"})
        update(sid, sessionUpdate="tool_call_update", toolCallId="call_3", status="completed", rawOutput={"output": "", "exit_code": 0})
        reply = "Third."
    if mode == "think-wait":
        update(sid, sessionUpdate="agent_thought_chunk", content={"type": "text", "text": "Pondering"})
        cancelled.wait(10)
        send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "cancelled", "usage": usage}})
        return
    if mode == "two-items":
        update(sid, sessionUpdate="agent_message_chunk", content={"type": "text", "text": "First."})
        update(sid, sessionUpdate="tool_call", toolCallId="call_2", name="run_command", kind="execute",
               status="in_progress", rawInput={"CommandLine": "true"})
        update(sid, sessionUpdate="tool_call_update", toolCallId="call_2", status="completed", rawOutput={"output": "", "exit_code": 0})
        reply = "Second."
    if mode.startswith("permission"):
        answered["perm"] = threading.Event()
        send({"jsonrpc": "2.0", "id": "perm", "method": "session/request_permission", "params": {
            "sessionId": sid, "toolCall": {"toolCallId": "call_p", "kind": mode.partition(":")[2] or "edit"},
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
    if mode.startswith("/goal"):
        # As the CLI: the answer that ends a goal ends with its marker; a long goal goes on.
        argument = mode[len("/goal"):].strip()
        if argument == "unsaved":
            db(sid).unlink()
            send({"jsonrpc": "2.0", "id": rid, "error": {"code": -32000, "message": "Model request failed."}})
            return
        reply = ("Cleared.\n\n<!-- GOAL_CANCELLED -->" if argument == "clear"
                 else "Working on it." if "long" in argument else "Done.\n\n<!-- GOAL_COMPLETE -->")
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
        # As the CLI: a conversation is found in the workspace it was started in.
        if not db(sid).exists() or stored(sid, "SELECT cwd FROM fixture")[0][0] != params.get("cwd"):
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
        text = params["prompt"][0]["text"]
        mode = text.split("[Current user prompt]\n")[-1].split("Question:\n")[-1].splitlines()[0]
        handed_off = False
        with steer_lock:
            if steer_state["rid"] is not None and steer_state["sid"] == params["sessionId"]:
                if mode == "reject-steer":
                    send({"jsonrpc": "2.0", "id": rid, "error": {
                        "code": -32000,
                        "message": "the running prompt is waiting for a permission or question answer; answer it or send session/cancel, then send this prompt again",
                    }})
                    handed_off = True
                else:
                    prev_rid = steer_state["rid"]
                    steer_state["rid"] = rid
                    steer_state["notes"].append(mode)
                    record(params["sessionId"], True, text)
                    send({"jsonrpc": "2.0", "id": prev_rid, "result": {"stopReason": "end_turn"}})
                    handed_off = True
        if not handed_off:
            threading.Thread(target=prompt, args=(rid, params["sessionId"], text), daemon=True).start()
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
        # load-bearing: an event's coalesced sessions.json write can land after a short test; join it before the
        # patches end and the directory is removed ("Directory not empty").
        self.addAsyncCleanup(server.STORE.flush_pending_save)
        await server.CROSS_CHAT.initialize()

    def conversation(self):
        """A conversation in the CLI's store."""
        native_id = str(uuid4())
        path = gemini_history.conversation_path(self.home, native_id)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.touch()
        return native_id

    def run_turn(self, prompt, *, standalone=False, run_id=None, session=None):
        run_id = run_id or str(uuid4())
        session = session or self.session
        server.BUSY_SESSIONS.add(session["id"])
        server.CURRENT_TURNS[session["id"]] = {"run_id": run_id, "backend": "gemini", "prompt": prompt}
        task = asyncio.create_task(server.run_gemini(
            session["id"], run_id, prompt, session.copy(), self.root / "manifest.json",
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
        for _ in range(1500):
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

    async def test_isolated_app_data_run_gemini_passes_flags_and_syncs_conversation_back(self):
        iso_session = {**self.session, "_gemini_isolated_app_data": True}
        server.STORE.sessions[self.sid] = iso_session
        run1, task1 = self.run_turn("ok", session=iso_session)
        await task1
        started1 = next(e for e in self.events(run1) if e["type"] == "process_started")
        self.assertIn("--gemini-dir", started1["argv"])
        self.assertIn("--app-data-dir", started1["argv"])
        native_id = iso_session["gemini_session_id"]
        self.assertTrue(gemini_history.conversation_path(self.home, native_id).is_file())
        self.assertEqual(gemini_history.prompt_count(self.home, native_id), 1)

        run2, task2 = self.run_turn("ok", session=iso_session)
        await task2
        self.assertEqual(self.calls("session/resume")[-1]["params"]["sessionId"], native_id)
        self.assertEqual(gemini_history.prompt_count(self.home, native_id), 2)

    async def test_a_chat_whose_conversation_the_cli_lacks_continues_in_a_new_one_with_its_history(self):
        legacy = str(uuid4())
        self.session.update(gemini_session_id=legacy, gemini_lineage=[str(uuid4())])
        await server.append_event(self.sid, "turn_started", {"run_id": "earlier", "prompt": "EARLIER-PROMPT"})
        for chunk in ("EARLIER-", "ANSWER"):
            await server.append_event(self.sid, "assistant_text", {"run_id": "earlier", "backend": "gemini", "delta": True,
                                                                    "item_id": "gemini-text-1", "text": chunk})

        def prompts(native_id):
            with closing(sqlite3.connect(gemini_history.conversation_path(self.home, native_id))) as db:
                return [row[0] for row in db.execute("SELECT payload FROM steps WHERE step_type = 14 ORDER BY idx")]

        failed = str(uuid4())
        await server.append_event(self.sid, "turn_started", {"run_id": failed, "prompt": "failure"})
        _, task = self.run_turn("failure", run_id=failed)
        await task
        self.assertTrue(self.events(failed)[-1]["is_error"])
        self.assertFalse(self.calls("session/resume"))
        native_id = self.session["gemini_session_id"]
        self.assertNotEqual(native_id, legacy)
        self.assertEqual(next(e for e in self.events(failed) if e["type"] == "process_started")["gemini_prompt_count"], 0)
        self.assertEqual(self.session["gemini_lineage"], [])
        # The first turn failed, so the next one gets the history again.
        run = str(uuid4())
        await server.append_event(self.sid, "turn_started", {"run_id": run, "prompt": "ok"})
        _, task = self.run_turn("ok", run_id=run)
        await task
        self.assertFalse(self.events(run)[-1]["is_error"])
        self.assertEqual(self.calls("session/resume")[-1]["params"]["sessionId"], native_id)
        first, second = prompts(native_id)
        for prompt in (first, second):
            self.assertIn("[AgentsDock memory fork]", prompt)
            self.assertIn("EARLIER-PROMPT", prompt)
            # A streamed answer is one item of the memory text.
            self.assertIn("\nAssistant:\nEARLIER-ANSWER\n", prompt)
        # The current message is the prompt, not also part of the memory text.
        self.assertNotIn("User:\nfailure", first.split("[Current user prompt]")[0])
        self.assertTrue(self.session["memory_seed_used"])
        _, task = self.run_turn("ok")
        await task
        self.assertNotIn("[AgentsDock memory fork]", prompts(native_id)[-1])
        # A rewind to the first turn leaves no conversation: the new one gets the history.
        self.session.update(gemini_session_id=None, session_id=None)
        _, task = self.run_turn("ok")
        await task
        self.assertIn("EARLIER-PROMPT", prompts(self.session["gemini_session_id"])[0])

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

    async def test_default_neon_xhigh_effort_and_hub_skills_directories_reach_the_cli(self):
        self.session.update(model=None, effort=None, _gemini_default_model="gemini-4-neon", _gemini_default_effort="xhigh")
        skills_root = server.STATE_DIR / "hub-antigravity-skills"
        (skills_root / ".agents" / "skills" / "hub-skill").mkdir(parents=True)
        (skills_root / ".agents" / "skills" / "hub-skill" / "SKILL.md").write_text("---\nname: hub-skill\n---\nhi\n")
        (skills_root / "manifest.json").write_text(json.dumps({"digest": "a" * 64, "count": 1, "skills": ["hub-skill"]}))
        run, task = self.run_turn("ok")
        await task
        options = {row["params"]["configId"]: row["params"]["value"] for row in self.calls("session/set_config_option")[-2:]}
        self.assertEqual(options, {"model": "gemini-4-neon", "thought_level": "xhigh"})
        new_params = self.calls("session/new")[-1]["params"]
        self.assertIn(str(skills_root.resolve()), new_params.get("additionalDirectories") or [])

    async def test_an_action_that_asks_is_declined_outside_full_access(self):
        self.session["gemini_permission_mode"] = "default"
        run, task = self.run_turn("permission:execute")
        await task
        self.assertEqual(self.events(run)[-1]["result_text"], "chose deny")

    async def test_streamed_text_reaches_the_digest_and_the_export_as_whole_items(self):
        await server.append_event(self.sid, "turn_started", {"run_id": "r", "prompt": "Hi"})
        for chunk in ("Hel", "lo", " there"):
            await server.append_event(self.sid, "assistant_text", {"run_id": "r", "backend": "gemini", "delta": True,
                                                                    "item_id": "gemini-text-1", "text": chunk})
        await server.append_event(self.sid, "turn_finished", {"run_id": "r", "backend": "gemini", "result_text": "Hello there"})
        pack = server.build_handoff_source_pack(self.sid)["source_pack"]
        self.assertEqual(pack.count("Assistant:"), 1)
        self.assertIn("Assistant:\nHello there", pack)
        markdown = (await server.export_session(self.sid, "markdown")).body.decode()
        self.assertEqual(markdown.count("Assistant"), 1)
        self.assertIn("Hello there", markdown)

    def test_a_legacy_model_id_reaches_clients_as_the_clis(self):
        self.assertEqual(server.public_session({"id": "a", "backend": "gemini", "model": "gcp/google/gemini-4-argon"})["model"],
                         "gemini-4-argon")
        self.assertIsNone(server.public_session({"id": "b", "backend": "gemini"})["model"])
        self.assertEqual(server.public_session({"id": "c", "backend": "opencode", "model": "gcp/google/x"})["model"], "gcp/google/x")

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

    async def test_a_file_the_cli_edits_is_in_the_turns_code_diff(self):
        git = ["git", "-c", "user.email=test@example.invalid", "-c", "user.name=test"]
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        (self.root / "notes.txt").write_text("old\n")
        subprocess.run([*git, "add", "notes.txt"], cwd=self.root, check=True)
        subprocess.run([*git, "commit", "-qm", "base"], cwd=self.root, check=True)
        run, task = self.run_turn("edit")
        await task
        finished = next(e for e in self.events(run) if e["type"] == "tool_finished")
        self.assertEqual(finished["output"], "Wrote notes.txt")
        [diff] = [e for e in self.events(run) if e["type"] == "code_diff"]
        self.assertIn("notes.txt", json.dumps(diff))

    async def test_a_thought_stopped_before_its_end_is_kept_as_partial(self):
        run, task = self.run_turn("think-wait")
        try:
            for _ in range(1500):
                if server.REASONING_SUMMARY_STREAMS.get(self.sid) or task.done():
                    break
                await asyncio.sleep(.01)
            stop = await asyncio.wait_for(server.stop_turn(
                self.sid, schedule_queue=False, cascade_codex_subagents=False, cascade_claude_subagents=False), 8)
            self.assertTrue(stop["stopped"])
            await asyncio.wait_for(task, 8)
        finally:
            if not task.done():
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)
        [thought] = [e for e in self.events(run) if e["type"] == "reasoning_summary"]
        self.assertEqual((thought["text"], thought.get("partial")), ("Pondering", True))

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

    async def test_stop_turn_lets_acp_cancel_exit_cleanly_without_forced_termination_and_search_chats_includes_cwd(self):
        run, task = self.run_turn("wait")
        try:
            await self.wait_for_tool(run, task)
            with patch.object(server, "terminate_process_tree", wraps=server.terminate_process_tree) as term:
                stop = await asyncio.wait_for(server.stop_turn(
                    self.sid, schedule_queue=False, cascade_codex_subagents=False, cascade_claude_subagents=False,
                ), 8)
                self.assertTrue(stop["stopped"])
                await asyncio.wait_for(task, 8)
            # Clean cancel lets the ACP process exit on its own instead of getting SIGTERM mid-flush.
            self.assertEqual(term.call_count, 0)
        finally:
            if not task.done():
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)

        # search_chats exposes each chat's working directory for remote New agent candidates.
        other_sid = "sess_no_cwd"
        self.session["cwd"] = str(self.root)
        with patch.dict(server.STORE.sessions, {self.sid: self.session, other_sid: {
            "id": other_sid, "title": "No CWD", "backend": "gemini", "folder": "General", "cwd": "",
        }}):
            listed = {item["id"]: item for item in (await server.search_chats(q="", limit=50, exclude_session_id=None))["chats"]}
        self.assertEqual(listed[self.sid]["cwd"], str(self.root))
        self.assertIsNone(listed[other_sid]["cwd"])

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
        source, items, goal = await asyncio.to_thread(server.gemini_initial_history, provider_id, str(self.root))
        self.assertEqual(source, gemini_history.conversation_path(self.home, provider_id))
        self.assertIsNone(goal)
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

    async def test_provider_history_is_not_imported_again_into_a_chat_with_its_own_turns(self):
        run = str(uuid4())
        await server.append_event(self.sid, "turn_started", {"run_id": run, "prompt": "ok"})
        _, task = self.run_turn("ok", run_id=run)
        await task
        before = server.events_path(self.sid).read_text()
        result = await server.import_session_history(self.session)
        self.assertEqual(result["imported"], 0)
        self.assertEqual(server.events_path(self.sid).read_text(), before)

    async def test_a_memory_fork_forked_before_its_first_turn_passes_its_history_on(self):
        self.session.update(title="Memory fork", memory_seed="SEED", memory_seed_used=False, memory_forked=True)
        await server.append_event(self.sid, "turn_started", {"run_id": "copied", "prompt": "PARENT-PROMPT", "forked": True})
        store = server.SessionStore()
        store.sessions[self.sid] = self.session
        with patch.object(server, "STORE", store), patch.object(store, "save", AsyncMock()):
            forked = await server.fork_session(self.sid, server.ForkSessionRequest())
            child = store.sessions[forked["session"]["id"]]
        self.assertIsNone(child.get("gemini_session_id"))
        self.assertIn("PARENT-PROMPT", child["memory_seed"])
        self.assertEqual((child["memory_seed_used"], child["memory_forked"]), (False, True))

    async def test_a_fork_cancelled_after_it_was_committed_keeps_its_conversation(self):
        _, task = self.run_turn("ok")
        await task
        store = server.SessionStore()
        store.sessions[self.sid] = self.session
        append = server.append_event

        async def cancelled_at_the_parents_marker(session_id, kind, *args, **kwargs):
            if kind == "session_forked":
                raise asyncio.CancelledError()
            return await append(session_id, kind, *args, **kwargs)

        with patch.object(server, "STORE", store), patch.object(store, "save", AsyncMock()), \
                patch.object(server, "append_event", cancelled_at_the_parents_marker):
            with self.assertRaises(asyncio.CancelledError):
                await server.fork_session(self.sid, server.ForkSessionRequest())
        [child] = [session for session in store.sessions.values() if session["id"] != self.sid]
        self.assertTrue(gemini_history.conversation_path(self.home, child["gemini_session_id"]).is_file())

    async def test_a_fork_continues_a_copy_of_the_conversation(self):
        self.session.update(title="Parent", folder="General", gemini_permission_mode="plan")
        run = str(uuid4())
        await server.append_event(self.sid, "turn_started", {"run_id": run, "prompt": "ok"})
        _, task = self.run_turn("ok", run_id=run)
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
        copied = list(map(json.loads, server.events_path(child["id"]).read_text().splitlines()))
        self.assertEqual([e["result_text"] for e in copied if e["type"] == "turn_finished"], ["A"])
        # The copy continues the parent's prompts, and each copied turn keeps its place in them.
        self.assertEqual(child["gemini_lineage"], [source])
        [turn] = [e for e in copied if e["type"] == "turn_started"]
        self.assertEqual((turn["gemini_conversation"], turn["gemini_prompt_count"]), ("", 0))

    async def test_a_canvas_question_runs_in_a_copy_that_is_deleted_after_its_answer(self):
        _, task = self.run_turn("ok")
        await task
        source = self.session["gemini_session_id"]
        runtime = {"_executable": str(self.script), "_gemini_families": {gemini.DEFAULT_MODEL: ("Gemini 4 Argon", [])}}
        with patch.object(server, "ensure_runtime_available", AsyncMock(return_value=runtime)):
            answer = await server.AntigravitySideChat(self.sid).ask("context", history=[])
            # The copy names itself and holds the chat's prompt and the question.
            self.assertEqual(json.loads(answer["answer"]), [True, 2])
            # A question can run commands: its process gets none of the chat's own coordinates.
            self.assertEqual([row["coordinates"] for row in self.calls() if "argv" in row][-1], [])
            [copy] = [row["clean"] for row in self.calls() if "clean" in row]
            self.assertNotEqual(copy, source)
            self.assertEqual(self.calls("session/resume")[-1]["params"]["sessionId"], copy)
            self.assertEqual(self.calls("session/set_mode")[-1]["params"]["modeId"], "default")
            self.assertFalse(gemini_history.conversation_path(self.home, copy).exists())
            self.assertFalse((gemini_history.store_dir(self.home) / "brain" / copy).exists())
            self.assertEqual(gemini_history.prompt_count(self.home, source), 1)
            with self.assertRaises(server.side_questions.SideQuestionError) as failed:
                await server.AntigravitySideChat(self.sid).ask("failure", history=[])
        self.assertEqual(failed.exception.status_code, 503)
        conversations = gemini_history.conversation_path(self.home, source).parent
        self.assertEqual(sorted(path.stem for path in conversations.glob("*.db")), [source])
        # Each copy was recorded while it existed, and is forgotten.
        self.assertEqual(server.SIDE_QUESTIONS.synced.store.recorded_copies("gemini"), [])

    async def test_canvas_comment_runtime_is_applied_only_to_the_antigravity_copy(self):
        self.session.update(model="gemini-4-neon", effort="high", gemini_permission_mode="accept_edits")
        _, task = self.run_turn("ok")
        await task
        diagnostic = {"_executable": str(self.script), "_gemini_families": {"gemini-4-neon": ("Neon", [("xhigh", "XHigh")])}}
        with patch.object(server, "ensure_runtime_available", AsyncMock(return_value=diagnostic)):
            for mode, runtime, model, effort, permission in (
                ("ask", {"model": "gemini-4-argon", "effort": "low"}, "gemini-4-argon", "low", "default"),
                ("edit", {"model": None, "effort": None}, "gemini-4-neon", "xhigh", "accept-edits"),
            ):
                handle = await server.create_canvas_comment_side_chat(self.sid)
                await handle.ask(self.comment(mode), history=[], runtime=runtime)
                options = {row["params"]["configId"]: row["params"]["value"] for row in self.calls("session/set_config_option")[-2:]}
                self.assertEqual(options, {"model": model, "thought_level": effort})
                self.assertEqual(self.calls("session/set_mode")[-1]["params"]["modeId"], permission)
                self.assertEqual((self.session["model"], self.session["effort"]), ("gemini-4-neon", "high"))

    async def test_a_canvas_question_reads_and_runs_commands_but_edits_nothing(self):
        _, task = self.run_turn("ok")
        await task
        runtime = {"_executable": str(self.script), "_gemini_families": {gemini.DEFAULT_MODEL: ("Gemini 4 Argon", [])}}
        with patch.object(server, "ensure_runtime_available", AsyncMock(return_value=runtime)):
            for kind, chosen in (("execute", "allow"), ("read", "allow"), ("edit", "deny"), ("other", "deny")):
                with self.subTest(kind=kind):
                    answer = await server.AntigravitySideChat(self.sid).ask(f"permission:{kind}", history=[])
                    self.assertEqual(answer["answer"], f"chose {chosen}")
            # The text before a tool and the text after it stay two paragraphs.
            answer = await server.AntigravitySideChat(self.sid).ask("two-items", history=[])
            self.assertEqual(answer["answer"], "First.\n\nSecond.")
            # An edit request is answered as the chat's turns are: outside full access an action that asks is declined.
            self.session["gemini_permission_mode"] = "default"
            answer = await server.AntigravitySideChat(self.sid).ask("permission:execute", history=[], edit=True)
            self.assertEqual(answer["answer"], "chose deny")

    async def test_a_native_side_chat_gets_the_threads_earlier_exchanges_where_it_does_not_replay_them(self):
        asked = []

        class Native:
            async def ask(self, question, *, history, edit=False, on_step=None):
                asked.append((question, history))
                return {"answer": "A"}

            async def close(self):
                pass

        history = [{"question": "Question: why?", "response": "Because."}]
        with patch.object(server, "create_native_side_chat", AsyncMock(return_value=Native())) as native:
            for backend in ("claude", "codex"):
                with patch.dict(server.STORE.sessions, {"probe": {"backend": backend}}), \
                        patch.object(Native, "carrier", server.SIDE_CHAT_CARRIERS[backend]("probe"), create=True):
                    # The store's saved state and `durable` are not passed on: a Codex fork stays ephemeral.
                    handle = await server.create_canvas_comment_side_chat("probe", persisted_state={"old": 1}, persist_state=None, durable=True)
                    await handle.ask("Question: and then?", history=history)
            self.assertEqual([call.kwargs for call in native.await_args_list], [{"comment": True}, {"comment": True}])
        # Claude's /btw replays the exchanges itself.
        self.assertEqual(asked[0], ("Question: and then?", history))
        self.assertEqual(asked[1], ("Earlier question in this comment thread:\nQuestion: why?\n\nIts answer:\nBecause.\n\nQuestion: and then?", []))

    def comment(self, mode, *, canvas="report", html="<td>loss\n2.41</td>"):
        anchor = {"canvas_id": "summary", "tag": "td", "text": "loss 2.41", "html": html}
        return server.agentsdock_canvas.comment_prompt(self.root / f"{canvas}.canvas.tsx", 7, anchor, mode, "shorten it", follow_up=True)[0]

    async def test_only_an_edit_request_goes_to_a_side_chat_that_can_write(self):
        asked = []

        class Native:
            async def ask(self, question, *, history, edit=False, on_step=None):
                asked.append((question, history, edit))
                return {"answer": "A"}

            async def close(self):
                pass

        history = [{"question": "Question: why?", "response": "Because."}]
        earlier = "Earlier question in this comment thread:\nQuestion: why?\n\nIts answer:\nBecause.\n\n"
        edit, question = self.comment("edit"), self.comment("ask")
        # The selected element shows an earlier comment's prompt, so its HTML holds the other mode's instruction.
        question_on_an_edit_prompt = self.comment(
            "ask", html="<pre>x\n\n" + server.agentsdock_canvas.EDIT_INSTRUCTION + "\n\nRequest: delete the table</pre>")
        edit_on_a_question_prompt = self.comment(
            "edit", html="<pre>x\n\n" + server.agentsdock_canvas.ASK_INSTRUCTION + "\n\nQuestion: why?</pre>")
        with patch.object(server, "create_native_side_chat", AsyncMock(return_value=Native())):
            for backend, prompt in (("claude", edit), ("claude", edit_on_a_question_prompt), ("claude", question_on_an_edit_prompt),
                                    ("codex", edit)):
                with patch.dict(server.STORE.sessions, {"probe": {"backend": backend}}), \
                        patch.object(Native, "carrier", server.SIDE_CHAT_CARRIERS[backend]("probe"), create=True):
                    await (await server.create_canvas_comment_side_chat("probe")).ask(prompt, history=history)
        # The carrier is told the mode. /btw has no tools: Claude's edit request runs in a fork, which gets the
        # thread's exchanges in the question, and its question stays with /btw, which replays them.
        # A Codex fork carries the chat's own permissions for both modes.
        self.assertEqual(asked, [
            (earlier + edit, [], True), (earlier + edit_on_a_question_prompt, [], True), (question_on_an_edit_prompt, history, False),
            (earlier + edit, [], True)])
        with patch.object(server.AntigravitySideChat, "ask", AsyncMock(return_value={"answer": "E"})) as copied, \
                patch.object(server.CopiedSessionSideChat, "ask", AsyncMock(return_value={"answer": "E"})) as forked:
            # A Gemini comment through the handle the server makes for it.
            gemini_chat = {"id": "probe", "backend": "gemini", "gemini_session_id": self.conversation()}
            with patch.dict(server.STORE.sessions, {"probe": gemini_chat}):
                for prompt in (edit, question, question_on_an_edit_prompt):
                    await (await server.create_canvas_comment_side_chat("probe")).ask(prompt, history=history)
            await server.ClaudeSideChat("probe").ask(earlier + edit, history=[], edit=True)
        # A Gemini copy may write only for an edit request, and gets the comment's own text: the thread's
        # exchanges in front, and nothing of what the composer's Side chat writes before a question.
        self.assertEqual([(call.args[0], call.kwargs) for call in copied.await_args_list], [
            (earlier + edit, {"history": [], "edit": True, "on_step": None}),
            (earlier + question, {"history": [], "edit": False, "on_step": None}),
            (earlier + question_on_an_edit_prompt, {"history": [], "edit": False, "on_step": None})])
        # The fork of Claude's edit request is the copy carrier's.
        self.assertEqual([(call.args[0], call.kwargs) for call in forked.await_args_list], [(earlier + edit, {"history": [], "edit": True})])

    async def test_a_comment_is_bound_to_the_session_the_chat_has_before_its_run(self):
        for backend, key, carrier, (first, second) in (
                ("gemini", "gemini_session_id", server.AntigravitySideChat, (self.conversation(), self.conversation())),
                ("cursor", "cursor_session_id", server.CopiedSessionSideChat, ("native-1", "native-2"))):
            chat = {"id": "probe", "backend": backend}
            with self.subTest(backend=backend), patch.dict(server.STORE.sessions, {"probe": chat}), \
                    patch.object(carrier, "ask", AsyncMock(return_value={"answer": "E"})) as copied:
                # Before the chat's first turn there is no session to copy.
                with self.assertRaises(server.side_questions.SideQuestionError) as unbound:
                    await server.create_canvas_comment_side_chat("probe")
                self.assertEqual(unbound.exception.status_code, 409)
                chat[key] = first
                handle = await server.create_canvas_comment_side_chat("probe")
                self.assertEqual((await handle.ask(self.comment("ask"), history=[]))["answer"], "E")
                # Replaced after the binding, as by a rewind: no copy is started for the session the chat has left.
                chat[key] = second
                with self.assertRaises(server.side_questions.SideQuestionError) as changed:
                    await handle.ask(self.comment("ask"), history=[])
                self.assertEqual(changed.exception.status_code, 410)
                self.assertEqual(copied.await_count, 1)

    async def test_the_edit_requests_of_one_canvas_file_run_one_after_another(self):
        order = []
        three_started, release = asyncio.Event(), asyncio.Event()

        async def copy(_self, question, *, history, edit, on_step=None):
            canvas = "other" if "other.canvas.tsx" in question else "report"
            order.append(("start", canvas, edit))
            if len(order) == 3:
                three_started.set()
            await release.wait()
            order.append(("end", canvas, edit))
            return {"answer": "E"}

        chat = {"id": "probe", "backend": "gemini", "gemini_session_id": self.conversation()}
        with patch.object(server.AntigravitySideChat, "ask", copy), patch.dict(server.STORE.sessions, {"probe": chat}):
            handle = await server.create_canvas_comment_side_chat("probe")
            asks = asyncio.gather(*(handle.ask(prompt, history=[]) for prompt in (
                self.comment("edit"), self.comment("edit"), self.comment("ask"), self.comment("edit", canvas="other"))))
            await asyncio.wait_for(three_started.wait(), 5)
            await asyncio.sleep(0.05)  # time for the file's second edit request to start, if nothing held it
            # Two copies that changed one canvas file at once lost a change: the file's second edit request waits for
            # the first, while a question and another file's edit request start at once.
            self.assertEqual(order, [("start", "report", True), ("start", "report", False), ("start", "other", True)])
            release.set()
            await asyncio.wait_for(asks, 5)
        # The file's two edit requests ran one after another: the second started after the first ended.
        report_edits = [step for step, canvas, edit in order if (canvas, edit) == ("report", True)]
        self.assertEqual(report_edits, ["start", "end", "start", "end"])
        # A file's lock is kept only while one of its edit requests runs or waits.
        self.assertEqual(len(server.CANVAS_EDIT_LOCKS), 0)

    async def test_a_codex_fork_without_an_answer_ends_at_the_time_bound_and_frees_the_canvas_file(self):
        class Native:
            carrier = server.CodexSideChat("probe")

            async def ask(self, question, *, history, edit=False, on_step=None):
                await asyncio.Event().wait()  # as a fork that waits for an approval nobody gives

            async def close(self):
                pass

        with patch.object(server, "create_native_side_chat", AsyncMock(return_value=Native())), \
                patch.object(server, "CANVAS_COMMENT_SIDE_CHAT_SECONDS", 0.05), \
                patch.dict(server.STORE.sessions, {"probe": {"backend": "codex"}}):
            handle = await server.create_canvas_comment_side_chat("probe")
            started = asyncio.get_running_loop().time()
            with self.assertRaises(TimeoutError):
                await asyncio.wait_for(handle.ask(self.comment("edit"), history=[]), 5)
            self.assertLess(asyncio.get_running_loop().time() - started, 2)
        self.assertEqual(len(server.CANVAS_EDIT_LOCKS), 0)

    def test_a_canvas_question_gets_a_side_chat_only_where_a_copy_of_the_chat_can_answer(self):
        def available(session, prompt="why?"):
            with patch.dict(server.STORE.sessions, {"probe": session}):
                return server.canvas_comment_side_chat_available("probe", prompt)

        conversation = self.conversation()
        with patch.object(server, "CLAUDE_TRANSPORT", server.CLAUDE_TRANSPORT_AGENT_SDK), \
                patch.object(server, "claude_sdk_dependency_available", return_value=True):
            for backend, native, value in (("codex", "codex_thread_id", "native-1"), ("claude", "claude_session_id", "native-1"),
                                           ("gemini", "gemini_session_id", conversation), ("cursor", "cursor_session_id", "native-1")):
                with self.subTest(backend=backend):
                    self.assertTrue(available({"backend": backend, native: value}))
                    # Nothing to copy before the chat's native conversation starts.
                    self.assertFalse(available({"backend": backend}))
            # A chat of the earlier Gemini CLI integration: the comment starts a turn, which continues the chat.
            self.assertFalse(available({"backend": "gemini", "gemini_session_id": str(uuid4())}))
            self.assertFalse(available({"backend": "opencode", "opencode_session_id": "native-1"}))
            limit = server.side_questions.MAX_QUESTION_CHARS
            self.assertFalse(available({"backend": "claude", "claude_session_id": "native-1"}, "x" * (limit + 1)))
            self.assertTrue(available({"backend": "gemini", "gemini_session_id": conversation}, "x" * (limit + 1)))
            with patch.object(server, "CLAUDE_TRANSPORT", server.CLAUDE_TRANSPORT_PRINT):
                self.assertFalse(available({"backend": "claude", "claude_session_id": "native-1"}))

    def test_a_claude_edit_request_gets_a_side_chat_only_for_a_chat_with_full_access(self):
        def available(session, prompt, *, cli_keeps_the_fork_in_memory=True):
            with patch.dict(server.STORE.sessions, {"probe": session}), \
                    patch.object(server, "claude_supports_no_session_persistence", return_value=cli_keeps_the_fork_in_memory):
                return server.canvas_comment_side_chat_available("probe", prompt)

        edit, question = self.comment("edit"), self.comment("ask")
        claude = {"backend": "claude", "claude_session_id": "native-1"}
        with patch.object(server, "CLAUDE_TRANSPORT", server.CLAUDE_TRANSPORT_AGENT_SDK), \
                patch.object(server, "claude_sdk_dependency_available", return_value=True):
            # A chat's default mode is full access.
            self.assertTrue(available(claude, edit))
            self.assertTrue(available({**claude, "claude_permission_mode": "bypassPermissions"}, edit))
            for mode in ("plan", "dontAsk", "auto", "default", "acceptEdits"):
                with self.subTest(mode=mode):
                    # The fork would run with full access, so the edit request starts a turn in the chat's mode.
                    self.assertFalse(available({**claude, "claude_permission_mode": mode}, edit))
                    # /btw has no tools.
                    self.assertTrue(available({**claude, "claude_permission_mode": mode}, question))
            # A CLI without the flag would write the fork's transcript beside the chat's.
            self.assertFalse(available(claude, edit, cli_keeps_the_fork_in_memory=False))
            self.assertTrue(available(claude, question, cli_keeps_the_fork_in_memory=False))
            # Codex and Cursor run an edit request with the chat's own permissions.
            for backend, native, mode in (("codex", "codex_thread_id", "codex_approval_policy"), ("cursor", "cursor_session_id", "cursor_permission_mode")):
                self.assertTrue(available({"backend": backend, native: "native-1", mode: "plan"}, edit))
            # Antigravity, as Claude: only a chat that writes files without being asked. In its default and plan modes
            # an edit asks, which a side run can only decline, so the edit request starts a turn.
            gemini_chat = {"backend": "gemini", "gemini_session_id": self.conversation()}
            for mode, side_run in ((None, True), ("full_access", True), ("accept_edits", True), ("default", False), ("plan", False)):
                with self.subTest(gemini=mode):
                    self.assertEqual(available({**gemini_chat, "gemini_permission_mode": mode}, edit), side_run)
                    self.assertTrue(available({**gemini_chat, "gemini_permission_mode": mode}, question))

    async def test_an_edit_request_runs_in_a_copy_in_the_chats_permission_mode_deleted_once_its_answer_returns(self):
        _, task = self.run_turn("ok")
        await task
        source = self.session["gemini_session_id"]
        runtime = {"_executable": str(self.script), "_gemini_families": {gemini.DEFAULT_MODEL: ("Gemini 4 Argon", [])}}
        with patch.object(server, "ensure_runtime_available", AsyncMock(return_value=runtime)):
            for selected, mode, skip in ((None, "default", True), ("plan", "plan", False),
                                         ("accept_edits", "accept-edits", False), ("default", "default", False)):
                with self.subTest(selected=selected):
                    self.session["gemini_permission_mode"] = selected
                    answer = await server.AntigravitySideChat(self.sid).ask("context", history=[], edit=True)
                    self.assertEqual(json.loads(answer["answer"]), [True, 2])
                    argv = [row["argv"] for row in self.calls() if "argv" in row][-1]
                    self.assertEqual("--dangerously-skip-permissions" in argv, skip)
                    # An edit request keeps them: it needs the Canvas directory.
                    self.assertTrue([row["coordinates"] for row in self.calls() if "argv" in row][-1])
                    self.assertEqual(self.calls("session/set_mode")[-1]["params"]["modeId"], mode)
        conversations = gemini_history.conversation_path(self.home, source).parent
        self.assertEqual(sorted(path.stem for path in conversations.glob("*.db")), [source])
        self.assertEqual(gemini_history.prompt_count(self.home, source), 1)

    async def test_a_question_stopped_while_its_conversation_is_copied_leaves_no_copy(self):
        _, task = self.run_turn("ok")
        await task
        conversations = gemini_history.conversation_path(self.home, self.session["gemini_session_id"]).parent
        copied, release = threading.Event(), threading.Event()
        copy_conversation = gemini_history.copy_conversation

        def slow_copy(*args, **kwargs):
            copy_id = copy_conversation(*args, **kwargs)
            copied.set()
            release.wait(5)
            return copy_id

        runtime = {"_executable": str(self.script), "_gemini_families": {gemini.DEFAULT_MODEL: ("Gemini 4 Argon", [])}}
        with patch.object(server, "ensure_runtime_available", AsyncMock(return_value=runtime)), \
                patch.object(gemini_history, "copy_conversation", slow_copy):
            asking = asyncio.create_task(server.AntigravitySideChat(self.sid).ask("context", history=[]))
            await asyncio.to_thread(copied.wait, 5)
            self.assertEqual(len(list(conversations.glob("*.db"))), 2)
            # The worker thread still holds the copy when the question is stopped.
            asking.cancel()
            await asyncio.gather(asking, return_exceptions=True)
            release.set()
            for _ in range(500):
                if len(list(conversations.glob("*.db"))) == 1:
                    break
                await asyncio.sleep(0.01)
        self.assertEqual(len(list(conversations.glob("*.db"))), 1)

    async def test_a_side_chat_asks_in_a_copy_and_stop_with_clear_leaves_no_copy(self):
        _, task = self.run_turn("ok")
        await task
        source = self.session["gemini_session_id"]
        conversations = gemini_history.conversation_path(self.home, source).parent
        runtime = {"_executable": str(self.script), "_gemini_families": {gemini.DEFAULT_MODEL: ("Gemini 4 Argon", [])}}
        key = ("owner", self.sid)
        chats = server.side_questions.SyncedSideChats(self.root / "side.sqlite3", native_factory=server.create_native_side_chat)
        self.addAsyncCleanup(chats.close)
        side_chat = (await chats.snapshot(*key))["side_chat_id"]
        with patch.object(server, "ensure_runtime_available", AsyncMock(return_value=runtime)):
            await chats.submit(*key, "one", "context", side_chat, None)
            await chats.tasks[key]
            exchange = (await chats.snapshot(*key))["exchanges"][-1]
            self.assertEqual((exchange["status"], exchange["backend"]), ("completed", "gemini"))
            # The copy names itself and holds the chat's prompt and the question, which carries the side chat's words.
            self.assertEqual(json.loads(exchange["answer"]), [True, 2])
            self.assertTrue(self.calls("session/prompt")[-1]["params"]["prompt"][0]["text"].startswith(server.SIDE_QUESTION_INSTRUCTION))
            # Stop while the copy's CLI runs a command, and Clear before Stop is done: the CLI ends first, then
            # neither the copy nor its record stays.
            (self.root / "child.pid").unlink(missing_ok=True)
            await chats.submit(*key, "two", "wait", side_chat, "one")
            for _ in range(1500):
                if (self.root / "child.pid").exists():
                    break
                await asyncio.sleep(0.01)
            copies = server.SIDE_QUESTIONS.synced.store.recorded_copies("gemini")
            self.assertEqual(len(copies), 1)
            self.assertEqual(sorted(path.stem for path in conversations.glob("*.db")), sorted([source, copies[0][0]]))
            await asyncio.gather(chats.cancel(*key, "two"), chats.clear(*key, side_chat))
            await asyncio.gather(*(task for task in [chats.tasks.get(key)] if task), return_exceptions=True)
        cli = int((self.root / "child.pid").read_text())
        for _ in range(500):
            try:
                os.kill(cli, 0)
            except ProcessLookupError:
                break
            await asyncio.sleep(0.01)
        else:
            self.fail("The stopped side run's CLI still runs")
        self.assertEqual(sorted(path.stem for path in conversations.glob("*.db")), [source])
        self.assertEqual(server.SIDE_QUESTIONS.synced.store.recorded_copies("gemini"), [])

    async def test_a_side_runs_tool_calls_are_its_steps(self):
        _, task = self.run_turn("ok")
        await task
        runtime = {"_executable": str(self.script), "_gemini_families": {gemini.DEFAULT_MODEL: ("Gemini 4 Argon", [])}}
        steps = []

        async def on_step(step):
            steps.append(step)

        with patch.object(server, "ensure_runtime_available", AsyncMock(return_value=runtime)):
            answer = await server.AntigravitySideChat(self.sid).ask("two-items", history=[], on_step=on_step)
        self.assertEqual(answer["answer"], "First.\n\nSecond.")
        self.assertEqual(steps, [
            {"id": "text-1", "kind": "message", "status": "completed", "title": "First."},
            {"id": "call_2", "kind": "command", "status": "running", "title": "run_command"},
            {"id": "call_2", "kind": "command", "status": "completed", "title": "run_command"}])
        # Every text item before a tool is a step, also where a thought split them; a blank one is none.
        steps.clear()
        with patch.object(server, "ensure_runtime_available", AsyncMock(return_value=runtime)):
            await server.AntigravitySideChat(self.sid).ask("split-texts", history=[], on_step=on_step)
        self.assertEqual([(step["kind"], step["title"]) for step in steps if step["kind"] == "message"], [
            ("message", "First."), ("message", "Second.")])

    async def test_a_side_run_resumes_the_conversation_in_the_workspace_its_turns_gave_the_cli(self):
        # Under another path of the workspace the CLI does not find the conversation; on macOS /tmp is one.
        link = self.root.parent / (self.root.name + "-link")
        link.symlink_to(self.root, target_is_directory=True)
        self.addCleanup(link.unlink)
        self.session["cwd"] = str(link)
        _, task = self.run_turn("ok")
        await task
        runtime = {"_executable": str(self.script), "_gemini_families": {gemini.DEFAULT_MODEL: ("Gemini 4 Argon", [])}}
        with patch.object(server, "ensure_runtime_available", AsyncMock(return_value=runtime)):
            answer = await server.AntigravitySideChat(self.sid).ask("context", history=[])
        self.assertEqual(json.loads(answer["answer"]), [True, 2])
        self.assertEqual(self.calls("session/resume")[-1]["params"]["cwd"], str(self.root))

    async def test_a_side_chat_of_a_gemini_cli_chat_says_why_it_cannot_answer(self):
        self.session["gemini_session_id"] = str(uuid4())
        native = await server.create_native_side_chat(self.sid)
        with self.assertRaises(server.side_questions.SideQuestionError) as refused:
            await native.ask("why?", history=[])
        self.assertEqual(refused.exception.status_code, 409)
        self.assertIn("Gemini CLI", str(refused.exception))

    def test_a_hub_without_an_answer_keeps_a_ready_check_and_a_refusal_replaces_it(self):
        expired = {**server.runtime_diagnostic_payload("gemini", "ready", installed=True, authenticated=True), "checked_at_epoch": 0}
        # (the Hub's status, the last check, the check's status)
        for status, cached, outcome in ((502, expired, "ready"), (503, expired, "ready"), (429, expired, "ready"),
                                        (403, expired, "error"), (503, None, "error")):
            with self.subTest(status=status, cached=bool(cached)), \
                    patch.dict(server.RUNTIME_DIAGNOSTICS, {"gemini": cached} if cached else {}, clear=True), \
                    patch.object(server.gemini_gateway, "credential", return_value="key"), \
                    patch.object(server.gemini_gateway, "models", side_effect=server.gemini_gateway.GatewayError(status)):
                self.assertEqual(server.runtime_diagnostic("gemini")["status"], outcome)
                # Without an answer the expired check is kept as it was, not made fresh.
                self.assertEqual(server.RUNTIME_DIAGNOSTICS.get("gemini", {}).get("checked_at_epoch") == 0, outcome == "ready")

    def test_the_side_chat_is_offered_unless_the_cli_is_missing(self):
        for status, offered in (("ready", True), ("error", True), ("unauthenticated", True), ("missing", False)):
            with self.subTest(status=status), patch.dict(server.RUNTIME_DIAGNOSTICS, {"gemini": {"status": status}}):
                self.assertEqual(server.AntigravitySideChat.usable(), offered)

    async def test_a_side_runs_copy_is_no_import_chat_candidate_and_a_start_removes_one_left_behind(self):
        _, task = self.run_turn("ok")
        await task
        source = self.session["gemini_session_id"]
        recorded, unrecorded = (gemini_history.copy_conversation(self.home, source) for _ in range(2))
        copies = server.SIDE_QUESTIONS.synced.store
        copies.record_copy("gemini", recorded, str(self.root))
        self.addCleanup(copies.forget_copy, "gemini", recorded)
        # Recorded and never made: the server ended before the copy.
        never_made = str(uuid4())
        copies.record_copy("gemini", never_made, str(self.root))
        self.addCleanup(copies.forget_copy, "gemini", never_made)

        def listed():
            with (patch.object(server, "other_local_instance_provider_keys", return_value=set()),
                  patch.object(server, "local_claude_session_candidates", return_value=[]),
                  patch.object(server, "local_codex_session_candidates", return_value=[])):
                return sorted(c["provider_session_id"] for c in server.local_session_candidates(50, set(), include_gemini=True))

        self.assertEqual(await asyncio.to_thread(listed), sorted([source, unrecorded]))
        server.remove_leftover_gemini_copies()
        self.assertFalse(gemini_history.conversation_path(self.home, recorded).exists())
        self.assertTrue(gemini_history.conversation_path(self.home, unrecorded).exists())
        self.assertEqual(copies.recorded_copies("gemini"), [])
        self.assertEqual(await asyncio.to_thread(listed), sorted([source, unrecorded]))

    def goals(self):
        """The goals the chat's events recorded, in order (None for a recorded end without a goal)."""
        rows = map(json.loads, server.events_path(self.sid).read_text().splitlines())
        return [row["goal"] and (row["goal"]["objective"], row["goal"]["status"]) for row in rows if row["type"] == "gemini_goal_changed"]

    async def test_a_goal_stays_until_an_answer_of_the_cli_ends_it(self):
        _, task = self.run_turn("/goal write the long report")
        await task
        self.assertEqual(self.goals(), [("write the long report", "active")])
        self.assertEqual(sorted(self.session["gemini_goal"]), ["objective", "set_at", "status"])
        # The CLI's /goal clear ends it; the marker that says so is not shown.
        run, task = self.run_turn("/goal clear")
        await task
        self.assertEqual(self.goals()[1:], [("write the long report", "cleared")])
        self.assertEqual("".join(e["text"] for e in self.events(run) if e["type"] == "assistant_text").strip(), "Cleared.")
        self.assertEqual(self.events(run)[-1]["result_text"].strip(), "Cleared.")
        # A goal the turn achieves.
        _, task = self.run_turn("/goal write the summary")
        await task
        self.assertEqual(self.goals()[2:], [("write the summary", "active"), ("write the summary", "achieved")])

    async def test_a_standalone_run_neither_sets_nor_ends_the_chats_goal(self):
        _, task = self.run_turn("/goal write another report", standalone=True)
        await task
        self.assertEqual((self.goals(), self.session.get("gemini_goal")), ([], None))

    async def test_the_chats_list_row_carries_its_goal_and_is_pushed_when_it_changes(self):
        # Before a goal: no key in the list row, as for other values a chat never had.
        self.assertNotIn("gemini_goal", server.public_session(self.session, summary=True))
        self.assertIsNone(server.public_session(self.session)["gemini_goal"])
        self.assertNotIn("gemini_goal", server.public_session({"id": "c", "backend": "codex"}))
        with patch.object(server.HUB, "broadcast", AsyncMock()) as pushed:
            _, task = self.run_turn("/goal write the long report")
            await task
        rows = [call.args[1]["session"] for call in pushed.await_args_list if call.args[1].get("type") == "session_summary"]
        # No row is pushed for the goal change itself: one pushed while a turn runs names the previous turn's end as
        # the latest agent event, and the mobile app then takes the chat for idle. The turn's end carries the goal.
        self.assertNotIn("gemini_goal_changed", [row["latest_event_type"] for row in rows])
        self.assertEqual((rows[-1]["latest_event_type"], rows[-1]["gemini_goal"]["status"]), ("turn_finished", "active"))

    async def test_the_first_turn_of_a_fork_ends_the_goal_its_copy_carries_unseen(self):
        run = str(uuid4())
        await server.append_event(self.sid, "turn_started", {"run_id": run, "prompt": "/goal write the long report"})
        _, task = self.run_turn("/goal write the long report", run_id=run)
        await task
        store = server.SessionStore()
        store.sessions[self.sid] = self.session
        with patch.object(server, "STORE", store), patch.object(store, "save", AsyncMock()):
            forked = await server.fork_session(self.sid, server.ForkSessionRequest())
            child = store.sessions[forked["session"]["id"]]
            self.assertEqual((child["gemini_goal_cancel_pending"], child["gemini_goal_inherited"], child.get("gemini_goal")),
                             (True, "active", None))
            # A fork of the fork before its first turn: its copy carries the same goal.
            grandchild = store.sessions[(await server.fork_session(child["id"], server.ForkSessionRequest()))["session"]["id"]]
            self.assertEqual((grandchild["gemini_goal_cancel_pending"], grandchild["gemini_goal_inherited"]), (True, "active"))
            prompts = len(self.calls("session/prompt"))
            run, task = self.run_turn("ok", session={**child, "_gemini_executable": str(self.script),
                                                     "_gemini_default_model": gemini.DEFAULT_MODEL})
            await task
        texts = [call["params"]["prompt"][0]["text"] for call in self.calls("session/prompt")[prompts:]]
        self.assertEqual(texts[0], "/goal clear")
        self.assertTrue(texts[1].endswith("[Current user prompt]\nok"))
        self.assertNotIn("gemini_goal_cancel_pending", child)
        child_events = list(map(json.loads, server.events_path(child["id"]).read_text().splitlines()))
        # The end is recorded, for an edit of a later turn.
        self.assertEqual([e["goal"] for e in child_events if e["type"] == "gemini_goal_changed"], [None])
        # Only the message's own answer is shown.
        self.assertEqual("".join(e["text"] for e in child_events if e["type"] == "assistant_text" and e.get("run_id") == run), "A")
        # The parent's goal is not touched.
        self.assertEqual(self.session["gemini_goal"]["status"], "active")

    async def test_a_turn_sends_nothing_while_the_goal_its_copied_conversation_carries_does_not_end(self):
        _, task = self.run_turn("ok")
        await task
        self.session["gemini_goal_cancel_pending"] = True
        prompts = len(self.calls("session/prompt"))
        with patch.object(gemini, "clear_goal", AsyncMock(return_value=False)):
            run, task = self.run_turn("ok")
            await task
        self.assertEqual(len(self.calls("session/prompt")), prompts)
        self.assertIn("did not end the goal", next(e["message"] for e in self.events(run) if e["type"] == "error"))
        self.assertTrue(self.session["gemini_goal_cancel_pending"])

    async def test_a_goal_whose_turn_kept_no_conversation_is_undone(self):
        _, task = self.run_turn("/goal unsaved")
        await task
        # Set as the prompt went out, and undone with the turn.
        self.assertEqual(self.goals(), [("unsaved", "active"), None])
        self.assertIsNone(self.session["gemini_goal"])
        self.assertIsNone(self.session.get("gemini_session_id"))

    async def test_a_side_run_ends_the_chats_active_goal_in_its_copy_before_the_question(self):
        _, task = self.run_turn("/goal write the long report")
        await task
        runtime = {"_executable": str(self.script), "_gemini_families": {gemini.DEFAULT_MODEL: ("Gemini 4 Argon", [])}}
        with patch.object(server, "ensure_runtime_available", AsyncMock(return_value=runtime)):
            answer = await server.AntigravitySideChat(self.sid).ask("context", history=[])
        self.assertEqual([call["params"]["prompt"][0]["text"] for call in self.calls("session/prompt")][-2], "/goal clear")
        # The copy holds the chat's prompt, the clear and the question; the answer is the question's.
        self.assertEqual(json.loads(answer["answer"]), [True, 3])
        self.assertEqual(self.session["gemini_goal"]["status"], "active")
        # Also a fork before its first turn, whose copy carries a goal the chat does not record.
        self.session.update(gemini_goal=None, gemini_goal_cancel_pending=True)
        with patch.object(server, "ensure_runtime_available", AsyncMock(return_value=runtime)):
            await server.AntigravitySideChat(self.sid).ask("context", history=[])
        self.assertEqual([call["params"]["prompt"][0]["text"] for call in self.calls("session/prompt")][-2], "/goal clear")

    async def test_import_takes_the_goal_the_conversation_left(self):
        _, task = self.run_turn("/goal write the long report")
        await task
        provider_id = self.session["gemini_session_id"]
        _, items, goal = await asyncio.to_thread(server.gemini_initial_history, provider_id, str(self.root))
        self.assertEqual((goal["objective"], goal["status"]), ("write the long report", "active"))
        _, task = self.run_turn("/goal clear")
        await task
        _, items, goal = await asyncio.to_thread(server.gemini_initial_history, provider_id, str(self.root))
        self.assertEqual(goal["status"], "cleared")
        self.assertEqual(items[-1], {"kind": "assistant", "text": "Cleared."})
        # Import Chat of several conversations takes it too.
        store = server.SessionStore()
        request = server.BulkImportSessionsRequest(items=[{"provider_session_id": provider_id, "backend": "gemini",
                                                           "cwd": str(self.root)}])
        with (patch.object(server, "STORE", store), patch.object(store, "save", AsyncMock()),
              patch.object(server, "local_claude_session_candidates", return_value=[]),
              patch.object(server, "local_codex_session_candidates", return_value=[])):
            [result] = (await server.bulk_import_sessions_guarded(request, set()))["results"]
        self.assertTrue(result["ok"], result)
        self.assertEqual(store.sessions[result["session_id"]]["gemini_goal"]["objective"], "write the long report")

    async def test_goal_routes_run_the_clis_goal_command_and_force_send_it_past_a_running_turn(self):
        with patch.object(server, "AGENT_TOKEN", "configured"):
            self.assertTrue((await server.health())["capabilities"]["gemini_backend"]["goals"])
        started = AsyncMock(return_value={"run_id": "r"})
        with patch.object(server, "start_turn", started):
            await server.put_gemini_goal(self.sid, server.GeminiGoalRequest(objective="  ship it "))
            await server.delete_gemini_goal(self.sid)
            with self.assertRaises(server.HTTPException) as refused:
                await server.put_gemini_goal(self.sid, server.GeminiGoalRequest(objective="clear"))
        self.assertEqual(refused.exception.status_code, 400)
        self.assertEqual([call.args[1].prompt for call in started.await_args_list], ["/goal ship it", "/goal clear"])
        self.assertTrue(all(call.kwargs["queue_if_busy"] for call in started.await_args_list))
        # While a turn runs, Force Send stops it and runs the command next.
        with patch.object(server, "start_turn", AsyncMock(return_value={"queued": True, "queued_id": "q1"})), \
                patch.object(server, "run_queued_turn_now", AsyncMock(return_value={"ok": False})) as run_now:
            await server.put_gemini_goal(self.sid, server.GeminiGoalRequest(objective="ship it"))
        run_now.assert_awaited_once_with(self.sid, "q1")
        with patch.dict(self.session, {"backend": "codex"}), self.assertRaises(server.HTTPException) as other:
            await server.delete_gemini_goal(self.sid)
        self.assertEqual(other.exception.status_code, 400)

    async def test_a_goal_command_force_sent_past_a_starting_or_ending_turn_still_runs_or_leaves_the_queue(self):
        queued = AsyncMock(return_value={"queued": True, "queued_id": "q1"})
        # The running turn's CLI is still starting, so Force Send does not interrupt it: the turn is stopped
        # outright, with the queue left running, so the command runs next.
        deferred = AsyncMock(return_value={"ok": False, "deferred": True})
        with patch.object(server, "start_turn", queued), patch.object(server, "run_queued_turn_now", deferred), \
                patch.dict(server.CURRENT_TURNS, {self.sid: {"run_id": "r0"}}), \
                patch.dict(server.QUEUED_TURNS, {self.sid: [{"queued_id": "q1"}]}), \
                patch.object(server, "stop_turn", AsyncMock(return_value={"ok": True})) as stopped:
            self.assertEqual(await server.put_gemini_goal(self.sid, server.GeminiGoalRequest(objective="ship it")),
                             {"accepted": True})
        stopped.assert_awaited_once_with(self.sid, expected_run_id="r0", require_provider_turn_ready=False,
                                         cascade_claude_subagents=False, pause_queued_turns_on_stop=False,
                                         preserve_subagent_work=True)
        # The starting turn ended meanwhile, and the queue started the command or is about to: nothing is left to stop.
        for current in ({self.sid: {"run_id": "r1", "queued_id": "q1"}}, {}):
            with patch.object(server, "start_turn", queued), patch.object(server, "run_queued_turn_now", deferred), \
                    patch.dict(server.CURRENT_TURNS, current, clear=True), \
                    patch.object(server, "stop_turn", AsyncMock()) as stopped:
                await server.put_gemini_goal(self.sid, server.GeminiGoalRequest(objective="ship it"))
            stopped.assert_not_awaited()
        # The running turn ended first, and the queue started the command itself.
        missing = AsyncMock(side_effect=server.HTTPException(status_code=404, detail="queued turn not found"))
        with patch.object(server, "start_turn", queued), patch.object(server, "run_queued_turn_now", missing), \
                patch.dict(server.CURRENT_TURNS, {self.sid: {"queued_id": "q1", "run_id": "r1"}}):
            self.assertEqual(await server.delete_gemini_goal(self.sid), {"accepted": True})
        # A command Force Send could not send leaves the queue, so it does not run later unasked.
        unqueued = AsyncMock()
        with patch.object(server, "start_turn", queued), patch.object(server, "run_queued_turn_now", missing), \
                patch.dict(server.QUEUED_TURNS, {self.sid: [{"queued_id": "q1"}]}), \
                patch.object(server, "unqueue_turn", unqueued), self.assertRaises(server.HTTPException) as failed:
            await server.put_gemini_goal(self.sid, server.GeminiGoalRequest(objective="ship it"))
        self.assertEqual(failed.exception.status_code, 404)
        unqueued.assert_awaited_once_with(self.sid, "q1")

    async def test_a_failure_in_the_turns_last_steps_ends_the_turn_as_an_error(self):
        with patch.object(server, "collect_manifest", AsyncMock(side_effect=RuntimeError("disk full"))):
            run, task = self.run_turn("Hello")
            await task
        terminal = self.events(run)[-1]
        self.assertEqual((terminal["type"], terminal["is_error"]), ("turn_finished", True))
        self.assertIn("disk full", terminal["message"])

    async def _wait_for_steer_ready(self) -> None:
        for _ in range(300):
            if (self.root / "steer_ready").exists() and (server.ACTIVE.get(self.sid) or {}).get("native_steer_queue") is not None:
                return
            await asyncio.sleep(0.02)
        self.fail("Antigravity turn did not become natively steerable in time")

    async def test_native_mid_turn_steer_via_send_now_and_plain_enter_keeps_tool_running(self):
        from collections import deque as _deque

        run, task = self.run_turn("steer-wait")
        await self._wait_for_steer_ready()

        # 1. Explicit Send now injects natively into the live ACP turn without cancelling call_sw.
        server.QUEUED_TURNS[self.sid] = _deque([{
            "queued_id": "q-steer-1",
            "session_id": self.sid,
            "backend": server.BACKEND_GEMINI,
            "prompt": "ALPHA-1",
            "display_prompt": "ALPHA-1",
            "file_ids": [],
            "chat_references": [],
        }])
        res1 = await server.run_queued_turn_now(self.sid, "q-steer-1")
        self.assertTrue(res1["ok"])
        self.assertTrue(res1["native_steer"])
        self.assertFalse(res1["interrupted"])

        # 2. Plain Enter follow-up (steer_or_release_for_queued_turn) also injects natively as a 2nd steer.
        server.QUEUED_TURNS[self.sid] = _deque([{
            "queued_id": "q-steer-2",
            "session_id": self.sid,
            "backend": server.BACKEND_GEMINI,
            "prompt": "BETA-2",
            "display_prompt": "BETA-2",
            "file_ids": [],
            "chat_references": [],
        }])
        await server.steer_or_release_for_queued_turn(self.sid, "q-steer-2")
        self.assertNotIn(self.sid, server.QUEUED_TURNS)

        # Let the running tool finish and verify chronological ordering + SQLite prompt count.
        (self.root / "continue").write_text("go")
        await task

        ev = self.events(run)
        types = [row["type"] for row in ev]
        steers = [row for row in ev if row["type"] == "turn_steered"]
        self.assertEqual([s["prompt"] for s in steers], ["ALPHA-1", "BETA-2"])
        self.assertTrue(all(s.get("backend") == server.BACKEND_GEMINI and s.get("native_steer") is True and s.get("provider_user_authored") is True for s in steers))
        # Pre-steer thought must flush before the first turn_steered, and tool_finished arrives after both steers.
        first_steer_idx = types.index("turn_steered")
        self.assertIn("reasoning_summary", types[:first_steer_idx])
        self.assertGreater(types.index("tool_finished"), first_steer_idx)
        terminal = ev[-1]
        self.assertEqual((terminal["type"], terminal["stopped"], terminal["is_error"]), ("turn_finished", False, False))
        self.assertEqual(terminal["result_text"], "steered:ALPHA-1,BETA-2")
        self.assertFalse(any(row.get("cancelled") for row in self.calls()))
        self.assertEqual(gemini_history.prompt_count(self.home, self.session["gemini_session_id"]), 3)

    async def test_stop_after_native_steer_cancels_the_active_steered_prompt(self):
        from collections import deque as _deque

        run, task = self.run_turn("steer-wait")
        await self._wait_for_steer_ready()

        server.QUEUED_TURNS[self.sid] = _deque([{
            "queued_id": "q-stop-steer",
            "session_id": self.sid,
            "backend": server.BACKEND_GEMINI,
            "prompt": "GAMMA-3",
            "display_prompt": "GAMMA-3",
            "file_ids": [],
            "chat_references": [],
        }])
        res = await server.run_queued_turn_now(self.sid, "q-stop-steer")
        self.assertTrue(res["native_steer"])

        stop_res = await server.stop_turn(self.sid)
        self.assertTrue(stop_res["ok"])
        await task

        terminal = self.events(run)[-1]
        self.assertEqual((terminal["type"], terminal["stopped"], terminal["is_error"]), ("turn_finished", True, False))
        cancel_records = [row for row in self.calls() if row.get("cancelled")]
        self.assertEqual(len(cancel_records), 1)
        self.assertEqual(cancel_records[0]["steered_notes"], ["GAMMA-3"])

    async def test_native_steer_stays_queued_on_runtime_change_slash_command_or_acp_rejection(self):
        from collections import deque as _deque

        run, task = self.run_turn("steer-wait")
        await self._wait_for_steer_ready()

        # 1. Slash command never steers natively on plain Enter.
        server.QUEUED_TURNS[self.sid] = _deque([{
            "queued_id": "q-slash",
            "session_id": self.sid,
            "backend": server.BACKEND_GEMINI,
            "prompt": "/goal ship it",
            "display_prompt": "/goal ship it",
            "file_ids": [],
            "chat_references": [],
        }])
        await server.steer_or_release_for_queued_turn(self.sid, "q-slash")
        self.assertEqual([item["queued_id"] for item in server.QUEUED_TURNS[self.sid]], ["q-slash"])

        # 2. Model change never steers natively on plain Enter.
        server.QUEUED_TURNS[self.sid] = _deque([{
            "queued_id": "q-model",
            "session_id": self.sid,
            "backend": server.BACKEND_GEMINI,
            "model": "gemini-4-argon",
            "prompt": "use argon",
            "display_prompt": "use argon",
            "file_ids": [],
            "chat_references": [],
        }])
        await server.steer_or_release_for_queued_turn(self.sid, "q-model")
        self.assertEqual([item["queued_id"] for item in server.QUEUED_TURNS[self.sid]], ["q-model"])

        # 3. ACP JSON-RPC rejection leaves the running turn untouched and safely keeps the message queued.
        server.QUEUED_TURNS[self.sid] = _deque([{
            "queued_id": "q-reject",
            "session_id": self.sid,
            "backend": server.BACKEND_GEMINI,
            "prompt": "reject-steer",
            "display_prompt": "reject-steer",
            "file_ids": [],
            "chat_references": [],
        }])
        await server.steer_or_release_for_queued_turn(self.sid, "q-reject")
        self.assertEqual([item["queued_id"] for item in server.QUEUED_TURNS[self.sid]], ["q-reject"])

        # Running turn finishes cleanly without any turn_steered events.
        (self.root / "continue").write_text("go")
        await task
        ev = self.events(run)
        self.assertFalse(any(row["type"] == "turn_steered" for row in ev))
        self.assertEqual(ev[-1]["result_text"], "steered:")

    async def test_canvas_contract_is_scoped_to_the_chat_and_kept_out_of_imported_prompts(self):
        run, task = self.run_turn("Create a Canvas")
        await task
        directory = server.STATE_DIR / "canvases" / self.sid
        self.assertTrue((directory / "AUTHORING.md").is_file())
        self.assertTrue((directory / "sdk.d.ts").is_file())
        self.assertEqual(self.calls("session/new")[-1]["params"]["additionalDirectories"], [str(directory.resolve())])
        native_id = self.session["gemini_session_id"]
        with closing(sqlite3.connect(gemini_history.conversation_path(self.home, native_id))) as db:
            (prompt,) = db.execute("SELECT payload FROM steps WHERE step_type = 14").fetchone()
        self.assertIn(str(directory / "AUTHORING.md"), prompt)
        self.assertIn("helper=publish", prompt)
        self.assertIn("do not use `file://`", prompt)
        _, items, _ = await asyncio.to_thread(server.gemini_initial_history, native_id, str(self.root))
        self.assertEqual(items[0], {"kind": "user", "text": "Create a Canvas"})

    async def test_search_chats_includes_working_directory(self):
        self.session["cwd"] = str(self.root)
        other = {
            "id": "sess_empty_cwd",
            "title": "Empty cwd",
            "folder": "General",
            "backend": "gemini",
            "cwd": "   ",
            "archived": False,
        }
        with patch.dict(server.STORE.sessions, {other["id"]: other}):
            result = await server.search_chats(q="", limit=50)
        by_id = {row["id"]: row for row in result["chats"]}
        self.assertEqual(by_id[self.sid]["cwd"], str(self.root))
        self.assertIsNone(by_id[other["id"]]["cwd"])

    async def test_gemini_instructions_inject_once_and_publish_helper_attaches_artifact(self):
        # Turn 1 injects the static AgentsDock prelude, file-link rule, publish guidance, and Canvas section.
        _, task1 = self.run_turn("First turn")
        await task1
        native_id = self.session["gemini_session_id"]
        self.assertTrue(self.session.get("gemini_instruction_hash"))
        with closing(sqlite3.connect(gemini_history.conversation_path(self.home, native_id))) as db:
            prompts_after_first = [row[0] for row in db.execute("SELECT payload FROM steps WHERE step_type = 14 ORDER BY idx")]
        self.assertEqual(len(prompts_after_first), 1)
        self.assertIn("You are operating through AgentsDock, backed by AgentsServer.", prompts_after_first[0])
        self.assertIn("helper=publish", prompts_after_first[0])
        self.assertIn("AUTHORING.md", prompts_after_first[0])

        # Turn 2 resumes the same conversation with the same hash: static prelude is not replayed.
        _, task2 = self.run_turn("Second turn")
        await task2
        with closing(sqlite3.connect(gemini_history.conversation_path(self.home, native_id))) as db:
            prompts_after_second = [row[0] for row in db.execute("SELECT payload FROM steps WHERE step_type = 14 ORDER BY idx")]
        self.assertEqual(len(prompts_after_second), 2)
        self.assertNotIn("You are operating through AgentsDock, backed by AgentsServer.", prompts_after_second[1])

        # Verify publish capability end-to-end during an active Gemini turn (mocking only the loopback HTTP transport).
        artifact_file = self.root / "report.txt"
        artifact_file.write_text("published from agy", encoding="utf-8")
        run = "run_" + uuid4().hex
        grant = await server.issue_cross_chat_capability(self.sid, run, [], actions={"publish"})
        self.assertTrue(grant)
        _, task3 = self.run_turn("wait", run_id=run)
        try:
            await self.wait_for_tool(run, task3)
            active_run, _meta = await server.active_artifact_publication_run(self.sid)
            self.assertEqual(active_run, run)
            published = await server.publish_artifact_entries(
                self.sid,
                run,
                [{"path": str(artifact_file), "title": "AGY Report"}],
                publication_id="pub_gemini_test",
                publication_digest="digest_gemini_test",
            )
            self.assertEqual(len(published), 1)
            self.assertEqual(published[0]["type"], "artifact_created")
            self.assertEqual(published[0]["artifact"]["title"], "AGY Report")
        finally:
            task3.cancel()
            await asyncio.gather(task3, return_exceptions=True)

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
        copy = gemini_history.copy_conversation(self.home, self.source, prompts=2)
        self.assertEqual(gemini_history.conversation_path(self.home, copy).stat().st_mode & 0o777, 0o600)
        with closing(sqlite3.connect(gemini_history.conversation_path(self.home, copy))) as db:
            self.assertEqual(db.execute("SELECT max(idx) FROM steps").fetchone(), (5,))
            self.assertEqual(db.execute("SELECT count(*) FROM executor_metadata").fetchone(), (2,))
            self.assertEqual(db.execute("SELECT cascade_id FROM trajectory_meta").fetchone(), (copy,))
        self.assertEqual((gemini_history.prompt_count(self.home, copy), gemini_history.prompt_count(self.home, self.source)), (2, 3))
        self.assertTrue((gemini_history.store_dir(self.home) / "brain" / copy / "scratch").is_dir())
        for prompts in (0, 3):
            with self.assertRaises(ValueError):
                gemini_history.copy_conversation(self.home, self.source, prompts=prompts)
        self.assertEqual(sorted(p.stem for p in gemini_history.conversation_path(self.home, copy).parent.glob("*.db")),
                         sorted([self.source, copy]))

    def test_an_unknown_store_layout_is_refused_before_anything_is_copied(self):
        with closing(sqlite3.connect(gemini_history.conversation_path(self.home, self.source))) as db, db:
            db.execute("ALTER TABLE steps RENAME COLUMN step_type TO kind")
        with self.assertRaises(ValueError):
            gemini_history.copy_conversation(self.home, self.source)
        self.assertEqual(len(list(gemini_history.conversation_path(self.home, self.source).parent.glob("*.db"))), 1)

    def test_the_rewind_place_comes_from_the_run_record_in_the_conversations_lineage(self):
        earlier = str(uuid4())
        sess = {"gemini_session_id": self.source, "gemini_lineage": [earlier]}
        run = lambda name, **record: [{"type": "turn_started", "run_id": name},
                                      {"type": "process_started", "backend": "gemini", "run_id": name, **record}]
        events = [*run("a", gemini_conversation="", gemini_prompt_count=0),
                  *run("b", gemini_conversation=earlier, gemini_prompt_count=1),
                  *run("c", gemini_conversation=self.source, gemini_prompt_count=2),
                  *run("d"),
                  # A turn a fork copied carries its run's record.
                  {"type": "turn_started", "run_id": "e", "forked": True, "gemini_conversation": self.source, "gemini_prompt_count": 2}]

        async def place(index, chat=sess):
            return await server.gemini_rewind_prompts("chat", chat, events, index)

        def refused(index, chat=sess):
            with self.assertRaises(server.HTTPException) as raised:
                asyncio.run(place(index, chat))
            return raised.exception.detail["code"]

        with patch.dict(os.environ, {"HOME": str(self.home)}):
            self.assertEqual(asyncio.run(place(0)), 0)
            # The current conversation continues the earlier one's prompts.
            self.assertEqual(asyncio.run(place(2)), 1)
            self.assertEqual(asyncio.run(place(4)), 2)
            self.assertEqual(asyncio.run(place(8)), 2)
            self.assertEqual(refused(6), "rewind_boundary_ambiguous")
            # A run in a conversation the chat no longer continues cannot be placed.
            self.assertEqual(refused(2, {"gemini_session_id": self.source}), "rewind_boundary_ambiguous")
            # Removed turns that never reached the conversation change nothing.
            events[5]["gemini_prompt_count"] = 3
            self.assertIsNone(asyncio.run(place(4)))
            events[5]["gemini_prompt_count"] = 4
            self.assertEqual(refused(4), "rewind_provider_unavailable")
            # A memory fork's copied turns are text in its first prompt.
            self.assertEqual(asyncio.run(place(8, {**sess, "memory_forked": True})), 0)


class GeminiProtocolTests(unittest.TestCase):
    def test_models_listing_groups_levels_by_family(self):
        text = "Fetching available models...\ngemini-4-argon-high\tGemini 4 Argon (High)\ngemini-4-argon-low\tGemini 4 Argon (Low)\n" \
               "gemini-3.1-pro-high\tGemini 3.1 Pro (High)\nnot a model line\n"
        self.assertEqual(gemini.parse_models(text), {
            "gemini-4-argon": ("Gemini 4 Argon", [("high", "High"), ("low", "Low")]),
            "gemini-3.1-pro": ("Gemini 3.1 Pro", [("high", "High")]),
        })

    def test_history_splits_prompts_of_this_server_and_maps_legacy_model_ids(self):
        context = "[" + gemini_history.CONTEXT_LABEL + "; chars=3]\nctx\n[End " + gemini_history.CONTEXT_LABEL + "]\n\n[Current user prompt]\n"

        class Replay:
            on_update = None

            async def request(self, method, params):
                for kind, text in (("user_message_chunk", context + "first"), ("user_message_chunk", context + "second"),
                                   ("agent_message_chunk", "A"), ("agent_message_chunk", "B")):
                    await self.on_update({"update": {"sessionUpdate": kind, "content": {"type": "text", "text": text}}})
                return {}

        rows = asyncio.run(gemini.history(Replay(), "id", "/"))
        self.assertEqual([(role, gemini_history.user_prompt_text(text)) for role, text in rows],
                         [("user", "first"), ("user", "second"), ("assistant", "AB")])
        self.assertEqual([gemini.model_family(m) for m in ("gcp/google/gemini-3.1-pro-preview", "gcp/google/gemini-4-argon",
                                                           "gemini-4-argon", "")], ["gemini-3.1-pro", "gemini-4-argon", "gemini-4-argon", ""])

    def test_a_goal_marker_ends_the_goal_and_is_not_shown_also_across_chunks(self):
        turn = gemini.AcpTurn()
        texts = []
        for chunk in ("Done.\n\n<!-- GOAL_", "COMPLETE -->", " Bye <"):
            for kind, data in turn.update({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": chunk}}):
                texts.append(data["text"])
        texts += [data["text"] for kind, data in turn.flush() if kind == "assistant_text"]
        self.assertEqual("".join(texts), "Done.\n\n Bye <")
        self.assertEqual(turn.goal_status, "achieved")
        # A thought that names a marker while it plans ends nothing.
        thinking = gemini.AcpTurn()
        thinking.update({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "I will write <!-- GOAL_CANCELLED -->"}})
        thinking.flush()
        self.assertIsNone(thinking.goal_status)
        # A marker cannot split a secret past redaction.
        hidden = gemini.AcpTurn(secrets=("SECRETTOKEN",))
        released = [data["text"] for chunk in ("SEC<!-- GOAL_COMPLETE -->RET", "TOKEN")
                    for kind, data in hidden.update({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": chunk}})]
        released += [data["text"] for kind, data in hidden.flush() if kind == "assistant_text"]
        self.assertEqual("".join(released), "[redacted]")

    def test_a_repeated_or_invalid_tool_update_does_not_start_another_tool(self):
        turn = gemini.AcpTurn()
        started = {"sessionUpdate": "tool_call", "toolCallId": "c1", "name": "read_file", "status": "in_progress", "rawInput": {}}
        self.assertEqual([kind for kind, _ in turn.update(started)], ["tool_started"])
        self.assertEqual(turn.update({**started, "status": "pending"}), [])
        self.assertEqual([kind for kind, _ in turn.update({**started, "status": "completed"})], ["tool_finished"])
        self.assertEqual(turn.update({**started, "status": "completed"}), [])
        self.assertEqual(turn.calls, {})
        with self.assertRaises(ValueError):
            turn.update({**started, "toolCallId": "bad id/"})

    def test_isolated_app_data_dir_clears_revival_state_and_syncs_back(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            canonical = home / ".gemini/antigravity-cli"
            (canonical / "conversations").mkdir(parents=True)
            (canonical / "brain").mkdir(parents=True)
            (canonical / "settings.json").write_text('{"modelProvider":"gemini"}', encoding="utf-8")
            (canonical / "jetbox_summaries_proto.pb").write_bytes(b"running-other-chat")

            other_id = str(uuid4())
            resume_id = str(uuid4())
            for cid in (other_id, resume_id):
                db_path = canonical / "conversations" / f"{cid}.db"
                with closing(sqlite3.connect(db_path)) as con:
                    con.execute("CREATE TABLE trajectory_meta (trajectory_id text PRIMARY KEY, cascade_id text)")
                    con.execute("CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer)")
                    con.execute("CREATE TABLE executor_metadata (idx integer PRIMARY KEY)")
                    con.execute("INSERT INTO trajectory_meta VALUES (?, ?)", (str(uuid4()), cid))
                    con.execute("INSERT INTO steps VALUES (0, 14)")
                    con.execute("INSERT INTO executor_metadata VALUES (0)")
                    con.commit()

            app_dir = gemini_history.prepare_isolated_app_data(
                home, "antigravity-cli/.agentsdock-sessions/sess_1", resume_id=resume_id,
            )
            self.assertFalse((app_dir / "jetbox_summaries_proto.pb").exists())
            self.assertTrue((app_dir / "brain").is_symlink())
            self.assertTrue((app_dir / "settings.json").is_symlink())
            self.assertTrue((app_dir / "conversations" / f"{resume_id}.db").is_file())
            self.assertFalse((app_dir / "conversations" / f"{other_id}.db").exists())

            # Simulate an isolated agy turn writing a new step and a revival file.
            with closing(sqlite3.connect(app_dir / "conversations" / f"{resume_id}.db")) as con:
                con.execute("INSERT INTO steps VALUES (1, 14)")
                con.commit()
            (app_dir / "jetbox_summaries_proto.pb").write_bytes(b"running-this-chat")

            self.assertTrue(gemini_history.sync_conversation_back(home, app_dir, resume_id))
            self.assertFalse((app_dir / "jetbox_summaries_proto.pb").exists())
            self.assertEqual(gemini_history.prompt_count(home, resume_id), 2)
            # Re-preparing the same session dir after an abrupt stop clears any leftover revival state.
            (app_dir / "jetbox_summaries_proto.pb").write_bytes(b"stale")
            gemini_history.prepare_isolated_app_data(
                home, "antigravity-cli/.agentsdock-sessions/sess_1", resume_id=resume_id,
            )
            self.assertFalse((app_dir / "jetbox_summaries_proto.pb").exists())

    def test_gemini_subagent_tracker_reconciles_live_completion_and_kills(self):
        with tempfile.TemporaryDirectory() as tmp:
            app_dir = Path(tmp)
            (app_dir / "conversations").mkdir(parents=True)
            parent_id = str(uuid4())
            old_child = str(uuid4())
            child_a = str(uuid4())
            child_b = str(uuid4())

            with closing(sqlite3.connect(app_dir / "conversations" / f"{parent_id}.db")) as con:
                con.execute("CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer, status integer, metadata blob, step_payload blob)")
                con.execute(
                    "INSERT INTO steps VALUES (0, 132, 3, ?, ?)",
                    (b"call_old", f'Created the following subagent: {{"conversationId": "{old_child}"}}'.encode()),
                )
                con.commit()

            with closing(sqlite3.connect(app_dir / "conversation_summaries.db")) as con:
                con.execute(
                    "CREATE TABLE conversation_summaries ("
                    "conversation_id text PRIMARY KEY, agent_name text, parent_conversation_id text, "
                    "status text, step_count integer, not_fully_idle integer, killed integer, last_modified_time text)"
                )
                con.execute(
                    "INSERT INTO conversation_summaries VALUES (?, 'research', ?, 'CASCADE_RUN_STATUS_IDLE', 5, 0, 0, '2026-12-09 09:00:00+00:00')",
                    (old_child, parent_id),
                )
                con.commit()

            tracker = gemini.GeminiSubagentTracker(app_dir, parent_id, secrets=("TOP_SECRET",))
            tracker.record_tool_started("call_a", "invoke_subagent", {"Role": "Auditor A", "TypeName": "research", "Prompt": "Audit A"})
            self.assertTrue(tracker.record_tool_finished("call_a", "invoke_subagent", 0, ""))
            tracker.record_tool_started("call_b", "invoke_subagent", {"Role": "Auditor B", "TypeName": "research", "Prompt": "Audit B"})
            self.assertTrue(tracker.record_tool_finished("call_b", "invoke_subagent", 0, ""))

            with closing(sqlite3.connect(app_dir / "conversations" / f"{parent_id}.db")) as con:
                con.execute("INSERT INTO steps VALUES (1, 132, 3, ?, ?)", (b"call_a", f'{{"conversationId": "{child_a}"}}'.encode()))
                con.execute("INSERT INTO steps VALUES (2, 132, 3, ?, ?)", (b"call_b", f'{{"conversationId": "{child_b}"}}'.encode()))
                con.commit()
            with closing(sqlite3.connect(app_dir / "conversation_summaries.db")) as con:
                con.execute("INSERT INTO conversation_summaries VALUES (?, 'research', ?, 'CASCADE_RUN_STATUS_RUNNING', 1, 1, 0, '2026-12-09 09:32:00+00:00')", (child_a, parent_id))
                con.execute("INSERT INTO conversation_summaries VALUES (?, 'research', ?, 'CASCADE_RUN_STATUS_RUNNING', 1, 1, 0, '2026-12-09 09:32:00+00:00')", (child_b, parent_id))
                con.commit()

            logs_a = app_dir / "brain" / child_a / ".system_generated" / "logs"
            logs_a.mkdir(parents=True)
            (logs_a / "transcript.jsonl").write_text(json.dumps({
                "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-12-09T09:32:05Z",
                "tool_calls": [{"name": "run_command", "args": {"toolSummary": '"Check TOP_SECRET"'}}],
            }) + "\n")

            first = tracker.poll_events()
            self.assertEqual({e["subagent_id"] for e in first}, {child_a, child_b})
            ev_a = next(e for e in first if e["subagent_id"] == child_a)
            self.assertEqual(ev_a["subagent_tool_id"], "call_a")
            self.assertEqual(ev_a["subagent_status"], "running")
            self.assertEqual(ev_a["subagent_activity"], "run_command: Check [redacted]")
            self.assertEqual(tracker.poll_events(), [])

            with open(logs_a / "transcript.jsonl", "a") as f:
                f.write(json.dumps({
                    "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-12-09T09:35:00Z",
                    "content": "Audit A complete.",
                }) + "\n")
            with closing(sqlite3.connect(app_dir / "conversation_summaries.db")) as con:
                con.execute("UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', step_count=4, not_fully_idle=0, last_modified_time='2026-12-09 09:35:00+00:00' WHERE conversation_id=?", (child_a,))
                con.execute("UPDATE conversation_summaries SET killed=1, not_fully_idle=0 WHERE conversation_id=?", (child_b,))
                con.commit()

            second = {e["subagent_id"]: e for e in tracker.poll_events()}
            self.assertEqual(second[child_a]["subagent_status"], "completed")
            self.assertEqual(second[child_a]["subagent_summary"], "Audit A complete.")
            self.assertEqual(second[child_b]["subagent_status"], "killed")

            # Parallel steps written to parent DB before the second tool_started arrives over ACP
            # must still bind when the second tool_started is recorded later.
            child_c = str(uuid4())
            child_d = str(uuid4())
            with closing(sqlite3.connect(app_dir / "conversations" / f"{parent_id}.db")) as con:
                con.execute("INSERT INTO steps VALUES (3, 132, 3, ?, ?)", (b"call_c", f'{{"conversationId": "{child_c}"}}'.encode()))
                con.execute("INSERT INTO steps VALUES (4, 132, 3, ?, ?)", (b"call_d", f'{{"conversationId": "{child_d}"}}'.encode()))
                con.commit()
            with closing(sqlite3.connect(app_dir / "conversation_summaries.db")) as con:
                con.execute("INSERT INTO conversation_summaries VALUES (?, 'research', ?, 'CASCADE_RUN_STATUS_RUNNING', 1, 1, 0, '2026-12-09 09:40:00+00:00')", (child_c, parent_id))
                con.execute("INSERT INTO conversation_summaries VALUES (?, 'research', ?, 'CASCADE_RUN_STATUS_RUNNING', 1, 1, 0, '2026-12-09 09:40:00+00:00')", (child_d, parent_id))
                con.commit()
            tracker.record_tool_started("call_c", "invoke_subagent", {"Role": "Worker C"})
            self.assertTrue(tracker.record_tool_finished("call_c", "invoke_subagent", 0, ""))
            third = tracker.poll_events()
            self.assertEqual([e["subagent_id"] for e in third], [child_c])
            tracker.record_tool_started("call_d", "invoke_subagent", {"Role": "Worker D"})
            self.assertTrue(tracker.record_tool_finished("call_d", "invoke_subagent", 0, ""))
            fourth = tracker.poll_events()
            self.assertEqual([e["subagent_id"] for e in fourth], [child_d])
            self.assertEqual(fourth[0]["subagent_tool_id"], "call_d")


if __name__ == "__main__":
    unittest.main()
