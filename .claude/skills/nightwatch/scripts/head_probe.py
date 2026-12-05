"""Runs on the selected head. Only the projected results leave that machine."""
import datetime
import errno
import hashlib
import json
import os
from pathlib import Path
import re
import socket
import shutil
import subprocess
import sys
import urllib.error
import urllib.request

client = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def dashboard(path):
    with client.open(f"http://127.0.0.1:{port}{path}", timeout=12) as response:
        return json.load(response)


def job_record(job, logs_dir):
    env = (job.get("runtime_env") or {}).get("env_vars") or {}
    command = job.get("entrypoint") or ""
    # Entrypoints and runtime_env can both contain inline credentials. Store exact
    # artifact references and a command fingerprint instead of copying the shell.
    job_id = job.get("submission_id") or job.get("job_id")
    row = {k: job.get(k) for k in ("type", "submission_id", "job_id", "status", "start_time",
                                   "end_time", "driver_node_id", "driver_exit_code")}
    row["entrypoint_sha256"] = hashlib.sha256(command.encode()).hexdigest()
    row["recipe"] = {k: env[k] for k in (
        "JOB_NAME", "OUTPUT_DIR", "NUM_NODES", "NUM_GPUS", "WORLD_SIZE", "MAX_STEPS",
        "DATA_YAML", "RESUME_FROM_CHECKPOINT", "WANDB_PROJECT", "WANDB_RUN_ID"
    ) if k in env}
    row["metadata"] = {k: v for k, v in (job.get("metadata") or {}).items()
                       if k in ("job_name", "stage4_version", "resumed_from", "cluster", "tag")}
    workdir = (job.get("runtime_env") or {}).get("working_dir")
    if isinstance(workdir, str) and (workdir.startswith(("gcs://_ray_pkg_", "/mnt/"))):
        row["working_dir"] = workdir.split("?", 1)[0]
    dirs = set(re.findall(r"(/mnt/[\w./-]+/\.ol/submissions/[\w.-]+)", command))
    row["submission_directories"] = sorted(d for d in dirs if Path(d).is_dir())
    row["source_status"] = "requires_verified_durable_launcher_and_source"
    manifests = []
    for dirname in row["submission_directories"]:
        directory = Path(dirname)
        try:
            manifest_paths = [p for root in (directory, directory / str(env.get("JOB_NAME") or ""))
                              for p in root.glob("*") if p.is_file() and p.suffix in (".json", ".yaml", ".yml", ".sh", ".toml")]
            for path in sorted(set(manifest_paths))[:24]:
                if path.stat().st_size <= 4 * 1024 * 1024:
                    manifests.append({"path": str(path), "sha256": hashlib.sha256(path.read_bytes()).hexdigest()})
        except OSError:
            continue
    if manifests:
        row["source_status"] = "durable_files_fingerprinted_verify_launcher_on_restore"
    row["manifests"] = manifests
    row["source_files"] = sorted(set(re.findall(
        r"(/mnt/[\w./-]+\.(?:yaml|yml|sh|py|toml))\b", command)))
    output = env.get("OUTPUT_DIR")
    if isinstance(output, str) and os.path.isabs(output):
        try:
            candidates = [(int(m[1]), p) for p in Path(output).iterdir()
                          if (m := re.fullmatch(r"checkpoint-(\d+)", p.name)) and p.is_dir()]
            if candidates:
                step, path = max(candidates)
                row["checkpoint_candidate"] = {"path": str(path), "step": step,
                                               "mtime": path.stat().st_mtime}
        except OSError as exc:
            row["output_error"] = type(exc).__name__
    if isinstance(job_id, str) and re.fullmatch(r"[\w.-]+", job_id):
        log = logs_dir / f"job-driver-{job_id}.log"
        if log.is_file():
            with log.open("rb") as stream:
                stream.seek(max(0, log.stat().st_size - 262144))
                tail = stream.read().decode(errors="replace")
            progress = re.findall(r"(?i)\b(?:global[_ ]step|optimizer[_ ]step|step)\s*[=:/ ]\s*(\d+)\b", tail)
            row["driver_log"] = {"path": str(log), "mtime": log.stat().st_mtime,
                                 "last_reported_step": int(progress[-1]) if progress else None}
    return row


if __name__ == "__main__":
    port = int(sys.argv[1])
    tracked = set(sys.argv[2:])
    result = {"host": socket.gethostname(), "port": port}
    if shutil.which("nvidia-smi"):
        try:
            count = subprocess.run(["nvidia-smi", "--query-gpu=uuid", "--format=csv,noheader"],
                                   capture_output=True, text=True, timeout=8, check=True)
            result["head_gpu_count"] = len({s.strip() for s in count.stdout.splitlines() if s.startswith("GPU-")})
        except (OSError, subprocess.SubprocessError) as exc:
            result["head_gpu_error"] = type(exc).__name__
    try:
        version = dashboard("/api/version")
        result.update(session=version["session_name"], version=version.get("ray_version"))
        rows = dashboard("/nodes?view=summary")["data"]["summary"]
        result["nodes"] = []
        logs_dir = Path("/tmp/ray/session_latest/logs")
        for node in rows:
            raylet = node["raylet"]
            if raylet.get("isHeadNode") and raylet.get("sessionDir"):
                logs_dir = Path(raylet["sessionDir"]) / "logs"
            result["nodes"].append({"id": raylet["nodeId"], "ip": node.get("ip"),
                                    "state": raylet.get("state"), "name": raylet.get("nodeName"),
                                    "gpus": (raylet.get("resourcesTotal") or {}).get("GPU", 0)})
        jobs = dashboard("/api/jobs/")
        recent = datetime.datetime.now().timestamp() * 1000 - 40 * 60 * 1000
        result["jobs"] = []
        for job in jobs:
            if (job.get("status") not in ("RUNNING", "PENDING") and job.get("submission_id") not in tracked
                    and (job.get("end_time") or 0) < recent):
                continue
            try:
                record = job_record(job, logs_dir)
            except (OSError, ValueError, TypeError) as exc:
                record = {k: job.get(k) for k in ("type", "job_id", "submission_id", "status", "start_time", "end_time")}
                record["recipe_error"] = type(exc).__name__
            result["jobs"].append(record)
        result["status"] = "ok"
    except urllib.error.URLError as exc:
        refused = getattr(exc.reason, "errno", None) == errno.ECONNREFUSED
        result.update(status="no_listener" if refused and "session" not in result else "unknown",
                      error=type(exc.reason).__name__)
    except (OSError, ValueError, KeyError, TypeError) as exc:
        result.update(status="unknown", error=type(exc).__name__)
    print(json.dumps(result, allow_nan=False))
