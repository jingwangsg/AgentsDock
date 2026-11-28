"""Tests for Cursor's read-only native GoalState decoding and projection."""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest
from unittest.mock import patch
from uuid import uuid4

from cursor_goals import (
    CursorGoalProjection,
    MAX_ROOT_BLOB_BYTES,
    decode_cursor_goal_state,
    normalize_cursor_goal_status,
    read_cursor_store_goal,
)


def _varint(value: int) -> bytes:
    if value < 0:
        value &= (1 << 64) - 1
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        if value:
            out.append(byte | 0x80)
        else:
            out.append(byte)
            return bytes(out)


def _field_varint(field_num: int, value: int) -> bytes:
    return _varint((field_num << 3) | 0) + _varint(value)


def _field_bytes(field_num: int, payload: bytes) -> bytes:
    return _varint((field_num << 3) | 2) + _varint(len(payload)) + payload


def _encode_goal_state(
    *,
    conversation_id: str,
    goal_id: str,
    objective: str,
    status: int,
    idle_continuations: int | None = None,
    active_duration_ms: int | None = None,
    last_accrued_at_ms: int | None = None,
    continuation_count: int | None = None,
    agent_session_id: str | None = None,
    context_tokens_added: int | None = None,
) -> bytes:
    parts = [
        _field_bytes(1, conversation_id.encode("utf-8")),
        _field_bytes(2, goal_id.encode("utf-8")),
        _field_bytes(3, objective.encode("utf-8")),
        _field_varint(4, status),
    ]
    if idle_continuations is not None:
        parts.append(_field_varint(5, idle_continuations))
    if active_duration_ms is not None:
        parts.append(_field_varint(6, active_duration_ms))
    if last_accrued_at_ms is not None:
        parts.append(_field_varint(7, last_accrued_at_ms))
    if continuation_count is not None:
        parts.append(_field_varint(8, continuation_count))
    if agent_session_id is not None:
        parts.append(_field_bytes(9, agent_session_id.encode("utf-8")))
    if context_tokens_added is not None:
        parts.append(_field_varint(11, context_tokens_added))
    return b"".join(parts)


def _encode_root_blob(goal_state_bytes: bytes | None) -> bytes:
    # Include typical leading fields (turns + summaries) alongside field 32.
    parts = [_field_bytes(1, b"turn-blob-ref")]
    if goal_state_bytes is not None:
        parts.append(_field_bytes(32, goal_state_bytes))
    return b"".join(parts)


def _write_cursor_store(
    chats_root: Path,
    cwd: Path,
    session_id: str,
    *,
    root_blob_id: str,
    root_blob: bytes,
    wal_mode: bool = True,
) -> Path:
    workspace_hash = hashlib.md5(str(cwd.resolve()).encode("utf-8")).hexdigest()
    session_dir = chats_root / workspace_hash / session_id
    session_dir.mkdir(parents=True, exist_ok=True)
    (session_dir / "meta.json").write_text(
        json.dumps({"cwd": str(cwd.resolve())}),
        encoding="utf-8",
    )
    db_path = session_dir / "store.db"
    conn = sqlite3.connect(str(db_path))
    try:
        if wal_mode:
            conn.execute("PRAGMA journal_mode=WAL")
        conn.execute("CREATE TABLE IF NOT EXISTS blobs (id TEXT PRIMARY KEY, data BLOB)")
        conn.execute("CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT)")
        meta_hex = json.dumps({
            "agentId": session_id,
            "latestRootBlobId": root_blob_id,
            "name": "Goal test",
            "mode": "default",
            "createdAt": 1_760_000_000_000,
        }).encode("utf-8").hex()
        conn.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('0', ?)", (meta_hex,))
        conn.execute("INSERT OR REPLACE INTO blobs (id, data) VALUES (?, ?)", (root_blob_id, root_blob))
        conn.commit()
    finally:
        conn.close()
    return db_path


