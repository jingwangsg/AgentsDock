"""Cursor CLI import: public exports only, exact native identity, isolated state."""
import asyncio
import hashlib
import json
import os
from pathlib import Path
import shutil
import sqlite3
import sys
import tempfile
import unittest
from unittest.mock import AsyncMock, patch

import agent_server as server
import cursor_history
from cursor_agent_client import CURSOR_PLUGIN_GIT_SSH_COMMAND, build_cursor_cmd
from tests.test_cursor_agent_client import FAKE_CLI_COMMAND_ENVIRONMENT, IMAGE_START_UP_FILES


def text_event(role, text):
    return {"role": role, "message": {"content": [{"type": "text", "text": text}]}}


def cursor_provider_envelope(prompt, *, memory=None, resumed=False):
    session = {"backend": "cursor", "cwd": "/tmp", "memory_seed": memory or ""}
    manifest = Path("/tmp/preview-fixture-manifest.json")
    if resumed:
        # A conversation that already holds the instructions and the memory: only the prompt is sent.
        session.update(cursor_session_id="resumed", memory_seed_used=True, cursor_instruction_version=server.CURSOR_PROMPT_POLICY_VERSION)
        session["cursor_instruction_hash"] = server.cursor_instruction_hash("sess_preview_fixture", session, manifest)
    return server.build_cursor_provider_prompt("sess_preview_fixture", session, prompt, manifest)[0]


def native_tool_binding():
    name = "plugin-agentsdock-" + "a" * 24 + "-native"
    return (
        "\n\n[AgentsDock tool binding]\n"
        f"For this turn only, use MCP server `{name}`, tool `run` "
        f"(Cursor tool `{name}-run`) for AgentsDock helpers. "
        "This supersedes older helper commands and earlier tool bindings. "
        "No shell fallback, credential lookup, or full-access permission is needed. "
        "Only this top-level agent may call it.\n[End AgentsDock tool binding]"
    )


def store_conversation(directory, prompts):
    """Give a fixture store a conversation in the CLI's layout: content-addressed blobs, a system and a
    context message, then each prompt with its answer, and one root per added message. Returns the id of
    each root by the number of messages it lists."""
    messages = [{"role": "system", "content": "system"}, {"role": "user", "content": "<user_info>context</user_info>"}]
    for number, prompt in enumerate(prompts):
        # The request id and the answer's id keep messages with equal text distinct blobs, as in the CLI's store.
        messages += [
            {"role": "user", "providerOptions": {"cursor": {"requestId": number}}, "content": [
                {"type": "text", "text": f"<timestamp>Saturday, Nov 28, 2026, 2:23 PM (UTC+8)</timestamp>\n<user_query>\n{prompt}\n</user_query>"},
            ]},
            {"role": "assistant", "id": str(number), "content": [{"type": "text", "text": "answer"}]},
        ]
    roots = {}
    with sqlite3.connect(directory / "store.db") as db:
        db.execute("CREATE TABLE blobs(id TEXT PRIMARY KEY, data BLOB)")

        def put(data):
            blob_id = hashlib.sha256(data).hexdigest()
            db.execute("INSERT INTO blobs VALUES (?, ?)", (blob_id, data))
            return blob_id

        entries = [b"\x0a\x20" + bytes.fromhex(put(json.dumps(message).encode())) for message in messages]
        for count in range(2, len(entries) + 1):
            roots[count] = put(b"".join(entries[:count]) + b"\x50\x01")
        metadata = json.loads(bytes.fromhex(db.execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))
        db.execute("UPDATE meta SET value = ? WHERE key = '0'",
                   (json.dumps({**metadata, "latestRootBlobId": roots[len(entries)]}).encode().hex(),))
    return roots


class CursorFixture:
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="cursor-import-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.config = self.root / ".cursor"
        self.cwd = self.root / "workspace"
        self.cwd.mkdir()
        self.enterContext(patch.object(Path, "home", return_value=self.root))
        self.enterContext(patch.dict(os.environ, {"CURSOR_CONFIG_DIR": str(self.config), "CURSOR_DATA_DIR": ""}))
        self.enterContext(patch.object(server, "local_claude_session_candidates", return_value=[]))
        self.enterContext(patch.object(server, "local_codex_session_candidates", return_value=[]))
        self.enterContext(patch.object(server, "other_local_instance_provider_keys", return_value=set()))

    def fixture(self, provider_id="native-cursor", *, cwd=None, title="Cursor native title", sidecar=None, metadata=None, events=None):
        cwd = str(cwd or self.cwd)
        bucket = hashlib.md5(cwd.encode(), usedforsecurity=False).hexdigest()
        directory = self.config / "chats" / bucket / provider_id
        directory.mkdir(parents=True, exist_ok=True)
        (directory / "meta.json").write_text(json.dumps({
            "schemaVersion": 1, "hasConversation": True, "cwd": cwd,
            "updatedAtMs": 1_790_000_000_000, **(sidecar or {}),
        }))
        with sqlite3.connect(directory / "store.db") as db:
            db.execute("CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT)")
            db.execute("INSERT OR REPLACE INTO meta VALUES ('0', ?)", (json.dumps({
                "agentId": provider_id, "name": title, **(metadata or {}),
            }).encode().hex(),))
        transcript = self.config / "projects" / cursor_history.project_slug(cwd) / "agent-transcripts" / provider_id / f"{provider_id}.jsonl"
        transcript.parent.mkdir(parents=True, exist_ok=True)
        records = events if events is not None else [
            text_event("user", "<timestamp>2026-09-20T00:00:00Z</timestamp>\n<user_query>Original question</user_query>"),
            text_event("assistant", "Original answer"),
        ]
        transcript.write_text("".join(json.dumps(event) + "\n" for event in records))
        return directory, transcript


FAKE_ASK_CLI = """#!PYTHON
import json, os, signal, sqlite3, sys, time
from pathlib import Path
config = Path(CONFIG)
copy_id = sys.argv[sys.argv.index('--resume') + 1]
question = sys.stdin.read()
(store,) = config.glob('chats/*/' + copy_id + '/store.db')
agent = json.loads(bytes.fromhex(sqlite3.connect(store).execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))['agentId']
(transcript,) = config.glob('projects/*/agent-transcripts')
(transcript / copy_id).mkdir()
with open(config / 'runs', 'a') as runs:
    runs.write(str(os.getpid()) + chr(10))
(config / 'env').write_text(json.dumps(sorted(name for name in os.environ if name.startswith(('AGENTSDOCK', 'TMUX')))))
if question.endswith('linger'):
    # As the real CLI: told to end, it takes a moment and writes its transcript last.
    def end(*_):
        time.sleep(0.35)
        (transcript / copy_id).mkdir(exist_ok=True)
        (transcript / copy_id / 'late.jsonl').write_text('late')
        os._exit(0)
    signal.signal(signal.SIGTERM, end)
if question.endswith('wait'):
    while not (config / 'go').exists():
        time.sleep(0.01)
if question.endswith(('hold', 'linger')):
    time.sleep(60)
print('progress that is not the result')
print(json.dumps({'type': 'result', 'is_error': 'fail' in question, 'result': json.dumps([agent == copy_id, sys.argv[1:], question])}))
"""


