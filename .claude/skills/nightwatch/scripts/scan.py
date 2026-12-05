"""Capture a bounded read-only fleet observation and retain last-known-good pointers."""
import argparse
import asyncio
from concurrent.futures import ThreadPoolExecutor
import datetime as dt
import fcntl
import gzip
import json
import os
from pathlib import Path
import shlex
import signal
import subprocess
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
import uuid

HERE = Path(__file__).resolve().parent
BOOK = Path.home() / ".agentsdock/nightwatch"
REPO = HERE.parents[3]
HUB = "http://127.0.0.1:7850"
SAFE_SESSION = ("id", "title", "backend", "cwd", "archived", "session_id", "claude_session_id",
                "codex_thread_id", "cursor_session_id", "gemini_session_id", "opencode_session_id",
                "latest_event_seq", "latest_event_type", "latest_event_at", "history_revision",
                "codex_needs_user_action", "claude_needs_user_action", "scheduled_job_run")


class LocalOnly(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise urllib.error.HTTPError(req.full_url, code, "unexpected redirect", headers, fp)


def hub(path, *, token=None):
    if token is None:
        token = os.environ.get("AGENTSDOCK_AGENT_TOKEN")
    if not token:
        env = Path.home() / ".config/agentsdock-local/env"
        for line in env.read_text().splitlines():
            assignment = line.strip().removeprefix("export ")
            if assignment.startswith("AGENTSDOCK_AGENT_TOKEN="):
                token = shlex.split(assignment.partition("=")[2])[0]
                break
    if not token:
        raise RuntimeError("Hub credential unavailable")
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), LocalOnly)
    req = urllib.request.Request(HUB + path,
                                 headers={"X-AgentsDock-Token": token, "Content-Type": "application/json"})
    with opener.open(req, timeout=20) as response:
        return json.load(response)


def atomic_write(path, payload):
    with tempfile.NamedTemporaryFile(dir=path.parent, prefix=".nightwatch-", delete=False) as f:
        f.write(payload)
        f.flush()
        os.fsync(f.fileno())
    os.replace(f.name, path)


def write_json(path, data):
    payload = json.dumps(data, ensure_ascii=False, separators=(",", ":")).encode()
    atomic_write(path, gzip.compress(payload) if path.suffix == ".gz" else payload)


def command(argv, *, stdin=None, env=None, timeout=70, ok_codes=(0,)):
    # Kill the whole temporary SSH/proxy tree on timeout, not the Hub's managed tunnels.
    proc = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            env=env, start_new_session=True)
    try:
        out, _ = proc.communicate(stdin, timeout=timeout)
    except subprocess.TimeoutExpired:
        os.killpg(proc.pid, signal.SIGKILL)
        proc.communicate()
        raise
    if proc.returncode not in ok_codes:
        raise RuntimeError(f"exit {proc.returncode}")
    return json.loads(out)


def error(exc):
    return {"error": type(exc).__name__, "http": getattr(exc, "code", None)}


def original_state(server):
    prefix = "" if server["id"] == "hub" else "/api/remote/" + urllib.parse.quote(server["id"], safe="")
    result = {}
    try:
        h = hub(prefix + "/api/health")
        if not h.get("ok") or not h.get("server_identity"):
            raise ValueError("health identity unavailable")
        result["health"] = {k: h.get(k) for k in ("server_identity", "server_instance_id", "server_version",
                                                   "state_dir", "active", "queued")}
        result["health"]["local_restart_resume"] = h.get("capabilities", {}).get("local_interrupted_turn_resume_v1") is True
    except Exception as exc:
        result["health"] = error(exc)
        return result
    try:
        result["sessions"] = [{k: s[k] for k in SAFE_SESSION if k in s}
                              for s in hub(prefix + "/api/sessions")["sessions"]]
    except Exception as exc:
        result["sessions_error"] = error(exc)
    if result["health"].get("active"):
        try:
            runs = hub(prefix + "/api/diagnostics/host?limit=1")["latest"]["active_runs"]
            result["active_runs"] = [{k: r.get(k) for k in ("session_id", "run_id", "backend", "started_at",
                                                             "stop_requested")} for r in runs]
        except Exception as exc:
            result["active_runs_error"] = error(exc)
    else:
        result["active_runs"] = []
    return result


