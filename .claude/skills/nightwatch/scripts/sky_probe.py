"""Batch the scheduler and physical-node reads once per relevant Kubernetes context."""
import ast
import concurrent.futures
import json
import os
import sys
import time

from gear import sky_auth

os.environ.update(sky_auth.sky_env(environment="poc"))
from sky.client import sdk
from sky.server import common
from sky.server.requests import payloads


def post(path, body):
    response = common.make_authenticated_request("POST", path, json=body, timeout=(8, 30))
    response.raise_for_status()
    value = response.json()
    return sdk.get(common.get_request_id(response)) if value is None else value


def capacity(context):
    try:
        body = payloads.KubernetesNodeInfoRequestBody(context=context)
        result = post("/kubernetes_node_info", json.loads(body.model_dump_json()))
        return result.node_info_dict
    except Exception as exc:
        return type(exc).__name__


def failures(context):
    now = int(time.time())
    try:
        events = post("/plugins/gpu-manager/node-failures-bulk", {
            "cluster_context": context, "contexts": [context], "since": now - 2400, "until": now})
        return {row["node"]: [{k: mode.get(k) for k in ("failure_mode", "xid_code", "count")}
                              for mode in row.get("failure_modes", [])]
                for row in events if row.get("context") == context}
    except Exception as exc:
        return type(exc).__name__


def pods(obj):
    try:
        data = post("/plugins/gpu-manager/pod-scheduling", {
            "k8s_context": obj["region"], "cluster_name_on_cloud": obj["cluster_name_on_cloud"]})
        return [{k: p.get(k) for k in ("name", "phase", "node", "terminating")} for p in data["pods"]]
    except Exception as exc:
        return type(exc).__name__


if __name__ == "__main__":
    assert common.get_server_url().rstrip("/") == "https://skypilot.gear.nvidia.com"
    names = set(sys.argv[1:])
    page = post("/plugins/api/pagination/clusters", {
        "all_users": True, "show_history": False, "filters": {"names": sorted(names)},
        "pagination": {"page": 1, "limit": max(50, len(names) * 4)}})
    result = {}
    for name in names:
        matches = [v for v in page["items"] if v.get("name") == name and not v.get("is_historical")]
        if len(matches) != 1:
            result[name] = {"status": "ambiguous" if matches else "not_listed"}
            continue
        fields = ("name", "cluster_hash", "cluster_name_on_cloud", "workspace", "region", "cloud",
                  "user_name", "user_hash", "status", "priority_class", "priority", "nodes",
                  "accelerators", "resources_str_full", "is_managed")
        obj = {k: matches[0].get(k) for k in fields}
        accelerators = obj.get("accelerators")
        if isinstance(accelerators, str):
            try:
                accelerators = ast.literal_eval(accelerators)
            except (SyntaxError, ValueError):
                accelerators = None
        if isinstance(accelerators, dict) and all(isinstance(v, (float, int)) for v in accelerators.values()):
            obj["accelerators"] = accelerators
        else:
            obj["accelerators"] = {}
            if matches[0].get("accelerators"):
                obj["accelerators_unparsed"] = True
        result[name] = obj
    kube = [v for v in result.values() if v.get("region") and v.get("cluster_name_on_cloud")
            and str(v.get("cloud") or "").lower() == "kubernetes"]
    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
        capacities = {v["region"]: None for v in kube}
        for ctx in capacities:
            capacities[ctx] = pool.submit(capacity, ctx)
        recent = {ctx: pool.submit(failures, ctx) for ctx in capacities}
        pods_by_name = {v["name"]: pool.submit(pods, v) for v in kube}
        for obj in kube:
            pod_rows = pods_by_name[obj["name"]].result()
            nodes = capacities[obj["region"]].result()
            if isinstance(pod_rows, str):
                obj["pods_error"] = pod_rows
                continue
            obj["pods"] = pod_rows
            if isinstance(nodes, str):
                obj["nodes_error"] = nodes
                continue
            failure_rows = recent[obj["region"]].result()
            if isinstance(failure_rows, str):
                obj["gpu_events_error"] = failure_rows
            obj["node_health"] = {}
            for hostname in sorted({p["node"] for p in pod_rows if p["node"]}):
                node = nodes.get(hostname)
                if node is None:
                    obj["node_health"][hostname] = {"ready": None}
                    continue
                obj["node_health"][hostname] = {
                    "ready": node.is_ready, "cordoned": node.is_cordoned,
                    "recent_gpu_events": failure_rows.get(hostname, []) if isinstance(failure_rows, dict) else None,
                    "allocatable_gpus": node.total.get("accelerator_allocatable"),
                    "taints": [t.get("key") for t in node.taints or [] if isinstance(t, dict)]}
    print(json.dumps(result))
