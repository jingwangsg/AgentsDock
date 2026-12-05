"""Read OCI fabric state on each owned user-Ray node without reserving its GPUs."""
import asyncio
from concurrent.futures import ThreadPoolExecutor
import fcntl
import gzip
import json
import os
from pathlib import Path
import shlex
import sys

from scan import BOOK, REPO, command, write_json


def probe(row, settings, source):
    from remote_servers import ssh_binary, ssh_route
    sky = row["sky"]
    route = asyncio.run(ssh_route(row["ssh_host"]))
    gcs = "127.0.0.1:" + str(int(settings.get("gcs_port", 6379)))
    guard = ("import sys,socket,ray; "
             "assert socket.gethostname()==sys.argv[1] and ray.__version__==sys.argv[2]; "
             "sys.argv=['oci_roce_gid_check.py',*sys.argv[3:]]; "
             "exec(compile(sys.stdin.buffer.read(),sys.argv[0],'exec'))")
    argv = [settings.get("ray_python", "python3"), "-c", guard,
            sky["cluster_name_on_cloud"] + "-head", row["ray"]["version"], str(sky["nodes"]), "--address", gcs]
    return command([ssh_binary(), *route.options, "-S", "none", "-o", "ControlMaster=no",
                    "-o", "BatchMode=yes", "-o", "ForwardAgent=no", route.destination, shlex.join(argv)],
                   stdin=source, env=route.env, timeout=185, ok_codes=(0, 2, 3))


if __name__ == "__main__":
    os.umask(0o077)
    sys.path.insert(0, str(REPO / "server"))
    policy = json.loads((BOOK / "policy.json").read_text()) if (BOOK / "policy.json").is_file() else {}
    owner = policy.get("sky_owner", {})
    label = json.loads((BOOK / "index.json").read_text())["latest_round"]
    directory = BOOK / "fabric"
    directory.mkdir(mode=0o700, exist_ok=True)
    lock = (directory / ".lock").open("a")
    fcntl.flock(lock, fcntl.LOCK_EX)
    dest = directory / (label + ".json.gz")
    if not dest.exists():
        with gzip.open(BOOK / "rounds" / (label + ".json.gz"), "rt") as inp:
            rows = json.load(inp)["servers"]
        targets = [r for r in rows if r.get("sky", {}).get("region") == "oci-gb300-prod"
                   and r["sky"].get("user_hash") == owner.get("user_hash") and owner.get("user_hash")
                   and r["sky"].get("user_name") == owner.get("user_name")
                   and r.get("ray", {}).get("status") == "ok" and r["health"].get("server_identity")
                   and "identity_mismatch" not in r["checks"] and r["sky"].get("cluster_name_on_cloud")]
        settings = json.loads((BOOK / "targets.json").read_text()) if (BOOK / "targets.json").is_file() else {}
        source = Path.home() / ".claude/skills/gear/scripts/oci_roce_gid_check.py"
        reports = {}
        with ThreadPoolExecutor(max_workers=3) as workers:
            tasks = {r["id"]: workers.submit(probe, r, settings.get(r["id"], {}), source.read_bytes())
                     for r in targets}
            for rid, result in tasks.items():
                try:
                    reports[rid] = result.result()
                except Exception as exc:
                    reports[rid] = {"unverified_error": type(exc).__name__}
        write_json(dest, reports)
    with gzip.open(dest, "rt") as inp:
        reports = json.load(inp)
    for rid, r in reports.items():
        print(rid, "healthy", r.get("healthy_nodes"), "expected", r.get("expected_nodes"),
              "confirmed-by-this-sample", len(r.get("bad", [])), "unknown", r.get("unverified_error"),
              "incomplete", bool(r.get("unverified") or r.get("failed") or r.get("timed_out_node_ids")))
