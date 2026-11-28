"""The Antigravity CLI's local conversation store, for the side chats and edits ACP does not offer.

`agy acp` lists and replays conversations (session/list, session/load) but has no fork or rewind, which the
CLI offers only in its terminal UI (/btw, /fork, /rewind). A side chat runs in a copy of the chat's
conversation and an edited turn continues a copy cut before that turn. Both copy the conversation's SQLite
file, which is not a documented format, so every operation first checks the tables and columns it uses.
"""
from contextlib import closing
import os
from pathlib import Path
import re
import shutil
import sqlite3
import uuid
from uuid import UUID


CONTEXT_LABEL = "AgentsDock Gemini turn context"
# load-bearing: the step type of a user prompt in the conversation stores of agy 1.5.
USER_INPUT_STEP = 14
SCHEMA = {
    "trajectory_meta": {"trajectory_id", "cascade_id"},
    "steps": {"idx", "step_type"},
    # One row per prompt, numbered from 0.
    "executor_metadata": {"idx"},
}


def user_prompt_text(content: str) -> str:
    # The length also disambiguates user text and instructions quoting the footer.
    prefix = re.match(r"^\[AgentsDock Gemini turn context; chars=(\d{1,9})\]\n", content)
    if prefix:
        end = prefix.end() + int(prefix[1])
        boundary = f"\n[End {CONTEXT_LABEL}]\n\n[Current user prompt]\n"
        if content.startswith(boundary, end):
            return content[end + len(boundary):]
    return content


def session_id(value):
    try:
        return value if isinstance(value, str) and str(UUID(value)) == value else None
    except ValueError:
        return None


def store_dir(home: str | Path) -> Path:
    return Path(home) / ".gemini/antigravity-cli"


def conversation_path(home: str | Path, native_id: str) -> Path:
    if not session_id(native_id):
        raise ValueError("Invalid Antigravity conversation id.")
    return store_dir(home) / "conversations" / f"{native_id}.db"


def checked(db: sqlite3.Connection) -> sqlite3.Connection:
    for table, columns in SCHEMA.items():
        if not columns <= {row[1] for row in db.execute(f"PRAGMA table_info({table})")}:
            raise ValueError("Unsupported Antigravity conversation store.")
    return db


def prompt_count(home: str | Path, native_id: str) -> int:
    """How many user prompts the conversation holds."""
    path = conversation_path(home, native_id)
    if not path.is_file():
        raise FileNotFoundError(path)
    with closing(sqlite3.connect(f"file:{path}?mode=ro", uri=True)) as db:
        (count,) = checked(db).execute("SELECT count(*) FROM steps WHERE step_type = ?", (USER_INPUT_STEP,)).fetchone()
    return count


def copy_conversation(home: str | Path, source_id: str, *, prompts: int | None = None, copy_id: str | None = None) -> str:
    """Copy a conversation under a new id, or ``copy_id``, and return the id. With ``prompts``, keep only its first prompts.

    The source is only read; SQLite's backup gives a consistent copy while the CLI writes to it.
    """
    source = conversation_path(home, source_id)
    if not source.is_file():
        raise FileNotFoundError(source)
    copy_id = copy_id or str(uuid.uuid4())
    target = conversation_path(home, copy_id)
    try:
        # Private like the CLI's own conversation files; SQLite gives its -wal and -shm files the same mode.
        os.close(os.open(target, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600))
        with closing(sqlite3.connect(f"file:{source}?mode=ro", uri=True)) as src, closing(sqlite3.connect(target)) as dst:
            checked(src).backup(dst)
            if prompts is not None:
                starts = [idx for (idx,) in dst.execute(
                    "SELECT idx FROM steps WHERE step_type = ? ORDER BY idx", (USER_INPUT_STEP,))]
                if not 0 < prompts < len(starts):
                    raise ValueError("The conversation has no prompt to cut the copy before.")
                dst.execute("DELETE FROM steps WHERE idx >= ?", (starts[prompts],))
                dst.execute("DELETE FROM executor_metadata WHERE idx >= ?", (prompts,))
            # The conversation id is stored only here; the CLI loads a conversation by its file name and this row.
            dst.execute("UPDATE trajectory_meta SET cascade_id = ?, trajectory_id = ?", (copy_id, str(uuid.uuid4())))
            dst.commit()
        brain = store_dir(home) / "brain"
        if (brain / source_id).is_dir():
            shutil.copytree(brain / source_id, brain / copy_id, symlinks=True)
    except BaseException:
        remove_copy_files(home, copy_id)
        raise
    return copy_id


def remove_copy_files(home: str | Path, copy_id: str) -> None:
    """Remove what copy_conversation wrote. `agy conversations clean` removes a copy the CLI ran but leaves its
    directory under brain/, which this also removes."""
    path = conversation_path(home, copy_id)
    for suffix in ("", "-wal", "-shm", "-journal"):
        path.with_name(path.name + suffix).unlink(missing_ok=True)
    shutil.rmtree(store_dir(home) / "brain" / copy_id, ignore_errors=True)
