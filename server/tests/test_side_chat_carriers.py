"""Both side chat entry points against a carrier that exists only here.

The composer's Side chat and Canvas comment threads reach a backend through side_questions.SideChatCarrier and
the server's SIDE_CHAT_CARRIERS alone. A backend that registers a carrier therefore needs nothing else: these
tests register one for a backend the server does not know and use nothing but the entry points.
"""
import asyncio
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import tempfile
import unittest
from unittest.mock import patch
import uuid

import agent_server as server
from side_questions import SideChatCarrier, SideQuestionError, SyncedSideChats


class Carrier(SideChatCarrier):
    """Keeps its side conversation, as a native fork would, and can wait for an approval."""

    approvals = True
    made: list["Carrier"] = []

    @staticmethod
    def provider_id(session):
        return str(session.get("fake_session_id") or "")

    @classmethod
    def available(cls, session, question, *, edit):
        return bool(cls.provider_id(session)) and (not edit or session.get("fake_edits") is True)

    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.asked, self.closed, self.conversation = [], 0, self.persisted_state
        Carrier.made.append(self)

    def lacks(self, history, *, edit=False):
        return bool(history) and self.conversation is None

    async def ask(self, question, *, history, edit=False, on_step=None):
        self.asked.append((question, history, edit))
        self.conversation = self.conversation or {"side": f"conversation of {self.binding['parent_id']}"}
        await self.persist_state(self.conversation)
        if on_step is not None:
            await on_step({"id": "step-1", "kind": "tool", "title": "look", "status": "completed"})
        if question.endswith("hold"):
            await asyncio.Event().wait()  # as a run that waits for an approval nobody gives
        if question.endswith("replace the session"):
            server.STORE.sessions[self.session_id]["fake_session_id"] += "-replaced"
        return {"answer": f"answer {len(self.asked)}", "context_note": "Fake context"}

    async def close(self):
        self.closed += 1


class SideChatCarrierTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.chat = {"id": "chat", "backend": "fake", "fake_session_id": "parent-1"}
        self.enterContext(patch.dict(server.SIDE_CHAT_CARRIERS, {"fake": Carrier}))
        self.enterContext(patch.dict(server.STORE.sessions, {"chat": self.chat}))
        self.enterContext(patch.object(Carrier, "made", []))

    def comment(self, mode, body):
        anchor = {"canvas_id": "summary", "tag": "td", "text": "loss 2.41", "html": ""}
        return server.agentsdock_canvas.comment_prompt(self.root / "report.canvas.tsx", 7, anchor, mode, body, follow_up=False)[0]

    async def test_the_capability_lists_a_composer_carrier_while_it_is_usable(self):
        async def listed():
            with patch.object(server, "working_tmux_bin", return_value=None):
                return "fake" in (await server.health())["capabilities"]["side_questions"]["backends"]

        self.assertTrue(await listed())
        with patch.object(Carrier, "usable", staticmethod(lambda: False)):
            self.assertFalse(await listed())
        with patch.object(Carrier, "composer", False):
            self.assertFalse(await listed())

    async def test_the_composers_side_chat_keeps_one_carrier_for_the_conversation_and_closes_it_when_it_ends(self):
        key = ("owner", "chat")
        chats = SyncedSideChats(self.root / "side.sqlite3", native_factory=server.create_native_side_chat)
        self.addAsyncCleanup(chats.close)
        side_chat = (await chats.snapshot(*key))["side_chat_id"]

        async def answered(request_id, question, after):
            await chats.submit(*key, request_id, question, side_chat, after)
            await asyncio.gather(chats.tasks[key], return_exceptions=True)
            return (await chats.snapshot(*key))["exchanges"][-1]

        first = await answered("one", "which?", None)
        self.assertEqual([first[field] for field in ("status", "backend", "answer", "context_note")], ["completed", "fake", "answer 1", "Fake context"])
        # A step that any carrier reports is recorded with the exchange.
        self.assertEqual([step["title"] for step in first["steps"]], ["look"])
        await answered("two", "and then?", "one")
        (carrier,) = Carrier.made
        # The carrier keeps the conversation, so the follow-up reaches it as typed, with the exchanges so far.
        self.assertEqual(carrier.asked, [("which?", [], False), ("and then?", [{"question": "which?", "response": "answer 1"}], False)])
        self.assertEqual((carrier.durable, carrier.closed), (True, 0))
        # A stopped message: the task that awaits `ask` is cancelled, then the carrier is closed.
        await chats.submit(*key, "three", "hold", side_chat, "two")
        while len(carrier.asked) < 3:
            await asyncio.sleep(0.01)
        self.assertEqual((await chats.cancel(*key, "three"))["exchanges"][-1]["status"], "cancelled")
        self.assertEqual(carrier.closed, 1)
        # The next message gets a new carrier with what the closed one saved: it takes the conversation up again.
        await answered("four", "still there?", "three")
        self.assertEqual((len(Carrier.made), Carrier.made[1].persisted_state), (2, {"side": "conversation of parent-1"}))
        self.assertEqual(Carrier.made[1].asked[0][0], "still there?")
        # Clear ends the conversation: the carrier is closed, and the next one starts with nothing saved.
        side_chat = (await chats.clear(*key, side_chat))["side_chat_id"]
        self.assertEqual(Carrier.made[1].closed, 1)
        await answered("five", "again?", None)
        self.assertEqual((len(Carrier.made), Carrier.made[2].persisted_state), (3, None))
        # The chat's provider conversation is another one now: the side conversation ends instead of answering.
        self.chat["fake_session_id"] = "parent-2"
        refused = await answered("six", "stale?", "five")
        self.assertEqual((refused["status"], refused["error"], len(Carrier.made[2].asked)), ("failed", "side_question_http_410", 1))

    async def test_a_canvas_comment_asks_the_carrier_whether_and_how_it_can_answer(self):
        history = [{"question": "Question: why?", "response": "Because."}]
        earlier = "Earlier question in this comment thread:\nQuestion: why?\n\nIts answer:\nBecause.\n\n"
        question, edit = self.comment("ask", "which one?"), self.comment("edit", "shorten it")
        available = lambda prompt: server.canvas_comment_side_chat_available("chat", prompt)
        # The carrier decides per mode, for the chat as it is; a backend without a carrier starts a turn.
        self.assertEqual((available(question), available(edit)), (True, False))
        self.chat["fake_edits"] = True
        self.assertTrue(available(edit))
        with patch.dict(self.chat, {"fake_session_id": ""}):
            self.assertFalse(available(question))
        with patch.dict(self.chat, {"backend": "unknown"}):
            self.assertFalse(available(question))
        # Every comment gets a new carrier that is told the mode. The store's saved state is not passed on, so
        # the carrier starts from the chat alone and the thread's earlier exchanges are in the question.
        for prompt in (question, edit):
            handle = await server.create_canvas_comment_side_chat("chat", persisted_state={"fake": {"old": 1}}, durable=True)
            self.assertEqual((await handle.ask(prompt, history=history))["answer"], "answer 1")
            await handle.close()
        self.assertEqual([(carrier.asked, carrier.durable, carrier.persisted_state, carrier.closed) for carrier in Carrier.made], [
            ([(earlier + question, [], False)], False, None, 1), ([(earlier + edit, [], True)], False, None, 1)])
        # A carrier that can wait for an approval is bounded, so an unanswered one frees the Canvas file.
        with patch.object(server, "CANVAS_COMMENT_SIDE_CHAT_SECONDS", 0.05), self.assertRaises(TimeoutError):
            await (await server.create_canvas_comment_side_chat("chat")).ask(self.comment("edit", "hold"), history=[])
        self.assertEqual(len(server.CANVAS_EDIT_LOCKS), 0)
        # The chat's provider conversation is replaced while a comment runs. A question's answer is dropped. An
        # edit request has changed the file by then, so its reply is delivered.
        with self.assertRaises(SideQuestionError) as dropped:
            await (await server.create_canvas_comment_side_chat("chat")).ask(self.comment("ask", "replace the session"), history=[])
        self.assertEqual(dropped.exception.status_code, 410)
        applied = await (await server.create_canvas_comment_side_chat("chat")).ask(self.comment("edit", "replace the session"), history=[])
        self.assertEqual(applied["answer"], "answer 1")
        # A carrier for Canvas comments only: the composer's Side chat refuses it, a comment thread does not.
        with patch.object(Carrier, "composer", False):
            with self.assertRaises(SideQuestionError) as refused:
                await server.create_native_side_chat("chat")
            self.assertEqual(refused.exception.status_code, 503)
            await (await server.create_canvas_comment_side_chat("chat")).ask(question, history=[])


