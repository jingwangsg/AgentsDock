"""Run Server Config's hub-first deployment and continue the interrupted native chats."""
import argparse
import fcntl
import hashlib
import http.client
import json
import os
import shlex
import subprocess
import sys
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import quote

ADMIN = "/api/admin/remote-servers"
ROOT = Path.home() / ".agentsdock/redeploy"
LATEST = ROOT / "latest.json"
TERMINALS = {"turn_finished", "turn_stopped", "turn_interrupted", "turn_failed"}
NETWORK_ERRORS = (OSError, http.client.HTTPException, ValueError)


class Hub:
    def __init__(self):
        # launchd workers read the same profile as the preview. Never forward a chat token in argv.
        settings = {}
        for line in (Path.home() / ".config/agentsdock-local/env").read_text().splitlines():
            name, _, value = line.strip().removeprefix("export ").partition("=")
            if name in ("AGENTSDOCK_AGENT_TOKEN", "AGENTSDOCK_AGENT_PORT"):
                settings[name] = shlex.split(value)[0]
        self.port = int(settings.get("AGENTSDOCK_AGENT_PORT", "7850"))
        self.headers = {"X-AgentsDock-Token": settings["AGENTSDOCK_AGENT_TOKEN"], "Content-Type": "application/json"}

    def __call__(self, path, body=None, *, method=None):
        # A direct loopback connection neither follows redirects nor consults HTTP_PROXY.
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=20)
        try:
            conn.request(method or ("GET" if body is None else "POST"), path,
                         None if body is None else json.dumps(body), self.headers)
            response = conn.getresponse()
            if not 200 <= response.status < 300:
                raise OSError(f"HTTP {response.status}")
            return json.load(response)
        finally:
            conn.close()


def binding(session):
    key = "codex_thread_id" if session["backend"] == "codex" else session["backend"] + "_session_id"
    native = session.get(key) or session.get("provider_session_id")
    if native:
        keys = [session["backend"], session.get("cwd"), native, session.get("history_revision")]
        return hashlib.sha256(json.dumps(keys).encode()).hexdigest()


def blocked(page):
    s = page["session"]
    return (s.get("archived") or s.get("scheduled_job_run") or s.get("needs_user_action")
            or s.get("codex_needs_user_action") or s.get("claude_needs_user_action")
            or s.get("pending_interaction_count") or page.get("queued_turns")
            or (s.get("goal") or {}).get("status") == "paused")


def snapshot(api, server):
    sid = server["id"]
    prefix = "" if sid == "hub" else "/api/remote/" + quote(sid, safe="")
    row = {"name": server["name"], "chats": {}}
    if server.get("transport") == "loopback":
        return sid, dict(row, skipped="loopback")
    try:
        h = api(prefix + "/api/health")
        if not h.get("ok") or not h.get("server_identity") or not h.get("server_instance_id"):
            raise ValueError("missing server identity")
        row.update(identity=h["server_identity"], before=h["server_instance_id"])
        runs = {r["session_id"]: r for r in h.get("active_runs", [])}
        for chat in h["active"]:
            run = runs.get(chat, {})
            item = row["chats"][chat] = {"run": run.get("run_id")}
            try:
                page = api(prefix + "/api/sessions/" + quote(chat, safe="") + "?limit=1&tail=true&prefetch=true")
                s = page["session"]
                last = page["events"][-1] if page["events"] else {}
                item.update(seq=s["latest_event_seq"], binding=binding(s), anchor=last.get("id"),
                            stop=s.get("_stop_recovery_through_seq") or 0)
                if run.get("run_id") and s.get("running") and last.get("seq") == item["seq"]:
                    item["observed_running"] = True
                if not item["run"]:
                    item["run"] = last.get("run_id")
                if (s["id"] != chat or s.get("running") is False or run.get("stop_requested")
                        or last.get("type") in TERMINALS or last.get("phase") == "final_answer"
                        or blocked(page) or item["stop"] >= item["seq"]):
                    item["skip"] = "inactive or stopping"
                elif not item["run"] or not item["binding"]:
                    item["error"] = "missing run or native session"
            except NETWORK_ERRORS as exc:
                item["error"] = type(exc).__name__
    except NETWORK_ERRORS as exc:
        row["error"] = type(exc).__name__
    return sid, row


