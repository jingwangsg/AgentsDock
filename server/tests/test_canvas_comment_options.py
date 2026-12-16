"""Canvas requests through the server, with isolated uploads and a recording native transport."""
import asyncio
from copy import deepcopy
import json
import os
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import AsyncMock, patch

import httpx

import agent_server as server
import codex_side_question
from tests.test_run_opencode import SESSION as FORK_ID, _reasoning_event, _step_finish, _step_start, _text_event, _tool_event


class CanvasCommentOptionsTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        canvases = server.agentsdock_canvas.canvas_root(server.STATE_DIR)
        canvases.mkdir(parents=True, exist_ok=True)
        directory = Path(self.enterContext(tempfile.TemporaryDirectory(dir=canvases)))
        self.sid = directory.name
        self.path = directory / "report.canvas.tsx"
        self.path.write_text("export default () => <p>Report</p>")
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.chat = {"id": self.sid, "backend": "codex", "cwd": str(self.root), "codex_thread_id": "parent",
                     "model": "gpt-5.4", "effort": "high", "codex_sandbox_mode": "read-only",
                     "codex_approval_policy": "on-request"}
        self.enterContext(patch.multiple(server, AGENT_TOKEN="canvas-test", STORE=server.SessionStore(),
                                         FILES_ROOT=self.root / "files", SESSIONS_FILE=self.root / "sessions.json"))
        server.STORE.sessions.update({self.sid: self.chat, "foreign": {"id": "foreign", "backend": "codex"}})
        self.addAsyncCleanup(server.STORE.flush_pending_save)
        self.chats = server.SIDE_QUESTIONS.comment_chats
        self.addCleanup(self.chats.delete_history, self.sid)
        self.addAsyncCleanup(self.chats.close_session, self.sid)
        self.client = await self.enterAsyncContext(httpx.AsyncClient(
            transport=httpx.ASGITransport(app=server.app), base_url="http://127.0.0.1",
            headers={"X-AgentsDock-Token": "canvas-test"}))
        self.url = f"/api/sessions/{self.sid}/canvases/report/comments"
        self.body = {"side_chat": True, "mode": "ask", "body": "why?", "revision": 1, "anchor": {"tag": "p"}}
        self.main_turn = self.enterContext(patch.object(server, "post_turn", AsyncMock(return_value={"run_id": "main"})))
        self.catalog = self.enterContext(patch.object(server, "runtime_catalog", AsyncMock(return_value={"backends": {
            "codex": {"models": [{"value": name} for name in ("gpt-5.4", "gpt-5.4-mini", "gpt-5.5")],
                      "efforts": [{"value": "high"}, {"value": "medium"}],
                      "model_efforts": {"gpt-5.4-mini": [{"value": "medium"}]}},
            "claude": {"models": [{"value": "opus"}, {"value": "haiku"}], "efforts": [{"value": "low"}]},
            "cursor": {"models": [{"value": "auto"}, {"value": "paid", "locked": True}], "efforts": []},
        }})))

        async def start_turn(thread, inputs, *, overrides):
            return SimpleNamespace(next_notification=AsyncMock(side_effect=[
                {"method": "item/completed", "params": {"item": {"type": "agentMessage", "text": "Answer"}}},
                {"method": "turn/completed", "params": {"turn": {"status": "completed"}}},
            ]), close=AsyncMock())

        self.codex = SimpleNamespace(start=AsyncMock(), close=AsyncMock(), fork_thread=AsyncMock(return_value="fork"),
                                     read_thread=AsyncMock(return_value={"ephemeral": True, "path": None}),
                                     start_turn=AsyncMock(side_effect=start_turn))
        self.enterContext(patch.object(codex_side_question, "_verify_protocol", AsyncMock()))
        self.enterContext(patch.object(codex_side_question, "CodexAppServerClient", return_value=self.codex))

    async def upload(self, filename, media, session=None):
        uploaded = await self.client.post(f"/api/sessions/{session or self.sid}/files",
                                          files={"file": (filename, b"contents", media)})
        self.assertEqual(uploaded.status_code, 200, uploaded.text)
        return uploaded.json()["file"]

    async def post(self, thread=None, **fields):
        url = f"{self.url}/{thread}/messages" if thread else self.url
        response = await self.client.post(url, json={**self.body, **fields})
        self.assertEqual(response.status_code, 200, response.text)
        return response.json()["thread"]

    async def listed(self):
        await asyncio.gather(*(task for (_, sid), task in self.chats.tasks.items() if sid == self.sid))
        return (await self.client.get(self.url)).json()["threads"]

    async def test_options_are_advertised_on_the_canvas_capability(self):
        with patch.object(server, "working_tmux_bin", return_value=None):
            health = (await self.client.get("/api/health")).json()
        self.assertIs(health["capabilities"]["canvas_v1"]["comment_options"], True)
        self.assertNotIn("opencode", health["capabilities"]["side_questions"]["backends"])

    async def test_ask_and_edit_dispatch_only_their_own_model_and_files_and_keep_public_metadata(self):
        image = await self.upload("chart.png", "image/png")
        notes = await self.upload("notes.txt", "text/plain")
        parent = deepcopy(self.chat)
        first = await self.post(body="", model="gpt-5.4-mini", effort="medium",
                                file_ids=[image["id"], image["id"]])
        ask = first["messages"][0]
        self.assertEqual((ask["body"], ask["model"], ask["effort"], ask["file_ids"]),
                         ("", "gpt-5.4-mini", "medium", [image["id"]]))
        self.assertEqual((await self.listed())[0]["messages"][0]["reply"]["status"], "done")
        follow = await self.post(first["id"], mode="edit", body="apply", model=None, effort=None, file_ids=[notes["id"]])
        edit = follow["messages"][-1]
        self.assertEqual((edit["model"], edit["effort"], edit["file_ids"]), (None, None, [notes["id"]]))
        await self.listed()
        await self.post(first["id"], body="again")
        messages = (await self.listed())[0]["messages"]
        self.assertEqual([message["reply"]["status"] for message in messages], ["done"] * 3)
        self.assertEqual(server.agentsdock_canvas.read_comments(self.path)[0]["messages"], messages)
        for saved, posted, upload in zip(messages, (ask, edit), (image, notes)):
            expected = {key: upload[key] for key in ("id", "filename", "size", "content_type", "created_at")}
            self.assertEqual(posted["files"], [expected])
            for key in ("model", "effort", "file_ids", "files"):
                self.assertEqual(saved[key], posted[key])
        self.assertFalse({"model", "effort", "file_ids", "files"}.intersection(messages[-1]))
        self.assertNotIn(str(self.root), json.dumps(messages))

        default_model, default_effort, _ = server.codex_runtime_settings({**parent, "model": None, "effort": None})
        turns = self.codex.start_turn.await_args_list
        self.assertEqual([(c.kwargs["overrides"]["model"], c.kwargs["overrides"]["effort"]) for c in turns],
                         [("gpt-5.4-mini", "medium"), (default_model, default_effort), ("gpt-5.4", "high")])
        for call, turn in zip(self.codex.fork_thread.await_args_list, turns):
            source, fork = call.args
            self.assertEqual((source, fork["ephemeral"], fork["model"]), ("parent", True, turn.kwargs["overrides"]["model"]))
            self.assertEqual((fork["sandbox"], fork["approvalPolicy"]), ("read-only", "on-request"))
        inputs = [turn.args[1] for turn in turns]
        self.assertEqual(inputs[0][1:], [{"type": "localImage", "path": str(Path(image["path"]).resolve())}])
        self.assertIn("Question: See the attached files.", inputs[0][0]["text"])
        self.assertIn("Canvas comment (edit request)", inputs[1][0]["text"])
        self.assertIn("[Attached files: chart.png]", inputs[1][0]["text"])
        self.assertIn(notes["path"], inputs[1][0]["text"])
        self.assertEqual(inputs[1][1:], [])
        self.assertNotIn(notes["path"], inputs[2][0]["text"])
        self.assertEqual(self.chat, parent)
        self.main_turn.assert_not_awaited()

    async def test_invalid_inputs_never_dispatch_or_store_a_comment(self):
        foreign = await self.upload("other.txt", "text/plain", "foreign")
        owned = await self.upload("mine.txt", "text/plain")
        missing = await self.upload("gone.txt", "text/plain")
        Path(missing["path"]).unlink()
        redirected = await self.upload("bad.txt", "text/plain")
        Path(redirected["path"]).with_name("meta.json").write_text(json.dumps({**redirected, "path": foreign["path"]}))
        cases = [
            (400, {"model": 42}), (400, {"model": "invalid model"}), (400, {"model": "--flag"}),
            (400, {"model": "m" * 257}), (400, {"effort": []}), (400, {"model": "gpt-5.4", "effort": "ultra"}),
            (400, {"model": "opus"}), (400, {"model": "gpt-5.4-mini", "effort": "high"}),
            (400, {"file_ids": None}), (400, {"file_ids": [123]}), (404, {"file_ids": [missing["id"]]}),
            (404, {"file_ids": [redirected["id"]]}),
            (400, {"file_ids": ""}), (400, {"file_ids": ["/client/path"]}), (400, {"file_ids": ["file"] * 21}),
            (400, {"body": " ", "file_ids": []}), (404, {"file_ids": [owned["id"], foreign["id"]]}),
            (400, {"side_chat": False, "model": None}), (400, {"side_chat": False, "file_ids": [owned["id"]]}),
            (400, {"files": [{"path": foreign["path"]}], "file_ids": [owned["id"]]}),
            (400, {"file_paths": [foreign["path"]]}), (400, {"attachments": []}), (400, {"path": "/client-file"}),
        ]
        for status, fields in cases:
            with self.subTest(fields=fields):
                result = await self.client.post(self.url, json={**self.body, **fields})
                self.assertEqual(result.status_code, status, result.text)
        self.assertEqual(await self.listed(), [])
        self.codex.fork_thread.assert_not_awaited()
        self.main_turn.assert_not_awaited()

    async def test_only_plain_comments_can_fall_back_to_a_main_turn(self):
        self.chat.pop("codex_thread_id")
        upload = await self.upload("notes.txt", "text/plain")
        for fields in ({"model": None}, {"effort": "high"}, {"file_ids": [upload["id"]]}):
            result = await self.client.post(self.url, json={**self.body, **fields})
            self.assertEqual(result.status_code, 409, result.text)
        self.assertEqual(await self.listed(), [])
        self.main_turn.assert_not_awaited()
        thread = await self.post()
        self.assertEqual(thread["messages"][0]["turn"]["run_id"], "main")
        self.main_turn.assert_awaited_once()
        self.codex.start_turn.assert_not_awaited()

    async def test_simultaneous_threads_do_not_share_overrides(self):
        first, second = await asyncio.gather(self.post(body="one", model="gpt-5.5", effort="high"),
                                             self.post(body="two", model=""))
        self.assertIsNone(second["messages"][0]["model"])
        self.assertNotIn("effort", second["messages"][0])
        self.assertNotEqual(first["id"], second["id"])
        self.assertEqual(len(await self.listed()), 2)
        default_model, default_effort, _ = server.codex_runtime_settings({**self.chat, "model": None, "effort": None})
        self.assertEqual({call.args[1][0]["text"].split("Question: ")[-1]:
                          (call.kwargs["overrides"]["model"], call.kwargs["overrides"]["effort"])
                          for call in self.codex.start_turn.await_args_list},
                         {"one": ("gpt-5.5", "high"), "two": (default_model, default_effort)})
        self.assertEqual((self.chat["model"], self.chat["effort"]), ("gpt-5.4", "high"))

    async def test_model_validation_cannot_send_to_a_replaced_parent(self):
        async def rewind_during_discovery():
            self.chat["codex_thread_id"] = "replacement"
            return self.catalog.return_value

        self.catalog.side_effect = rewind_during_discovery
        response = await self.client.post(self.url, json={**self.body, "model": "gpt-5.5"})
        self.assertEqual(response.status_code, 409, response.text)
        self.assertEqual(await self.listed(), [])
        self.codex.fork_thread.assert_not_awaited()

    async def test_custom_codex_uses_its_own_default_and_manual_ids_without_changing_endpoint(self):
        store = server.codex_provider.ProviderStore(self.root / "providers")
        store.save({"base_url": "https://provider.invalid/v1", "model": "endpoint/default", "api_key": "synthetic"})
        bound = store.registration()
        store.record_thread("parent", bound)
        self.enterContext(patch.multiple(server, CODEX_PROVIDER_STORE=store, CODEX_TRANSPORT=server.CODEX_TRANSPORT_APP_SERVER))
        self.chat.update(codex_provider="custom", codex_provider_revision=bound["credential_id"], model="endpoint/parent")
        invalid = await self.client.post(self.url, json={**self.body, "model": "endpoint/manual", "effort": "high"})
        self.assertEqual(invalid.status_code, 400, invalid.text)
        thread = await self.post(model="endpoint/manual")
        await self.listed()
        await self.post(thread["id"], model=None)
        self.assertEqual([m["reply"]["status"] for m in (await self.listed())[0]["messages"]], ["done", "done"])
        self.assertEqual([call.args[1]["modelProvider"] for call in self.codex.fork_thread.await_args_list],
                         [server.codex_provider.PROVIDER_ID] * 2)
        self.assertEqual([call.kwargs["overrides"]["model"] for call in self.codex.start_turn.await_args_list],
                         ["endpoint/manual", "endpoint/default"])
        self.assertEqual(self.chat["model"], "endpoint/parent")
        self.catalog.assert_not_awaited()

    def recording_cli(self):
        script = self.root / "cli"
        script.write_text(f"""#!{sys.executable}
import json, sys
with open("calls.jsonl", "a") as out:
    print(json.dumps([sys.argv[1:], sys.stdin.read()]), file=out)
print(json.dumps({{"type": "result", "is_error": False, "result": "Answer"}}))
""")
        script.chmod(0o700)
        return str(script)

    async def test_cursor_picker_and_attachments_are_local_to_the_copy(self):
        self.chat.update(backend="cursor", cursor_session_id="native", model="parent", effort=None,
                         cursor_permission_mode="plan")
        self.enterContext(patch.multiple(server, HUB_PROVIDER_INSTALL=False, CURSOR_DEFAULT_MODEL_OFFERED=True))
        self.enterContext(patch.object(server, "resolve_cursor_executable", return_value=self.recording_cli()))
        self.enterContext(patch.object(server.cursor_history, "copy_session", return_value=[]))
        for invalid in ({"model": "paid"}, {"model": "auto", "effort": "low"}):
            response = await self.client.post(self.url, json={**self.body, **invalid})
            self.assertEqual(response.status_code, 400, response.text)
        upload = await self.upload("notes.txt", "text/plain")
        thread = await self.post(model="auto", file_ids=[upload["id"]])
        await self.listed()
        await self.post(thread["id"], mode="edit", model=None, effort=None)
        self.assertEqual([m["reply"]["status"] for m in (await self.listed())[0]["messages"]], ["done", "done"])
        calls = [json.loads(line) for line in (self.root / "calls.jsonl").read_text().splitlines()]
        for (args, prompt), mode, model in zip(calls, ("ask", "plan"), ("auto", server.CURSOR_DEFAULT_MODEL), strict=True):
            self.assertEqual(args[args.index("--model") + 1], model)
            self.assertEqual(args[args.index("--mode") + 1], mode)
            self.assertNotIn("--force", args)
            self.assertEqual(upload["path"] in prompt, mode == "ask")
        self.assertEqual(self.chat["model"], "parent")

    async def test_claude_override_uses_an_isolated_fork_and_edits_still_require_full_access(self):
        self.chat.update(backend="claude", claude_session_id="native", model="sonnet", claude_permission_mode="plan")
        self.enterContext(patch.dict(os.environ, CLAUDE_CODE_OAUTH_TOKEN="test-token"))
        self.enterContext(patch.multiple(server, CLAUDE_BIN=self.recording_cli(), CLAUDE_PROJECTS_ROOT=self.root / "projects",
                                         CLAUDE_TRANSPORT=server.CLAUDE_TRANSPORT_AGENT_SDK,
                                         CLAUDE_NO_SESSION_PERSISTENCE_SUPPORTED=True))
        self.enterContext(patch.object(server, "claude_sdk_manager", AsyncMock(side_effect=AssertionError("used parent"))))
        transcript = server.claude_resume_file_for_cwd("native", str(self.root))
        transcript.parent.mkdir(parents=True, exist_ok=True)
        transcript.touch()
        upload = await self.upload("notes.txt", "text/plain")
        thread = await self.post(model="opus", effort="low")
        self.assertEqual((await self.listed())[0]["messages"][0]["reply"]["status"], "done")
        edit = {**self.body, "mode": "edit", "file_ids": [upload["id"]], "model": "haiku", "effort": None}
        reply_url = f"{self.url}/{thread['id']}/messages"
        self.assertEqual((await self.client.post(reply_url, json=edit)).status_code, 409)
        with patch.dict(self.chat, claude_permission_mode="bypassPermissions"):
            await self.post(thread["id"], **edit)
            await self.listed()
        await self.post(thread["id"], body="and?", file_ids=[upload["id"]])
        self.assertEqual(len((await self.listed())[0]["messages"]), 3)
        calls = [json.loads(line) for line in (self.root / "calls.jsonl").read_text().splitlines()]
        self.assertEqual([args[args.index("--model") + 1] for args, _ in calls], ["opus", "haiku", "sonnet"])
        self.assertEqual([args[args.index("--effort") + 1] if "--effort" in args else None for args, _ in calls],
                         ["low", None, "high"])
        for index, (args, text) in enumerate(calls):
            self.assertIn("--fork-session", args)
            self.assertIn("--no-session-persistence", args)
            self.assertEqual("--dangerously-skip-permissions" in args, index == 1)
            if index != 1:
                self.assertEqual(args[args.index("--tools") + 1], "Read" if index == 2 else "")
                self.assertEqual(args[args.index("--permission-mode") + 1], "dontAsk")
            self.assertEqual(upload["path"] in text, index != 0)
            self.assertEqual("Earlier question in this comment thread" in text, index != 0)
        self.assertEqual((self.chat["model"], self.chat["effort"]), ("sonnet", "high"))
        self.main_turn.assert_not_awaited()

    def use_opencode(self):
        self.chat.update(backend="opencode", opencode_session_id="ses_parent", opencode_session_cwd=str(self.root),
                         opencode_permission_mode="full_access", model="local/parent", effort="high")
        self.catalog.return_value["backends"]["opencode"] = {
            "models": [{"value": "local/parent"}, {"value": "local/ask"}], "efforts": [],
            "model_efforts": {"local/ask": [{"value": "low"}]},
        }
        self.stream = self.root / "events.json"
        self.calls = self.root / "calls.jsonl"
        (self.root / "native.json").write_text(json.dumps({"ses_parent": {"tool_result": "Only in native history"}}))
        script = self.root / "opencode"
        script.write_text(f"#!{sys.executable}\n" + """
import json, os, signal, sys
from pathlib import Path
args = sys.argv[1:]
if args == ["run", "--help"]:
    print("opencode run --format --dir --session --fork --agent --file --model")
    sys.exit()
if args == ["--version"]:
    print("1.18.29")
    sys.exit()
if args[0] == "auth":
    print("0 credentials")
    sys.exit()
db = os.getenv("OPENCODE_DB")
if args[0] == "export":
    assert args[1] == "ses_parent"
    parent = json.loads(Path("native.json").read_text())[args[1]]
    print(json.dumps({"info":{"id":args[1],"directory":os.getcwd()}, "messages":[parent]}))
    sys.exit()
if args == ["db", "path"]:
    print("shared.db" if Path("ignores-db").exists() else db)
    sys.exit()
if args[0] == "import":
    path = Path(args[1])
    assert path.parent == Path(db).parent and not path.parent.stat().st_mode & 0o077
    Path(db).write_bytes(path.read_bytes())
    sys.exit()
env = {key: value for key, value in os.environ.items() if key.startswith(("AGENTSDOCK", "TMUX"))}
with open("calls.jsonl", "a") as out:
    print(json.dumps([args, sys.stdin.read(), env, json.loads(os.environ["OPENCODE_CONFIG_CONTENT"]), db, os.getpid()]), file=out)
assert args[0] == "run" and args.count("--fork") == 1 and "--thinking" in args
copy = json.loads(Path(db).read_text())
assert copy["info"]["id"] == args[args.index("-s") + 1]
parent = copy["messages"][0]
for event in json.loads(Path("events.json").read_text()):
    if event == "hold":
        signal.pause()
    if isinstance(event, int):
        sys.exit(event)
    print(json.dumps(event).replace("$result", parent["tool_result"]), flush=True)
""")
        script.chmod(0o700)
        self.enterContext(patch.multiple(server, OPENCODE_BIN=str(script), OPENCODE_BIN_OVERRIDE=str(script),
                                         RUNTIME_DIAGNOSTICS={}, RUNTIME_DIAGNOSTIC_GENERATIONS={}, CLI_VERIFIED_FILES={}))
        self.enterContext(patch.dict(os.environ, OPENCODE_CONFIG_CONTENT='{"permission":{"*":"allow"}}',
                                     AGENTSDOCK_CHAT_ID="main", AGENTSDOCK_PROVIDER_AUTHORITY_FILE="private", TMUX="main"))

    async def test_opencode_canvas_forks_with_per_message_permissions_options_steps_and_thread_history(self):
        self.use_opencode()
        image = await self.upload("chart.png", "image/png")
        note = await self.upload("note.txt", "text/plain")
        parent = deepcopy(self.chat)
        self.stream.write_text(json.dumps([_step_start(), _text_event("First observation"), _reasoning_event("Checking"),
                                           _tool_event(), _step_finish("tool-calls"), _text_event("$result"), _step_finish()]))
        thread = await self.post(body="", model="local/ask", effort="low", file_ids=[image["id"], image["id"]])
        reply = (await self.listed())[0]["messages"][0]["reply"]
        self.assertEqual((reply["status"], reply["text"]), ("done", "First observation\n\nOnly in native history"))
        self.assertEqual([s["kind"] for s in reply["steps"]], ["message", "message", "tool"])
        self.assertEqual([s["title"] for s in reply["steps"][:2]], ["First observation", "Checking"])
        self.assertEqual(reply["steps"][-1]["output"], _tool_event()["part"]["state"]["output"])
        self.stream.write_text(json.dumps([_text_event("Updated"), _step_finish()]))
        await self.post(thread["id"], mode="edit", body="apply", model=None, file_ids=[note["id"]])
        self.assertEqual((await self.listed())[0]["messages"][-1]["reply"]["text"], "Updated")
        with patch.dict(self.chat, opencode_permission_mode="default"):
            await self.post(mode="edit", body="separate thread")
            await self.listed()

        calls = list(map(json.loads, self.calls.read_text().splitlines()))
        self.assertEqual(len(calls), 3)
        self.assertEqual(len({c[-2] for c in calls}), 3)
        for index, (args, prompt, env, config, db, _) in enumerate(calls):
            self.assertFalse(Path(db).parent.exists())
            self.assertEqual(args[args.index("--dir") + 1], str(self.root))
            self.assertEqual(args[args.index("--format") + 1], "json")
            self.assertNotIn("Canvas comment", " ".join(args))
            self.assertEqual(args[args.index("-m") + 1] if "-m" in args else None, ("local/ask", None, "local/parent")[index])
            self.assertEqual(args[args.index("--variant") + 1] if "--variant" in args else None, ("low", None, "high")[index])
            self.assertEqual([args[i + 1] for i, arg in enumerate(args) if arg == "--file"],
                             ([image["path"]], [note["path"]], [])[index])
            self.assertEqual(env, {"AGENTSDOCK_CANVAS_DIR": str(self.path.parent.resolve())} if index else {})
            self.assertEqual("Only in native history" in prompt, index == 1)
            self.assertEqual("[Attached files: chart.png]" in prompt, index == 1)
            self.assertEqual(image["path"] in prompt, index == 0)
            if index == 2:
                self.assertNotIn("--agent", args)
                self.assertEqual(config, {"permission": {"*": "allow"}})
            else:
                agent = config["agent"][args[args.index("--agent") + 1]]
                self.assertEqual(agent["mode"], "primary")
                self.assertEqual(agent["permission"]["external_directory"], {f"{self.path.parent.resolve()}/*": "allow"})
                for tool in ("bash", "edit", "write", "patch"):
                    self.assertEqual(agent["permission"][tool], "allow" if index else "deny")
                if not index:
                    self.assertEqual(agent["permission"]["task"], "deny")
                    self.assertEqual(agent["permission"]["*"], "deny")
                    self.assertEqual(agent["permission"]["read"], "allow")
        self.assertEqual(self.chat, parent)
        self.main_turn.assert_not_awaited()

    async def test_opencode_masks_inline_and_environment_keys_in_steps_and_answer(self):
        self.use_opencode()
        tool = _tool_event()
        tool["part"]["state"]["output"] = "Result: fixture-inline-key"
        self.stream.write_text(json.dumps([_reasoning_event("Checking fixture-env-key"), tool,
                                           _step_finish("tool-calls"), _text_event("Read fixture-"),
                                           _text_event("inline-key with fixture-env-key"), _step_finish()]))
        config = {"provider": {"example": {"options": {"apiKey": "fixture-inline-key"}}}}
        with patch.dict(os.environ, OPENCODE_CONFIG_CONTENT=json.dumps(config), FIXTURE_API_KEY="fixture-env-key"):
            await self.post(model="local/ask")
            reply = (await self.listed())[0]["messages"][0]["reply"]
        self.assertEqual(reply["text"], "Read [redacted] with [redacted]")
        self.assertEqual(reply["steps"][0]["title"], "Checking [redacted]")
        self.assertEqual(reply["steps"][1]["output"], "Result: [redacted]")

    async def test_opencode_rejects_ineligible_comments_before_admission_and_has_no_composer_side_chat(self):
        self.use_opencode()
        with self.assertRaises(server.side_questions.SideQuestionError) as blocked:
            await server.create_native_side_chat(self.sid)
        self.assertEqual(blocked.exception.status_code, 503)
        note = await self.upload("note.txt", "text/plain")
        with patch.object(server, "MAX_OPENCODE_ATTACHMENT_FILE_BYTES", 1):
            for status, session, fields in [
                (409, {"opencode_session_id": None}, {}),
                (409, {"opencode_session_cwd": str(self.root.parent)}, {}),
                (409, {"cwd": str(self.root / "missing")}, {}),
                (409, {"opencode_permission_mode": "plan"}, {"mode": "edit"}),
                (400, {}, {"model": "local/parent", "effort": "low"}),
                (413, {}, {"file_ids": [note["id"]]}),
            ]:
                with self.subTest(session=session, fields=fields), patch.dict(self.chat, session):
                    response = await self.client.post(self.url, json={**self.body, "model": None, **fields})
                    self.assertEqual(response.status_code, status, response.text)
        # Returning unavailable for a plain comment would dispatch it to the main runner, which can reset the binding.
        for session, mode in [({"opencode_permission_mode": "plan"}, "edit"),
                              ({"opencode_session_cwd": str(self.root.parent)}, "ask")]:
            with self.subTest(session=session), patch.dict(self.chat, session):
                response = await self.client.post(self.url, json={**self.body, "mode": mode})
                self.assertEqual(response.status_code, 409, response.text)
        self.assertEqual(await self.listed(), [])
        self.assertFalse(self.calls.exists())
        self.main_turn.assert_not_awaited()

    async def test_opencode_requires_a_distinct_consistent_fork_and_completed_turn(self):
        self.use_opencode()
        parent = deepcopy(self.chat)
        server.STORE.sessions["foreign"].update(backend="opencode", opencode_session_id="ses_foreign")
        for events in ([_step_start("ses_parent")], [_step_start("--bad-id")], [_step_start("ses_foreign")],
                       [_step_start(), _text_event(session_id="ses_unrelated")],
                       [_text_event()], [_text_event(), _step_finish("tool-calls")],
                       [_text_event("not the answer"), _tool_event(), _step_finish("tool-calls"), _step_finish()],
                       [_text_event(), _step_finish("length")], [_text_event(), _step_finish(), 1],
                       [_text_event(), {"type": "error", "sessionID": FORK_ID, "error": "private"}]):
            with self.subTest(events=events):
                self.stream.write_text(json.dumps(events))
                handle = await server.create_canvas_comment_side_chat(self.sid)
                with self.assertRaises(server.side_questions.SideQuestionError) as failed:
                    await handle.ask("question", history=[])
                self.assertNotIn("private", str(failed.exception))
        for args, _, _, _, db, _ in map(json.loads, self.calls.read_text().splitlines()):
            self.assertEqual(args[0], "run")
            self.assertFalse(Path(db).parent.exists())
        self.assertEqual(self.chat, parent)

    async def test_opencode_requires_database_isolation_and_cleans_up_before_first_event(self):
        self.use_opencode()
        sentinel = self.root / "ignores-db"
        sentinel.touch()
        self.stream.write_text(json.dumps(["hold"]))
        handle = await server.create_canvas_comment_side_chat(self.sid)
        with self.assertRaises(server.side_questions.SideQuestionError):
            await asyncio.wait_for(handle.ask("question", history=[]), 5)
        self.assertFalse(self.calls.exists())
        sentinel.unlink()
        thread = await self.post(model="local/ask")
        async with asyncio.timeout(10):
            while not self.calls.exists() or not self.calls.read_text():
                await asyncio.sleep(.01)
            run = json.loads(self.calls.read_text())
            self.assertEqual((await self.client.delete(f"{self.url}/{thread['id']}")).status_code, 200)
        self.assertFalse(Path(run[-2]).parent.exists())
        with self.assertRaises(ProcessLookupError):
            os.kill(run[-1], 0)
        self.main_turn.assert_not_awaited()

    async def test_opencode_deleting_a_running_comment_reaps_the_child_and_leaves_the_parent_running(self):
        self.use_opencode()
        # The first main turn has announced its native ID but has not yet saved it.
        self.chat.pop("opencode_session_id")
        self.chat.pop("opencode_session_cwd")
        running = {"backend": "opencode", "provider_session_id": "ses_parent", "cwd": str(self.root), "run_id": "main"}
        self.enterContext(patch.dict(server.ACTIVE, {self.sid: running}))
        tool = _tool_event()
        tool["part"]["state"] = {"status": "running", "input": {"pattern": "*"}}
        self.stream.write_text(json.dumps([_step_start(), tool, "hold"]))
        thread = await self.post(model="local/ask")
        async with asyncio.timeout(10):
            while not (steps := (await self.client.get(self.url)).json()["threads"][0]["messages"][0]["reply"].get("steps")):
                await asyncio.sleep(.01)
            self.assertEqual(steps[0]["status"], "running")
            self.assertEqual((await self.client.delete(f"{self.url}/{thread['id']}")).status_code, 200)
        run = json.loads(self.calls.read_text())
        self.assertFalse(Path(run[-2]).parent.exists())
        with self.assertRaises(ProcessLookupError):
            os.kill(run[-1], 0)
        self.assertIs(server.ACTIVE[self.sid], running)
        self.assertEqual(running["provider_session_id"], "ses_parent")
        self.assertNotIn("opencode_session_id", self.chat)
        self.main_turn.assert_not_awaited()