class CursorDiscoveryTests(CursorFixture, unittest.TestCase):
    def test_a_copied_session_is_a_session_of_its_own_and_its_source_is_only_read(self):
        directory, transcript = self.fixture()
        before = {path: path.read_bytes() for path in (directory / "meta.json", directory / "store.db")}
        copy, copy_transcript = cursor_history.copy_session("native-cursor", "copy-1", str(self.cwd))
        self.assertEqual((copy, copy_transcript), (directory.with_name("copy-1"), transcript.parent.with_name("copy-1")))
        with sqlite3.connect(copy / "store.db") as db:
            metadata = json.loads(bytes.fromhex(db.execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))
        self.assertEqual(metadata, {"agentId": "copy-1", "name": "Cursor native title"})
        self.assertEqual((copy / "meta.json").read_bytes(), before[directory / "meta.json"])
        self.assertEqual({path: path.read_bytes() for path in before}, before)
        with self.assertRaises(FileNotFoundError):
            cursor_history.copy_session("missing", "copy-2", str(self.cwd))
        self.assertFalse(directory.with_name("copy-2").exists())

    def test_a_copy_with_a_root_resumes_from_that_root_and_the_source_keeps_its_own(self):
        directory, _transcript = self.fixture()
        roots = store_conversation(directory, ["first prompt", "second prompt"])
        before = (directory / "store.db").read_bytes()
        copy, _copy_transcript = cursor_history.copy_session("native-cursor", "copy-1", str(self.cwd), roots[4])
        self.assertEqual(cursor_history.latest_root_blob_id("copy-1", str(self.cwd)), roots[4])
        self.assertEqual(cursor_history.latest_root_blob_id("native-cursor", str(self.cwd)), roots[6])
        self.assertEqual((directory / "store.db").read_bytes(), before)
        # Every blob is in the copy, so a root recorded for an earlier turn stays usable there.
        self.assertEqual(cursor_history.copy_session("copy-1", "copy-2", str(self.cwd), roots[6])[0], copy.with_name("copy-2"))
        with self.assertRaises(FileNotFoundError):
            cursor_history.copy_session("native-cursor", "copy-3", str(self.cwd), "ab" * 32)
        self.assertFalse(directory.with_name("copy-3").exists())

    def test_copy_session_across_cwd_buckets_updates_sidecar_and_preserves_blobs(self):
        dir_a = self.cwd
        dir_b = self.root / "workspace-b"
        dir_b.mkdir()
        directory_a, _ = self.fixture("native-cursor", cwd=dir_a)
        roots = store_conversation(directory_a, ["first prompt", "second prompt"])
        before_a = {p: p.read_bytes() for p in (directory_a / "meta.json", directory_a / "store.db")}

        copy_dir, copy_transcript = cursor_history.copy_session(
            "native-cursor", "migrated-b", str(dir_b), source_cwd=str(dir_a),
        )
        real_b = os.path.realpath(dir_b)
        expected_bucket_b = hashlib.md5(real_b.encode(), usedforsecurity=False).hexdigest()
        self.assertEqual(copy_dir, self.config / "chats" / expected_bucket_b / "migrated-b")
        self.assertEqual(
            copy_transcript,
            self.config / "projects" / cursor_history.project_slug(real_b) / "agent-transcripts" / "migrated-b",
        )
        self.assertEqual(json.loads((copy_dir / "meta.json").read_text())["cwd"], real_b)
        self.assertEqual(cursor_history.latest_root_blob_id("migrated-b", str(dir_b)), roots[6])
        self.assertTrue(cursor_history.has_blob("migrated-b", str(dir_b), roots[4]))
        self.assertEqual({p: p.read_bytes() for p in before_a}, before_a)

    def test_session_directory_prefers_target_and_preferred_cwd_over_duplicate_buckets(self):
        dir_a = self.cwd
        dir_b = self.root / "workspace-b"
        dir_c = self.root / "workspace-c"
        dir_b.mkdir()
        dir_c.mkdir()
        store_a, _ = self.fixture("dup-id", cwd=dir_a)
        roots_a = store_conversation(store_a, ["turn one", "turn two"])
        store_b, _ = self.fixture("dup-id", cwd=dir_b)
        roots_b = store_conversation(store_b, ["empty-context turn"])

        found_a, sidecar_a = cursor_history.session_directory("dup-id", str(dir_a))
        found_b, sidecar_b = cursor_history.session_directory("dup-id", str(dir_b))
        found_pref, _ = cursor_history.session_directory("dup-id", str(dir_b), preferred_cwd=str(dir_a))
        self.assertEqual((found_a, sidecar_a["cwd"]), (store_a, str(dir_a)))
        self.assertEqual((found_b, sidecar_b["cwd"]), (store_b, str(dir_b)))
        self.assertEqual(found_pref, store_a)
        self.assertEqual(cursor_history.latest_root_blob_id("dup-id", str(dir_a)), roots_a[6])
        self.assertEqual(cursor_history.latest_root_blob_id("dup-id", str(dir_b)), roots_b[4])
        self.assertEqual(cursor_history.latest_root_blob_id("dup-id", str(dir_b), preferred_cwd=str(dir_a)), roots_a[6])
        with self.assertRaises(FileNotFoundError):
            cursor_history.session_directory("dup-id", str(dir_c), allow_cross_bucket=False)

    def test_copy_subagent_session_across_cwd_buckets(self):
        dir_a = self.cwd
        dir_b = self.root / "workspace-b"
        dir_b.mkdir()
        real_a = os.path.realpath(dir_a)
        real_b = os.path.realpath(dir_b)
        bucket_a = self.config / "chats" / hashlib.md5(real_a.encode(), usedforsecurity=False).hexdigest()
        sub_src = bucket_a / "sub-orig"
        sub_src.mkdir(parents=True)
        (sub_src / "meta.json").write_text(json.dumps({"schemaVersion": 1, "isSubagent": True, "cwd": real_a}))
        with sqlite3.connect(sub_src / "store.db") as db:
            db.execute("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT)")
            db.execute("CREATE TABLE blobs(id TEXT PRIMARY KEY, data BLOB)")
            db.execute("INSERT INTO meta VALUES ('0', ?)", (json.dumps({
                "agentId": "sub-orig",
                "latestRootBlobId": "aa" * 32,
                "subagentInfo": {"parentAgentId": "parent-a", "rootParentAgentId": "parent-a", "toolCallId": "tc1"},
            }).encode().hex(),))
        tx_a = self.config / "projects" / cursor_history.project_slug(real_a) / "agent-transcripts" / "parent-a" / "subagents" / "sub-orig.jsonl"
        tx_a.parent.mkdir(parents=True)
        tx_a.write_text(json.dumps({"role": "user", "message": {"content": [{"type": "text", "text": "scan"}]}}) + "\n")

        copied_dir, copied_tx = cursor_history.copy_subagent_session(
            "sub-orig", "sub-migrated", "parent-b", str(dir_b), source_cwd=str(dir_a),
        )
        expected_bucket_b = self.config / "chats" / hashlib.md5(real_b.encode(), usedforsecurity=False).hexdigest()
        self.assertEqual(copied_dir, expected_bucket_b / "sub-migrated")
        self.assertEqual(json.loads((copied_dir / "meta.json").read_text())["cwd"], real_b)
        with sqlite3.connect(copied_dir / "store.db") as db:
            meta = json.loads(bytes.fromhex(db.execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))
        self.assertEqual(meta["agentId"], "sub-migrated")
        self.assertEqual(meta["subagentInfo"]["parentAgentId"], "parent-b")
        self.assertEqual(meta["subagentInfo"]["rootParentAgentId"], "parent-b")
        self.assertEqual(
            copied_tx,
            self.config / "projects" / cursor_history.project_slug(real_b) / "agent-transcripts" / "parent-b" / "subagents" / "sub-migrated.jsonl",
        )
        self.assertTrue(copied_tx.is_file())

    def test_a_store_is_read_for_a_rewind_only_while_its_session_can_be_copied(self):
        directory, _transcript = self.fixture()
        roots = store_conversation(directory, ["first prompt"])
        self.assertTrue(cursor_history.has_blob("native-cursor", str(self.cwd), roots[4]))
        self.assertFalse(cursor_history.has_blob("native-cursor", str(self.cwd), "ab" * 32))
        # A copy needs the session's sidecar: without it a rewind could not adopt anything it finds here.
        (directory / "meta.json").unlink()
        for read in (cursor_history.latest_root_blob_id, cursor_history.prompt_roots):
            with self.assertRaises(FileNotFoundError):
                read("native-cursor", str(self.cwd))
        with self.assertRaises(FileNotFoundError):
            cursor_history.has_blob("native-cursor", str(self.cwd), roots[4])
        # Nor is a store behind a symlink read or copied.
        linked, _transcript = self.fixture("linked")
        store_conversation(linked, ["first prompt"])
        (linked / "store.db").rename(self.root / "elsewhere.db")
        (linked / "store.db").symlink_to(self.root / "elsewhere.db")
        for use in (cursor_history.latest_root_blob_id, lambda provider_id, cwd: cursor_history.copy_session(provider_id, "copy-1", cwd)):
            with self.assertRaises(FileNotFoundError):
                use("linked", str(self.cwd))

    def test_metadata_that_names_no_root_is_an_unreadable_store_not_a_chat_without_a_conversation(self):
        # A run records what latest_root_blob_id returns, and "" in that record means the chat had no conversation.
        for number, value in enumerate(("", None, 7)):
            directory, _transcript = self.fixture(f"rootless-{number}")
            store_conversation(directory, ["first prompt"])
            with sqlite3.connect(directory / "store.db") as db:
                db.execute("UPDATE meta SET value = ? WHERE key = '0'", (json.dumps({"latestRootBlobId": value}).encode().hex(),))
            for read in (cursor_history.latest_root_blob_id, cursor_history.prompt_roots):
                with self.subTest(value=value, read=read.__name__), self.assertRaises(ValueError):
                    read(f"rootless-{number}", str(self.cwd))

    def test_each_prompt_is_paired_with_the_one_root_that_lists_the_messages_before_it(self):
        directory, _transcript = self.fixture()
        roots = store_conversation(directory, ["first prompt", "second prompt", "third prompt"])
        # No turn is before the prompt the conversation begins with.
        self.assertEqual(cursor_history.prompt_roots("native-cursor", str(self.cwd)),
                         [("first prompt", ""), ("second prompt", roots[4]), ("third prompt", roots[6])])
        with sqlite3.connect(directory / "store.db") as db:
            # A second root over the same four messages, and no root left over the first six.
            (four,) = db.execute("SELECT data FROM blobs WHERE id = ?", (roots[4],)).fetchone()
            twin = four[:-2] + b"\x50\x02"
            db.execute("INSERT INTO blobs VALUES (?, ?)", (hashlib.sha256(twin).hexdigest(), twin))
            db.execute("DELETE FROM blobs WHERE id = ?", (roots[6],))
        self.assertEqual(cursor_history.prompt_roots("native-cursor", str(self.cwd)),
                         [("first prompt", ""), ("second prompt", None), ("third prompt", None)])

    def test_a_prompt_in_the_opening_place_does_not_begin_the_conversation_when_one_is_before_it(self):
        directory, _transcript = self.fixture()
        roots = store_conversation(directory, ["first prompt", "second prompt"])
        with sqlite3.connect(directory / "store.db") as db:
            # The same store without a context message and without the first answer: system, first prompt,
            # second prompt, its answer. The second prompt stands where a conversation's first one does.
            (six,) = db.execute("SELECT data FROM blobs WHERE id = ?", (roots[6],)).fetchone()
            entries = [six[offset:offset + 34] for offset in range(0, 6 * 34, 34)]
            ids = {}
            for name, listed in (("before the second prompt", [0, 2]), ("latest", [0, 2, 4, 5])):
                data = b"".join(entries[index] for index in listed) + six[6 * 34:]
                ids[name] = hashlib.sha256(data).hexdigest()
                db.execute("INSERT INTO blobs VALUES (?, ?)", (ids[name], data))
            metadata = json.loads(bytes.fromhex(db.execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))
            db.execute("UPDATE meta SET value = ? WHERE key = '0'",
                       (json.dumps({**metadata, "latestRootBlobId": ids["latest"]}).encode().hex(),))
        self.assertEqual(cursor_history.prompt_roots("native-cursor", str(self.cwd)),
                         [("first prompt", None), ("second prompt", ids["before the second prompt"])])

    def test_native_title_and_exact_identity_are_read_only(self):
        directory, transcript = self.fixture()
        paths = [directory / "meta.json", directory / "store.db", transcript]
        before = [path.read_bytes() for path in paths]
        found = server.local_cursor_session_candidates(set())
        self.assertEqual([(row["backend"], row["provider_session_id"], row["label"], row["cwd"]) for row in found],
                         [("cursor", "native-cursor", "Cursor native title", str(self.cwd))])
        self.assertEqual(before, [path.read_bytes() for path in paths])
        self.assertEqual(server.local_cursor_session_candidates({"native-cursor"}), [])

    def test_placeholder_falls_back_to_sidecar_then_human_prompt(self):
        self.fixture(title=" New Agent ", sidecar={"title": "Sidecar title"})
        self.assertEqual(server.local_cursor_session_candidates(set())[0]["label"], "Sidecar title")
        self.fixture(title="New Agent")
        self.assertEqual(server.local_cursor_session_candidates(set())[0]["label"], "Original question")

    def test_native_title_wins_over_sidecar_and_prompt(self):
        self.fixture(title="Original Cursor name", sidecar={"title": "Stale sidecar name"})
        self.assertEqual(server.local_cursor_session_candidates(set())[0]["label"], "Original Cursor name")

    def test_sanitize_before_falling_back_to_sidecar(self):
        for title in (None, 42, "\x00\u200b", "New\u200b Agent", "x" * 4097):
            with self.subTest(title_type=type(title).__name__):
                self.fixture(title=title, sidecar={"title": "Native\x00 sidecar\n title"})
                self.assertEqual(server.local_cursor_session_candidates(set())[0]["label"],
                                 "Native sidecar title")

    def test_cursor_names_are_not_agentsdock_placeholders(self):
        for title in ("New chat", "Untitled", "New session - 2026-09-21"):
            with self.subTest(title=title):
                self.fixture(title=title)
                self.assertEqual(server.local_cursor_session_candidates(set())[0]["label"], title)
                self.assertEqual(server.cursor_native_session_title("native-cursor", str(self.cwd)), title)

    def test_fallback_uses_first_human_message_not_internal_or_latest_text(self):
        self.fixture(title="New Agent", events=[
            text_event("user", "Internal context, not a human message"),
            {"role": "user", "message": {"content": [{"type": "tool_result", "content": "Tool result"}]}},
            text_event("assistant", "Earlier assistant content"),
            text_event("user", "<user_query>" + "\n " * 100 + "First request\n continued</user_query>"),
            text_event("assistant", "An answer"),
            text_event("user", "<user_query>Latest request</user_query>"),
        ])
        self.assertEqual(server.local_cursor_session_candidates(set())[0]["label"],
                         "First request continued")

    def test_preview_is_message_text_not_a_placeholder_title(self):
        for message, expected in (("New chat", "New chat"), ("New Agent", "New Agent"),
                                  ("Fix\x00 the\n issue\u202e", "Fix the issue")):
            with self.subTest(message=message):
                self.fixture(title="New Agent", events=[text_event("user", f"<user_query>{message}</user_query>")])
                candidate = server.local_cursor_session_candidates(set())[0]
                self.assertEqual(candidate["label"], expected)
                self.assertEqual(candidate["cwd"], str(self.cwd))

    def test_no_native_title_or_user_text_uses_identity_not_project(self):
        self.fixture(title="New Agent", events=[text_event("assistant", "Assistant-only export")])
        self.assertEqual(server.local_cursor_session_candidates(set())[0]["label"], "Cursor chat native-c")

    def test_identical_previews_in_different_projects_stay_distinct(self):
        other = self.root / "another-project"
        other.mkdir()
        self.fixture("first", title="New Agent")
        self.fixture("second", title="New Agent", cwd=other)
        rows = server.local_cursor_session_candidates(set())
        self.assertEqual(len(rows), 2)
        self.assertEqual({row["label"] for row in rows}, {"Original question"})
        self.assertEqual({row["cwd"] for row in rows}, {str(self.cwd), str(other)})

    def test_actual_server_envelope_is_unwrapped_for_preview_and_history_projection(self):
        wrapped = cursor_provider_envelope("Fix the real issue")
        event = text_event("user", f"<user_query>\n{wrapped}\n</user_query>")
        directory, transcript = self.fixture(title="New Agent", events=[event])
        paths = [directory / "store.db", directory / "meta.json", transcript]
        before = [path.read_bytes() for path in paths]
        self.assertEqual(server.local_cursor_session_candidates(set())[0]["label"], "Fix the real issue")
        self.assertEqual(server.cursor_history_event_item(event, for_preview=True)["text"], "Fix the real issue")
        self.assertEqual(server.cursor_history_event_item(event)["text"], "Fix the real issue")
        self.assertEqual(before, [path.read_bytes() for path in paths])

    def test_cutoff_retry_prompts_are_omitted_from_native_import_while_user_go_on_is_kept(self):
        stream_ceiling_prompt = (
            f"{server.CURSOR_STREAM_CEILING_CONTINUE_PREFIX}\n"
            "AgentsDock ended the previous Cursor CLI process.\n"
            f"{server.CURSOR_STREAM_CEILING_CONTINUE_SUFFIX}"
        )
        in_turn_interrupted_retry = (
            "go on\n\n"
            "[AgentsDock interrupted sub-agents]\n"
            "The previous Cursor CLI process in this turn was ended while these sub-agents were still running. "
            "They ended with it and returned nothing:\n"
            "- Inspect logs (explore): agent ID sub-1\n"
            "Each one still has the context of its work so far. Continue that work by calling the Task tool "
            "with `resume` set to the agent ID and a prompt that says what remains; a command it was running "
            "when it was interrupted did not finish.\n"
            "[End AgentsDock interrupted sub-agents]"
        )
        for retry_prompt in (*sorted(server.CURSOR_PROVIDER_CUTOFF_RETRY_PROMPTS), stream_ceiling_prompt, in_turn_interrupted_retry):
            for wrapped_query in (retry_prompt, f"[Current user prompt]\n{retry_prompt}", cursor_provider_envelope(retry_prompt)):
                with self.subTest(retry_prompt=retry_prompt[:24], wrapped=wrapped_query[:24]):
                    event = text_event("user", f"<user_query>\n{wrapped_query}\n</user_query>")
                    self.assertIsNone(server.cursor_history_event_item(event))
                    self.assertIsNone(server.cursor_history_event_item(event, for_preview=True))
        for user_text in ("go on", "Please continue with section 2"):
            with self.subTest(user_text=user_text):
                real_event = text_event("user", f"<user_query>\n{user_text}\n</user_query>")
                self.assertEqual(server.cursor_history_event_item(real_event)["text"], user_text)
                self.assertEqual(server.cursor_history_event_item(real_event, for_preview=True)["text"], user_text)
                managed_event = text_event("user", f"<user_query>\n[Current user prompt]\n{user_text}\n</user_query>")
                self.assertEqual(server.cursor_history_event_item(managed_event, session_managed=True)["text"], user_text)

    def test_managed_cursor_history_unwraps_turns_and_omits_internal_wakes_and_synthetic_prompts(self):
        long_policy_body = (
            "You are operating through AgentsDock, backed by AgentsServer.\n"
            + ("- Policy detail line.\n" * 650)
            + "- Keep the final answer concise;\n"
        )
        turn1 = (
            "[AgentsDock provider instructions]\n"
            + long_policy_body
            + "[End AgentsDock provider instructions]\n\n"
            "[Current user prompt]\n"
            "First human prompt beyond 12k instruction header"
        )
        interrupted_suffix = (
            "\n\n[AgentsDock interrupted sub-agents]\n"
            "An earlier turn of this conversation was interrupted while these sub-agents were still running. "
            "They ended with it and returned nothing:\n"
            "- Check metrics (explore): agent ID sub-2\n"
            "Each one still has the context of its work so far. If the message above still calls for that work, "
            "continue it by calling the Task tool with `resume` set to the agent ID and a prompt that says what "
            "remains; a command it was running when it was interrupted did not finish. If the message asks for "
            "something else, leave them as they are.\n"
            "[End AgentsDock interrupted sub-agents]\n"
        )
        routes_suffix = (
            "\n\n[AgentsDock @chat routes]\n"
            '"@Peer · host" #1: route_id=route_1 alias=peer\n'
            "[End AgentsDock @chat routes]"
        )
        ts_a = "<timestamp>Monday, Nov 30, 2026, 7:49 PM (UTC)</timestamp>"
        ts_b = "<timestamp>Monday, Nov 30, 2026, 7:55 PM (UTC)</timestamp>"
        events = [
            # Turn 1 (>12 KiB instructions) — real prompt must survive without truncation.
            text_event("user", f"{ts_a}\n<user_query>\n{turn1}\n</user_query>"),
            {"role": "assistant", "message": {"content": [{"type": "text", "text": "Checking files"}, {"type": "tool_use", "name": "Read"}]}},
            # Mid-turn Cursor CLI re-emission of identical timestamp + user_query after tool_use.
            text_event("user", f"{ts_a}\n<user_query>\n{turn1}\n</user_query>"),
            text_event("assistant", "First reply"),
            # Hidden AgentsDock mailbox wake on Turn 2 (bare [Current user prompt]) — must be omitted.
            text_event("user", f"{ts_b}\n<user_query>\n[Current user prompt]\n{server.CHAT_MAILBOX_WAKE_PROMPT}\n</user_query>"),
            text_event("assistant", "Handled peer mail"),
            # Cursor CLI synthetic background-task & sub-agent notifications — must be omitted.
            text_event("user", f"{ts_b}\n<user_query>\nBriefly inform the user about the task result and perform any follow-up actions (if needed).\n</user_query>"),
            text_event("assistant", "Background command done"),
            text_event("user", f"{ts_b}\n<user_query>\nPerform any necessary follow-up actions in response to the subagent completion above. If no follow-up work is needed, no further action is required. If you mention an agent or subagent in your response, link it with the `[Name](id)` Don't use generic label such as `[agent]`, `[worker]`, or `[subagent]`. Don't repeat the same confirmation every time.\n</user_query>"),
            text_event("assistant", "Subagent done"),
            # Turn 3: bare [Current user prompt] + @chat routes + interrupted sub-agents suffix + final-result handoff.
            text_event(
                "user",
                f"{ts_b}\n<user_query>\n[Current user prompt]\nSecond human request{routes_suffix}"
                f"{interrupted_suffix}\n\n{server.LEGACY_PROVIDER_FINAL_RESULT_HANDOFF}\n</user_query>",
            ),
            text_event("assistant", "Second reply"),
            # Turn 4: Cursor <manually_attached_skills> before <timestamp> and <user_query>.
            text_event(
                "user",
                "<manually_attached_skills>\n<agent_skill fullPath=\"/tmp/goal.md\">goal</agent_skill>\n</manually_attached_skills>\n"
                f"{ts_b}\n<user_query>\n[Current user prompt]\n/goal finish all gates\n</user_query>",
            ),
            text_event("assistant", "Goal set"),
            # Legitimate repeated human prompt AFTER a completed text-only assistant reply — must be kept.
            text_event("user", f"{ts_b}\n<user_query>\n[Current user prompt]\n/goal finish all gates\n</user_query>"),
            text_event("assistant", "Still on it"),
        ]
        self.fixture(title="New Agent", events=events)
        _, items, _ = server.cursor_initial_history("native-cursor", str(self.cwd))
        user_texts = [item["text"] for item in items if item["kind"] == "user"]
        self.assertEqual(user_texts, [
            "First human prompt beyond 12k instruction header",
            "Second human request",
            "/goal finish all gates",
            "/goal finish all gates",
        ])

    def test_first_turn_mailbox_wake_still_marks_session_managed_and_skips_preview(self):
        events = [
            text_event("user", "<user_query>\n" + cursor_provider_envelope(server.CHAT_MAILBOX_WAKE_PROMPT) + "\n</user_query>"),
            text_event("assistant", "Read peer mail"),
            text_event("user", "<user_query>\n[Current user prompt]\nReal human follow-up\n</user_query>"),
            text_event("assistant", "Done"),
        ]
        self.fixture(title="New Agent", events=events)
        self.assertEqual(server.local_cursor_session_candidates(set())[0]["label"], "Real human follow-up")
        _, items, _ = server.cursor_initial_history("native-cursor", str(self.cwd))
        self.assertEqual(
            [(item["kind"], item["text"]) for item in items],
            [("assistant", "Read peer mail"), ("user", "Real human follow-up"), ("assistant", "Done")],
        )

    def test_native_unmanaged_session_preserves_literal_current_user_prompt_marker(self):
        events = [
            text_event("user", "<user_query>[Current user prompt]\nA native CLI user quotation</user_query>"),
            text_event("assistant", "Understood"),
        ]
        self.fixture(title="New Agent", events=events)
        _, items, _ = server.cursor_initial_history("native-cursor", str(self.cwd))
        self.assertEqual(items[0]["text"], "[Current user prompt]\nA native CLI user quotation")

    def test_gemini_initial_history_omits_wrapped_mailbox_wake_only(self):
        import gemini_history
        ctx = "Turn context"
        wrapped_wake = (
            f"[{gemini_history.CONTEXT_LABEL}; chars={len(ctx)}]\n"
            f"{ctx}\n[End {gemini_history.CONTEXT_LABEL}]\n\n"
            f"[Current user prompt]\n{server.CHAT_MAILBOX_WAKE_PROMPT}"
        )
        wrapped_real = (
            f"[{gemini_history.CONTEXT_LABEL}; chars={len(ctx)}]\n"
            f"{ctx}\n[End {gemini_history.CONTEXT_LABEL}]\n\n"
            "[Current user prompt]\nReal Gemini question"
        )
        fake_rows = [
            ("user", wrapped_wake),
            ("assistant", "Checked inbox"),
            ("user", wrapped_real),
            ("assistant", "Answered"),
        ]
        with patch.object(server.shutil, "which", return_value="/usr/bin/agy"), \
             patch.object(server.gemini_agent_client, "read_store", return_value=fake_rows):
            _, items, _ = server.gemini_initial_history("11111111-1111-1111-1111-111111111111", str(self.cwd))
        self.assertEqual(
            [(item["kind"], item["text"]) for item in items],
            [("assistant", "Checked inbox"), ("user", "Real Gemini question"), ("assistant", "Answered")],
        )

    def test_preview_uses_real_prompt_after_length_delimited_memory(self):
        prompt = "[Current user prompt]\nThis marker is part of my example"
        wrapped = cursor_provider_envelope(prompt, memory="Context with [Current user prompt] inside it")
        self.assertEqual(server.cursor_import_user_preview(wrapped), prompt)

    def test_resumed_current_prompt_requires_exact_tool_binding(self):
        wrapped = "[Current user prompt]\nActual request" + native_tool_binding()
        self.assertEqual(server.cursor_import_user_preview(wrapped), "Actual request")
        for malformed in (wrapped.replace("plugin-agentsdock-", "plugin-other-", 1),
                          wrapped.removesuffix("[End AgentsDock tool binding]")):
            self.assertEqual(server.cursor_import_user_preview(malformed), malformed)

    def test_current_prompt_with_generated_authority_suffix(self):
        authority = server.cross_chat_provider_authority_block(
            [], server.cross_chat_authority_path("run_preview_fixture", "a" * 32),
            "sess_preview_fixture", {"publish"}, "blocked", compact=True,
        )
        wrapped = "[Current user prompt]\nActual request" + authority
        self.assertEqual(server.cursor_import_user_preview(wrapped), "Actual request")

    def test_quoted_and_incomplete_envelopes_are_preserved(self):
        valid = cursor_provider_envelope("Actual request")
        for text in (
            "[Current user prompt]\nA native CLI user quotation",
            "Please explain this:\n" + valid,
            "```text\n" + valid + "\n```",
            valid.replace("[End AgentsDock provider instructions]", "[Other footer]"),
            valid.replace("You are operating through AgentsDock, backed by AgentsServer.", "Quoted instructions"),
            cursor_provider_envelope("Actual request", memory="abc").replace("chars=3", "chars=99"),
        ):
            with self.subTest(prefix=text[:35]):
                self.assertEqual(server.cursor_import_user_preview(text), text)

    def test_native_title_wins_even_when_first_message_has_policy(self):
        self.fixture(title="Original name", events=[text_event("user", "<user_query>" + cursor_provider_envelope("Actual request") + "</user_query>")])
        self.assertEqual(server.local_cursor_session_candidates(set())[0]["label"], "Original name")

    def test_empty_generated_prompt_does_not_hide_the_first_real_message(self):
        self.fixture(title="New Agent", events=[
            text_event("user", "<user_query>" + cursor_provider_envelope("") + "</user_query>"),
            text_event("user", "<user_query>First real request</user_query>"),
        ])
        self.assertEqual(server.local_cursor_session_candidates(set())[0]["label"], "First real request")

    def test_invalid_entries_do_not_hide_a_valid_main_session(self):
        self.fixture("valid")
        for index, values in enumerate([
            {"sidecar": {"hasConversation": False}}, {"sidecar": {"isSubagent": True}},
            {"sidecar": {"schemaVersion": 2}}, {"metadata": {"subagentInfo": {"parentId": "parent"}}},
            {"metadata": {"agentId": "foreign"}}, {"sidecar": {"cwd": "/wrong-workspace"}},
            {"sidecar": {"cwd": "relative"}}, {"sidecar": {"cwd": "\ud800"}},
            {"cwd": self.root / "deleted-project"},
        ]):
            self.fixture(f"invalid-{index}", **values)
        self.assertEqual([row.provider_id for row in cursor_history.local_sessions()], ["valid"])

    def test_missing_or_corrupt_sources_are_skipped(self):
        for file in ("meta.json", "store.db", "transcript"):
            with self.subTest(file=file):
                directory, transcript = self.fixture()
                target = transcript if file == "transcript" else directory / file
                saved = target.read_bytes()
                target.unlink()
                self.assertEqual(list(cursor_history.local_sessions()), [])
                target.write_bytes(saved)
        (directory / "meta.json").write_text("{" + "x" * cursor_history.MAX_METADATA_BYTES)
        self.assertEqual(list(cursor_history.local_sessions()), [])

    def test_symlinked_transcript_is_not_followed(self):
        _, transcript = self.fixture()
        outside = self.root / "unrelated.jsonl"
        transcript.rename(outside)
        transcript.symlink_to(outside)
        self.assertEqual(list(cursor_history.local_sessions()), [])

    def test_repeated_titles_are_not_identity_and_copied_ids_are_ambiguous(self):
        self.fixture("first")
        self.fixture("second")
        self.assertEqual(len(server.local_cursor_session_candidates(set())), 2)
        another = self.root / "another-workspace"
        another.mkdir()
        self.fixture("first", cwd=another)
        self.assertEqual([row["provider_session_id"] for row in server.local_cursor_session_candidates(set())], ["second"])

    def test_known_and_other_instance_ids_are_removed_before_limit(self):
        self.fixture("owned")
        self.fixture("available", sidecar={"updatedAtMs": 1_780_000_000_000})
        with patch.object(server, "other_local_instance_provider_keys", return_value={("cursor", "owned")}):
            found = server.local_session_candidates(1, set(), include_cursor=True)
        self.assertEqual([row["provider_session_id"] for row in found], ["available"])
        self.assertEqual(server.local_session_candidates(100, set()), [])
        self.assertEqual(server.local_session_candidates(100, {("cursor", "owned"), ("cursor", "available")}, include_cursor=True), [])

    def test_custom_root_keeps_native_home_export_location(self):
        directory, _ = self.fixture()
        custom = self.root / "custom-config"
        custom.mkdir()
        (self.config / "chats").rename(custom / "chats")
        with patch.dict(os.environ, {"CURSOR_CONFIG_DIR": str(custom)}):
            self.assertEqual(len(list(cursor_history.local_sessions())), 1)
            self.assertIsNotNone(cursor_history.find_session(directory.name, str(self.cwd)))

    def test_resume_rejects_wrong_workspace_and_invalid_ids(self):
        self.fixture()
        for provider_id, cwd in (("../native-cursor", str(self.cwd)), ("native-cursor", str(self.root)), ("native-cursor", "\ud800")):
            self.assertIsNone(cursor_history.find_session(provider_id, cwd))

    def test_custom_data_root_is_independent_from_configuration(self):
        self.fixture()
        data = self.root / "native-data"
        data.mkdir()
        (self.config / "projects").rename(data / "projects")
        with patch.dict(os.environ, {"CURSOR_DATA_DIR": str(data)}):
            self.assertEqual(len(list(cursor_history.local_sessions())), 1)
            self.assertEqual(len(server.cursor_initial_history("native-cursor", str(self.cwd))[1]), 2)

    def test_public_projection_preserves_repeats_and_omits_internal_content(self):
        events = [
            text_event("user", "unwrapped runtime context"),
            {"role": "user", "message": {"content": [{"type": "tool_result", "content": "not a user"}]}},
            text_event("user", "<user_query>Quote </user_query> literally</user_query>"),
            text_event("assistant", "Same reply"), text_event("assistant", "Same reply"),
            {"role": "assistant", "message": {"content": [{"type": "thinking", "text": "private"}, {"type": "tool_use", "text": "tool"}]}},
        ]
        self.fixture(events=events)
        _, items, _ = server.cursor_initial_history("native-cursor", str(self.cwd))
        self.assertEqual([(item["kind"], item["text"]) for item in items], [
            ("user", "Quote </user_query> literally"), ("assistant", "Same reply"), ("assistant", "Same reply"),
        ])

    def test_initial_snapshot_ignores_partial_record_and_detects_changes(self):
        _, transcript = self.fixture()
        with transcript.open("ab") as output:
            output.write(b'{"role":"assistant"')
        self.assertEqual(len(server.cursor_initial_history("native-cursor", str(self.cwd))[1]), 2)
        original = server.provider_history_source_snapshot
        def changed(*args):
            result = original(*args)
            with transcript.open("ab") as output:
                output.write(b'changed')
            return result
        with patch.object(server, "provider_history_source_snapshot", side_effect=changed):
            with self.assertRaises(ValueError):
                server.cursor_initial_history("native-cursor", str(self.cwd))


