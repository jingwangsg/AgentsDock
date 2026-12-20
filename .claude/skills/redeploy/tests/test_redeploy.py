import json
import sys
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import redeploy


class Fleet:
    """The same session ID on two servers must never alias."""
    def __init__(self):
        self.posts = []
        self.started = False
        self.busy = False
        self.offline = False
        self.job_error = None
        self.remote = {"id": "remote", "hidden": True, "name": "test", "transport": "ssh"}
        self.health = {"server_identity": "remote", "server_instance_id": "new"}
        self.session = {}
        self.pre_session = {}
        self.earlier = []
        self.cancelled = False
        self.racing = False
        self.removed = []
        self.marker = {"seq": 90, "type": "turn_stopped", "run_id": "r", "recovered_after_restart": True}
        self.events = [self.marker]
        self.queue = []
        self.reply_lost = False
        self.polls = 0

    def __call__(self, path, body=None, *, method=None):
        if method == "DELETE":
            assert path == "/api/remote/remote/api/sessions/s/queue/q_own" and self.racing
            self.removed.append(path)
            return {"removed": True}
        if body is not None:
            self.posts.append((path, body))
        if path == "/api/admin/remote-servers":
            return {"servers": [self.remote], "running_job_id": "busy" if self.busy else None}
        if path == "/api/admin/remote-servers/update-all":
            assert not self.started and body == {"force": True, "hub_first": True}
            self.started = True
            return {"job_id": "job"}
        if path == "/api/admin/remote-servers/deploy/job":
            self.polls += 1
            if self.polls == 1:
                raise ConnectionResetError()
            return {"job_id": "job", "done": True, "cancelled": self.cancelled, "error": self.job_error,
                    "results": {"hub": [], "remote": ["CLI"] if self.job_error else []}}
        remote = path.startswith("/api/remote/remote/")
        route = path.removeprefix("/api/remote/remote")
        if remote and self.offline:
            raise TimeoutError()
        if route == "/api/health":
            runs = [] if self.started else [{"session_id": "s", "run_id": "r"}]
            return {"ok": True, "active": [r["session_id"] for r in runs], "active_runs": runs,
                    "server_identity": "remote" if remote else "local",
                    "server_instance_id": "new" if self.started else "old",
                    **(self.health if self.started and remote else {})}
        if route.startswith("/api/sessions/s?"):
            query = parse_qs(urlsplit(route).query)
            events = [{"seq": 5, "type": "turn_started", "run_id": "r", "id": "start"}]
            if remote:
                events.extend(self.earlier)
            events.append({"seq": 7, "type": "tool_started", "run_id": "r", "id": "baseline"})
            if self.started:
                events += self.events if remote else [{"type": "turn_stopped", "run_id": "r", "seq": 9,
                                                          "recovered_after_restart": True}]
            s = {"id": "s", "backend": "codex", "cwd": "/test", "provider_session_id": "native",
                 "latest_event_seq": events[-1]["seq"], "running": not self.started}
            if remote:
                s.update(self.session if self.started else self.pre_session)
            events = [e for e in events if int(query.get("after", [0])[0]) < e["seq"] < int(query.get("before", [99999])[0])]
            limit = int(query["limit"][0])
            tail = query.get("tail") == ["true"]
            return {"session": s, "events": events[-limit:] if tail else events[:limit], "has_more": len(events) > limit, "queued_turns": self.queue if remote else [],
                    "latest_seq": s["latest_event_seq"]}
        if route == "/api/sessions/s/turns":
            assert self.started and self.polls >= 2
            assert body["prompt"] == "Continue"
            if self.racing and remote:
                return {"queued": True, "queued_id": "q_own", "client_request_id": body["client_request_id"]}
            if self.reply_lost and remote:
                raise ConnectionResetError()
            return {"queued": False, "event": {"type": "turn_started", "run_id": "next"}}
        raise AssertionError(path)


def run(fleet, execute=True):
    receipts = []
    redeploy.run(fleet, lambda r: receipts.append(json.loads(json.dumps(r))), execute, sleep=lambda _: None)
    return receipts


def test_plan_covers_hidden_without_posting():
    fleet = Fleet()
    report = run(fleet, False)[-1]
    assert set(report["servers"]) == {"hub", "remote"}
    assert fleet.posts == []


def test_busy_deployment_is_never_replaced():
    fleet = Fleet()
    fleet.busy = True
    with pytest.raises(RuntimeError, match="busy"):
        run(fleet)
    assert not fleet.posts


@pytest.mark.parametrize("legacy", [False, True])
def test_short_and_long_interrupted_turns(legacy):
    fleet = Fleet()
    if legacy:
        del fleet.marker["run_id"]
    receipts = run(fleet)
    assert sorted(path for path, _ in fleet.posts) == [
        "/api/admin/remote-servers/update-all", "/api/remote/remote/api/sessions/s/turns", "/api/sessions/s/turns"]
    assert receipts[-1]["servers"]["remote"]["chats"]["s"]["new_run"] == "next"
    assert len({b["client_request_id"] for _, b in fleet.posts[1:]}) == 2


