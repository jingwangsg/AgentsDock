"""Capture an owned bootstrap recipe while the exact Sky job spec is still retrievable."""
from concurrent.futures import ThreadPoolExecutor
import gzip
import hashlib
import json
import os
import re
import sys
import yaml

from scan import BOOK, write_json
from sky_probe import post

def references(source):
    # Shell is arbitrary code (even a positional argument can be a credential).
    # Persist only the digest and path-shaped script/config references.
    text = source if isinstance(source, str) else json.dumps(source, sort_keys=True)
    return {"sha256": hashlib.sha256(text.encode()).hexdigest(),
            "source_files": sorted(set(re.findall(r"(/mnt/[\w./-]+\.(?:yaml|yml|sh|py|toml))\b", text)))}


def assert_generation(sky):
    page = post("/plugins/api/pagination/clusters", {"all_users": True, "show_history": False,
                "filters": {"names": [sky["name"]]}, "pagination": {"page": 1, "limit": 12}})
    active = [r for r in page["items"] if r["name"] == sky["name"] and not r.get("is_historical")]
    if len(active) != 1 or any(active[0].get(k) != sky[k] for k in
                               ("cluster_hash", "user_hash", "user_name", "workspace", "region")):
        raise ValueError("cluster identity changed during bootstrap capture")


def template(row):
    sky = row['sky']
    dest = BOOK / "recipes" / row["id"] / sky["cluster_hash"]
    path = dest / "bootstrap.json"
    if path.is_file() and json.loads(path.read_text()).get("schema") == 2:
        return
    assert_generation(sky)
    spec = post("/cluster_job_spec", {"cluster_name": sky["name"], "job_id": 1,
                "override_skypilot_config": {"active_workspace": sky["workspace"]}})
    assert_generation(sky)
    raw = yaml.safe_load(spec["task_yaml"])
    if int(raw.get("num_nodes", 1)) != int(sky["nodes"]):
        raise ValueError("verify original bootstrap job ID and generation")
    resources = raw.get("resources") or {}
    env = raw.get("envs") or {}
    kube = (raw.get("config") or {}).get("kubernetes") or {}
    pod = (kube.get("pod_config") or {}).get("spec") or {}
    mounts = [v for c in pod.get("containers", []) for v in c.get("volumeMounts", [])]
    source = {k: env[k] for k in ("GEAR_GIT_COMMIT", "GEAR_GIT_BRANCH", "GEAR_WORKDIR_S3_PATH", "GROOT_RUN_ID")
              if isinstance(env.get(k), str) and re.fullmatch(r"[a-zA-Z0-9@_./:+-]+", env[k])}
    record = {"schema": 2, "server_id": row["id"], "cluster_hash": sky["cluster_hash"],
              "owner": sky["user_name"], "workspace": sky["workspace"], "source_job_id": 1,
              "source_sha256": hashlib.sha256(spec["task_yaml"].encode()).hexdigest(),
              "num_nodes": raw.get("num_nodes", 1), "resources": {
                  k: resources[k] for k in ("infra", "cloud", "region", "zone", "accelerators", "cpus",
                                           "memory", "image_id", "disk_size", "disk_tier", "priority_class")
                  if k in resources},
              "mount_paths": sorted({v["mountPath"] for v in mounts if v.get("mountPath")}),
              "volumes": [{k: v[k] for k in ("name", "persistentVolumeClaim", "nfs") if k in v}
                          for v in pod.get("volumes", [])],
              "node_selector": pod.get("nodeSelector", {}), "source": source,
              "environment_names": sorted(env), "required_secret_names": sorted(raw.get("secrets") or {}),
              "command_references": {k: references(v) for k, v in raw.items() if k in ("setup", "run")},
              "requested_priority_for_recovery": "emergency",
              "restore_from": "original immutable spec and verified source; resolve credentials at the original issuer"}
    dest.mkdir(mode=0o700, parents=True, exist_ok=True)
    write_json(path, record)


if __name__ == "__main__":
    os.umask(0o077)
    index = json.loads((BOOK / "index.json").read_text())
    policy_path = BOOK / "policy.json"
    policy = json.loads(policy_path.read_text()) if policy_path.exists() else {}
    owner = policy.get("sky_owner") or {}
    with gzip.open(BOOK / "rounds" / (index['latest_round'] + ".json.gz"), "rt") as f:
        rows = json.load(f)["servers"]
    owned = [r for r in rows if owner.get("user_hash") and owner.get("user_name")
             and "identity_mismatch" not in r["checks"] and r.get("sky", {}).get("user_hash") == owner["user_hash"]
             and r["sky"].get("user_name") == owner["user_name"] and r["sky"].get("cluster_hash")]
    if any("sky" in r for r in rows) and not owner:
        print("Sky capture awaiting verified owner enrollment in policy.json; observations are retained.")
    # Training enrollment is per logical experiment and original submission; retain every attempt.
    for row in rows:
        if (row["ray"].get("status") != "ok" or not row["health"].get("server_identity")
                or "identity_mismatch" in row["checks"]):
            continue
        for job in row["ray"]["jobs"]:
            if not job.get("submission_id") or job["status"] not in ("PENDING", "RUNNING"):
                continue
            name = hashlib.sha256(job["submission_id"].encode()).hexdigest()
            directory = BOOK / "recipes" / row["id"] / "ray"
            directory.mkdir(mode=0o700, parents=True, exist_ok=True)
            path = directory / (name + ".json")
            saved = json.loads(path.read_text()) if path.exists() else {}
            candidate = job.get("checkpoint_candidate") or saved.get("last_seen_checkpoint")
            write_json(path, {"server_identity": row["health"].get("server_identity"), "cluster_hash": (row.get("sky") or {}).get("cluster_hash"),
                             "verify_job_ownership_before_recovery": True,
                             "round": index["latest_round"], "ray_session": row["ray"]["session"],
                             "last_seen_checkpoint": candidate,
                             "source_status": job.get("source_status", "requires_verified_durable_launcher_and_source"), "job": job})
    with ThreadPoolExecutor(max_workers=5) as pool:
        pending = [(r, pool.submit(template, r)) for r in owned]
        failed = False
        for row, future in pending:
            try:
                future.result()
                print(row["name"], "captured")
            except Exception as exc:
                failed = True
                print(row["name"], "capture unverified:", type(exc).__name__)
    sys.exit(1 if failed else 0)