class CursorImportTests(CursorFixture, unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        super().setUp()
        state = self.root / "server-state"
        state.mkdir()
        self.enterContext(patch.object(server, "STATE_DIR", state))
        self.enterContext(patch.object(server, "SESSIONS_FILE", state / "sessions.json"))
        self.store = server.SessionStore()
        self.enterContext(patch.object(server, "STORE", self.store))
        self.enterContext(patch.object(server, "ensure_dirs", side_effect=lambda session_id=None:
            (server.session_dir(session_id) if session_id else state).mkdir(parents=True, exist_ok=True)))
        self.enterContext(patch.object(server, "ensure_codex_thread_not_pending_fork_cleanup"))
        self.fixture()

    def request(self, **kwargs):
        return server.BulkImportSessionsRequest(items=[{
            "provider_session_id": "native-cursor", "backend": "cursor", "cwd": str(self.cwd), **kwargs,
        }])

    async def test_a_side_run_of_a_chat_with_no_model_uses_the_servers_default_model(self):
        script = self.root / "agent"
        script.write_text(FAKE_ASK_CLI.replace("#!PYTHON", "#!" + sys.executable).replace("CONFIG", repr(str(self.config))))
        script.chmod(0o700)
        self.store.sessions["chat"] = {"id": "chat", "backend": "cursor", "cwd": str(self.cwd), "cursor_session_id": "native-cursor"}
        for offered, expected in [(True, ["--model", "gemini-4-neon-xhigh"]), (False, [])]:
            with self.subTest(offered=offered), patch.object(server, "resolve_cursor_executable", return_value=str(script)), \
                    patch.object(server, "CURSOR_DEFAULT_MODEL_OFFERED", offered):
                handle = await server.create_canvas_comment_side_chat("chat")
                _own, argv, _question = json.loads((await handle.ask("Question: why?", history=[]))["answer"])
                # The same model the chat's own turn would run.
                self.assertEqual(argv[8:], expected)

    async def test_a_canvas_question_is_answered_in_a_copy_of_the_session_deleted_once_its_answer_returns(self):
        directory = self.config / "chats" / hashlib.md5(str(self.cwd).encode(), usedforsecurity=False).hexdigest()
        transcripts = self.config / "projects" / cursor_history.project_slug(str(self.cwd)) / "agent-transcripts"
        before = (directory / "native-cursor" / "store.db").read_bytes()
        script = self.root / "agent"
        script.write_text(FAKE_ASK_CLI.replace("#!PYTHON", "#!" + sys.executable).replace("CONFIG", repr(str(self.config))))
        script.chmod(0o700)
        self.store.sessions["chat"] = {"id": "chat", "backend": "cursor", "cwd": str(self.cwd), "cursor_session_id": "native-cursor", "model": "auto"}
        with patch.object(server, "resolve_cursor_executable", return_value=str(script)):
            handle = await server.create_canvas_comment_side_chat("chat")
            # Cursor has no native replay: the thread's earlier exchange arrives in the question.
            answer = await handle.ask("Question: and then?", history=[{"question": "Question: why?", "response": "Because."}])
            is_own_chat, argv, question = json.loads(answer["answer"])
            self.assertTrue(is_own_chat)
            # Without the copy's id: read-only ask mode on the chat's model.
            self.assertEqual(argv[:4] + argv[5:], ["-p", "--output-format", "stream-json", "--resume", "--trust", "--mode", "ask", "--model", "auto"])
            self.assertEqual(question, "Earlier question in this comment thread:\nQuestion: why?\n\nIts answer:\nBecause.\n\nQuestion: and then?")
            # Nothing of the copy is left, and the chat's store was only read.
            self.assertEqual([path.name for path in directory.iterdir()], ["native-cursor"])
            self.assertEqual([path.name for path in transcripts.iterdir()], ["native-cursor"])
            self.assertEqual((directory / "native-cursor" / "store.db").read_bytes(), before)
            with self.assertRaises(server.side_questions.SideQuestionError) as failed:
                await handle.ask("fail", history=[])
            self.assertEqual(failed.exception.status_code, 503)
            self.assertEqual([path.name for path in directory.iterdir()], ["native-cursor"])
            # Cursor finds a session by its workspace: with the chat's gone, no copy is made to resume elsewhere.
            self.store.sessions["chat"]["cwd"] = str(self.root / "gone")
            with self.assertRaises(server.side_questions.SideQuestionError):
                await handle.ask("Question: why?", history=[])
            # A copy that cannot be made, here of a store that is not there, leaves no record either.
            self.store.sessions["chat"].update(cwd=str(self.cwd), cursor_session_id="native-cursor")
            handle = await server.create_canvas_comment_side_chat("chat")
            shutil.rmtree(directory / "native-cursor")
            with self.assertRaises(server.side_questions.SideQuestionError):
                await handle.ask("Question: why?", history=[])
        self.assertEqual(list(directory.iterdir()), [])
        self.assertEqual(server.SIDE_QUESTIONS.synced.store.recorded_copies("cursor"), [])

    async def test_a_side_chat_asks_each_question_in_a_new_copy_while_the_chats_turn_runs(self):
        directory = self.config / "chats" / hashlib.md5(str(self.cwd).encode(), usedforsecurity=False).hexdigest()
        transcripts = self.config / "projects" / cursor_history.project_slug(str(self.cwd)) / "agent-transcripts"
        script = self.root / "agent"
        script.write_text(FAKE_ASK_CLI.replace("#!PYTHON", "#!" + sys.executable).replace("CONFIG", repr(str(self.config))))
        script.chmod(0o700)
        session = self.store.sessions["chat"] = {"id": "chat", "backend": "cursor", "cwd": str(self.cwd), "cursor_session_id": "native-cursor", "model": "auto"}
        # The chat's own turn runs for the whole side chat.
        turns = {"chat": {"run_id": "run-1", "backend": "cursor"}}
        before = (directory / "native-cursor" / "store.db").read_bytes(), json.dumps(session, sort_keys=True), json.dumps(turns)
        key = ("owner", "chat")
        chats = server.side_questions.SyncedSideChats(self.root / "side.sqlite3", native_factory=server.create_native_side_chat)
        self.addAsyncCleanup(chats.close)
        side_chat = (await chats.snapshot(*key))["side_chat_id"]
        leftovers = lambda: ([path.name for path in directory.iterdir()], [path.name for path in transcripts.iterdir()])

        async def answered(request_id, question, after):
            await chats.submit(*key, request_id, question, side_chat, after)
            await chats.tasks[key]
            exchange = (await chats.snapshot(*key))["exchanges"][-1]
            self.assertEqual((exchange["request_id"], exchange["status"], exchange["backend"]), (request_id, "completed", "cursor"))
            self.assertEqual(exchange["context_note"], "The chat's native session from when the message was sent.")
            return exchange["answer"]

        with patch.object(server, "resolve_cursor_executable", return_value=str(script)), \
                patch.object(server, "CURRENT_TURNS", turns), patch.object(server, "BUSY_SESSIONS", {"chat"}), \
                patch.dict(os.environ, {"TMUX": "/tmp/tmux-0/default,1,0", "TMUX_PANE": "%1"}):
            first = await answered("one", "which?", None)
            is_own_chat, argv, question = json.loads(first)
            self.assertTrue(is_own_chat)
            # Read-only ask mode on the chat's model, as for a Canvas question.
            self.assertEqual(argv[:4] + argv[5:], ["-p", "--output-format", "stream-json", "--resume", "--trust", "--mode", "ask", "--model", "auto"])
            self.assertEqual(question, server.SIDE_QUESTION_INSTRUCTION + "Question:\nwhich?")
            # A question can run shell commands: it gets none of the chat's own coordinates, nor the server's terminal.
            self.assertEqual(json.loads((self.config / "env").read_text()), [])
            # Nothing is kept on the provider's side, so the follow-up carries the earlier exchange.
            second = await answered("two", "and then?", "one")
            self.assertEqual(json.loads(second)[2], server.SIDE_QUESTION_INSTRUCTION
                             + f"Earlier question in this side chat:\nwhich?\n\nYour answer:\n{first}\n\nQuestion:\nand then?")
            self.assertEqual(leftovers(), (["native-cursor"], ["native-cursor"]))
            # A stopped question: its process ends, and its copy and what the run left are deleted.
            await chats.submit(*key, "three", "hold", side_chat, "two")
            for _ in range(500):
                if (self.config / "runs").read_text().count("\n") == 3:
                    break
                await asyncio.sleep(0.01)
            self.assertEqual([len(names) for names in leftovers()], [2, 2])
            # While it runs, its copy is recorded: the next start removes it if this server ends here.
            (copy_id,) = set(leftovers()[0]) - {"native-cursor"}
            copies = server.SIDE_QUESTIONS.synced.store
            self.assertEqual(copies.recorded_copies("cursor"), [(copy_id, str(self.cwd))])
            held = int((self.config / "runs").read_text().split()[-1])
            self.assertEqual((await chats.cancel(*key, "three"))["exchanges"][-1]["status"], "cancelled")
            self.assertEqual(leftovers(), (["native-cursor"], ["native-cursor"]))
            self.assertEqual(copies.recorded_copies("cursor"), [])
            for _ in range(500):
                try:
                    os.kill(held, 0)
                except ProcessLookupError:
                    break
                await asyncio.sleep(0.01)
            else:
                self.fail("The stopped question's CLI still runs")
        # The chat's native store, its settings and its running turn were not touched.
        self.assertEqual(((directory / "native-cursor" / "store.db").read_bytes(), json.dumps(session, sort_keys=True), json.dumps(turns)), before)
        self.assertEqual(server.read_events("chat"), [])

    async def test_a_cursor_side_chat_streams_live_thinking_interim_text_and_tool_steps_with_redaction(self):
        gate = self.root / "release"
        script = self.root / "stream_agent"
        script.write_text(
            f"#!{sys.executable}\n"
            "import json, pathlib, sys, time\n"
            "sys.stdin.read()\n"
            f"gate = pathlib.Path({str(gate)!r})\n"
            "def emit(obj):\n"
            "    print(json.dumps(obj), flush=True)\n"
            "emit({'type': 'system', 'subtype': 'init', 'session_id': 'copy', 'model': 'gemini-4-neon-xhigh'})\n"
            "emit({'type': 'thinking', 'subtype': 'delta', 'text': 'Checking secret-tok-123 metrics.'})\n"
            "emit({'type': 'thinking', 'subtype': 'delta', 'text': '\\n\\nComparing YAM vs Tianji runs.'})\n"
            "emit({'type': 'thinking', 'subtype': 'completed'})\n"
            "emit({'type': 'assistant', 'message': {'role': 'assistant', 'content': [{'type': 'text', 'text': 'Checking secret-tok-123 logs now.'}]}})\n"
            "emit({'type': 'tool_call', 'subtype': 'started', 'call_id': 'c-read', 'tool_call': {'readToolCall': {'args': {'path': 'metrics.txt'}}}})\n"
            "emit({'type': 'tool_call', 'subtype': 'completed', 'call_id': 'c-read', 'tool_call': {'readToolCall': {'args': {'path': 'metrics.txt'}, 'result': {'success': {'content': 'ok'}}}}})\n"
            "emit({'type': 'tool_call', 'subtype': 'started', 'call_id': 'c-shell', 'tool_call': {'shellToolCall': {'args': {'command': 'echo secret-tok-123', 'description': 'Inspect run'}}}})\n"
            "while not gate.exists():\n"
            "    time.sleep(0.01)\n"
            "emit({'type': 'tool_call', 'subtype': 'completed', 'call_id': 'c-shell', 'tool_call': {'shellToolCall': {'args': {'command': 'echo secret-tok-123'}, 'result': {'success': {'stdout': 'line secret-tok-123', 'exitCode': 0}}}}})\n"
            "emit({'type': 'tool_call', 'subtype': 'started', 'call_id': 'c-fail', 'tool_call': {'shellToolCall': {'args': {'command': 'false'}}}})\n"
            "emit({'type': 'tool_call', 'subtype': 'completed', 'call_id': 'c-fail', 'tool_call': {'shellToolCall': {'args': {'command': 'false'}, 'result': {'success': {'stderr': 'boom secret-tok-123', 'exitCode': 2}}}}})\n"
            "emit({'type': 'tool_call', 'subtype': 'started', 'call_id': 'c-web', 'tool_call': {'webSearchToolCall': {'args': {'query': 'tianji benchmark'}}}})\n"
            "emit({'type': 'tool_call', 'subtype': 'completed', 'call_id': 'c-web', 'tool_call': {'webSearchToolCall': {'args': {'query': 'tianji benchmark'}, 'result': {'rejected': {'reason': 'blocked secret-tok-123'}}}}})\n"
            "emit({'type': 'assistant', 'message': {'role': 'assistant', 'content': [{'type': 'text', 'text': 'Final answer with secret-tok-123.'}]}})\n"
            "emit({'type': 'result', 'subtype': 'success', 'is_error': False, 'result': 'Checking secret-tok-123 logs now.Final answer with secret-tok-123.'})\n"
        )
        script.chmod(0o700)
        self.store.sessions["chat"] = {"id": "chat", "backend": "cursor", "cwd": str(self.cwd), "cursor_session_id": "native-cursor", "model": "auto"}
        key = ("owner", "chat")
        notified: list[tuple[str, str]] = []

        async def notify(owner: str, session_id: str) -> None:
            notified.append((owner, session_id))

        chats = server.side_questions.SyncedSideChats(
            self.root / "side-stream.sqlite3",
            native_factory=server.create_native_side_chat,
            notify=notify,
        )
        self.addAsyncCleanup(chats.close)
        side_chat = (await chats.snapshot(*key))["side_chat_id"]
        with patch.object(server, "resolve_cursor_executable", return_value=str(script)), \
                patch.object(server, "HUB_PROVIDER_INSTALL", True), \
                patch.object(server, "cursor_hub_env", side_effect=lambda env: {**env, "CURSOR_AUTH_TOKEN": "secret-tok-123"}):
            await chats.submit(*key, "req-1", "how did you calculate that?", side_chat)
            # Wait until live steps appear BEFORE releasing the shell command.
            live_exchange = None
            for _ in range(500):
                snap = await chats.snapshot(*key)
                ex = snap["exchanges"][-1]
                if any(step["id"] == "c-shell" and step["status"] == "running" for step in ex.get("steps", [])):
                    live_exchange = ex
                    break
                await asyncio.sleep(0.01)
            self.assertIsNotNone(live_exchange, "expected live steps while Cursor side chat is still running")
            self.assertEqual(live_exchange["status"], "running")
            self.assertGreaterEqual(len(notified), 4)
            # Check live steps order and redaction before completion.
            self.assertEqual([step["id"] for step in live_exchange["steps"]], ["thinking-1", "text-1", "c-read", "c-shell"])
            self.assertEqual(live_exchange["steps"][0]["status"], "completed")
            self.assertIn("Comparing YAM vs Tianji runs.", live_exchange["steps"][0]["title"])
            self.assertIn("[REDACTED]", live_exchange["steps"][0]["output"])
            self.assertNotIn("secret-tok-123", live_exchange["steps"][0]["output"])
            self.assertEqual(live_exchange["steps"][1]["title"], "Checking [REDACTED] logs now.")
            self.assertEqual(live_exchange["steps"][2], {"id": "c-read", "kind": "tool", "status": "completed", "title": "Read metrics.txt"})
            self.assertEqual(live_exchange["steps"][3], {"id": "c-shell", "kind": "command", "status": "running", "title": "Inspect run\n$ echo [REDACTED]"})
            # Let the CLI finish.
            gate.touch()
            await chats.tasks[key]
            done = (await chats.snapshot(*key))["exchanges"][-1]

        self.assertEqual(done["status"], "completed")
        # Final answer excludes the interim assistant text already reported as a step (and redacts secrets).
        self.assertEqual(done["answer"], "Final answer with [REDACTED].")
        by_id = {step["id"]: step for step in done["steps"]}
        self.assertEqual(by_id["c-shell"]["status"], "completed")
        self.assertEqual(by_id["c-shell"]["output"], "line [REDACTED]")
        self.assertEqual(by_id["c-fail"]["status"], "failed")
        self.assertEqual(by_id["c-fail"]["output"], "boom [REDACTED]")
        self.assertEqual(by_id["c-web"]["kind"], "web_search")
        self.assertEqual(by_id["c-web"]["status"], "failed")
        self.assertEqual(by_id["c-web"]["output"], "blocked [REDACTED]")
        self.assertNotIn("secret-tok-123", json.dumps(done))

    async def test_a_cursor_side_chat_survives_an_oversized_tool_result_line_and_fails_on_error_result(self):
        script = self.root / "big_line_agent"
        script.write_text(
            f"#!{sys.executable}\n"
            "import json, sys\n"
            "prompt = sys.stdin.read()\n"
            "print(json.dumps({'type': 'tool_call', 'subtype': 'started', 'call_id': 'c-big', 'tool_call': {'shellToolCall': {'args': {'command': 'cat huge.log'}}}}), flush=True)\n"
            "if 'error-case' in prompt:\n"
            "    print(json.dumps({'type': 'assistant', 'message': {'role': 'assistant', 'content': [{'type': 'text', 'text': 'Partial text'}]}}), flush=True)\n"
            "    print(json.dumps({'type': 'result', 'subtype': 'error', 'is_error': True, 'result': 'boom'}), flush=True)\n"
            "else:\n"
            "    print(json.dumps({'type': 'tool_call', 'subtype': 'completed', 'call_id': 'c-big', 'tool_call': {'shellToolCall': {'args': {'command': 'cat huge.log'}, 'result': {'success': {'stdout': 'x' * 5000, 'exitCode': 0}}}}}), flush=True)\n"
            "    print(json.dumps({'type': 'assistant', 'message': {'role': 'assistant', 'content': [{'type': 'text', 'text': 'Recovered cleanly.'}]}}), flush=True)\n"
            "    print(json.dumps({'type': 'result', 'subtype': 'success', 'is_error': False, 'result': 'Recovered cleanly.'}), flush=True)\n"
        )
        script.chmod(0o700)
        self.store.sessions["chat"] = {"id": "chat", "backend": "cursor", "cwd": str(self.cwd), "cursor_session_id": "native-cursor", "model": "auto"}
        steps: list[dict[str, object]] = []

        async def record_step(step: dict[str, object]) -> None:
            steps.append(dict(step))

        with patch.object(server, "resolve_cursor_executable", return_value=str(script)), \
                patch.object(server, "PROCESS_STREAM_LIMIT", 1024):
            reply = await server.CopiedSessionSideChat("chat").ask("check huge log", history=[], on_step=record_step)
            self.assertEqual(reply["answer"], "Recovered cleanly.")
            self.assertEqual([step["status"] for step in steps], ["running", "completed"])
            self.assertEqual(steps[-1]["id"], "c-big")
            self.assertEqual(steps[-1]["output"], "(output omitted: exceeded line limit)")
            with self.assertRaises(server.side_questions.SideQuestionError) as failed:
                await server.CopiedSessionSideChat("chat").ask("error-case", history=[], on_step=record_step)
            self.assertEqual(failed.exception.status_code, 503)

    async def test_after_a_rewind_during_its_run_a_canvas_question_is_dropped_and_an_edit_request_gets_its_reply(self):
        script = self.root / "agent"
        script.write_text(FAKE_ASK_CLI.replace("#!PYTHON", "#!" + sys.executable).replace("CONFIG", repr(str(self.config))))
        script.chmod(0o700)
        chat = self.store.sessions["chat"] = {"id": "chat", "backend": "cursor", "cwd": str(self.cwd), "model": "auto"}
        anchor = {"canvas_id": "summary", "tag": "td", "text": "loss 2.41", "html": ""}
        with patch.object(server, "resolve_cursor_executable", return_value=str(script)):
            for mode in ("ask", "edit"):
                chat["cursor_session_id"] = "native-cursor"
                for name in ("runs", "go"):
                    (self.config / name).unlink(missing_ok=True)
                prompt = server.agentsdock_canvas.comment_prompt(self.root / "report.canvas.tsx", 7, anchor, mode, "wait", follow_up=False)[0]
                asking = asyncio.ensure_future((await server.create_canvas_comment_side_chat("chat")).ask(prompt, history=[]))
                for _ in range(500):
                    if (self.config / "runs").exists():
                        break
                    await asyncio.sleep(0.01)
                # A rewind makes a copy of the session the chat's session while the comment's CLI runs.
                chat["cursor_session_id"] = "rewound-copy"
                (self.config / "go").touch()
                if mode == "ask":
                    # As a Codex or Claude comment: an answer about the conversation the chat has left is not shown.
                    with self.assertRaises(server.side_questions.SideQuestionError) as dropped:
                        await asking
                    self.assertEqual(dropped.exception.status_code, 410)
                else:
                    # The file is changed by then, so the reply that says what changed is delivered.
                    self.assertTrue(json.loads((await asking)["answer"])[0])

    def left_copy(self, copy_id):
        """A side run's copy as it is once the CLI has written to it: a session of its own, with the chat's title."""
        directory, transcripts = cursor_history.copy_session("native-cursor", copy_id, str(self.cwd))
        transcripts.mkdir()
        (transcripts / f"{copy_id}.jsonl").write_text(json.dumps(text_event("user", "<user_query>Side question</user_query>")) + "\n")
        return directory, transcripts

    def test_a_recorded_copy_is_no_import_chat_candidate(self):
        copies = server.SIDE_QUESTIONS.synced.store
        self.left_copy("side-copy")
        listed = lambda: sorted(item["provider_session_id"] for item in server.local_cursor_session_candidates(set()))
        self.assertEqual(listed(), ["native-cursor", "side-copy"])
        copies.record_copy("cursor", "side-copy", str(self.cwd))
        self.addCleanup(copies.forget_copy, "cursor", "side-copy")
        self.assertEqual(listed(), ["native-cursor"])
        # Also for a server started after this one: the record is read from the file.
        copies.close()
        self.assertEqual(listed(), ["native-cursor"])

    def test_a_start_removes_the_copies_that_an_ended_server_recorded_and_nothing_else(self):
        copies = server.SIDE_QUESTIONS.synced.store
        recorded, unrecorded = self.left_copy("recorded-copy"), self.left_copy("unrecorded-copy")
        copies.record_copy("cursor", "recorded-copy", str(self.cwd))
        # Recorded and never made: the server ended before the copy.
        copies.record_copy("cursor", "never-made", str(self.cwd))
        copies.close()
        server.remove_leftover_cursor_copies()
        self.assertEqual([path.exists() for path in (*recorded, *unrecorded)], [False, False, True, True])
        self.assertEqual(copies.recorded_copies("cursor"), [])
        # The chat's own session and a directory nobody recorded stay, and stay importable.
        self.assertEqual(sorted(item["provider_session_id"] for item in server.local_cursor_session_candidates(set())),
                         ["native-cursor", "unrecorded-copy"])

    async def test_clear_right_after_stop_removes_the_copy_only_when_the_cli_has_ended(self):
        directory = self.config / "chats" / hashlib.md5(str(self.cwd).encode(), usedforsecurity=False).hexdigest()
        transcripts = self.config / "projects" / cursor_history.project_slug(str(self.cwd)) / "agent-transcripts"
        script = self.root / "agent"
        script.write_text(FAKE_ASK_CLI.replace("#!PYTHON", "#!" + sys.executable).replace("CONFIG", repr(str(self.config))))
        script.chmod(0o700)
        self.store.sessions["chat"] = {"id": "chat", "backend": "cursor", "cwd": str(self.cwd), "cursor_session_id": "native-cursor"}
        key = ("owner", "chat")
        chats = server.side_questions.SyncedSideChats(self.root / "side.sqlite3", native_factory=server.create_native_side_chat)
        self.addAsyncCleanup(chats.close)
        side_chat = (await chats.snapshot(*key))["side_chat_id"]
        with patch.object(server, "resolve_cursor_executable", return_value=str(script)):
            await chats.submit(*key, "one", "linger", side_chat)
            for _ in range(500):
                if (self.config / "runs").exists():
                    break
                await asyncio.sleep(0.01)
            cli = int((self.config / "runs").read_text())
            stopping = asyncio.create_task(chats.cancel(*key, "one"))
            await asyncio.sleep(0.05)
            # Clear cancels the answer a second time, while the CLI is still ending.
            await chats.clear(*key, side_chat)
            await stopping
        # The CLI had ended before the copy was removed, so what it wrote last is removed with it.
        with self.assertRaises(ProcessLookupError):
            os.kill(cli, 0)
        self.assertEqual(([path.name for path in directory.iterdir()], [path.name for path in transcripts.iterdir()]),
                         (["native-cursor"], ["native-cursor"]))

    async def test_the_side_chat_capability_lists_cursor_unless_its_cli_is_not_installed(self):
        # None: no check has run since the server started. A check that failed and a login that expired
        # keep Cursor listed, so a client can still read, stop and clear a side chat it shows.
        for status, listed in ((None, ["cursor"]), ("unknown", ["cursor"]), ("ready", ["cursor"]),
                               ("unauthenticated", ["cursor"]), ("error", ["cursor"]), ("missing", [])):
            checked = {"cursor": server.runtime_diagnostic_payload("cursor", status, installed=None, authenticated=None)} if status else {}
            with self.subTest(status=status), patch.dict(server.RUNTIME_DIAGNOSTICS, checked, clear=True), \
                    patch.object(server, "working_tmux_bin", return_value=None):
                capability = (await server.health())["capabilities"]["side_questions"]
            # Antigravity, not checked here, stays listed as Cursor does.
            self.assertEqual(capability["backends"], ["codex", "claude", *listed, "gemini"])

    async def test_an_edit_request_runs_in_a_copy_with_the_permission_flags_of_the_chats_turns(self):
        directory = self.config / "chats" / hashlib.md5(str(self.cwd).encode(), usedforsecurity=False).hexdigest()
        transcripts = self.config / "projects" / cursor_history.project_slug(str(self.cwd)) / "agent-transcripts"
        script = self.root / "agent"
        script.write_text(FAKE_ASK_CLI.replace("#!PYTHON", "#!" + sys.executable).replace("CONFIG", repr(str(self.config))))
        script.chmod(0o700)
        self.store.sessions["chat"] = {"id": "chat", "backend": "cursor", "cwd": str(self.cwd), "cursor_session_id": "native-cursor", "model": "auto"}
        prompt = server.agentsdock_canvas.comment_prompt(
            self.root / "report.canvas.tsx", 7, {"canvas_id": "summary", "tag": "td", "text": "loss 2.41", "html": ""},
            "edit", "shorten it", follow_up=False)[0]
        with patch.object(server, "resolve_cursor_executable", return_value=str(script)):
            handle = await server.create_canvas_comment_side_chat("chat")
            # Unattended edits by default; a chat that only plans gets a plan.
            for selected, flags in ((None, ["--trust", "--force"]), ("plan", ["--trust", "--mode", "plan"]), ("default", ["--trust"])):
                self.store.sessions["chat"]["cursor_permission_mode"] = selected
                is_own_chat, argv, question = json.loads((await handle.ask(prompt, history=[]))["answer"])
                self.assertTrue(is_own_chat)
                self.assertEqual(argv[:4] + argv[5:], ["-p", "--output-format", "stream-json", "--resume", *flags, "--model", "auto"])
                self.assertEqual(question, prompt)
        # An edit request keeps the chat's coordinates, which a question does not get: it needs the Canvas directory.
        self.assertIn("AGENTSDOCK_CANVAS_DIR", json.loads((self.config / "env").read_text()))
        # Nothing of the copies is left.
        self.assertEqual([path.name for path in directory.iterdir()], ["native-cursor"])
        self.assertEqual([path.name for path in transcripts.iterdir()], ["native-cursor"])

    async def test_a_copys_commands_keep_the_servers_home_and_path_through_a_login_shell_that_replaces_them(self):
        if "zsh" in str(self.root) or "bash" in str(self.root):
            self.skipTest("the temporary directory's random name spells a shell, where no stand-in is used")
        for name, start_up in IMAGE_START_UP_FILES.items():
            (self.root / name).write_text(start_up)
        # A CLI whose answer is what one of its commands sees.
        script = self.root / "agent"
        script.write_text("#!" + sys.executable + FAKE_CLI_COMMAND_ENVIRONMENT + "import json\n"
                          "print(json.dumps({'type': 'result', 'is_error': False, 'result': json.dumps(command_environment())}))\n")
        script.chmod(0o700)
        self.store.sessions["chat"] = {"id": "chat", "backend": "cursor", "cwd": str(self.cwd), "cursor_session_id": "native-cursor", "model": "auto"}
        with patch.object(server, "resolve_cursor_executable", return_value=str(script)), \
                patch.dict(os.environ, {"HOME": str(self.root), "SHELL": shutil.which("bash")}):
            # A question and an edit request are started with different environments.
            for edit in (False, True):
                with self.subTest(edit=edit):
                    seen = json.loads((await server.CopiedSessionSideChat("chat").ask("Question: why?", history=[], edit=edit))["answer"])
                    # The home the server runs with, not the one the login shell's start-up file sets, and the
                    # entries of the server's PATH that the file left out.
                    self.assertEqual(seen["HOME"], str(self.root))
                    self.assertIn(f"{self.root}/.local/bin", seen["PATH"].split(":"))
                    self.assertEqual(seen["SHELL"], shutil.which("bash"))

    async def test_a_copys_plugin_git_env_is_bounded_without_leaking_to_tool_shells(self):
        if "zsh" in str(self.root) or "bash" in str(self.root):
            self.skipTest("the temporary directory's random name spells a shell, where no stand-in is used")
        script = self.root / "agent_git_env"
        script.write_text(
            f"#!{sys.executable}\n"
            "import json, os, subprocess\n"
            "shell = os.environ['SHELL']\n"
            "out = subprocess.run([shell, '-O', 'extglob', '-ilc',\n"
            "    'printf \"%s|%s|%s\" \"${GIT_SSH_COMMAND-__UNSET__}\" \"${GIT_CONFIG_PARAMETERS-__UNSET__}\" \"$(env | grep ^__AGENTSDOCK_CURSOR_ || true)\"'],\n"
            "    stdin=subprocess.DEVNULL, capture_output=True, text=True, check=True).stdout\n"
            "payload = {'cli_ssh': os.environ.get('GIT_SSH_COMMAND'), 'cli_cfg': os.environ.get('GIT_CONFIG_PARAMETERS'), 'shell': out}\n"
            "print(json.dumps({'type': 'result', 'is_error': False, 'result': json.dumps(payload)}))\n"
        )
        script.chmod(0o700)
        self.store.sessions["chat"] = {"id": "chat", "backend": "cursor", "cwd": str(self.cwd), "cursor_session_id": "native-cursor", "model": "auto"}
        with patch.object(server, "resolve_cursor_executable", return_value=str(script)), \
                patch.dict(os.environ, {"HOME": str(self.root), "SHELL": shutil.which("bash")}, clear=False):
            os.environ.pop("GIT_SSH_COMMAND", None)
            os.environ.pop("GIT_CONFIG_PARAMETERS", None)
            for edit in (False, True):
                with self.subTest(edit=edit):
                    seen = json.loads((await server.CopiedSessionSideChat("chat").ask("Question: why?", history=[], edit=edit))["answer"])
                    self.assertEqual(seen["cli_ssh"], CURSOR_PLUGIN_GIT_SSH_COMMAND)
                    self.assertIn("http.lowSpeedLimit=1000", seen["cli_cfg"])
                    self.assertIn("http.lowSpeedTime=20", seen["cli_cfg"])
                    self.assertEqual(seen["shell"], "__UNSET__|__UNSET__|")

    async def test_legacy_and_opt_in_picker(self):
        self.assertEqual((await server.get_local_sessions(limit=100))["sessions"], [])
        self.assertEqual((await server.get_local_sessions(limit=100, include_cursor=True))["sessions"][0]["backend"], "cursor")

    async def test_bulk_import_persists_history_and_native_resume_identity(self):
        results = (await server.bulk_import_sessions_guarded(self.request(), set()))["results"]
        self.assertTrue(results[0]["ok"], results)
        self.assertEqual(results[0]["imported"], 2)
        session = self.store.sessions[results[0]["session_id"]]
        self.assertEqual(session["cursor_session_id"], "native-cursor")
        self.assertEqual(session["cwd"], str(self.cwd))
        self.assertEqual(session["title"], "Cursor native title")
        self.assertNotIn("_history_import_initializing", session)
        command = build_cursor_cmd(session)
        self.assertEqual(command[command.index("--resume") + 1], "native-cursor")
        events = server.read_events(session["id"])
        self.assertEqual([event["prompt"] for event in events if event["type"] == "turn_started"], ["Original question"])
        self.assertEqual([event["text"] for event in events if event["type"] == "assistant_text"], ["Original answer"])
        self.assertEqual(events[-1]["type"], "turn_finished")
        self.assertTrue(events[-1]["imported"])
        self.assertEqual((await server.import_session_history(session, force=True))["imported"], 0)
        again = (await server.bulk_import_sessions_guarded(self.request(), set()))["results"][0]
        self.assertEqual(again["code"], "already_imported")
        self.assertEqual(len(self.store.sessions), 1)
        persisted = json.loads(server.SESSIONS_FILE.read_text())
        self.assertEqual(persisted[session["id"]]["cursor_session_id"], "native-cursor")

    async def test_manual_resume_import_and_explicit_name(self):
        session = await self.store.create(server.CreateSessionRequest(
            backend="cursor", provider_session_id="native-cursor", cwd=str(self.cwd), title="My name",
        ))
        self.assertEqual((await server.import_session_history(session))["imported"], 2)
        self.assertEqual(session["title"], "My name")
        self.assertEqual((await server.import_session_history(session, force=True))["imported"], 0)

    async def test_bulk_import_keeps_unwrapped_picker_title(self):
        self.fixture(title="New Agent", events=[
            text_event("user", "<user_query>" + cursor_provider_envelope("The first actual question") + "</user_query>"),
            text_event("assistant", "An answer"),
        ])
        picker = await server.get_local_sessions(limit=100, include_cursor=True)
        self.assertEqual(picker["sessions"][0]["label"], "The first actual question")
        result = (await server.bulk_import_sessions_guarded(self.request(), set()))["results"][0]
        self.assertTrue(result["ok"], result)
        self.assertEqual(self.store.sessions[result["session_id"]]["title"], "The first actual question")

    async def test_picker_name_is_preserved_on_import_without_generation(self):
        cases = [
            ("Original Cursor name", "Original Cursor name"),
            ("New Agent", "Original question"),
            ("New chat", "New chat"),
            ("Untitled", "Untitled"),
        ]
        with patch.object(server, "generate_session_title", new_callable=AsyncMock) as generate:
            for index, (native_title, expected) in enumerate(cases):
                with self.subTest(title=native_title):
                    provider_id = f"named-cursor-{index}"
                    self.fixture(provider_id, title=native_title)
                    picker = await server.get_local_sessions(limit=100, include_cursor=True)
                    candidate = next(row for row in picker["sessions"] if row["provider_session_id"] == provider_id)
                    self.assertEqual(candidate["label"], expected)
                    request = server.BulkImportSessionsRequest(items=[{
                        "provider_session_id": provider_id, "backend": "cursor", "cwd": str(self.cwd),
                    }])
                    result = (await server.bulk_import_sessions_guarded(request, set()))["results"][0]
                    self.assertTrue(result["ok"], result)
                    session = self.store.sessions[result["session_id"]]
                    self.assertEqual(session["title"], expected)
                    self.assertEqual(session["_title_source"], "manual")
                    self.assertFalse(server.generated_title_eligible(session))
                    persisted = json.loads(server.SESSIONS_FILE.read_text())
                    self.assertEqual(persisted[session["id"]]["title"], expected)
            generate.assert_not_called()

    async def test_foreign_claim_and_changed_workspace_do_not_create_sessions(self):
        result = (await server.bulk_import_sessions_guarded(self.request(), {("cursor", "native-cursor")}))["results"][0]
        self.assertEqual(result["code"], "already_imported")
        result = (await server.bulk_import_sessions_guarded(self.request(cwd=str(self.root)), set()))["results"][0]
        self.assertEqual(result["code"], "candidate_changed")
        self.assertEqual(self.store.sessions, {})

    async def test_failed_staging_rolls_back_only_agentsdock_entry(self):
        with patch.object(server, "append_staged_imported_history", side_effect=OSError("test write failure")):
            result = (await server.bulk_import_sessions_guarded(self.request(), set()))["results"][0]
        self.assertEqual(result["code"], "import_failed")
        self.assertEqual(self.store.sessions, {})
        self.assertIsNotNone(cursor_history.find_session("native-cursor", str(self.cwd)))

    async def test_empty_export_creates_no_chat(self):
        self.fixture(events=[])
        result = (await server.bulk_import_sessions_guarded(self.request(), set()))["results"][0]
        self.assertEqual(result["code"], "no_messages")
        self.assertEqual(self.store.sessions, {})

    async def test_truncated_meta_json_recovers_via_sibling_trusted_and_known_cwds_without_mutating_source(self):
        # 1. Sibling recovery: 0-byte and partial JSON in a bucket with an intact sibling.
        self.fixture("intact-sibling", title="Intact sibling")
        zero_dir, _ = self.fixture("zero-meta", title="Zero meta chat", metadata={"latestRootBlobId": "ab" * 32})
        partial_dir, _ = self.fixture("partial-meta", title="Partial meta chat", metadata={"latestRootBlobId": "cd" * 32})
        (zero_dir / "meta.json").write_bytes(b"")
        (partial_dir / "meta.json").write_text('{"schemaVersion":1,"cre', encoding="utf-8")

        # Negative guards: subagent, empty root blob, empty transcript, and missing meta.json stay excluded.
        sub_dir, _ = self.fixture("zero-subagent", metadata={"subagentInfo": {"parentId": "p"}, "latestRootBlobId": "ef" * 32})
        (sub_dir / "meta.json").write_bytes(b"")
        empty_root_dir, _ = self.fixture("zero-empty-root", metadata={"latestRootBlobId": ""})
        (empty_root_dir / "meta.json").write_bytes(b"")
        empty_tx_dir, empty_tx = self.fixture("zero-empty-tx", metadata={"latestRootBlobId": "11" * 32})
        (empty_tx_dir / "meta.json").write_bytes(b"")
        empty_tx.write_bytes(b"")
        missing_dir, _ = self.fixture("unlinked-meta", metadata={"latestRootBlobId": "22" * 32})
        (missing_dir / "meta.json").unlink()

        found_ids = {row.provider_id for row in cursor_history.local_sessions()}
        self.assertIn("zero-meta", found_ids)
        self.assertIn("partial-meta", found_ids)
        self.assertNotIn("zero-subagent", found_ids)
        self.assertNotIn("zero-empty-root", found_ids)
        self.assertNotIn("zero-empty-tx", found_ids)
        self.assertNotIn("unlinked-meta", found_ids)

        # Source meta.json remains untouched (strictly read-only discovery).
        self.assertEqual((zero_dir / "meta.json").read_bytes(), b"")
        self.assertIsNotNone(cursor_history.find_session("zero-meta", str(self.cwd)))

        # copy_session works on a truncated-meta session, leaves source untouched, writes valid JSON to copy.
        copy_dir, _ = cursor_history.copy_session("zero-meta", "zero-meta-copy", str(self.cwd))
        self.assertEqual((zero_dir / "meta.json").read_bytes(), b"")
        copied_meta = json.loads((copy_dir / "meta.json").read_text(encoding="utf-8"))
        self.assertEqual(copied_meta["schemaVersion"], 1)
        self.assertTrue(copied_meta["hasConversation"])
        self.assertEqual(copied_meta["cwd"], str(self.cwd))
        shutil.rmtree(copy_dir)

        # Bulk import succeeds for the 0-byte meta.json chat.
        bulk = await server.bulk_import_sessions_guarded(
            server.BulkImportSessionsRequest(items=[{
                "provider_session_id": "zero-meta", "backend": "cursor", "cwd": str(self.cwd),
            }]),
            set(),
        )
        self.assertTrue(bulk["results"][0]["ok"], bulk)
        self.assertEqual(bulk["results"][0]["imported"], 2)

        # 2. Single-chat bucket without intact sibling recovers via .workspace-trusted.
        solo_trusted = self.root / "solo-trusted"
        solo_trusted.mkdir()
        solo_dir, solo_tx = self.fixture("solo-trusted-chat", cwd=solo_trusted, metadata={"latestRootBlobId": "33" * 32})
        (solo_dir / "meta.json").write_bytes(b"")
        self.assertNotIn("solo-trusted-chat", {row.provider_id for row in cursor_history.local_sessions()})
        (solo_tx.parents[2] / ".workspace-trusted").write_text(
            json.dumps({"workspacePath": str(solo_trusted)}), encoding="utf-8",
        )
        self.assertIn("solo-trusted-chat", {row.provider_id for row in cursor_history.local_sessions()})

        # 3. Single-chat bucket without sibling or .workspace-trusted recovers via known_cwds.
        solo_known = self.root / "solo-known"
        solo_known.mkdir()
        known_dir, _ = self.fixture("solo-known-chat", cwd=solo_known, metadata={"latestRootBlobId": "44" * 32})
        (known_dir / "meta.json").write_bytes(b"")
        self.assertNotIn("solo-known-chat", {row.provider_id for row in cursor_history.local_sessions()})
        self.assertIn(
            "solo-known-chat",
            {row.provider_id for row in cursor_history.local_sessions(known_cwds=[str(solo_known)])},
        )

    async def test_backend_filter_and_bulk_import_bypass_cross_provider_limit(self):
        # Older Cursor chat behind newer Codex chats exceeds a 1-row global cap.
        self.fixture("older-cursor", title="Older Cursor chat", sidecar={"updatedAtMs": 1_700_000_000_000})
        codex_rows = [
            {
                "provider_session_id": f"codex-{i}",
                "backend": server.BACKEND_CODEX,
                "label": f"Codex alert {i}",
                "updated_at": f"2026-11-30T00:0{i}:00Z",
                "cwd": str(self.cwd),
            }
            for i in range(3)
        ]
        with patch.object(server, "local_codex_session_candidates", return_value=codex_rows), \
                patch.object(server, "local_claude_session_candidates", return_value=[]):
            all_limited = await server.get_local_sessions(limit=1, include_cursor=True)
            self.assertEqual([row["backend"] for row in all_limited["sessions"]], [server.BACKEND_CODEX])

            cursor_only = await server.get_local_sessions(limit=1, include_cursor=True, backend="cursor")
            self.assertEqual([row["provider_session_id"] for row in cursor_only["sessions"]], ["native-cursor"])

            cursor_all = await server.get_local_sessions(limit=10, include_cursor=True, backend="cursor")
            self.assertEqual({row["provider_session_id"] for row in cursor_all["sessions"]}, {"native-cursor", "older-cursor"})

            # Opt-in contract preserved when include_cursor is false.
            opt_out = await server.get_local_sessions(limit=10, include_cursor=False, backend="cursor")
            self.assertEqual(opt_out["sessions"], [])

            with self.assertRaises(server.HTTPException) as invalid:
                await server.get_local_sessions(limit=10, backend="unknown")
            self.assertEqual(invalid.exception.status_code, 400)

            # Bulk import queries per requested backend so older-cursor imports even if global cap is 2.
            with patch.object(server, "MAX_LOCAL_SESSION_LIST_ITEMS", 2):
                result = (await server.bulk_import_sessions_guarded(
                    server.BulkImportSessionsRequest(items=[{
                        "provider_session_id": "older-cursor", "backend": "cursor", "cwd": str(self.cwd),
                    }]),
                    set(),
                ))["results"][0]
            self.assertTrue(result["ok"], result)
            self.assertEqual(result["imported"], 2)