@pytest.mark.parametrize("field, patch", [
    ("marker", {"type": "turn_finished", "recovered_after_restart": False}),
    ("marker", {"recovered_after_restart": False}),
    ("marker", {"local_resume_enrolled": True}),
    ("marker", {"seq": 7}),
    ("marker", {"run_id": "different"}),
    ("marker", {"imported": True}),
    ("health", {"server_instance_id": "old"}),
    ("health", {"server_identity": "another"}),
    ("session", {"running": True}),
    ("session", {"archived": True}),
    ("session", {"needs_user_action": True}),
    ("session", {"_stop_recovery_through_seq": 8}),
    ("session", {"_stop_recovery_through_seq": 6}),
    ("session", {"provider_session_id": "other"}),
    ("session", {"goal": {"status": "paused"}}),
    ("session", {"scheduled_job_run": True}),
    ("pre_session", {"pending_interaction_count": 1}),
    ("pre_session", {"_stop_recovery_through_seq": 6}),
])
def test_only_proven_restart_interruptions(field, patch):
    fleet = Fleet()
    getattr(fleet, field).update(patch)
    run(fleet)
    assert [p for p, _ in fleet.posts] == ["/api/admin/remote-servers/update-all", "/api/sessions/s/turns"]


@pytest.mark.parametrize("case", ["queue", "offline", "new_turn", "final", "early_final"])
def test_other_chats_still_resume(case):
    fleet = Fleet()
    if case == "queue":
        fleet.queue.append({"id": "q"})
    elif case == "offline":
        fleet.offline = True
    elif case == "new_turn":
        fleet.events.insert(0, {"seq": 70, "type": "turn_started", "run_id": "different"})
        del fleet.marker["run_id"]
    elif case == "final":
        fleet.events.insert(0, {"seq": 80, "type": "assistant_text", "phase": "final_answer"})
    else:
        fleet.earlier.append({"seq": 6, "type": "assistant_text", "phase": "final_answer"})
    run(fleet)
    assert [p for p, _ in fleet.posts] == ["/api/admin/remote-servers/update-all", "/api/sessions/s/turns"]


def test_multiple_event_pages_without_run_id_on_marker():
    fleet = Fleet()
    fleet.marker["seq"] = 1220
    del fleet.marker["run_id"]
    fleet.events = [{"seq": n, "type": "tool_finished", "run_id": "r"} for n in range(8, 1220)] + [fleet.marker]
    assert run(fleet)[-1]["servers"]["remote"]["chats"]["s"]["new_run"] == "next"


def test_queue_race_retracts_only_this_continue():
    fleet = Fleet()
    fleet.racing = True
    run(fleet)
    assert fleet.removed == ["/api/remote/remote/api/sessions/s/queue/q_own"]


def test_cancelled():
    fleet = Fleet()
    fleet.cancelled = True
    assert run(fleet)[-1]["phase"] == "partial"
    assert len(fleet.posts) == 1


def test_graceful_shutdown_and_cli_failure_still_recover():
    fleet = Fleet()
    fleet.marker.update(type="turn_finished", stopped=True, reason="server_shutdown", recovered_after_restart=False)
    fleet.job_error = "CLI failed"
    result = run(fleet)[-1]
    assert result["servers"]["remote"]["chats"]["s"]["new_run"] == "next"
    assert result["phase"] == "partial"


def test_ambiguous_post_is_not_retried():
    fleet = Fleet()
    fleet.reply_lost = True
    result = run(fleet)[-1]
    assert result["phase"] == "partial"
    assert len(fleet.posts) == 3


@pytest.mark.parametrize("later", [[], [{"type": "tool_finished", "seq": 8, "run_id": "r"}]])
def test_rust_shutdown_clears_running_without_appending_a_stop_event(later):
    fleet = Fleet()
    fleet.events = later
    assert run(fleet)[-1]["servers"]["remote"]["chats"]["s"]["new_run"] == "next"


@pytest.mark.parametrize("extra", [
    {"type": "turn_finished", "seq": 8, "run_id": "r"},
    {"type": "turn_stopped", "seq": 8, "run_id": "r"},
    {"type": "tool_started", "seq": 8, "run_id": "other"},
    {"type": "error", "seq": 8, "run_id": "r"},
    {"type": "assistant_text", "seq": 8, "phase": "final_answer", "run_id": "r"},
])
def test_never_treat_other_outcomes_as_silent_shutdown(extra):
    fleet = Fleet()
    fleet.events = [extra]
    run(fleet)
    assert len(fleet.posts) == 2