class CursorGoalDecoderTests(unittest.TestCase):
    def test_status_normalization_covers_ints_and_protobuf_json_names(self) -> None:
        self.assertEqual(normalize_cursor_goal_status(1), "active")
        self.assertEqual(normalize_cursor_goal_status(2), "paused")
        self.assertEqual(normalize_cursor_goal_status(3), "complete")
        self.assertEqual(normalize_cursor_goal_status(4), "cleared")
        self.assertIsNone(normalize_cursor_goal_status(0))
        self.assertIsNone(normalize_cursor_goal_status(True))
        self.assertEqual(normalize_cursor_goal_status("GOAL_STATUS_ACTIVE"), "active")
        self.assertEqual(normalize_cursor_goal_status("GOAL_STATUS_PAUSED"), "paused")
        self.assertEqual(normalize_cursor_goal_status("GOAL_STATUS_COMPLETE"), "complete")
        self.assertEqual(normalize_cursor_goal_status("GOAL_STATUS_CLEARED"), "cleared")
        self.assertIsNone(normalize_cursor_goal_status("GOAL_STATUS_UNSPECIFIED"))

    def test_decodes_field_32_goal_state_and_enforces_conversation_ownership(self) -> None:
        conv_id = str(uuid4())
        goal_id = str(uuid4())
        root = _encode_root_blob(
            _encode_goal_state(
                conversation_id=conv_id,
                goal_id=goal_id,
                objective="  Run tests until green  ",
                status=1,
                active_duration_ms=42_500,
                last_accrued_at_ms=1_760_000_123_456,
                continuation_count=3,
                idle_continuations=1,
                context_tokens_added=9_800,
            )
        )
        decoded = decode_cursor_goal_state(root, expected_conversation_id=conv_id)
        self.assertEqual(
            decoded,
            {
                "goal_id": goal_id,
                "objective": "Run tests until green",
                "status": "active",
                "active_duration_ms": 42_500,
                "last_accrued_at_ms": 1_760_000_123_456,
                "continuation_count": 3,
                "idle_continuations": 1,
                "context_tokens_added": 9_800,
            },
        )
        # Copied/forked stores keep the parent conversation_id inside field 32
        # and must never leak the parent's goal into a child chat.
        self.assertIsNone(decode_cursor_goal_state(root, expected_conversation_id=str(uuid4())))

    def test_rejects_malformed_or_oversized_blobs_without_raising(self) -> None:
        conv_id = str(uuid4())
        goal_id = str(uuid4())
        self.assertIsNone(decode_cursor_goal_state(b"", expected_conversation_id=conv_id))
        self.assertIsNone(decode_cursor_goal_state(b"\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff", expected_conversation_id=conv_id))
        # Invalid UUID goal_id rejected.
        bad_uuid = _encode_root_blob(
            _encode_goal_state(conversation_id=conv_id, goal_id="not-a-uuid", objective="hi", status=1)
        )
        self.assertIsNone(decode_cursor_goal_state(bad_uuid, expected_conversation_id=conv_id))
        # Valid root blob without field 32 yields None.
        self.assertIsNone(decode_cursor_goal_state(_encode_root_blob(None), expected_conversation_id=conv_id))
        # Oversized root blob rejected before parsing.
        self.assertIsNone(
            decode_cursor_goal_state(b"x" * (MAX_ROOT_BLOB_BYTES + 1), expected_conversation_id=conv_id)
        )
        # Truncated field 32 fails closed.
        valid = _encode_root_blob(
            _encode_goal_state(conversation_id=conv_id, goal_id=goal_id, objective="x", status=1)
        )
        self.assertIsNone(decode_cursor_goal_state(valid[:-3], expected_conversation_id=conv_id))


