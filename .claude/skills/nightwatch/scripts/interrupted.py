"""Locate incident-interrupted original turns for the operator; no messages are sent."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import gzip
import json
import os
import re

from scan import BOOK, hub, write_json

NATIVE = {"codex": "codex_thread_id", "claude": "claude_session_id", "cursor": "cursor_session_id",
          "gemini": "gemini_session_id", "opencode": "opencode_session_id"}
TERMINAL = {"turn_finished", "turn_stopped", "turn_failed"}


def decision(previous, current, timeline, previous_run, *, local_restart_resume=False):
    if current.get("archived") or current.get("scheduled_job_run"):
        return "inactive_or_scheduler_owned", None
    if current.get("codex_needs_user_action") or current.get("claude_needs_user_action"):
        return "awaiting_user", None
    native_key = NATIVE.get(current.get("backend"))
    if (not native_key or not current.get(native_key) or previous.get(native_key) != current[native_key]
            or previous.get("cwd") != current.get("cwd") or previous.get("backend") != current.get("backend")):
        return "verify_native_history", None
    events = timeline.get("events", [])
    receipt = next((e for e in reversed(events) if e.get("purpose") == "restart_resume"
                    and e.get("provider_generated") is True and not e.get("imported") and e.get("resumed_from_run_id")
                    and e.get("run_id") and isinstance(e.get("resumed_from_seq"), int)
                    and e.get("run_id") != e["resumed_from_run_id"]
                    and (e.get("resumed_from_seq") or 0) > (previous.get("latest_event_seq") or 0)), None)
    if receipt:
        return "resumed_by_original_server", {
            "session_id": current["id"], "interrupted_run": receipt["resumed_from_run_id"],
            "terminal_seq": receipt["resumed_from_seq"], "new_run": receipt["run_id"],
            "native_id": current[native_key], "progress_seen": any(
                e.get("run_id") == receipt["run_id"] and e.get("type") in ("assistant_text", "tool_finished")
                for e in events)}
    if timeline.get("queued_turns"):
        return "already_queued", None
    boundary = next((e for e in reversed(events) if e.get("type") in TERMINAL | {"turn_started"}), {})
    if (boundary.get("type") not in TERMINAL or boundary.get("imported") or not boundary.get("recovered_after_restart")
            or not boundary.get("run_id")
            or boundary.get("seq", 0) <= previous.get("latest_event_seq", 0)):
        return "no_unresolved_crash_marker", None
    if boundary.get("forced_restart"):
        return "reconcile_forced_restart_with_incident", None
    if previous_run and previous_run.get("run_id") == boundary["run_id"] and previous_run.get("stop_requested"):
        return "user_stopped", None
    state = "awaiting_original_server" if local_restart_resume and boundary.get("local_resume_enrolled") else "verify_then_continue"
    return state, {"session_id": current["id"], "interrupted_run": boundary["run_id"],
                                    "backend": current["backend"], "native_id": current[native_key],
                                    "cwd": current.get("cwd"), "terminal_seq": boundary["seq"]}


def read_round(label):
    if not re.fullmatch(r"\d{8}T\d{6}Z-[a-f0-9]{8}", label):
        raise ValueError("invalid round identifier")
    with gzip.open(BOOK / "rounds" / (label + ".json.gz"), "rt") as f:
        return json.load(f)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("round", nargs="?")
    args = parser.parse_args()
    os.umask(0o077)
    label = args.round or json.loads((BOOK / "index.json").read_text())["latest_round"]
    snapshot = read_round(label)
    for row in snapshot["servers"]:
        if "server_restarted" not in row["checks"] or "sessions" not in row:
            continue
        before = row["previous"].get("sessions_round")
        if not before:
            continue
        old = next(x for x in read_round(before)["servers"] if x["id"] == row["id"])
        if old["health"].get("server_identity") != row["health"]["server_identity"]:
            continue
        old_sessions = {s["id"]: s for s in old["sessions"]}
        old_runs = {r["session_id"]: r for r in old.get("active_runs", [])}
        now_active = set(row["health"].get("active", []))
        prefix = "" if row["id"] == "hub" else "/api/remote/" + row["id"]
        def inspect(s):
            prior = old_sessions.get(s["id"])
            local_resume = row["health"].get("local_restart_resume") is True
            if (s["id"] in now_active and not local_resume) or s.get("archived") or s.get("scheduled_job_run"):
                return None
            if prior is None:
                # New chats may have started between samples. Account/cwd/native and ownership
                # need the outage-local registry before an automatic continuation is admissible.
                return {"session_id": s["id"], "review": "new_chat_in_outage"} if s.get("latest_event_type") == "turn_stopped" else None
            if s.get("latest_event_seq") == prior.get("latest_event_seq") and s["id"] not in old_runs:
                return None
            try:
                detail = hub(prefix + "/api/sessions/" + s["id"] + "?tail=true&prefetch=true&limit=60")
                state, target = decision(prior, s, detail, old_runs.get(s["id"]), local_restart_resume=local_resume)
                if s["id"] in now_active and state != "resumed_by_original_server":
                    return {"session_id": s["id"], "review": "already_active"}
                if target:
                    return dict(target, review=state)
                if state in ("verify_native_history", "reconcile_forced_restart_with_incident") or s["id"] in old_runs:
                    return {"session_id": s["id"], "review": state}
            except Exception as exc:
                return {"session_id": s["id"], "review": "unverified", "error": type(exc).__name__}
        with ThreadPoolExecutor(max_workers=4) as pool:
            items = [v for v in pool.map(inspect, row["sessions"]) if v]
        if items:
            dest = BOOK / "incidents" / (row["id"] + "-" + label + "-turns.json")
            write_json(dest, {"identity": row["health"]["server_identity"], "before": before, "after": label, "turns": items})
            print(row["name"], dest, len(items))
