"""Capture or verify the original chat IDs and event-log prefixes of an AgentsServer."""

import argparse
import hashlib
import json
import os
import sys
from pathlib import Path


def read_registry(state):
    records = json.loads((state / "sessions.json").read_bytes())
    if isinstance(records, dict) and "sessions" in records:
        records = records["sessions"]
    pairs = records.items() if isinstance(records, dict) else ((r["id"], r) for r in records)
    chats = {}
    for sid, record in pairs:
        if not sid or Path(sid).name != sid or sid in (".", "..") or record.get("id", sid) != sid:
            raise ValueError(f"invalid session ID in registry: {sid!r}")
        if sid in chats:
            raise ValueError(f"duplicate session ID: {sid}")
        chats[sid] = record
    return chats


def event_prefix(path, length):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        if length is None:
            length = os.fstat(stream.fileno()).st_size
        if not isinstance(length, int) or length < 0:
            raise ValueError(f"invalid event-log length for {path}")
        remaining = length
        while remaining:
            chunk = stream.read(min(remaining, 1024 * 1024))
            if not chunk:
                raise ValueError(f"short event log: {path}")
            digest.update(chunk)
            remaining -= len(chunk)
    return {"bytes": length, "sha256": digest.hexdigest()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    capture = commands.add_parser("capture", help="print a private JSON manifest")
    capture.add_argument("state_dir", type=Path)
    verify = commands.add_parser("verify", help="check a backup or restored state against a manifest")
    verify.add_argument("state_dir", type=Path)
    verify.add_argument("manifest", type=Path)
    args = parser.parse_args()
    state = args.state_dir.resolve(strict=True)
    chats = read_registry(state)
    identity = state / "server-identity"
    identity_sha = hashlib.sha256(identity.read_bytes()).hexdigest() if identity.is_file() else None
    result = {"version": 1, "identity_sha256": identity_sha, "chats": {}}
    expected = None
    problems = []
    if args.action == "verify":
        expected = json.loads(args.manifest.read_bytes())
        if expected["version"] != 1:
            raise ValueError("unsupported manifest version")
        if expected["identity_sha256"] and expected["identity_sha256"] != identity_sha:
            problems.append("server identity differs")
    ids = sorted(chats if expected is None else expected["chats"])
    for sid in ids:
        if sid not in chats:
            problems.append(f"{sid}: missing from registry")
            continue
        record = chats[sid]
        fields = ("title", "folder", "archived", "cwd", "backend", "session_id", "claude_session_id",
                  "codex_thread_id", "cursor_session_id", "opencode_session_id", "gemini_session_id")
        metadata = json.dumps([record.get(k) for k in fields], ensure_ascii=False).encode()
        before = None if expected is None else expected["chats"][sid]
        try:
            path = (state / "sessions" / sid / "events.jsonl").resolve(strict=True)
            if not path.is_relative_to(state):
                raise ValueError(f"{sid}: event log resolves outside the selected state")
            log = event_prefix(path, before["bytes"] if before else None)
        except (OSError, ValueError) as error:
            problems.append(str(error))
            continue
        log["metadata_sha256"] = hashlib.sha256(metadata).hexdigest()
        result["chats"][sid] = log
        if before is not None:
            for key in ("sha256", "metadata_sha256"):
                if log[key] != before[key]:
                    problems.append(f"{sid}: {key} differs")
    if problems:
        raise ValueError("\n".join(problems))
    if expected is None:
        print(json.dumps(result, sort_keys=True))
    else:
        print(f"Verified {len(ids)} original chats, {len(chats) - len(ids)} additional chats.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, KeyError, TypeError, ValueError) as exc:
        sys.exit(str(exc))