class CursorGoalStoreAndProjectionTests(unittest.TestCase):
    def test_reads_wal_store_read_only_and_uses_root_blob_cache(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            chats_root = root / "chats"
            cwd = root / "workspace"
            cwd.mkdir()
            conv_id = str(uuid4())
            goal_id = str(uuid4())
            _write_cursor_store(
                chats_root,
                cwd,
                conv_id,
                root_blob_id="root-1",
                root_blob=_encode_root_blob(
                    _encode_goal_state(
                        conversation_id=conv_id,
                        goal_id=goal_id,
                        objective="Keep iterating until tests pass",
                        status=2,
                        active_duration_ms=12_000,
                        continuation_count=2,
                    )
                ),
            )
            with patch.dict("os.environ", {"CURSOR_CONFIG_DIR": str(root)}):
                root_id, goal, unchanged = read_cursor_store_goal(conv_id, str(cwd))
                self.assertEqual(root_id, "root-1")
                self.assertFalse(unchanged)
                self.assertEqual(goal["status"], "paused")
                self.assertEqual(goal["objective"], "Keep iterating until tests pass")

                # Second read with cached root short-circuits.
                root_id_2, goal_2, unchanged_2 = read_cursor_store_goal(
                    conv_id, str(cwd), cached_root_blob_id="root-1"
                )
                self.assertEqual(root_id_2, "root-1")
                self.assertIsNone(goal_2)
                self.assertTrue(unchanged_2)

    def test_reads_wal_store_without_shm_in_read_only_directory(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            chats_root = root / "chats"
            cwd = root / "workspace"
            cwd.mkdir()
            conv_id = str(uuid4())
            goal_id = str(uuid4())
            db_path = _write_cursor_store(
                chats_root,
                cwd,
                conv_id,
                root_blob_id="root-ro",
                root_blob=_encode_root_blob(
                    _encode_goal_state(
                        conversation_id=conv_id,
                        goal_id=goal_id,
                        objective="Read-only store fallback",
                        status=1,
                        active_duration_ms=5_000,
                    )
                ),
            )
            session_dir = db_path.parent
            # Remove -wal/-shm if any and make directory read-only so plain ?mode=ro
            # cannot create -shm; fallback to immutable=1 must succeed without writes.
            for suffix in ("-wal", "-shm"):
                p = Path(f"{db_path}{suffix}")
                if p.exists():
                    p.unlink()
            session_dir.chmod(0o555)
            try:
                with patch.dict("os.environ", {"CURSOR_CONFIG_DIR": str(root)}):
                    root_id, goal, unchanged = read_cursor_store_goal(conv_id, str(cwd))
                self.assertEqual(root_id, "root-ro")
                self.assertFalse(unchanged)
                self.assertEqual(goal["objective"], "Read-only store fallback")
                self.assertEqual(goal["status"], "active")
            finally:
                session_dir.chmod(0o755)

    def test_live_tool_overlay_reconciles_when_store_advances_or_run_ends(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            chats_root = root / "chats"
            cwd = root / "workspace"
            cwd.mkdir()
            conv_id = str(uuid4())
            goal_id = str(uuid4())
            projection = CursorGoalProjection(conv_id)

            # Live createGoal projects immediately before store.db checkpoints.
            changed = projection.record_tool_event(
                run_id="run-1",
                provider_session_id=conv_id,
                tool="createGoal",
                args={"objective": "Ship cursor goals"},
                result={},
                now_ms=1_000_000,
            )
            self.assertTrue(changed)
            self.assertEqual(projection.goal["status"], "active")
            self.assertEqual(projection.goal["objective"], "Ship cursor goals")
            self.assertEqual(projection.goal["last_accrued_at_ms"], 1_000_000)

            # Live updateGoal transitions status & freezes accrued time.
            changed = projection.record_tool_event(
                run_id="run-1",
                provider_session_id=conv_id,
                tool="updateGoal",
                args={"status": "GOAL_STATUS_COMPLETE"},
                result={"status": "GOAL_STATUS_COMPLETE"},
                now_ms=1_004_200,
            )
            self.assertTrue(changed)
            self.assertEqual(projection.goal["status"], "complete")
            self.assertEqual(projection.goal["active_duration_ms"], 4_200)
            self.assertNotIn("last_accrued_at_ms", projection.goal)

            # An intermediate root blob carrying the pre-update active goal must NOT
            # wipe the live complete overlay before the goal checkpoint lands.
            _write_cursor_store(
                chats_root,
                cwd,
                conv_id,
                root_blob_id="root-intermediate",
                root_blob=_encode_root_blob(
                    _encode_goal_state(
                        conversation_id=conv_id,
                        goal_id=goal_id,
                        objective="Ship cursor goals",
                        status=1,
                        active_duration_ms=2_500,
                        continuation_count=0,
                    )
                ),
            )
            with patch.dict("os.environ", {"CURSOR_CONFIG_DIR": str(root)}):
                changed = projection.refresh(conv_id, str(cwd))
            self.assertFalse(changed)
            self.assertEqual(projection.goal["status"], "complete")

            # Once store.db writes an authoritative root blob reflecting complete, store.db takes over.
            _write_cursor_store(
                chats_root,
                cwd,
                conv_id,
                root_blob_id="root-authoritative",
                root_blob=_encode_root_blob(
                    _encode_goal_state(
                        conversation_id=conv_id,
                        goal_id=goal_id,
                        objective="Ship cursor goals",
                        status=3,
                        active_duration_ms=4_500,
                        continuation_count=1,
                    )
                ),
            )
            with patch.dict("os.environ", {"CURSOR_CONFIG_DIR": str(root)}):
                self.assertTrue(projection.refresh(conv_id, str(cwd)))
            self.assertEqual(projection.goal["goal_id"], goal_id)
            self.assertEqual(projection.goal["active_duration_ms"], 4_500)
            self.assertEqual(projection.goal["continuation_count"], 1)

            # Unfinished live overlay on a stopped brand-new turn clears on finish_run.
            brand_new = CursorGoalProjection("")
            brand_new.record_tool_event(
                run_id="run-aborted",
                provider_session_id="temp-id",
                tool="createGoal",
                args={"objective": "Aborted turn 1"},
                result={},
                now_ms=2_000_000,
            )
            self.assertIsNotNone(brand_new.goal)
            self.assertTrue(brand_new.finish_run("run-aborted"))
            self.assertIsNone(brand_new.goal)


if __name__ == "__main__":
    unittest.main()