def ray(server, config, tracked):
    args = ["python3", "-", str(int(config.get("ray_port", 8265))), *tracked]
    env = None
    if server["id"] == "hub":
        argv = [sys.executable, *args[1:]]
    elif server.get("ssh_host") and server.get("transport", "ssh") == "ssh":
        from remote_servers import ssh_route, ssh_binary
        route = asyncio.run(ssh_route(server["ssh_host"]))
        argv = [ssh_binary(), *route.options, "-S", "none", "-o", "ControlMaster=no",
                "-o", "ForwardAgent=no", "-o", "BatchMode=yes", "-o", "ConnectTimeout=18",
                route.destination, shlex.join(args)]
        env = route.env
    else:
        return {"status": "no_ssh_route"}
    return command(argv, stdin=(HERE / "head_probe.py").read_bytes(), env=env)


def observe(server, settings, last):
    record = dict(server)
    record.update(original_state(server))
    try:
        record["ray"] = ray(server, settings, last.get("live_submissions", []))
    except Exception as exc:
        record["ray"] = dict(status="unknown", **error(exc))
    host = server.get("ssh_host") or ""
    if host.startswith("osmo@"):
        try:
            wid = host.partition("@")[2]
            raw = command(["osmo", "workflow", "query", wid, "-t", "json"], timeout=45)
            if isinstance(raw, list):
                raw, = raw
            record["osmo"] = {k: raw.get(k) for k in ("name", "workflow_id", "status", "pool", "user")}
            record["osmo"]["tasks"] = [{k: t.get(k) for k in ("name", "status", "node_name", "lead")}
                                       for g in raw.get("groups", []) for t in g.get("tasks", [])]
        except Exception as exc:
            record["osmo"] = error(exc)
    return record


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=REPO, help="AgentsDock checkout")
    args = parser.parse_args()
    sys.path.insert(0, str(args.repo / "server"))
    os.umask(0o077)
    BOOK.mkdir(mode=0o700, parents=True, exist_ok=True)
    for name in ("rounds", "recipes", "incidents"):
        (BOOK / name).mkdir(mode=0o700, exist_ok=True)
    lock = (BOOK / ".scan.lock").open("a")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        raise SystemExit("An observation is in progress; reuse its completed round.")
    now = dt.datetime.now(dt.timezone.utc)
    label = now.strftime("%Y%m%dT%H%M%SZ") + "-" + uuid.uuid4().hex[:8]
    index_path = BOOK / "index.json"
    index = json.loads(index_path.read_text()) if index_path.exists() else {"profiles": {}}
    config_path = BOOK / "targets.json"
    settings = json.loads(config_path.read_text()) if config_path.exists() else {}
    registry_error = None
    try:
        remotes = hub("/api/admin/remote-servers")["servers"]
        remotes = [{k: r.get(k) for k in ("id", "name", "ssh_host", "transport", "install_dir", "hidden")}
                   for r in remotes]
        index["registry"] = remotes
    except Exception as exc:
        registry_error = error(exc)
        remotes = index.get("registry", [])
    servers = [{"id": "hub", "name": "Hub"}, *remotes]
    sky_names = sorted({s["ssh_host"].split("@", 1)[1] for s in remotes
                        if (s.get("ssh_host") or "").startswith(("oci@", "aws@"))})
    gear_python = Path(os.environ.get("NIGHTWATCH_GEAR_PYTHON", Path.home() / "WORKSPACE/gr00t/.venv/bin/python"))
    with ThreadPoolExecutor(max_workers=10) as workers:
        sky_task = workers.submit(command, [str(gear_python), "-B", str(HERE / "sky_probe.py"), *sky_names],
                                  timeout=160) if sky_names else None
        tasks = [workers.submit(observe, s, settings.get(s["id"], {}), index["profiles"].get(s["id"], {}))
                 for s in servers]
        rows = [task.result() for task in tasks]
        try:
            sky = sky_task.result() if sky_task else {}
        except Exception as exc:
            sky = {n: error(exc) for n in sky_names}
    brief = []
    for r in rows:
        key = r["id"]
        prev = index["profiles"].setdefault(key, {})
        r["previous"] = dict(prev)
        health = r.get("health", {})
        identity = health.get("server_identity")
        ray_info = r["ray"]
        flags = []
        if ray_info.get("head_gpu_error"):
            flags.append("head_gpu_query_failed")
        if not identity:
            flags.append("endpoint_unreachable")
        elif prev.get("identity") and identity != prev["identity"]:
            flags.append("identity_mismatch")
        else:
            if prev.get("instance") and prev["instance"] != health.get("server_instance_id"):
                flags.append("server_restarted")
            prev.update(identity=identity, instance=health.get("server_instance_id"), health_round=label)
            if "sessions" in r:
                prev["sessions_round"] = label
            else:
                flags.append("sessions_unknown")
            if "active_runs" in r:
                prev["active_round"] = label
            else:
                flags.append("active_runs_unknown")
        trusted = bool(identity) and "identity_mismatch" not in flags
        if ray_info["status"] == "ok" and trusted:
            if prev.get("ray_session") and prev["ray_session"] != ray_info["session"]:
                flags.append("ray_restarted")
            active = [j for j in ray_info["jobs"] if j["status"] in ("PENDING", "RUNNING") and j.get("submission_id")]
            live = {j["submission_id"] for j in active}
            gone = set(prev.get("live_submissions", [])) - live
            if gone:
                r["submissions_to_reconcile"] = sorted(gone)
                flags.append("job_transition")
            alive = [n for n in ray_info["nodes"] if n.get("state") == "ALIVE"]
            total_gpu = sum(n.get("gpus") or 0 for n in alive)
            if (total_gpu < prev.get("alive_gpus", 0) or len(alive) < prev.get("alive_nodes", 0)):
                flags.append("ray_membership_loss")
            target_gpu = settings.get(key, {}).get("training_min_gpus")
            if target_gpu is not None and total_gpu < target_gpu:
                flags.append("below_training_requirement")
            prev.update(alive_nodes=len(alive), alive_gpus=total_gpu)
            prev.update(ray_round=label, ray_session=ray_info["session"], live_submissions=sorted(live))
        elif prev.get("ray_session") or ray_info["status"] == "unknown":
            flags.append("ray_unverified")
        host = r.get("ssh_host") or ""
        if host.startswith(("oci@", "aws@")):
            provider = r["sky"] = sky.get(host.partition("@")[2], {})
            if provider.get("status") != "UP":
                flags.append("check_allocation")
            if "pods" in provider:
                present = {p["node"] for p in provider["pods"] if p.get("node") and
                           p.get("phase") == "Running" and not p.get("terminating")}
                if len(present) < (provider.get("nodes") or 0):
                    flags.append("partial_allocation")
                if any(n.get("ready") is not True for n in provider.get("node_health", {}).values()):
                    flags.append("node_health")
                health_rows = provider.get("node_health", {}).values()
                requested_gpus = sum((provider.get("accelerators") or {}).values())
                if any(n.get("allocatable_gpus") is not None and n["allocatable_gpus"] < requested_gpus
                       for n in health_rows):
                    flags.append("gpu_capacity_reduced")
                if any(n.get("recent_gpu_events") for n in health_rows):
                    flags.append("inspect_recent_gpu_events")
                if ray_info["status"] == "ok" and trusted and requested_gpus:
                    workloads = [j for j in ray_info["jobs"] if j.get("type") == "SUBMISSION"
                                 and j.get("status") in ("PENDING", "RUNNING") and j.get("recipe", {}).get("OUTPUT_DIR")]
                    counts = [str(j["recipe"].get("NUM_NODES", "")) for j in workloads]
                    if counts and all(n.isdigit() for n in counts):
                        need = sum(int(n) for n in counts) * requested_gpus
                        r["training_gpu_demand_estimate"] = need
                        if total_gpu < need:
                            flags.append("check_training_placement")
            if provider.get("pods_error") or provider.get("nodes_error") or provider.get("gpu_events_error"):
                flags.append("scheduler_telemetry_unknown")
            if provider.get("cluster_hash") and trusted:
                prev["allocation_round"] = label
        if "osmo" in r and str(r["osmo"].get("status")).upper() != "RUNNING":
            flags.append("check_workflow")
        r["checks"] = flags
        brief.append({"server": r["name"], "chats": len(r["sessions"]) if "sessions" in r else None,
                      "active": len(health["active"]) if isinstance(health.get("active"), list) else None, "ray": ray_info["status"],
                      "ray_gpus": (sum(n["gpus"] for n in ray_info["nodes"] if n.get("state") == "ALIVE")
                                   if ray_info["status"] == "ok" and trusted else None),
                      "checks": flags})
    snapshot = {"started_at": now.isoformat(), "finished_at": dt.datetime.now(dt.timezone.utc).isoformat(),
                "round": label, "registry_error": registry_error, "servers": rows}
    write_json(BOOK / "rounds" / (label + ".json.gz"), snapshot)
    index["latest_round"] = label
    write_json(index_path, index)
    lines = ["# Nightwatch 当前观测", "", now.astimezone().isoformat(timespec="seconds"), "",
             "| 服务器 | 原对话 | 活动对话 | 云端节点（运行/申请） | 用户 Ray GPU | 待核对 |",
             "| --- | ---: | ---: | ---: | ---: | --- |"]
    training = []
    for row, summary in zip(rows, brief):
        cloud = row.get("sky") or {}
        allocation = "—"
        if "pods" in cloud:
            running = {p["node"] for p in cloud["pods"] if p.get("node") and
                       p.get("phase") == "Running" and not p.get("terminating")}
            allocation = f"{len(running)}/{cloud.get('nodes')}"
        safe_name = row["name"].replace("|", " ").replace("\n", " ")
        gpu = summary["ray_gpus"]
        lines.append(f"| {safe_name} | {summary['chats'] if summary['chats'] is not None else '未知'} | "
                     f"{summary['active'] if summary['active'] is not None else '未知'} | {allocation} | "
                     f"{int(gpu) if gpu is not None else '—'} | {', '.join(summary['checks']) or '—'} |")
        for job in row["ray"].get("jobs", []):
            if job.get("type") == "SUBMISSION" and job.get("status") in ("PENDING", "RUNNING"):
                submission = job.get("submission_id")
                candidate = job.get("checkpoint_candidate") or {}
                training.append(f"- {safe_name} · `{submission}` · {job['status']} · "
                                f"checkpoint 候选 {candidate.get('step', '待确认')}")
    lines += ["", "## 当前 Ray 提交", "", *(training or ["本轮没有读到活动提交。"]), "",
              f"[本轮机器清单](rounds/{label}.json.gz) · [恢复 notebook](NOTEBOOK.md)", ""]
    atomic_write(BOOK / "CURRENT.md", "\n".join(lines).encode())
    notebook = BOOK / "NOTEBOOK.md"
    with notebook.open("a") as f:
        if f.tell() == 0:
            f.write("# Nightwatch 恢复 notebook\n\n[当前状态与在训作业](CURRENT.md)。每轮清单在 rounds/，最后一次成功读取的指针在 index.json。"
                    "训练恢复资料在 recipes/，现场证据、操作回执和未完成交接在 incidents/、actions.sqlite3。\n\n")
        flagged = [r["server"] + " " + ",".join(r["checks"]) for r in brief if r["checks"]]
        f.write(f"- {label} · {len(rows)} 个入口 · " +
                ("Hub 注册表读取失败，使用上一次清单 · " if registry_error else "") +
                (" / ".join(flagged) if flagged else "基础探测通过") + "\n")
        f.flush()
        os.fsync(f.fileno())
    print(json.dumps({"round": label, "registry_error": registry_error, "servers": brief},
                     ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