def interruption(api, path, chat, item):
    # A long Rust turn may lose its run_id on the restart marker. Walk back to the
    # actual start, checking both the snapshot event and the original Stop fence.
    query = path + "?tail=true&skeleton=true&limit=256"
    page = api(query)
    latest = page["session"]["latest_event_seq"]
    if not page["events"] or page["events"][-1]["seq"] != latest or latest < item["seq"]:
        return "missing latest event"
    anchored = restarted = False
    while True:
        s = page["session"]
        if s["id"] != chat or binding(s) != item["binding"] or s["latest_event_seq"] != latest:
            return "session or history changed"
        if blocked(page) or s.get("running"):
            return "busy, paused or waiting"
        for event in reversed(page["events"]):
            seq, kind = event["seq"], event["type"]
            if event.get("imported") or event.get("phase") == "final_answer" or kind == "error":
                return "imported, answered or failed"
            if event.get("run_id") not in (None, item["run"]):
                return "different turn"
            if seq == item["seq"]:
                anchored = item["anchor"] and event.get("id") == item["anchor"]
            if kind in TERMINALS:
                if restarted or seq <= item["seq"]:
                    return "superseded or finished"
                if event.get("local_resume_enrolled"):
                    return "server recovery enrolled"
                restarted = ((kind == "turn_stopped" and event.get("recovered_after_restart") is True)
                             or (kind == "turn_finished" and event.get("stopped") and event.get("reason") == "server_shutdown"))
                if not restarted:
                    return "no restart interruption"
            if kind == "turn_started":
                if not anchored or event.get("run_id") != item["run"]:
                    return "history changed"
                if seq <= max(item["stop"], s.get("_stop_recovery_through_seq") or 0):
                    return "manual stop"
                if event.get("job_id") or event.get("shared_chat_id") or event.get("cross_chat_envelope_id"):
                    return "managed delivery"
                # Rust drops ActiveRunCompletion during graceful shutdown, clearing
                # running without writing a terminal event. Require both live signals.
                if restarted or (item.get("observed_running") and s.get("running") is False):
                    return None
                return "no restart interruption"
        if not page.get("has_more"):
            return "missing turn start"
        before = page["events"][0]["seq"]
        page = api(f"{query}&before={before}")
        if not page["events"] or page["events"][-1]["seq"] >= before:
            return "missing event page"


def recover(api, sid, row, job_id):
    prefix = "" if sid == "hub" else "/api/remote/" + quote(sid, safe="")
    try:
        h = api(prefix + "/api/health")
        if not h.get("ok") or h.get("server_identity") != row["identity"]:
            row["error"] = "server identity changed"
            return
        row["after"] = h.get("server_instance_id")
        if not row["after"] or row["after"] == row["before"]:
            row["error"] = "restart not observed"
            return
    except NETWORK_ERRORS as exc:
        row["error"] = type(exc).__name__
        return
    for chat, item in row["chats"].items():
        if "skip" in item or "error" in item:
            continue
        path = prefix + "/api/sessions/" + quote(chat, safe="")
        try:
            reason = "already running" if chat in h["active"] else interruption(api, path, chat, item)
            if reason:
                item["skip"] = reason
                continue
            key = uuid.uuid5(uuid.NAMESPACE_URL, f"{job_id}/{sid}/{chat}/{item['run']}").hex
            request_id = "redeploy_" + key
            receipt = api(path + "/turns", {"prompt": "Continue", "client_request_id": request_id})
            event = receipt.get("event", {})
            if event.get("type") == "turn_started" and event.get("run_id"):
                item["new_run"] = event["run_id"]
            elif receipt.get("queued") and receipt.get("queued_id") and receipt.get("client_request_id") == request_id:
                # A user turn won admission between GET and POST. Retract only our own queued message.
                item["queued_id"] = receipt["queued_id"]
                api(path + "/queue/" + quote(receipt["queued_id"], safe=""), method="DELETE")
                item["skip"] = "withdrew queued Continue"
            else:
                item["error"] = "queued" if receipt.get("queued") else "no start receipt"
        except NETWORK_ERRORS as exc:
            # A missing POST response is ambiguous. Never send a second turn.
            item["error"] = type(exc).__name__