class ActiveTurnOneSideChatTests(unittest.IsolatedAsyncioTestCase):
    def _write_cursor_store(self, config_dir: Path, cwd: str, provider_id: str, root_blob_id: str) -> Path:
        bucket = hashlib.md5(cwd.encode(), usedforsecurity=False).hexdigest()
        session_dir = config_dir / "chats" / bucket / provider_id
        session_dir.mkdir(parents=True, exist_ok=True)
        (session_dir / "meta.json").write_text(json.dumps({"cwd": cwd}))
        with closing(sqlite3.connect(session_dir / "store.db")) as db:
            db.execute("CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT)")
            db.execute("CREATE TABLE IF NOT EXISTS blobs (id TEXT PRIMARY KEY, data BLOB)")
            meta = {"agentId": provider_id, "latestRootBlobId": root_blob_id}
            db.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('0', ?)", (json.dumps(meta).encode().hex(),))
            if root_blob_id:
                db.execute("INSERT OR REPLACE INTO blobs (id, data) VALUES (?, ?)", (root_blob_id, b"\x0a\x20" + b"\x00" * 32))
            db.commit()
        return session_dir

    async def test_cursor_turn_one_side_chat_resolves_live_provider_id_once_store_has_context(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            cwd = str(root / "workspace")
            Path(cwd).mkdir()
            config_dir = root / "cursor-config"
            provider_id = str(uuid.uuid4())
            chat = {"id": "cursor-chat-1", "backend": server.BACKEND_CURSOR, "cwd": cwd}

            with (
                patch.dict(os.environ, {"CURSOR_CONFIG_DIR": str(config_dir)}),
                patch.dict(server.STORE.sessions, {"cursor-chat-1": chat}),
                patch.dict(server.ACTIVE, {
                    "cursor-chat-1": {"run_id": "run-1", "backend": server.BACKEND_CURSOR, "provider_turn_ready": False},
                }),
                patch.dict(server.CURRENT_TURNS, {
                    "cursor-chat-1": {"run_id": "run-1", "backend": server.BACKEND_CURSOR, "provider_context_mode": "chat"},
                }),
            ):
                await server.mark_provider_turn_ready("cursor-chat-1", "run-1", provider_id)
                self.assertEqual(server.CURRENT_TURNS["cursor-chat-1"]["provider_session_id"], provider_id)

                # Before Cursor writes a root blob, provider_id stays empty so no premature binding is saved.
                self._write_cursor_store(config_dir, cwd, provider_id, root_blob_id="")
                self.assertEqual(server.CursorSideChat.provider_id(chat), "")
                with self.assertRaises(SideQuestionError) as early:
                    await server.create_native_side_chat("cursor-chat-1")
                self.assertEqual(early.exception.status_code, 409)

                # Once a root blob is flushed, Turn 1 Side chat binds cleanly even before cursor_session_id is persisted.
                self._write_cursor_store(config_dir, cwd, provider_id, root_blob_id="ab" * 32)
                self.assertEqual(server.CursorSideChat.provider_id(chat), provider_id)
                native = await server.create_native_side_chat("cursor-chat-1")

                # Clearing ACTIVE during teardown before persist_run_provider_session keeps the binding valid via CURRENT_TURNS.
                await server.clear_active_process("cursor-chat-1", expected_run_id="run-1")
                self.assertEqual(server.CursorSideChat.provider_id(chat), provider_id)
                self.assertEqual(native.current()["id"], "cursor-chat-1")

                # Standalone turns never leak their provider session into the chat's Side chat.
                server.CURRENT_TURNS["cursor-chat-1"]["provider_context_mode"] = "standalone"
                self.assertEqual(server.CursorSideChat.provider_id(chat), "")

                # Once Turn 1 persists cursor_session_id and clears CURRENT_TURNS, the binding stays valid with zero 410.
                chat["cursor_session_id"] = provider_id
                server.CURRENT_TURNS.pop("cursor-chat-1", None)
                self.assertEqual(server.CursorSideChat.provider_id(chat), provider_id)
                self.assertEqual(native.current()["cursor_session_id"], provider_id)

    async def test_cursor_turn_one_copied_side_chat_copies_live_provider_id_without_persisted_key(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            cwd = str(root / "workspace")
            Path(cwd).mkdir()
            config_dir = root / "cursor-config"
            provider_id = str(uuid.uuid4())
            self._write_cursor_store(config_dir, cwd, provider_id, root_blob_id="cd" * 32)
            chat = {"id": "cursor-chat-2", "backend": server.BACKEND_CURSOR, "cwd": cwd}

            copied_sources: list[str] = []

            class FakeStdin:
                def write(self, _data: bytes) -> None:
                    pass
                async def drain(self) -> None:
                    pass
                def close(self) -> None:
                    pass

            class FakeStdout:
                def __init__(self) -> None:
                    self._lines = [json.dumps({"type": "result", "is_error": False, "result": "About 3x faster."}).encode() + b"\n"]
                def __aiter__(self):
                    return self
                async def __anext__(self) -> bytes:
                    if not self._lines:
                        raise StopAsyncIteration
                    return self._lines.pop(0)

            class FakeProc:
                returncode = 0
                stdin = FakeStdin()
                stdout = FakeStdout()

            async def fake_subprocess(*_args, **_kwargs):
                return FakeProc()

            def fake_copy_session(source_id: str, copy_id: str, copy_cwd: str):
                copied_sources.append(source_id)
                return []

            with (
                patch.dict(os.environ, {"CURSOR_CONFIG_DIR": str(config_dir)}),
                patch.dict(server.STORE.sessions, {"cursor-chat-2": chat}),
                patch.dict(server.CURRENT_TURNS, {
                    "cursor-chat-2": {
                        "run_id": "run-2",
                        "backend": server.BACKEND_CURSOR,
                        "provider_context_mode": "chat",
                        "provider_session_id": provider_id,
                    },
                }),
                patch.object(server, "HUB_PROVIDER_INSTALL", False),
                patch.object(server, "resolve_cursor_executable", return_value="/usr/bin/true"),
                patch.object(server.cursor_history, "copy_session", side_effect=fake_copy_session),
                patch.object(server.SIDE_QUESTIONS.synced.store, "record_copy"),
                patch.object(server.SIDE_QUESTIONS.synced.store, "forget_copy"),
                patch.object(asyncio, "create_subprocess_exec", side_effect=fake_subprocess),
            ):
                native = await server.create_native_side_chat("cursor-chat-2")
                result = await native.ask("How much faster?", history=[])
                self.assertEqual(result["answer"], "About 3x faster.")
                self.assertEqual(copied_sources, [provider_id])

    async def test_antigravity_turn_one_side_chat_resolves_live_provider_id_once_conversation_exists(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake_home = Path(tmp).resolve()
            native_id = str(uuid.uuid4())
            chat = {"id": "gemini-chat-1", "backend": server.BACKEND_GEMINI, "cwd": str(fake_home)}

            with (
                patch.object(server.Path, "home", return_value=fake_home),
                patch.dict(server.STORE.sessions, {"gemini-chat-1": chat}),
                patch.dict(server.CURRENT_TURNS, {
                    "gemini-chat-1": {
                        "run_id": "run-g1",
                        "backend": server.BACKEND_GEMINI,
                        "provider_context_mode": "chat",
                        "provider_session_id": native_id,
                    },
                }),
            ):
                # Before the conversation SQLite file appears on disk, provider_id and stored stay false.
                self.assertEqual(server.AntigravitySideChat.provider_id(chat), "")
                self.assertFalse(server.AntigravitySideChat.stored(chat))

                conv = server.gemini_history.conversation_path(fake_home, native_id)
                conv.parent.mkdir(parents=True, exist_ok=True)
                conv.write_bytes(b"")
                self.assertEqual(server.AntigravitySideChat.provider_id(chat), native_id)
                self.assertTrue(server.AntigravitySideChat.stored(chat))

                server.CURRENT_TURNS["gemini-chat-1"]["provider_context_mode"] = "standalone"
                self.assertEqual(server.AntigravitySideChat.provider_id(chat), "")
                self.assertFalse(server.AntigravitySideChat.stored(chat))

    async def test_claude_attachment_side_question_uses_read_only_fork_and_streams_read_steps(self):
        captured_cmd = []
        captured_stdin = []
        captured_env = {}
        steps = []

        class FakeStdin:
            def write(self, data):
                captured_stdin.append(data.decode())

            async def drain(self):
                pass

            def close(self):
                pass

        lines = [
            json.dumps({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "id": "tu-1", "name": "Read", "input": {"file_path": "/tmp/shot.png"}},
            ]}}).encode() + b"\n",
            json.dumps({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "tu-1", "content": "ok", "is_error": False},
            ]}}).encode() + b"\n",
            json.dumps({"type": "result", "is_error": False, "result": "It is a red pixel."}).encode() + b"\n",
        ]

        class FakeStdout:
            def __init__(self):
                self._it = iter(lines)

            def __aiter__(self):
                return self

            async def __anext__(self):
                try:
                    return next(self._it)
                except StopIteration:
                    raise StopAsyncIteration

        class FakeProc:
            returncode = 0
            stdin = FakeStdin()
            stdout = FakeStdout()

        async def fake_exec(*args, **kwargs):
            captured_cmd.extend(args)
            captured_env.update(kwargs.get("env") or {})
            return FakeProc()

        async def record_step(step):
            steps.append(step)

        with tempfile.TemporaryDirectory() as tmp:
            cwd = str(Path(tmp).resolve())
            claude_chat = {"id": "claude-chat-1", "backend": server.BACKEND_CLAUDE,
                           "claude_session_id": "claude-parent-1", "cwd": cwd}
            file_meta = {"id": "file_shot", "session_id": "claude-chat-1", "kind": "upload",
                         "filename": "shot.png", "path": "/tmp/shot.png", "size": 100, "content_type": "image/png"}
            fake_env = {
                "PATH": "/usr/bin",
                "CLAUDE_CODE_OAUTH_TOKEN": "sk-ant-oat-test-token",
                "CLAUDE_CODE_ENTRYPOINT": "parent-cli",
                "CLAUDECODE": "1",
                "AGENTSDOCK_SESSION_ID": "claude-chat-1",
                "TMUX": "/tmp/tmux-1",
            }
            with (
                patch.dict(server.STORE.sessions, {"claude-chat-1": claude_chat}),
                patch.object(server, "runner_env", return_value=fake_env),
                patch.object(server, "require_claude_oauth_token", return_value=None),
                patch.object(server, "claude_supports_no_session_persistence", return_value=True),
                patch.object(server, "resolve_claude_resume_provider", return_value=("claude-parent-1", None)),
                patch.object(server, "validate_session_file_ids", return_value=["file_shot"]),
                patch.object(server, "load_file_meta", return_value=file_meta),
                patch.object(server.asyncio, "create_subprocess_exec", side_effect=fake_exec),
            ):
                native = await server.create_native_side_chat("claude-chat-1")
                result = await native.ask(
                    "What color?",
                    history=[{"question": "Earlier?", "response": "Earlier answer"}],
                    on_step=record_step,
                    file_ids=("file_shot",),
                )
        self.assertEqual(result["answer"], "It is a red pixel.")
        self.assertEqual(captured_env.get("CLAUDE_CODE_OAUTH_TOKEN"), "sk-ant-oat-test-token")
        self.assertNotIn("CLAUDE_CODE_ENTRYPOINT", captured_env)
        self.assertNotIn("CLAUDECODE", captured_env)
        self.assertNotIn("AGENTSDOCK_SESSION_ID", captured_env)
        self.assertNotIn("TMUX", captured_env)
        self.assertNotIn("--dangerously-skip-permissions", captured_cmd)
        self.assertIn("--tools", captured_cmd)
        self.assertIn("Read", captured_cmd)
        self.assertIn("--allowedTools", captured_cmd)
        self.assertIn("--permission-mode", captured_cmd)
        self.assertIn("dontAsk", captured_cmd)
        self.assertIn("--fork-session", captured_cmd)
        self.assertIn("--no-session-persistence", captured_cmd)
        prompt_text = "".join(captured_stdin)
        self.assertIn("Earlier question in this side chat:", prompt_text)
        self.assertIn("[Attached files]", prompt_text)
        self.assertIn("/tmp/shot.png", prompt_text)
        self.assertEqual([(s["id"], s["status"], s["title"]) for s in steps], [
            ("tu-1", "running", "Read /tmp/shot.png"),
            ("tu-1", "completed", "Read /tmp/shot.png"),
        ])


if __name__ == "__main__":
    unittest.main()