def run(api, save, execute, sleep=time.sleep):
    registry = api(ADMIN)
    if registry.get("running_job_id"):
        raise RuntimeError("deployment busy")
    servers = [{"id": "hub", "name": "Local Hub"}, *registry["servers"]]
    with ThreadPoolExecutor(max_workers=8) as pool:
        rows = dict(pool.map(lambda s: snapshot(api, s), servers))
    report = {"phase": "snapshot", "servers": rows}
    save(report)
    if not execute:
        return
    if "error" in rows["hub"]:
        raise RuntimeError("local Hub unavailable")
    if (registry.get("delegated_hub") or {}).get("proxy_remotes"):
        raise RuntimeError("run on the managing Hub")
    report["phase"] = "submitting"
    save(report)
    job_id = api(ADMIN + "/update-all", {"force": True, "hub_first": True})["job_id"]
    report.update(phase="deploying", job_id=job_id)
    save(report)
    last_response = time.monotonic()
    deadline = last_response + 7200
    while time.monotonic() < deadline:
        try:
            job = api(ADMIN + "/deploy/" + quote(job_id, safe=""))
            if job["job_id"] != job_id:
                raise RuntimeError("deployment changed")
            last_response = time.monotonic()
            if job["done"]:
                break
        except NETWORK_ERRORS:
            if time.monotonic() - last_response > 300:
                raise RuntimeError("Hub did not reconnect") from None
        sleep(3)
    else:
        raise RuntimeError("deployment timed out")

    if job.get("cancelled") or (job.get("error") or "").startswith("Update cancelled."):
        report.update(phase="partial", cancelled=True)
        save(report)
        return
    results = job["results"]
    report.update(phase="recovering", deployment_error=bool(job.get("error")))
    for sid, row in rows.items():
        if "skipped" in row:
            continue
        if sid not in results:
            row["error"] = "missing deployment result"
        else:
            row["failures"] = len(results[sid])
    save(report)
    # Even a job with CLI errors can have restarted its server.
    with ThreadPoolExecutor(max_workers=8) as pool:
        futures = [pool.submit(recover, api, sid, row, job_id) for sid, row in rows.items()
                   if "error" not in row and "skipped" not in row]
        for future in futures:
            future.result()
    partial = report["deployment_error"] or any(
        row.get("error") or row.get("failures") or any("error" in c for c in row["chats"].values())
        for row in rows.values())
    report["phase"] = "partial" if partial else "done"
    save(report)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", nargs="?", choices=("plan", "start", "status", "_worker"), default="plan")
    args = parser.parse_args()
    os.umask(0o077)
    if args.action == "plan":
        run(Hub(), lambda report: print(json.dumps(report, indent=2)), False)
        return
    if args.action == "status":
        print(LATEST.read_text() if LATEST.exists() else "No Redeploy record.")
        return

    ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    if args.action == "start":
        # The chat issuing this command is itself one of the turns that launchd will interrupt.
        label = "com.agentsdock.redeploy." + uuid.uuid4().hex
        subprocess.run(["/bin/launchctl", "submit", "-l", label, "--", "/usr/bin/env",
                        f"HOME={Path.home()}", sys.executable, "-I", str(Path(__file__).resolve()), "_worker"],
                       check=True)
        print(f"Tracking {label}. After a restart use status.", flush=True)
        phase = None
        while True:
            report = json.loads(LATEST.read_text()) if LATEST.exists() else {}
            if report.get("worker") == label:
                if report["phase"] in ("failed", "partial", "done"):
                    print(json.dumps(report, indent=2))
                    sys.exit(0 if report["phase"] == "done" else 1)
                if report["phase"] != phase:
                    phase = report["phase"]
                    print(phase, report.get("job_id", ""), flush=True)
            if subprocess.run(["/bin/launchctl", "list", label], check=False, capture_output=True).returncode:
                raise SystemExit("Worker exited. Read status before taking any action.")
            time.sleep(2)

    label = os.environ["XPC_SERVICE_NAME"]
    if not label.startswith("com.agentsdock.redeploy."):
        raise SystemExit("Use start")
    state = {"worker": label, "started": int(time.time())}

    def save(fields):
        state.update(fields)
        tmp = LATEST.with_suffix(".tmp")
        tmp.write_text(json.dumps(state, indent=2) + "\n")
        tmp.replace(LATEST)

    with (ROOT / "lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            save({"phase": "preparing"})
            try:
                run(Hub(), save, True)
            except Exception as exc:
                save({"phase": "failed", "error": str(exc) if isinstance(exc, RuntimeError) else type(exc).__name__})
                raise
        finally:
            subprocess.run(["/bin/launchctl", "remove", label], check=False)


if __name__ == "__main__":
    main()
