"""Remote-server hub: registry, tunnel argv, header rewriting, and the HTTP/WS reverse proxy."""
from __future__ import annotations

import asyncio
import base64
import contextlib
import hashlib
import json
import logging
import os
import re
import shlex
import shutil
import socket
import stat
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import time
import types
import unittest
import io
from collections.abc import Callable
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

import httpx
import uvicorn
import websockets
from fastapi import FastAPI, HTTPException, Request, WebSocket
from fastapi.responses import JSONResponse, Response, StreamingResponse
from fastapi.testclient import TestClient
from pydantic import ValidationError
from starlette.requests import ClientDisconnect
from websockets.asyncio.client import connect as websocket_connect

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import remote_servers as rs  # noqa: E402

HUB_TOKEN = "hub-token-" + "h" * 30
REMOTE_TOKEN = "remote-token-" + "r" * 40
# As the module has it: the tests run with the delay patched away (see setUp).
HUB_RESTART_DELAY_SECONDS = rs.HUB_RESTART_DELAY_SECONDS
# The real rs.refresh_sky_ssh_entry, saved before RemoteServerTests.setUp stubs it, for the test of the function itself.
REFRESH_SKY_SSH_ENTRY = rs.refresh_sky_ssh_entry

# Plays the host for deploy jobs: answers the probe and the bootstrap from
# host.json and logs each call's full argv, its SSL_CERT_FILE, and ``tail``, the part
# after ``bash -s --`` (None for a plain remote command such as the upload's ``cat >``).
FAKE_SSH = r'''#!{python}
import json, os, subprocess, sys
state = {state!r}
argv = sys.argv[1:]
if "-G" in argv:  # ssh -G: the resolved configuration, with ssh_config percent tokens left as is
    print("identityfile ~/.ssh/id_rsa\nidentityfile %d/.ssh/id_%u\nidentityfile ~/.ssh/id_ed25519")
    sys.exit(0)
stdin = sys.stdin.buffer.read()
tail = argv[argv.index("--") + 1:] if "--" in argv else None
# A password step offers it through an askpass helper; the fake runs the helper like ssh would.
askpass = os.environ.get("SSH_ASKPASS")
password = subprocess.run([askpass, "password:"], capture_output=True, text=True).stdout.strip() if askpass else None
with open(os.path.join(state, "calls.jsonl"), "a") as log:
    log.write(json.dumps(dict(tail=tail, command=None if tail is not None else argv[-1], argv=argv, ca=os.environ.get("SSL_CERT_FILE"),
                              stdin_head=stdin[:120].decode("utf-8", "replace"), password=password,
                              force=b"AGENTSDOCK_DEPLOY_FORCE=1\n" in stdin,
                              askpass_require=os.environ.get("SSH_ASKPASS_REQUIRE"))) + "\n")
if password == "wrong":  # the host refuses the password
    print(argv[-2] + ": Permission denied (publickey,password).")
    sys.exit(255)
if password == "keys-only":  # the host takes no passwords at all
    print(argv[-2] + ": Permission denied (publickey).")
    sys.exit(255)
host = json.load(open(os.path.join(state, "host.json")))
if tail is not None and b"AGENTSDOCK_TUNNEL_PROBE" in stdin:  # probe: bash -s -- <candidate install dirs>
    # Optional "installs" (directory -> port): only these hold an install. As in remote_probe.sh the install is
    # the first candidate holding one, else the first whose home is usable ("unmounted" lists the others).
    # Without "installs" every directory has existing_port. When no candidate's home is usable, the search
    # (a last argument "<name>/<install directory name>") finds the install's place in "shared", the home the
    # host's NFS holds.
    installs = host.get("installs")
    search = tail.pop() if not tail[-1].startswith(("/", "~")) else None
    held = [d for d in tail if installs is not None and d in installs]
    mounted = [d for d in tail if d.rpartition("/")[0] not in host.get("unmounted", [])]
    choice = (held or mounted or tail)[0]
    candidate = tail.index(choice)
    if search and not mounted and host.get("shared"):
        candidate, choice = len(tail), host["shared"] + "/" + search.rpartition("/")[2]
    port = host["existing_port"] if installs is None else installs.get(choice)
    print("AGENTSDOCK_TUNNEL_PROBE=" + json.dumps(dict(os="Linux", arch="x86_64", uid=1000, home="/h", tmux=True, free_port=7850, existing_port=port,
                                                      install_dir="/h" + choice[1:] if choice.startswith("~") else choice,
                                                      candidate=candidate)))
elif tail is not None:  # bootstrap: bash -s -- <install_dir> <port> <home> [restart]
    if host.get("bootstrap_failure"):  # the host's script prints these lines and fails
        print("\n".join(host["bootstrap_failure"]))
        sys.exit(1)
    if host.get("busy") and b"AGENTSDOCK_DEPLOY_FORCE=1\n" not in stdin:
        # As remote_deploy_drain.py with running work: a deploy nobody confirmed waits, then gives up.
        print("[AgentsDock setup] Waiting for running work before redeploy", flush=True)
        print("Running work did not finish within 10 minutes; this server was not redeployed.", file=sys.stderr)
        sys.exit(1)
    print("[AgentsDock setup] Starting AgentsServer on port " + tail[1])
    print("AGENTSDOCK_SETUP_RESULT=" + json.dumps(dict(access_token=host["token"], remote_port=int(tail[1]), install_dir=tail[0], server_version="1.2.3")))
'''


# The two OpenSSH records that bracket a successful local bind.
SSH_LISTENER = r"""
import sys
port = sys.argv[sys.argv.index("-L") + 1].split(":")[-3]
print(f"debug1: Local forwarding listening on 127.0.0.1 port {port}.", file=sys.stderr)
print("debug1: channel 0: new port-listener [port listener]", file=sys.stderr, flush=True)
"""


def make_server(**overrides) -> rs.RemoteServer:
    values = dict(
        id="abcdef123456", name="osmo", ssh_host="osmo_9000", install_dir="/mnt/lustre/.agentsdock-server",
        remote_port=7850, local_port=7851, token=REMOTE_TOKEN, created_at="2026-09-27T00:00:00Z",
    )
    values.update(overrides)
    return rs.RemoteServer(**values)


def raw(*pairs: tuple[str, str]) -> list[tuple[bytes, bytes]]:
    return [(name.encode(), value.encode()) for name, value in pairs]


# --- proxy integration helpers (fake upstream, no ssh) -------------------------


def fake_upstream(identity: str = "fake-remote") -> FastAPI:
    """identity tells a test that runs two fakes which one answered."""
    app = FastAPI()

    def token_headers(request: Request) -> list[tuple[str, str]]:
        return [(name.decode(), value.decode()) for name, value in request.scope["headers"] if name.lower() in (b"authorization", b"x-agentsdock-token", b"x-zenithdock-token", b"cookie")]

    async def read_body(request: Request) -> bytes:
        try:
            return await request.body()
        except ClientDisconnect:  # the hub dropped this connection along with its own client
            return b""

    @app.post("/api/admin/runtimes/{backend}/update")
    async def runtime_update(request: Request, backend: str) -> dict:
        # The real route takes the remote's own token in this header and nothing else.
        if dict(token_headers(request)).get("x-agentsdock-token") != REMOTE_TOKEN:
            raise HTTPException(status_code=401, detail="unauthorized")
        # This remote had no codex CLI, so its update installed it.
        return {"output": "", "diagnostic": {"available": True, "version": f"{backend}-2.0"}, "action": "install" if backend == "codex" else "update"}

    @app.api_route("/echo/{rest:path}", methods=["GET", "POST", "PUT", "PATCH", "DELETE"])
    async def echo(request: Request, rest: str) -> dict:
        body = await read_body(request)
        return {
            "method": request.method, "path": rest, "query": request.url.query,
            "credentials": token_headers(request),
            "content_length": request.headers.get("content-length"),
            "transfer_encoding": request.headers.get("transfer-encoding"),
            "forwarded": request.headers.get("x-forwarded-for"),
            "sha256": hashlib.sha256(body).hexdigest(), "size": len(body),
        }

    @app.get("/admin")
    async def admin(request: Request) -> Response:
        names = [name for name, _ in token_headers(request)]
        if names in (["x-agentsdock-token"], ["x-zenithdock-token"]) and token_headers(request)[0][1] == REMOTE_TOKEN:
            return JSONResponse({"ok": True})
        return JSONResponse({"detail": "unauthorized", "seen": names}, status_code=401)

    @app.get("/bearer")
    async def bearer(request: Request) -> Response:
        creds = token_headers(request)
        if creds == [("authorization", f"Bearer {REMOTE_TOKEN}")]:
            return JSONResponse({"ok": True})
        return JSONResponse({"detail": "unauthorized", "seen": creds}, status_code=401)

    @app.get("/stream")
    async def stream() -> StreamingResponse:
        async def chunks():
            for index in range(3):
                yield f"chunk-{index};".encode()
                await asyncio.sleep(0.01)
        return StreamingResponse(chunks(), media_type="text/plain")

    @app.api_route("/range", methods=["GET", "HEAD"])
    async def ranged(request: Request) -> Response:
        payload = b"0123456789" * 10
        header = request.headers.get("range")
        if header:
            start, end = (int(part) for part in header.removeprefix("bytes=").split("-"))
            return Response(payload[start:end + 1], status_code=206, headers={"Content-Range": f"bytes {start}-{end}/{len(payload)}", "Accept-Ranges": "bytes"}, media_type="application/octet-stream")
        return Response(payload, media_type="application/octet-stream")

    @app.get("/api/health")
    async def health(request: Request) -> dict:
        return {"server_identity": identity, "token_ok": ("x-agentsdock-token", REMOTE_TOKEN) in token_headers(request)}

    @app.api_route("/api/sessions/{rest:path}", methods=["GET", "POST"])
    async def session_route(request: Request, rest: str) -> dict:
        body = await read_body(request)
        return {"identity": identity, "method": request.method, "path": rest, "size": len(body), "content_length": request.headers.get("content-length")}

    @app.websocket("/api/{rest:path}")
    async def ws_identity(ws: WebSocket, rest: str) -> None:
        await ws.accept()
        await ws.send_text(json.dumps({"identity": identity, "path": rest}))
        await ws.close()

    @app.websocket("/ws")
    async def ws_echo(ws: WebSocket) -> None:
        offered = [part.strip() for part in ws.headers.get("sec-websocket-protocol", "").split(",") if part.strip()]
        await ws.accept(subprotocol=offered[0] if offered else None)
        await ws.send_text(json.dumps({"protocols": offered, "query": ws.url.query, "header_token": ws.headers.get("x-agentsdock-token")}))
        while True:
            message = await ws.receive()
            if message["type"] == "websocket.disconnect":
                return
            if message.get("bytes") is not None:
                await ws.send_bytes(message["bytes"][::-1])
            elif message["text"] == "close":
                await ws.close(code=4001, reason="bye")
                return
            else:
                await ws.send_text("echo:" + message["text"])

    @app.websocket("/slow-ws")
    async def ws_slow(ws: WebSocket) -> None:
        await asyncio.sleep(0.3)
        await ws.accept()
        await ws.receive()

    return app


async def serve(app: FastAPI):
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    sock.listen(16)
    # log_config=None keeps uvicorn's loggers propagating, so a root-logger
    # handler sees ASGI errors.
    server = uvicorn.Server(uvicorn.Config(app, log_level="error", log_config=None, access_log=False, lifespan="off"))
    task = asyncio.create_task(server.serve(sockets=[sock]))
    while not server.started:
        await asyncio.sleep(0.01)
    return server, task, sock.getsockname()[1]


async def stop(server: uvicorn.Server, task: asyncio.Task) -> None:
    server.should_exit = True
    await task


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


async def gone(pid: int) -> bool:
    """Whether the process has exited and been reaped within 2 s."""
    for _ in range(100):
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return True
        await asyncio.sleep(0.02)
    return False


def hub_hooks(**overrides):
    """The hub-side callables Update & redeploy all needs; tests inspect the mocks.

    `hub_restart` plays a hub that launchd runs: asked with kick=False it only says that it can restart."""
    return SimpleNamespace(**{
        "hub_running_chat_count": lambda: 0,
        "hub_restart_blockers": None,
        "hub_update_cli": mock.AsyncMock(side_effect=lambda backend: (f"{backend}-hub-9.9", False)),
        "hub_restart": mock.AsyncMock(return_value=None),
        **overrides,
    })


def kicks(hooks) -> int:
    """How often launchd was asked for the hub's restart; the calls with kick=False only asked whether it can."""
    return sum(1 for call in hooks.hub_restart.await_args_list if call.kwargs.get("kick", True))


async def restart_never_came(manager: rs.RemoteServerManager) -> None:
    """The tests' hub is not restarted by launchd: once a restart was asked for, forget it, as its limit would."""
    if manager._hub_restart is not None:
        await manager._hub_restart
    manager._hub_restart_asked = None


async def until(condition: Callable[[], object], what: str) -> None:
    """Wait until `condition()` holds; a wait that would never end fails the test after 30 s instead."""
    deadline = time.monotonic() + 30
    while not condition():
        assert time.monotonic() < deadline, f"timed out waiting for {what}"
        await asyncio.sleep(0.01)


async def hub_with_fake(tmp_path: Path, ws_authorized=lambda ws: True, hooks=None, upstream=None):
    hooks = hooks or hub_hooks()
    upstream_server, upstream_task, upstream_port = await serve(upstream or fake_upstream())
    manager = rs.RemoteServerManager(tmp_path, source_dir=tmp_path, manage_tunnels=False)
    remote = make_server(local_port=upstream_port)
    manager.servers[remote.id] = remote
    dead = make_server(id="deaddeaddead", name="dead", local_port=free_port())
    manager.servers[dead.id] = dead
    hub = FastAPI()
    rs.register_remote_server_routes(hub, manager=manager, authorize_admin=lambda request: None, websocket_authorized=ws_authorized,
                                     hub_running_chat_count=hooks.hub_running_chat_count,
                                     hub_restart_blockers=hooks.hub_restart_blockers,
                                     hub_update_cli=hooks.hub_update_cli, hub_restart=hooks.hub_restart)
    hub_server, hub_task, hub_port = await serve(hub)

    async def close() -> None:
        await manager.stop()
        await stop(hub_server, hub_task)
        await stop(upstream_server, upstream_task)

    return manager, remote, dead, hub_port, close


class RemoteServerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp_path = Path(self.enterContext(tempfile.TemporaryDirectory()))
        # Deploys and failed oci@/aws@ tunnels call refresh_sky_ssh_entry, which runs the sky CLI; tests get a stub.
        self.refresh_sky_ssh_entry = self.enterContext(mock.patch.object(rs, "refresh_sky_ssh_entry", mock.AsyncMock()))
        # Pools recorded by one test's osmo queries, or a developer shell's pool homes, must not choose another's home.
        self.enterContext(mock.patch.object(rs, "OSMO_POOLS", {}))
        self.enterContext(mock.patch.dict(os.environ))
        os.environ.pop("AGENTSDOCK_OSMO_POOL_HOMES", None)
        # launchd is asked for a hub restart after a delay of 5 s; the tests that are about the delay set their own.
        self.enterContext(mock.patch.object(rs, "HUB_RESTART_DELAY_SECONDS", 0))

    # --- registry -------------------------------------------------------------

    def test_registry_roundtrip_is_private_and_hides_tokens(self) -> None:
        path = self.tmp_path / "state" / "remote-servers.json"
        servers = [make_server(provider_auth_key="d" * 64), make_server(id="123456abcdef", name="lab", local_port=7852)]
        rs.save_registry(path, servers)
        assert stat.S_IMODE(path.stat().st_mode) == 0o600
        assert rs.load_registry(path) == servers
        view = rs.public_view(servers[0], {"state": "connected", "restarts": 0, "last_error": None})
        assert "token" not in view and view["proxy_path"] == "/api/remote/abcdef123456"
        assert "provider_auth_key" not in view and "d" * 64 not in json.dumps(view)
        assert rs.load_registry(self.tmp_path / "missing.json") == []

    def test_create_rejects_dangerous_input(self) -> None:
        for field, value in [
            ("ssh_host", "-oProxyCommand=curl evil"),
            ("ssh_host", "host name"),
            ("install_dir", "/tmp/with space"),
            ("install_dir", "-rf"),
            ("remote_port", 80),
            ("remote_port", 70000),
            ("token", "short"),
            ("token", "has whitespace " + "x" * 40),
        ]:
            with self.subTest(field=field, value=value):
                payload = {"ssh_host": "osmo_9000", "install_dir": "~/.agentsdock-server", "remote_port": 7850, "token": REMOTE_TOKEN}
                payload[field] = value
                with self.assertRaises(ValidationError):
                    rs.RemoteServerCreate(**payload)

    def test_update_changes_an_entry_in_place_and_redeploys_a_moved_one(self) -> None:
        async def main() -> None:
            manager = rs.RemoteServerManager(self.tmp_path, source_dir=self.tmp_path, manage_tunnels=False)
            manager.servers["abcdef123456"] = make_server(provider_auth_key="d" * 64)
            deploys: list[str | None] = []
            live_tunnel = mock.Mock(server=manager.servers["abcdef123456"])
            manager.tunnels["abcdef123456"] = live_tunnel
            with mock.patch.object(manager, "start_deploy", side_effect=lambda request, *, redeploy_id: deploys.append(redeploy_id) or rs.DeployJob(job_id="job")):
                renamed, job = manager.update("abcdef123456", rs.RemoteServerUpdate(name=" lab "))
                assert (renamed.name, job, deploys) == ("lab", None, [])
                assert renamed.provider_auth_key == "d" * 64
                # A rename keeps the live forward instead of restarting it.
                assert manager.tunnels["abcdef123456"] is live_tunnel and live_tunnel.server.name == "lab"

                with mock.patch.dict(os.environ, {"AGENTSDOCK_OCI_HOME": "/mnt/lustre/me"}):
                    moved, job = manager.update("abcdef123456", rs.RemoteServerUpdate(ssh_host="oci@new_cluster"))
                assert job is not None and deploys == ["abcdef123456"]
                assert moved.provider_auth_key is None
                with mock.patch.dict(os.environ, {"AGENTSDOCK_OCI_HOME": "/mnt/lustre/me"}), self.assertRaises(HTTPException) as odd:
                    manager.update("abcdef123456", rs.RemoteServerUpdate(ssh_host="oci@a:b"))
                assert odd.exception.status_code == 422
            # Same id, so client profiles stay; chats belong to their machine, so the new host gets its own
            # install instead of the old host's state, in the configured home its deploy finds on the host.
            saved = rs.load_registry(manager.path)[0]
            assert (saved.id, saved.name, saved.ssh_host) == ("abcdef123456", "lab", "oci@new_cluster")
            assert saved.install_dir == rs.DEFAULT_INSTALL_DIR

            running = asyncio.get_running_loop().create_future()
            manager.jobs["busy"] = rs.DeployJob(job_id="busy", task=asyncio.ensure_future(running))
            with self.assertRaises(HTTPException) as busy:
                manager.update("abcdef123456", rs.RemoteServerUpdate(install_dir="/mnt/lustre/other"))
            assert busy.exception.status_code == 409 and manager.servers["abcdef123456"].install_dir == saved.install_dir
            running.cancel()
            with self.assertRaises(HTTPException) as unknown:
                manager.update("000000000000", rs.RemoteServerUpdate(name="x"))
            assert unknown.exception.status_code == 404

        asyncio.run(main())

    def test_update_route_rejects_unsafe_fields(self) -> None:
        manager = rs.RemoteServerManager(self.tmp_path, source_dir=self.tmp_path, manage_tunnels=False)
        manager.servers["abcdef123456"] = make_server()
        hub = FastAPI()
        rs.register_remote_server_routes(hub, manager=manager, authorize_admin=lambda request: None, websocket_authorized=lambda ws: True, **vars(hub_hooks()))
        client = TestClient(hub)
        assert client.patch(f"{rs.ADMIN_PATH}/abcdef123456", json={"ssh_host": "-oProxyCommand=x"}).status_code == 422
        response = client.patch(f"{rs.ADMIN_PATH}/abcdef123456", json={"name": "lab"})
        assert response.status_code == 200 and response.json()["server"]["name"] == "lab" and response.json()["job_id"] is None
        assert "token" not in response.json()["server"]

    def test_hiding_a_remote_changes_only_what_clients_list(self) -> None:
        manager = rs.RemoteServerManager(self.tmp_path, source_dir=self.tmp_path, manage_tunnels=False)
        server = manager.servers["abcdef123456"] = make_server()
        manager.servers["123456abcdef"] = make_server(id="123456abcdef", name="lab", local_port=7852)
        live_tunnel = mock.Mock(server=server, status={"state": "connected", "restarts": 0, "last_error": None})
        manager.tunnels["abcdef123456"] = live_tunnel
        hub = FastAPI()
        rs.register_remote_server_routes(hub, manager=manager, authorize_admin=lambda request: None, websocket_authorized=lambda ws: True, **vars(hub_hooks()))
        client = TestClient(hub)
        with mock.patch.object(manager, "start_deploy") as deploy:
            response = client.patch(f"{rs.ADMIN_PATH}/abcdef123456", json={"hidden": True})
        assert response.status_code == 200 and response.json()["server"]["hidden"] is True and response.json()["job_id"] is None
        # The same entry object: the mail relay keeps its end, and the tunnel keeps running.
        assert manager.servers["abcdef123456"] is server and server.hidden and live_tunnel.server is server
        deploy.assert_not_called()
        assert [entry.hidden for entry in rs.load_registry(manager.path)] == [True, False]
        assert [entry["hidden"] for entry in client.get(rs.ADMIN_PATH).json()["servers"]] == [True, False]
        assert rs.capability(manager)["hidden"] == ["abcdef123456"]
        assert client.patch(f"{rs.ADMIN_PATH}/abcdef123456", json={"hidden": False}).json()["server"]["hidden"] is False
        assert rs.capability(manager)["hidden"] == [] and manager.servers["abcdef123456"] is server
        # A registry written before the field loads every server as shown.
        legacy = make_server().model_dump()
        del legacy["hidden"]
        manager.path.write_text(json.dumps({"version": 1, "servers": [legacy]}))
        assert rs.load_registry(manager.path)[0].hidden is False

    def test_a_rename_changes_the_names_clients_reconcile_on(self) -> None:
        manager = rs.RemoteServerManager(self.tmp_path, source_dir=self.tmp_path, manage_tunnels=False)
        manager.servers["abcdef123456"] = make_server()
        manager.servers["123456abcdef"] = make_server(id="123456abcdef", name="lab", local_port=7852)
        hub = FastAPI()
        rs.register_remote_server_routes(hub, manager=manager, authorize_admin=lambda request: None, websocket_authorized=lambda ws: True, **vars(hub_hooks()))
        client = TestClient(hub)
        assert rs.capability(manager)["names"] == ["osmo", "lab"]
        # The hub saves the name trimmed; clients show what it saved. Another remote's name is allowed, as on deploy.
        response = client.patch(f"{rs.ADMIN_PATH}/abcdef123456", json={"name": "  lab  "})
        assert response.status_code == 200 and response.json()["server"]["name"] == "lab"
        assert rs.capability(manager)["names"] == ["lab", "lab"] and rs.capability(manager)["ids"] == ["abcdef123456", "123456abcdef"]
        assert client.patch(f"{rs.ADMIN_PATH}/abcdef123456", json={"name": "   "}).status_code == 422
        assert rs.capability(manager)["names"] == ["lab", "lab"]
        # A name cut at 120 characters does not end in the space before the cut.
        long_name = client.patch(f"{rs.ADMIN_PATH}/abcdef123456", json={"name": "a" * 119 + " bcd"}).json()["server"]["name"]
        assert long_name == "a" * 119

    def test_order_route_reorders_the_registry_around_what_the_client_has_synced(self) -> None:
        manager = rs.RemoteServerManager(self.tmp_path, source_dir=self.tmp_path, manage_tunnels=False)
        manager.servers["abcdef123456"] = make_server()
        manager.servers["123456abcdef"] = make_server(id="123456abcdef", name="lab", local_port=7852)
        manager.servers["fedcba654321"] = make_server(id="fedcba654321", name="new", local_port=7853)
        manager.servers["aaaaaa111111"] = make_server(id="aaaaaa111111", name="newer", local_port=7854)
        hub = FastAPI()
        rs.register_remote_server_routes(hub, manager=manager, authorize_admin=lambda request: None, websocket_authorized=lambda ws: True, **vars(hub_hooks()))
        client = TestClient(hub)
        # The client still holds a removed server's id and has not synced the two newest ones.
        assert client.put(f"{rs.ADMIN_PATH}/order", json={"ids": ["123456abcdef", "000000000000", "abcdef123456"]}).status_code == 204
        expected = ["123456abcdef", "abcdef123456", "fedcba654321", "aaaaaa111111"]
        assert [server["id"] for server in manager.list()] == expected
        assert [server.id for server in rs.load_registry(manager.path)] == expected
        assert rs.capability(manager)["ids"] == expected

    def test_loading_leaves_out_an_entry_the_removed_attach_registered(self) -> None:
        path = self.tmp_path / "remote-servers.json"
        own, attached = make_server(), make_server(id="attachedatta", name="mac-a", ssh_host="mac-a")
        path.write_text(json.dumps({"servers": [own.model_dump(), {**attached.model_dump(), "attached": True}]}))
        with self.assertLogs("agents-server", level="WARNING") as logs:
            assert rs.load_registry(path) == [own]
        assert "dropping remote mac-a (mac-a)" in logs.output[0]

    def test_deploy_request_defaults_and_port_zero(self) -> None:
        request = rs.RemoteDeployRequest(ssh_host="user@host")
        assert request.install_dir == "~/.agentsdock-server" and request.port == 0
        with self.assertRaises(ValidationError):
            rs.RemoteDeployRequest(ssh_host="host", port=22)

    # --- ssh argv and supervisor decisions ------------------------------------

    def test_tunnel_and_revive_args(self) -> None:
        assert rs.tunnel_args("osmo_9000", 7851, 7850) == [
            "-N", "-o", "BatchMode=yes", "-o", "ExitOnForwardFailure=yes", "-o", "ConnectTimeout=10",
            "-o", "ServerAliveInterval=10", "-o", "ServerAliveCountMax=3", "-o", "StrictHostKeyChecking=accept-new",
            "-o", "ControlMaster=no", "-o", "ControlPath=none",
            "-L", "127.0.0.1:7851:127.0.0.1:7850", "osmo_9000",
        ]
        # JSON tunnels ask ssh to compress; the argv is otherwise unchanged.
        compressed = rs.tunnel_args("osmo_9000", 7851, 7850, compress=True)
        assert compressed[-4:] == ["-C", "-L", "127.0.0.1:7851:127.0.0.1:7850", "osmo_9000"]
        assert [arg for arg in compressed if arg != "-C"] == rs.tunnel_args("osmo_9000", 7851, 7850)
        assert rs.revive_args("osmo_9000", "~/.agentsdock-server")[-3:] == ["bash", "-lc", "'exec bash ~/.agentsdock-server/start.sh'"]
        assert rs.remote_shell_args("h")[-4:] == ["h", "bash", "-s", "--"]
        with self.assertRaises(ValueError):
            rs.tunnel_args("-oProxyCommand=x", 7851, 7850)

    def test_the_provider_login_relay_ssh_has_the_tunnels_keepalive(self) -> None:
        # Seen live 2026-11-26: the relay's connection died without a close reaching the hub. ssh waited on
        # it, and provider login on that remote stayed unavailable until that ssh was ended by hand.
        async def main() -> list:
            started = asyncio.Event()
            argv: list = []

            async def refuse(*args, **kwargs):
                argv.extend(args)
                started.set()
                raise OSError("this test starts no ssh")

            with mock.patch.object(rs.asyncio, "create_subprocess_exec", refuse):
                serving = asyncio.create_task(rs.Tunnel(make_server(), None)._serve_provider_auth(rs.SSHRoute([], "lab", {})))
                try:
                    await asyncio.wait_for(started.wait(), 5)
                finally:
                    serving.cancel()
                    await asyncio.gather(serving, return_exceptions=True)
            return argv

        assert {"ServerAliveInterval=10", "ServerAliveCountMax=3"} <= set(asyncio.run(main()))

    def test_provider_auth_gemini_grant_includes_rotates_and_disables_direct_key(self) -> None:
        config_dir = self.tmp_path / "hub-config"
        config_dir.mkdir(mode=0o700)
        key_file = config_dir / "gemini-inference-key"
        key_file.write_text("nvapi-key-v1\n", encoding="utf-8")
        key_file.chmod(0o600)

        async def main() -> list[dict]:
            observed: list[dict] = []

            class FakeProc:
                def __init__(self, stdout: bytes = b""):
                    self.pid = 424242
                    self.returncode = 0
                    self._stdout = stdout

                async def communicate(self):
                    return (self._stdout, b"")

                def kill(self):
                    pass

                async def wait(self):
                    return 0

            async def fake_exec(*args, **kwargs):
                if "-O" in args and "forward" in args:
                    return FakeProc(b"54321\n")
                return FakeProc()

            async def fake_forward(_proc, _key, issue):
                observed.append(await issue("gemini", "", False))
                key_file.write_text("nvapi-key-v2\n", encoding="utf-8")
                observed.append(await issue("gemini", "", False))
                with mock.patch.dict(os.environ, {"AGENTSDOCK_HUB_GEMINI_DIRECT_AUTH": "0"}):
                    observed.append(await issue("gemini", "", False))
                key_file.unlink()
                observed.append(await issue("gemini", "", False))
                raise asyncio.CancelledError()

            with mock.patch.dict(os.environ, {"AGENTS_SERVER_CONFIG_DIR": str(config_dir)}), \
                    mock.patch.object(rs.gemini_gateway, "hub_key", ""), \
                    mock.patch.object(rs.asyncio, "create_subprocess_exec", fake_exec), \
                    mock.patch.object(rs, "tell_group_killer", lambda *_a, **_kw: None), \
                    mock.patch.object(rs, "kill_process_group", lambda *_a, **_kw: None), \
                    mock.patch.object(rs.hub_provider_auth, "forward_requests", fake_forward):
                with self.assertRaises(asyncio.CancelledError):
                    await rs.Tunnel(make_server(), None)._serve_provider_auth(rs.SSHRoute([], "lab", {}))
            return observed

        grants = asyncio.run(main())
        assert len(grants) == 4
        assert all(g["port"] == 54321 and g["supportsAntigravity"] is True and g["accessToken"] for g in grants)
        assert grants[0]["directKey"] == "nvapi-key-v1"
        assert grants[1]["directKey"] == "nvapi-key-v2"
        assert "directKey" not in grants[2]
        assert "directKey" not in grants[3]

    def test_plain_ssh_forward_persists_and_preserves_its_mapping(self) -> None:
        profile = rs.SSHForward(
            id="123456abcdef", name="herorun dashboard", ssh_host="herorun-288g-recovery-e0b3",
            local_port=8266, remote_port=8265, bind_mode="ipv4",
            channel_timeout="direct-tcpip=2m", ca_bundle_path="/tmp/sky-ca.pem",
            created_at="2026-09-28T00:00:00Z",
        )
        path = self.tmp_path / "state" / "ssh-forwards.json"
        rs.save_forward_registry(path, [profile])
        assert stat.S_IMODE(path.stat().st_mode) == 0o600
        assert rs.load_forward_registry(path) == [profile]
        args = rs.tunnel_args(profile.ssh_host, profile.local_port, profile.remote_port,
                              bind_mode=profile.bind_mode, channel_timeout=profile.channel_timeout)
        assert args[-5:] == ["-o", "ChannelTimeout=direct-tcpip=2m", "-L",
                             "127.0.0.1:8266:127.0.0.1:8265", profile.ssh_host]
        assert rs.tunnel_args("jing-debug-1e47", 9000, 22, bind_mode="dual")[-3:] == [
            "-L", "9000:127.0.0.1:22", "jing-debug-1e47",
        ]
        with self.assertRaises(ValidationError):
            rs.SSHForward(id="abcdef123456", created_at="2026-09-28T00:00:00Z",
                          name="bad", ssh_host="-oProxyCommand=x", local_port=9000, remote_port=22)
        with self.assertRaises(ValidationError):
            rs.SSHForward(id="abcdef123456", created_at="2026-09-28T00:00:00Z",
                          name="bad", ssh_host="jing-debug-1e47", local_port=9000, remote_port=0)

    def test_restart_preserves_a_port_while_an_old_connection_is_in_time_wait(self) -> None:
        # Have the forward close first, as when its worker exits with a live HTTP connection.
        with socket.socket() as listener:
            listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            listener.bind(("127.0.0.1", 0))
            listener.listen()
            address = listener.getsockname()
            assert not rs.local_port_free(address[1])
            with socket.create_connection(address, timeout=2) as client:
                connection, _ = listener.accept()
                connection.close()
                assert client.recv(1) == b""
        assert rs.local_port_free(address[1])

    def test_restart_moves_a_busy_port_clear_of_every_registered_port(self) -> None:
        # Seen live: the first server's port was still held by the old hub's ssh, and the
        # replacement was the port the second server, loaded later, was registered with.
        script = self.tmp_path / "ssh"
        script.write_text("#!/bin/sh\nexec sleep 30\n")
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        first_free = rs.find_free_local_port(set())
        with socket.socket() as busy:
            busy.bind(("127.0.0.1", 0))
            held = busy.getsockname()[1]
            manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path)
            rs.save_registry(manager.path, [
                make_server(id="aaaaaaaaaaaa", local_port=held),
                make_server(id="bbbbbbbbbbbb", local_port=first_free),
            ])

            async def main() -> None:
                await manager.start()
                await manager.stop()

            asyncio.run(main())
        ports = {server.id: server.local_port for server in rs.load_registry(manager.path)}
        assert ports["bbbbbbbbbbbb"] == first_free
        assert ports["aaaaaaaaaaaa"] not in (held, first_free)

    def test_plain_ssh_forward_loads_after_manager_restart(self) -> None:
        async def main() -> None:
            manager = rs.RemoteServerManager(self.tmp_path, source_dir=self.tmp_path, manage_tunnels=False)
            original = rs.SSHForward(
                id="abcdef123456", created_at="2026-09-28T00:00:00Z", name="debug ssh",
                ssh_host="jing-debug-1e47", local_port=9000, remote_port=22, bind_mode="dual",
            )
            rs.save_forward_registry(manager.forward_path, [original])
            await manager.start()
            assert manager.list_forwards()[0]["ssh_host"] == "jing-debug-1e47"
            await manager.stop()

            rs.save_forward_registry(manager.forward_path, [original.model_copy(update={"ssh_host": "jing-debug-3edd"})])
            restarted = rs.RemoteServerManager(self.tmp_path, source_dir=self.tmp_path, manage_tunnels=False)
            await restarted.start()
            assert restarted.list_forwards()[0]["ssh_host"] == "jing-debug-3edd"
            await restarted.stop()

        asyncio.run(main())

    def test_plain_ssh_forward_retries_after_process_exit(self) -> None:
        script = self.tmp_path / "ssh"
        calls = self.tmp_path / "forward-calls.jsonl"
        script.write_text(f'''#!{sys.executable}
import json, os, socket, sys, time
args = sys.argv[1:]
if "-G" in args:
    print("proxycommand ssh -tt -W '[%h]:%p' root@127.0.0.1")
    sys.exit(0)
with open({str(calls)!r}, "a") as out:
    out.write(json.dumps({{"args": args, "ca": os.environ.get("SSL_CERT_FILE"),
                          "requests_ca": os.environ.get("REQUESTS_CA_BUNDLE")}}) + "\\n")
count = len(open({str(calls)!r}).readlines())
if count == 1:
    print("channel 1: open failed: connect failed: Connection refused", file=sys.stderr)
    sys.exit(255)
binding = args[args.index("-L") + 1].split(":")
with socket.socket() as listener:
    listener.bind((binding[0], int(binding[1])))
    listener.listen(1)
{textwrap.indent(SSH_LISTENER, '    ')}
    time.sleep(30)
''')
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        self.enterContext(mock.patch.object(rs, "MIN_BACKOFF", 0.05))
        local_port = free_port()
        manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path)
        forward = rs.SSHForward(
            id="123456abcdef", name="debug", ssh_host="jing-debug-1e47", local_port=local_port,
            remote_port=20034, bind_mode="ipv4", ca_bundle_path=str(self.tmp_path / "sky-ca.pem"),
            created_at="2026-09-28T00:00:00Z",
        )
        rs.save_forward_registry(manager.forward_path, [forward])

        async def main() -> None:
            await manager.start()
            try:
                for _ in range(100):
                    status = manager.list_forwards()[0]["tunnel"]
                    if status["state"] == "connected" and status["restarts"] == 1:
                        break
                    await asyncio.sleep(0.05)
                else:
                    self.fail(f"forward did not reconnect: {status}")
                with socket.create_connection(("127.0.0.1", local_port), timeout=1):
                    pass
            finally:
                await manager.stop()

        asyncio.run(main())
        records = [json.loads(line) for line in calls.read_text().splitlines()]
        assert len(records) == 2
        assert all(record["ca"] == str(self.tmp_path / "sky-ca.pem")
                   and record["requests_ca"] == record["ca"] for record in records)
        assert all("ConnectTimeout=30" in record["args"] for record in records)
        assert all(
            any(
                arg.startswith(
                    f"ProxyCommand=ssh -S none -o ControlMaster=no -o ControlPath=none -o ConnectTimeout={rs.SLOW_PROXY_CONNECT_TIMEOUT} "
                )
                for arg in record["args"]
            )
            for record in records
        )

    def test_stalled_ssh_never_claims_the_port_and_retries_after_its_deadline(self) -> None:
        # ssh prints "listening" before bind(2), including when another process wins the port.
        script = self.tmp_path / "ssh"
        calls = self.tmp_path / "starts"
        script.write_text(f"""#!{sys.executable}
import socket, sys, time
from pathlib import Path
host, port = sys.argv[sys.argv.index("-L") + 1].split(":")[:2]
attempt = Path({str(calls)!r})
first = not attempt.exists()
attempt.touch()
print(f"debug1: Local forwarding listening on {{host}} port {{port}}.", file=sys.stderr, flush=True)
if first:
    time.sleep(30)
listener = socket.socket()
listener.bind((host, int(port)))
listener.listen()
print("debug1: channel 0: new [port listener]", file=sys.stderr, flush=True)
time.sleep(30)
""")
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        self.enterContext(mock.patch.object(rs, "MIN_BACKOFF", 0.05))
        server = make_server(ssh_host="lab", local_port=free_port())
        manager = rs.RemoteServerManager(self.tmp_path, source_dir=self.tmp_path, manage_tunnels=False)
        ready = []
        tunnel = manager.tunnels[server.id] = rs.Tunnel(server, None, on_connected=lambda: ready.append(tunnel._proc.pid))

        async def main() -> None:
            try:
                # Only the deliberately stalled attempt gets the short deadline.
                with mock.patch.object(rs, "TUNNEL_START_TIMEOUT", 0.6):
                    tunnel.start()
                    await until(calls.exists, "first handshake")
                    first = tunnel._proc.pid
                    assert manager.tunnel_down_on(server.local_port) is tunnel
                    await until(lambda: tunnel.status["restarts"], "startup timeout")
                await until(lambda: bool(ready), "successful retry")
                assert ready == [tunnel._proc.pid] and first != ready[0]
                assert tunnel.status["restarts"] == 1
                assert manager.tunnel_down_on(server.local_port) is None
                with socket.create_connection(("127.0.0.1", server.local_port), timeout=1):
                    pass
            finally:
                await manager.stop()

        asyncio.run(main())

    def test_a_slow_sky_login_probe_cannot_delay_the_next_connection_attempt(self) -> None:
        async def main() -> None:
            retried = asyncio.Event()
            probes = []

            async def route(_host):
                if probes:
                    retried.set()
                raise OSError("Sky entry unavailable")

            async def diagnose(host):
                probes.append(host)
                await asyncio.sleep(30)

            tunnel = rs.Tunnel(make_server(ssh_host="oci@cluster", local_port=free_port()), None)
            with mock.patch.object(rs, "ssh_route", route), mock.patch.object(rs, "sky_login_reason", diagnose):
                tunnel._backoff = 0.05
                tunnel.start()
                try:
                    await asyncio.wait_for(retried.wait(), 1)
                    assert tunnel.status["state"] == "reconnecting"
                finally:
                    await tunnel.stop()

        asyncio.run(main())

    def test_a_closed_sky_forward_reconnects_before_diagnosing_a_stale_cluster_entry(self) -> None:
        script = self.tmp_path / "ssh"
        calls = self.tmp_path / "calls"
        script.write_text(f"""#!{sys.executable}
import socket, sys, time
from pathlib import Path
host, port = sys.argv[sys.argv.index("-L") + 1].split(":")[:2]
listener = socket.socket()
listener.bind((host, int(port)))
listener.listen()
print(f"debug1: Local forwarding listening on {{host}} port {{port}}.", file=sys.stderr)
print("debug1: channel 0: new port-listener [port listener]", file=sys.stderr, flush=True)
if not Path({str(calls)!r}).exists():
    Path({str(calls)!r}).touch()
    time.sleep(0.15)
    print("Connection closed by UNKNOWN port 65535", file=sys.stderr)
    sys.exit(255)
time.sleep(30)
""")
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        self.enterContext(mock.patch.object(rs, "ssh_route", mock.AsyncMock(return_value=rs.SSHRoute([], "cluster", {}))))
        login = self.enterContext(mock.patch.object(rs, "sky_login_reason", mock.AsyncMock(return_value=None)))
        server = make_server(ssh_host="oci@cluster", local_port=free_port())
        tunnel = rs.Tunnel(server, None)

        async def main() -> None:
            started = time.monotonic()
            tunnel.start()
            try:
                await asyncio.wait_for(until(lambda: tunnel.status["state"] == "connected"
                                            and tunnel.status["restarts"] == 1, "reconnected"), 6)
                elapsed = time.monotonic() - started
                assert elapsed < 1.8, f"first reconnect took {elapsed:.2f}s"
                login.assert_not_awaited()
                self.refresh_sky_ssh_entry.assert_not_awaited()
            finally:
                await tunnel.stop()

        asyncio.run(main())

    def test_a_tunnel_restarts_when_its_ssh_exits_while_a_proxycommand_child_holds_stderr(self) -> None:
        # Seen live 2026-10-13 after a Sky proxy blip: ssh exited, the websocket proxy its ProxyCommand had
        # started lived on with ssh's stderr, and the tunnel never restarted while it still said "connected".
        script = self.tmp_path / "ssh"
        children = self.tmp_path / "children"
        script.write_text(f'''#!{sys.executable}
import subprocess, sys, time
{SSH_LISTENER}
# Plays the ProxyCommand's child: it inherits stderr and outlives ssh.
child = subprocess.Popen(["sleep", "30"])
with open({str(children)!r}, "a") as out:
    out.write(f"{{child.pid}}\\n")
if len(open({str(children)!r}).readlines()) == 1:
    time.sleep(0.3)
    print("Connection closed by UNKNOWN port 65535", file=sys.stderr, flush=True)
    sys.exit(255)
time.sleep(30)
''')
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        # Long enough to observe the state between the exit and the next ssh.
        self.enterContext(mock.patch.object(rs, "MIN_BACKOFF", 0.5))
        server = make_server(ssh_host="lab", local_port=free_port())
        manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path, manage_tunnels=False)
        tunnel = manager.tunnels[server.id] = rs.Tunnel(server, None)

        async def main() -> tuple[list[dict], bool]:
            tunnel.start()
            seen: list[dict] = []
            refused_while_the_child_may_exit = False
            try:
                # Up to 1 s to see the exit, 5 s for the child to end by itself before it is killed, then the backoff.
                for _ in range(750):
                    if not seen or seen[-1] != tunnel.status:
                        seen.append(dict(tunnel.status))
                    if tunnel.status["state"] == "connected" and manager.tunnel_down_on(server.local_port) is tunnel:
                        refused_while_the_child_may_exit = True
                    if tunnel.status["state"] == "connected" and tunnel.status["restarts"] == 1:
                        break
                    await asyncio.sleep(0.02)
                else:
                    self.fail(f"the tunnel did not restart: {seen}")
                assert await gone(int(children.read_text().split()[0])), "the first ssh's child outlived it"
            finally:
                await manager.stop()
            return seen, refused_while_the_child_may_exit

        seen, refused_while_the_child_may_exit = asyncio.run(main())
        assert {"state": "reconnecting", "restarts": 1, "last_error": "Connection closed by UNKNOWN port 65535"} in seen
        # ssh had exited, so its port was refused before the status changed.
        assert refused_while_the_child_may_exit

    def test_hub_shutdown_ends_the_proxycommand_children_of_every_tunnel(self) -> None:
        script = self.tmp_path / "ssh"
        children = self.tmp_path / "children"
        script.write_text(f'''#!{sys.executable}
import subprocess, time
child = subprocess.Popen(["sleep", "30"])
with open({str(children)!r}, "a") as out:
    out.write(f"{{child.pid}}\\n")
time.sleep(30)
''')
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path)
        rs.save_registry(manager.path, [make_server(ssh_host="lab", local_port=free_port())])

        async def main() -> None:
            await manager.start()
            try:
                # The main, bulk, stream and surface tunnels.
                for _ in range(200):
                    if children.exists() and len(children.read_text().split()) == 4:
                        break
                    await asyncio.sleep(0.05)
                else:
                    self.fail("tunnels did not start")
            finally:
                await manager.stop()
            survivors = [pid for pid in map(int, children.read_text().split()) if not await gone(pid)]
            assert survivors == [], survivors

        asyncio.run(main())

    def test_a_killed_hub_leaves_no_tunnel_ssh_or_proxycommand_child_behind(self) -> None:
        # A SIGKILLed hub runs no shutdown, and launchd ends only the hub's own process group, which the
        # tunnels' ssh processes are not in.
        script = self.tmp_path / "ssh"
        pids = self.tmp_path / "pids"
        script.write_text(f'''#!{sys.executable}
import os, subprocess, time
child = subprocess.Popen(["sleep", "30"])
with open({str(pids)!r}, "a") as out:
    out.write(f"{{os.getpid()}} {{child.pid}}\\n")
time.sleep(30)
''')
        script.chmod(0o700)
        rs.save_registry(self.tmp_path / "state" / "remote-servers.json", [make_server(ssh_host="lab", local_port=free_port())])
        hub = self.tmp_path / "hub.py"
        hub.write_text(f'''
import asyncio, sys
from pathlib import Path
from unittest import mock
sys.path.insert(0, {str(Path(__file__).resolve().parents[1])!r})
import remote_servers as rs

async def main():
    with mock.patch.object(rs, "ssh_binary", return_value={str(script)!r}):
        await rs.RemoteServerManager(Path({str(self.tmp_path / "state")!r}), source_dir=Path({str(self.tmp_path)!r})).start()
        await asyncio.sleep(60)

asyncio.run(main())
''')
        hub_process = subprocess.Popen([sys.executable, str(hub)])
        try:
            # The main, bulk, stream and surface tunnels.
            for _ in range(500):
                if pids.exists() and len(pids.read_text().splitlines()) == 4:
                    break
                time.sleep(0.02)
            else:
                self.fail("tunnels did not start")
        finally:
            hub_process.kill()
            hub_process.wait()

        async def survivors() -> list[int]:
            return [pid for pid in map(int, pids.read_text().split()) if not await gone(pid)]

        assert asyncio.run(survivors()) == []

    def test_early_ssh_close_reports_the_resolver_error_even_with_unwritten_stdin(self) -> None:
        script = self.tmp_path / "ssh"
        script.write_text("#!/bin/sh\necho 'ssh: Could not resolve hostname missing.example' >&2\nexit 255\n")
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))

        async def main():
            manager = rs.RemoteServerManager(self.tmp_path, source_dir=self.tmp_path, manage_tunnels=False)
            try:
                with self.assertRaisesRegex(rs.SSHConnectionLost, "Could not resolve hostname"):
                    await manager._run_ssh(rs.DeployJob(job_id="earlyclose"), await rs.ssh_route("missing.example"),
                                           ["missing.example"], stdin=b"x" * 1048576, idle_timeout=5)
            finally:
                await manager.stop()

        asyncio.run(main())

    def test_one_shot_ssh_commands_end_when_ssh_exits_while_a_proxycommand_child_holds_their_output(self) -> None:
        # They read ssh's output until end of file; seen live 2026-10-13 on a hub running older code, the git
        # rewrite waited out its 120 s timeout behind a Sky websocket proxy that outlived ssh.
        script = self.tmp_path / "ssh"
        children = self.tmp_path / "children"
        script.write_text(f'''#!{sys.executable}
import subprocess, sys
# Plays the ProxyCommand's child: it inherits ssh's output and outlives ssh.
child = subprocess.Popen(["sleep", "30"])
with open({str(children)!r}, "a") as out:
    out.write(f"{{child.pid}}\\n")
sys.stdin.buffer.read()
print("done")
''')
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        server = make_server(ssh_host="lab", local_port=free_port())
        manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path, manage_tunnels=False)
        tunnel = rs.Tunnel(server, None)
        # One -R site forward, so the git rewrite has a command to run.
        tunnel._site_args = ["-R", "12052:git.example:12051"]

        async def main() -> None:
            route = await rs.ssh_route(server.ssh_host)
            started = time.monotonic()
            try:
                # The child sleeps 30 s. ssh's exit is seen within 1 s and the group killed 5 s later, so all
                # four end in about 6 s; the old code waited for the child.
                lines, *_ = await asyncio.wait_for(asyncio.gather(
                    manager._run_ssh(rs.DeployJob(job_id="deploystep01"), route, [route.destination, "true"], stdin=b"", idle_timeout=60),
                    manager._upload_from(rs.DeployJob(job_id="upload000001"), route, "/tmp/install", b"source", 0),
                    rs.start_remote_server(server),
                    tunnel._point_git_at_forwards(route),
                ), 15)
            finally:
                await manager.stop()
            assert time.monotonic() - started >= 5, "the children got no time to exit by themselves"
            assert lines == ["done"]
            pids = list(map(int, children.read_text().split()))
            assert len(pids) == 4
            assert [pid for pid in pids if not await gone(pid)] == []

        asyncio.run(main())

    def test_a_tunnel_stays_off_a_local_port_another_process_holds_and_takes_it_once_free(self) -> None:
        # Seen live 2026-10-13: a test harness listened on a remote's tunnel port while that tunnel was down.
        # Each ssh connected in full and then could not bind, and the hub proxy sent the remote's token to
        # the harness, whose 401 made the remote look like it refused the hub.
        script = self.tmp_path / "ssh"
        calls = self.tmp_path / "tunnel-calls.jsonl"
        script.write_text(f'''#!{sys.executable}
import json, socket, sys, time
args = sys.argv[1:]
with open({str(calls)!r}, "a") as out:
    out.write(json.dumps(args) + "\\n")
host, port = args[args.index("-L") + 1].split(":")[:2]
listener = socket.socket()
listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
try:
    listener.bind((host, int(port)))
except OSError:
    # Reached only if the tunnel starts ssh on a taken port, as the previous code did; these are the
    # lines ssh then prints, after the connect.
    print(f"bind [{{host}}]:{{port}}: Address already in use", file=sys.stderr)
    print(f"channel_setup_fwd_listener_tcpip: cannot listen to port: {{port}}", file=sys.stderr)
    print("Could not request local forwarding.", file=sys.stderr)
    sys.exit(255)
listener.listen()
{SSH_LISTENER}
time.sleep(30)
''')
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        self.enterContext(mock.patch.object(rs, "MIN_BACKOFF", 0.2))
        received = 0

        async def answer_401(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
            nonlocal received
            received += 1
            body = b'{"detail":"unauthorized"}'
            writer.write(b"HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\nconnection: close\r\n"
                         + b"content-length: %d\r\n\r\n" % len(body) + body)
            await writer.drain()
            writer.close()

        async def main() -> None:
            manager, _remote, dead, hub_port, close = await hub_with_fake(self.tmp_path)
            other_process = await asyncio.start_server(answer_401, "127.0.0.1", dead.local_port)
            tunnel = manager.tunnels[dead.id] = rs.Tunnel(dead, None)
            tunnel.start()
            try:
                for _ in range(500):
                    if tunnel.status["state"] == "reconnecting":
                        break
                    await asyncio.sleep(0.02)
                else:
                    self.fail(f"the tunnel never reported the taken port: {tunnel.status}")
                assert f"local port {dead.local_port}: Address already in use" in tunnel.status["last_error"], tunnel.status
                async with httpx.AsyncClient() as client:
                    response = await client.get(f"http://127.0.0.1:{hub_port}/api/remote/{dead.id}/api/health",
                                                headers={"X-AgentsDock-Token": HUB_TOKEN})
                assert response.status_code == 502 and response.json()["detail"]["code"] == "remote_unreachable", response.text
                assert response.json()["detail"]["tunnel"]["last_error"] == tunnel.status["last_error"]
                with self.assertRaises(websockets.exceptions.InvalidStatus):
                    async with websocket_connect(f"ws://127.0.0.1:{hub_port}/api/remote/{dead.id}/ws/echo"):
                        pass
                assert await manager.probe_health(dead) is None
                # No ssh started, and no request with the remote's token reached the other process.
                assert received == 0 and not calls.exists()

                other_process.close()
                await other_process.wait_closed()
                for _ in range(500):
                    if tunnel.status["state"] == "connected" and calls.exists():
                        break
                    await asyncio.sleep(0.02)
                else:
                    self.fail(f"the tunnel did not take the freed port: {tunnel.status}")
                assert len(calls.read_text().splitlines()) == 1
            finally:
                other_process.close()
                await close()

        asyncio.run(main())

    def test_backoff_and_revive_detection(self) -> None:
        values = []
        current = rs.MIN_BACKOFF
        for _ in range(6):
            values.append(current)
            current = rs.next_backoff(current)
        assert values == [2, 4, 8, 10, 10, 10]
        assert rs.needs_revive("channel 3: open failed: connect failed: Connection refused\n")
        assert not rs.needs_revive("Warning: Permanently added 'osmo' (ED25519) to the list of known hosts.")

    def test_parse_probe_result_and_setup_log(self) -> None:
        probe = rs.parse_probe(["noise", 'AGENTSDOCK_TUNNEL_PROBE={"home": "/h", "free_port": 7850, "tmux": true}'])
        assert probe["free_port"] == 7850
        with self.assertRaises(RuntimeError):
            rs.parse_probe(["nothing"])
        result = rs.parse_setup_result([
            "[AgentsDock setup] Starting AgentsServer on port 7850",
            'AGENTSDOCK_SETUP_RESULT={"access_token": "t", "remote_port": 7850, "install_dir": "/h/.agentsdock-server"}',
        ])
        assert result["install_dir"] == "/h/.agentsdock-server"
        assert rs.setup_log_message("[AgentsDock setup] Installing uv") == "Installing uv"
        assert rs.setup_log_message("plain") is None

    def test_source_tarball_excludes_only_the_agreed_paths(self) -> None:
        source = self.tmp_path / "server"
        for relative in ["agent_server.py", ".venv/lib/x.py", "tests/test_x.py", "pkg/__pycache__/x.pyc", "pkg/keep.py", "canvas_runtime/node_modules/lib/tests/keep.js", ".DS_Store"]:
            target = source / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text("x")
        with tarfile.open(fileobj=io.BytesIO(rs.build_source_tarball(source)), mode="r:gz") as tar:
            names = sorted(tar.getnames())
        assert names == ["agent_server.py", "canvas_runtime", "canvas_runtime/node_modules", "canvas_runtime/node_modules/lib", "canvas_runtime/node_modules/lib/tests", "canvas_runtime/node_modules/lib/tests/keep.js", "pkg", "pkg/keep.py"]

    # --- deploy jobs against a scripted host ----------------------------------

    def fake_host(self, existing_port: int | None, bootstrap_failure: list[str] | None = None, installs: dict[str, int] | None = None,
                  unmounted: list[str] | None = None, shared: str | None = None, busy: bool = False) -> Path:
        """Point ssh at a script playing the host; returns the argv log it appends to."""
        state = self.tmp_path / "host"
        state.mkdir(exist_ok=True)  # a test may script the host again with another failure shape
        (state / "host.json").write_text(json.dumps({"token": REMOTE_TOKEN, "existing_port": existing_port, "bootstrap_failure": bootstrap_failure,
                                                     "installs": installs, "unmounted": unmounted or [], "shared": shared, "busy": busy}))
        script = self.tmp_path / "ssh"
        script.write_text(FAKE_SSH.format(python=sys.executable, state=str(state)))
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        # manage_tunnels=False opens no tunnel, so the health poll is answered here.
        self.enterContext(mock.patch.object(rs.RemoteServerManager, "_wait_health", mock.AsyncMock(return_value={"version": "1.2.3"})))
        # So is the deploy's CLI step: another process may listen on the port the entry names.
        self.update_cli = self.enterContext(mock.patch.object(rs.RemoteServerManager, "update_cli", mock.AsyncMock(return_value=("2.0", False))))
        return state / "calls.jsonl"

    def run_job(self, request: rs.RemoteDeployRequest) -> tuple[rs.RemoteServerManager, rs.DeployJob]:
        manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path, manage_tunnels=False)

        async def main() -> rs.DeployJob:
            job = manager.start_deploy(request)
            assert job.task is not None
            await job.task
            await manager.stop()
            return job

        return manager, asyncio.run(main())

    def test_rust_deploy_requires_the_target_binary_and_a_matching_installer_receipt(self) -> None:
        self.fake_host(existing_port=7851)
        self.enterContext(mock.patch.dict(os.environ, {"AGENTSDOCK_REMOTE_RUST_RELEASE_DIR": str(self.tmp_path)}))
        upload = self.enterContext(mock.patch.object(rs.RemoteServerManager, "_upload", mock.AsyncMock()))
        request = rs.RemoteDeployRequest(ssh_host="dev@build-host")
        _, missing = self.run_job(request)
        self.assertIn("no Rust remote package", missing.error or "")
        upload.assert_not_awaited()
        blob = b"\x7fELFremote-test"
        (self.tmp_path / "agentsdock-server-rs-linux-x86_64").write_bytes(blob)
        _, wrong_version = self.run_job(request)
        self.assertIn("did not report a Rust 2.x server", wrong_version.error or "")
        self.assertEqual(rs.gzip.decompress(upload.await_args.args[-1]), blob)

    def test_rust_bootstrap_syncs_hub_auth_env_and_exact_64_byte_proof(self) -> None:
        import remote_rust_bootstrap as rrb

        install = self.tmp_path / "rust-install"
        install.mkdir()
        env_path = install / "env"
        claude_tok = "sk-ant-oat01-" + "x" * 40
        changed = rrb.sync_env_file(env_path, install, 7851, REMOTE_TOKEN, claude_tok)
        self.assertTrue(changed)
        text = env_path.read_text()
        self.assertIn(f"export AGENTSDOCK_AGENT_TOKEN={REMOTE_TOKEN}\n", text)
        self.assertIn("export AGENTSDOCK_AGENT_PORT=7851\n", text)
        self.assertIn(f"export AGENTS_SERVER_CONFIG_DIR={install}\n", text)
        self.assertIn("export AGENTSDOCK_HUB_PROVIDER_AUTH=1\n", text)
        self.assertIn(f"export CLAUDE_CODE_OAUTH_TOKEN={claude_tok}\n", text)
        # Idempotent on repeat calls with same values.
        self.assertFalse(rrb.sync_env_file(env_path, install, 7851, REMOTE_TOKEN, claude_tok))
        # Preserves explicit AGENTSDOCK_HUB_PROVIDER_AUTH=0 on promoted standalone hubs.
        env_path.write_text(text.replace("AGENTSDOCK_HUB_PROVIDER_AUTH=1", "AGENTSDOCK_HUB_PROVIDER_AUTH=0"))
        rrb.sync_env_file(env_path, install, 7851, REMOTE_TOKEN, claude_tok)
        self.assertIn("export AGENTSDOCK_HUB_PROVIDER_AUTH=0\n", env_path.read_text())
        self.assertNotIn("AGENTSDOCK_HUB_PROVIDER_AUTH=1", env_path.read_text())
        # Verify exact 64-byte proof write contract (no trailing newline).
        src = (rs.SERVER_DIR / "remote_rust_bootstrap.py").read_text()
        self.assertIn('replace(directory / ".hub-provider-proof", proof.encode())', src)

    def test_rust_bootstrap_json_values_equal_and_safe_temp_dir(self) -> None:
        import remote_rust_bootstrap as rrb

        # 1-ULP IEEE-754 float64 round-trip drift between Python json and Rust serde_json (observed on oci_posttrain_512g).
        self.assertTrue(rrb.json_values_equal(
            {"job": {"next_run_at": 1796595901.2668657, "steps": [1.0, 0.30000000000000004]}},
            {"job": {"next_run_at": 1796595901.2668655, "steps": [1, 0.3]}},
        ))
        # Genuine differences must still fail: millisecond float drift, bool vs int, large 64-bit ints, keys, strings.
        self.assertFalse(rrb.json_values_equal(1796595901.266, 1796595901.267))
        self.assertFalse(rrb.json_values_equal(True, 1))
        self.assertFalse(rrb.json_values_equal(False, 0))
        self.assertFalse(rrb.json_values_equal(1234567890123456789, 1234567890123456790))
        self.assertFalse(rrb.json_values_equal({"a": 1}, {"a": 1, "b": 2}))
        self.assertFalse(rrb.json_values_equal("1.0", 1.0))

        # safe_temp_dir creates and removes a 0700 directory and does not raise on Lustre-like rmtree OSErrors.
        with rrb.safe_temp_dir(".canary-", self.tmp_path) as tmp:
            created = Path(tmp)
            self.assertTrue(created.is_dir())
        self.assertFalse(created.exists())
        with mock.patch.object(rrb.shutil, "rmtree") as rmtree:
            with rrb.safe_temp_dir(".canary-", self.tmp_path) as tmp:
                created2 = Path(tmp)
            rmtree.assert_called_once_with(str(created2), ignore_errors=True)
            shutil.rmtree(created2, ignore_errors=True)

    def test_rust_bootstrap_stage_suppresses_and_restores_jobs_and_queues(self) -> None:
        import remote_rust_bootstrap as rrb

        legacy = self.tmp_path / "legacy"
        (legacy / "queues").mkdir(parents=True)
        (legacy / "queues" / "sess_a.json").write_text('[{"id":"q1"}]')
        (legacy / "jobs_state.json").write_text('{"jobs":[{"id":"j1"}]}')
        state = self.tmp_path / "rust-state"
        observed: dict[str, object] = {}

        class FakeProc:
            def __init__(self, _argv, cwd, env, stdout, stderr):
                observed["canary_env"] = env.get("AGENTSDOCK_CANARY_MODE")
                observed["jobs_during"] = json.loads((state / "jobs_state.json").read_text())
                observed["queues_during"] = (state / "queues").exists()
                stdout.write(b"ready | http=127.0.0.1:45678 |\n")
                stdout.flush()

            def poll(self):
                return None

            def terminate(self):
                pass

            def wait(self, timeout=None):
                return 0

        def fake_request(_port, _token, resource="health"):
            if resource == "health":
                return {"ok": True, "auth_required": True, "server_version": "2.0.0-beta.1", "server_identity": "abc"}
            return {"sessions": [{"id": "sess_a"}]}

        with (
            mock.patch.object(rrb.subprocess, "Popen", FakeProc),
            mock.patch.object(rrb, "request", fake_request),
        ):
            health, ids = rrb.stage("/bin/false", legacy, state, "tok", False)

        self.assertEqual(health["server_version"], "2.0.0-beta.1")
        self.assertEqual(ids, {"sess_a"})
        self.assertEqual(observed["canary_env"], "1")
        self.assertEqual(observed["jobs_during"], {"jobs": []})
        self.assertFalse(observed["queues_during"])
        self.assertEqual(json.loads((state / "jobs_state.json").read_text()), {"jobs": [{"id": "j1"}]})
        self.assertEqual((state / "queues" / "sess_a.json").read_text(), '[{"id":"q1"}]')

    def test_rust_bootstrap_skips_blob_dirs_in_upgrade_canary_and_restores_rollback_files(self) -> None:
        import remote_rust_bootstrap as rrb

        live = self.tmp_path / "rust-state"
        (live / "files" / "sess_a").mkdir(parents=True)
        (live / "files" / "sess_a" / "big.bin").write_bytes(b"attachment-bytes")
        (live / "code_diffs").mkdir()
        (live / "code_diffs" / "d1.diff").write_text("diff")
        (live / "sessions" / "sess_a").mkdir(parents=True)
        (live / "sessions" / "sess_a" / "events.jsonl").write_text("{}\n")
        (live / "cross_chat.sqlite3").write_bytes(b"legacy-sidecar")
        (live / "host_health.jsonl").write_text("{}\n")
        (live / "folder_order.json").write_text('{"order":["a"]}')

        staged = self.tmp_path / "canary-state"

        class FakeProc:
            def __init__(self, _argv, cwd, env, stdout, stderr):
                stdout.write(b"ready | http=127.0.0.1:45679 |\n")
                stdout.flush()

            def poll(self):
                return None

            def terminate(self):
                pass

            def wait(self, timeout=None):
                return 0

        def fake_request(_port, _token, resource="health"):
            if resource == "health":
                return {"ok": True, "auth_required": True, "server_version": "2.0.0-beta.1", "server_identity": "abc"}
            return {"sessions": []}

        with (
            mock.patch.object(rrb.subprocess, "Popen", FakeProc),
            mock.patch.object(rrb, "request", fake_request),
        ):
            rrb.stage("/bin/false", live, staged, "tok", migrate=False)

        # Upgrade canary copies live Rust metadata without copying multi-GB blob/legacy trees.
        self.assertTrue((staged / "folder_order.json").is_file())
        self.assertFalse((staged / "files").exists())
        self.assertFalse((staged / "code_diffs").exists())
        self.assertFalse((staged / "sessions").exists())
        self.assertFalse((staged / "cross_chat.sqlite3").exists())
        self.assertFalse((staged / "host_health.jsonl").exists())

        # Offline rollback snapshot copies only top-level mutable files (no NFS directory walks)
        # and restore_rust_state puts them back cleanly while leaving immutable subdirs intact.
        backup = self.tmp_path / "rollback-state"
        rrb.backup_rust_state(live, backup)
        self.assertFalse((backup / "files").exists())
        self.assertFalse((backup / "code_diffs").exists())
        self.assertFalse((backup / "host_health.jsonl").exists())
        self.assertTrue((backup / "folder_order.json").is_file())

        (live / "folder_order.json").write_text('{"order":["corrupted"]}')
        (live / "agentsdock_v2.sqlite3-wal").write_bytes(b"stale-wal")
        rrb.restore_rust_state(backup, live)
        self.assertEqual((live / "folder_order.json").read_text(), '{"order":["a"]}')
        self.assertFalse((live / "agentsdock_v2.sqlite3-wal").exists())
        self.assertEqual((live / "files" / "sess_a" / "big.bin").read_bytes(), b"attachment-bytes")

    def test_a_password_installs_the_hubs_key_once_before_the_probe(self) -> None:
        calls = self.fake_host(existing_port=None)
        self.enterContext(mock.patch.object(rs, "hub_public_key", mock.AsyncMock(return_value="ssh-ed25519 AAAAtest hub")))
        request = rs.RemoteDeployRequest(ssh_host="dev@build-host", password="hunter2")
        assert "hunter2" not in repr(request)
        manager, job = self.run_job(request)
        assert job.done and job.error is None, job.log
        sessions = [json.loads(line) for line in calls.read_text().splitlines()]
        # The key install comes first, authenticates with the password from the askpass helper, and no other session sees it.
        install = sessions[0]
        assert install["tail"] is None and "BatchMode=yes" not in install["argv"] and install["askpass_require"] == "force"
        assert {"BatchMode=no", "PubkeyAuthentication=no", "PasswordAuthentication=yes", "NumberOfPasswordPrompts=1"} <= set(install["argv"])
        assert install["command"] == "'umask 077 && mkdir -p ~/.ssh && cat >> ~/.ssh/authorized_keys'"
        assert install["stdin_head"] == "\nssh-ed25519 AAAAtest hub\n" and install["password"] == "hunter2"
        assert "hunter2" not in json.dumps(install["argv"]) and "hunter2" not in install["stdin_head"]
        assert all(session["password"] is None for session in sessions[1:]) and sessions[1]["tail"] == ["~/.agentsdock-server"]
        messages = [entry["message"] for entry in job.log]
        assert any(message.startswith("Installing this hub's SSH key on dev@build-host") for message in messages)
        assert "hunter2" not in json.dumps(job.view(None))

    def test_a_refused_password_fails_the_key_install_with_the_hosts_reason(self) -> None:
        self.fake_host(existing_port=None)
        self.enterContext(mock.patch.object(rs, "hub_public_key", mock.AsyncMock(return_value="ssh-ed25519 AAAAtest hub")))
        _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="dev@build-host", password="wrong"))
        assert job.error == "dev@build-host did not accept the password."
        _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="dev@build-host", password="keys-only"))
        assert job.error == "dev@build-host does not accept passwords; install a key there by hand."

    def test_a_failed_bootstrap_step_logs_its_output_and_names_its_error(self) -> None:
        # Seen live: uv built pydantic-core from source on a host without a compiler, and the
        # job kept only uv's trailing hint line, so nothing said which package failed or why.
        # uv 0.13 opens its block with "error: Failed to build …", uv 0.11 with an indented "×".
        for headline in ("error: Failed to build `pydantic-core==2.46.4`", "  × Failed to build `pydantic-core==2.46.4`"):
            output = [
                "[AgentsDock setup] Unpacking AgentsServer source",
                "[AgentsDock setup] Preparing the Python runtime (uv sync)",
                headline,
                "  ├─▶ The build backend returned an error",
                "",
                "         error: linker `cc` not found",
                "hint: Build failures usually indicate a problem with the package or the build environment",
            ]
            self.fake_host(existing_port=None, bootstrap_failure=output)
            _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="dev@build-host"))
            assert job.error == headline.strip(), job.log
            # The step heading (streamed by on_line), the step's non-blank output in order, then the error the deploy appends.
            messages = [entry["message"] for entry in job.log]
            assert messages[-6:] == ["Preparing the Python runtime (uv sync)", *[line for line in output[2:] if line], job.error]
        # The setup's line each minute is no step: one printed after the error output hides neither the output nor the error.
        self.fake_host(existing_port=None, bootstrap_failure=[*output, "[AgentsDock setup] Setup is still running (3 min)"])
        _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="dev@build-host"))
        assert job.error == headline.strip(), job.log
        assert [entry["message"] for entry in job.log][-5:-1] == [line for line in output[2:] if line]
        # start.sh timeout with a non-empty prior server.log: the error is start.sh's headline, not the trailing log line.
        timeout_output = [
            "[AgentsDock setup] Starting AgentsServer on port 8765",
            "error: AgentsServer did not become healthy within 180s.",
            "Server log tail:",
            "2026-11-28 22:10:28,614 [INFO] uvicorn.error: Finished server process [54865]",
        ]
        self.fake_host(existing_port=None, bootstrap_failure=timeout_output)
        _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="dev@build-host"))
        assert job.error == "error: AgentsServer did not become healthy within 180s.", job.log
        assert "2026-11-28 22:10:28,614 [INFO] uvicorn.error: Finished server process [54865]" in [
            entry["message"] for entry in job.log
        ]

    def test_a_deploy_ends_by_updating_the_clis_and_a_failed_one_leaves_it_deployed(self) -> None:
        self.fake_host(existing_port=None)
        # A server with the Gemini backend: a deploy updates its Antigravity CLI too.
        health = {"version": "1.2.3", "capabilities": {"gemini_backend": {"available": True, "version": 1}}}
        self.enterContext(mock.patch.object(rs.RemoteServerManager, "_wait_health", mock.AsyncMock(return_value=health)))

        async def update_cli(server: rs.RemoteServer, backend: str, timeout: float) -> tuple[str, bool]:
            if backend == "codex":
                raise RuntimeError("The codex installer exited with 22: curl: (22) The requested URL returned error: 403")
            # This host had no Cursor CLI, so its update installed it.
            return f"{backend}-2.0", backend == "cursor"

        self.update_cli.side_effect = update_cli
        with self.assertLogs(rs.logger, "WARNING") as logged:
            _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="dev@build-host"))
        assert job.done and job.error is None and job.server is not None, job.log
        # Each CLI once, on the server the deploy registered, with the deploy's bound.
        assert [call.args for call in self.update_cli.await_args_list] == [
            (job.server, backend, rs.DEPLOY_CLI_UPDATE_TIMEOUT) for backend in ("claude", "codex", "cursor", "gemini")]
        # After the health check. The line that ends a deploy and the job's view repeat the failure: a client keeps the latest line.
        failed = "Codex: The codex installer exited with 22: curl: (22) The requested URL returned error: 403"
        assert job.view(None)["cli_failures"] == [failed]
        # The job and a row note do not outlast a hub restart or a closed server list; the hub's log does.
        assert logged.output == [f"WARNING:agents-server:remote deployment {job.job_id} left CLI failures on {job.server.id} (dev@build-host): {failed}"]
        assert [(entry["phase"], entry["message"]) for entry in job.log[-10:]] == [
            ("health", "Waiting for the server behind the tunnel…"),
            ("cli", "Updating Claude Code…"), ("cli", "Claude Code claude-2.0"),
            ("cli", "Updating Codex…"), ("cli", failed),
            ("cli", "Updating Cursor…"), ("cli", "Installed Cursor cursor-2.0"),
            ("cli", "Updating Antigravity CLI…"), ("cli", "Antigravity CLI gemini-2.0"),
            ("complete", f"AgentsServer 1.2.3 is reachable through the hub. {failed}"),
        ]
        # A deploy that fails before its server is up asks for no CLI. fake_host stubs update_cli anew: the count starts at 0.
        self.fake_host(existing_port=None, bootstrap_failure=["setup failed"])
        _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="dev@build-host"))
        assert job.error == "setup failed" and self.update_cli.await_count == 0, job.log

    def test_cli_retry_uses_the_final_curl_error_when_download_hosts_disagree(self) -> None:
        self.fake_host(existing_port=None)
        denied = "curl: (22) The requested URL returned error: 401"
        transient = "curl: (22) The requested URL returned error: 503"
        self.update_cli.side_effect = [
            RuntimeError(denied), RuntimeError(f"{denied}\n{transient}"), ("2.0", False), ("2.0", False),
        ]
        _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="dev@build-host"))
        self.assertIsNone(job.error, job.log)
        self.assertEqual([call.args[1] for call in self.update_cli.await_args_list], ["claude", "codex", "codex", "cursor"])
        self.assertEqual(job.cli_failures, [f"Claude Code: {denied}"])

    def test_a_cancel_during_the_cli_step_leaves_the_deploy_deployed(self) -> None:
        self.fake_host(existing_port=None)
        manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path, manage_tunnels=False)

        async def main() -> rs.DeployJob:
            updating = asyncio.Event()

            async def update_cli(server: rs.RemoteServer, backend: str, timeout: float) -> tuple[str, bool]:
                updating.set()
                await asyncio.Event().wait()  # until the job is cancelled

            self.update_cli.side_effect = update_cli
            job = manager.start_deploy(rs.RemoteDeployRequest(ssh_host="dev@build-host"))
            assert job.task is not None
            await asyncio.wait_for(updating.wait(), 30)
            assert manager.cancel_job(job.job_id)
            await job.task
            await manager.stop()
            return job

        job = asyncio.run(main())
        # The server is registered and answers: only the CLI update was cancelled, and no later CLI was asked for.
        assert job.done and job.error is None and job.server is not None and job.server.id in manager.servers, job.log
        assert job.cli_failures == ["CLI update cancelled at Claude Code."]
        assert (job.log[-1]["phase"], job.log[-1]["message"]) == ("complete", "AgentsServer 1.2.3 is reachable through the hub. CLI update cancelled at Claude Code.")
        assert [call.args[1] for call in self.update_cli.await_args_list] == ["claude"]

    def test_the_cli_step_stops_where_the_next_cli_would_fail_the_same_way(self) -> None:
        # Not a failure per CLI: the tunnel is down, the remote still runs the CLI the hub stopped waiting for, or it runs another update.
        for failure in (httpx.ConnectError("ssh tunnel build-host is down: Connection refused"),
                        httpx.ReadTimeout("no answer within 3 minutes; the update still runs on the server"),
                        RuntimeError(rs.CLI_UPDATE_RUNNING)):
            with self.subTest(failure=failure):
                self.fake_host(existing_port=None)
                self.update_cli.side_effect = [("2.0", False), failure]
                _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="dev@build-host"))
                assert job.error is None and job.cli_failures == [f"CLI update stopped at Codex: {failure}"], job.log
                assert job.log[-1]["message"] == f"AgentsServer 1.2.3 is reachable through the hub. CLI update stopped at Codex: {failure}"
                assert [call.args[1] for call in self.update_cli.await_args_list] == ["claude", "codex"]

    def test_a_cli_update_the_remote_does_not_answer_in_time_says_so(self) -> None:
        async def main() -> str:
            release = asyncio.Event()
            remote = FastAPI()

            @remote.post("/api/admin/runtimes/{backend}/update")
            async def update(backend: str) -> None:
                await release.wait()

            server, task, port = await serve(remote)
            manager = rs.RemoteServerManager(self.tmp_path, source_dir=self.tmp_path, manage_tunnels=False)
            try:
                with self.assertRaises(httpx.ReadTimeout) as raised:
                    await manager.update_cli(make_server(local_port=port), "claude", 0.3)
                return str(raised.exception)
            finally:
                release.set()
                await manager.stop()
                await stop(server, task)

        # httpx's own ReadTimeout has no text.
        assert asyncio.run(main()) == "no answer within 0.005 minutes; the update still runs on the server"

    def test_a_cluster_target_rejects_a_password(self) -> None:
        self.fake_host(existing_port=None)
        with mock.patch.object(rs, "ssh_route", mock.AsyncMock(return_value=rs.SSHRoute([], "root@wf", {}))):
            _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="osmo@wf", password="hunter2"))
        assert job.error == "oci@, aws@ and osmo@ targets are reached through the cluster CLI; leave the password empty."

    def test_hub_public_key_uses_the_resolved_identity_or_generates_one(self) -> None:
        self.fake_host(existing_port=None)
        home = self.tmp_path / "home"
        home.mkdir()
        with mock.patch.dict(os.environ, {"HOME": str(home)}):
            # No public key yet: an ed25519 key is generated, preferred over the id_rsa and the %-token entries.
            generated = asyncio.run(rs.hub_public_key(rs.SSHRoute([], "build-host", dict(os.environ))))
            assert generated.startswith("ssh-ed25519 ") and generated.endswith(" agentsdock-hub")
            assert (home / ".ssh" / "id_ed25519.pub").read_text().strip() == generated
            # The first resolved identity with a public key is reused, never regenerated.
            (home / ".ssh" / "id_rsa.pub").write_text("ssh-rsa AAAAexisting me\n")
            assert asyncio.run(rs.hub_public_key(rs.SSHRoute([], "build-host", dict(os.environ)))) == "ssh-rsa AAAAexisting me"
            # A private key whose .pub is missing is read back, not overwritten.
            (home / ".ssh" / "id_rsa.pub").unlink()
            (home / ".ssh" / "id_ed25519.pub").unlink()
            derived = asyncio.run(rs.hub_public_key(rs.SSHRoute([], "build-host", dict(os.environ))))
            assert derived.split()[:2] == generated.split()[:2]
            assert (home / ".ssh" / "id_ed25519").exists() and not (home / ".ssh" / "id_ed25519.pub").exists()

    def test_the_probe_reads_either_env_format_and_takes_the_fallback_only_without_an_install(self) -> None:
        def probe(*dirs: Path) -> dict:
            proc = subprocess.run(["bash", "-s", "--", *map(str, dirs)], input=rs.PROBE_SCRIPT.read_bytes(), capture_output=True, timeout=30)
            assert proc.returncode == 0, proc.stderr.decode()
            return rs.parse_probe(proc.stdout.decode().splitlines())

        deployed, config = self.tmp_path / "deployed", self.tmp_path / "config"
        deployed.mkdir()
        config.mkdir()
        # install.sh writes plain NAME=value lines.
        (config / "env").write_text(f"AGENTSDOCK_AGENT_PORT=7999\nAGENTSDOCK_AGENT_TOKEN={REMOTE_TOKEN}\n")
        found = probe(deployed, config)
        assert (found["install_dir"], found["existing_port"]) == (str(config), 7999)
        # A hub-deployed env (export, possibly quoted) wins over the fallback.
        (deployed / "env").write_text(f'export AGENTSDOCK_AGENT_PORT="7998"\nexport AGENTSDOCK_AGENT_TOKEN={HUB_TOKEN}\n')
        found = probe(deployed, config)
        assert (found["install_dir"], found["existing_port"]) == (str(deployed), 7998)
        # The bootstrap reports the token the hub keeps; the probe has no use for it.
        assert "existing_token" not in found
        missing = probe(self.tmp_path / "missing")
        assert missing["existing_port"] is None

    def test_the_probe_takes_the_first_candidate_holding_an_install_else_the_first_whose_home_is_writable(self) -> None:
        def probe(*dirs: Path) -> dict:
            proc = subprocess.run(["bash", "-s", "--", *map(str, dirs)], input=rs.PROBE_SCRIPT.read_bytes(), capture_output=True, timeout=30)
            assert proc.returncode == 0, proc.stderr.decode()
            return rs.parse_probe(proc.stdout.decode().splitlines())

        # A GCP cluster has no OCI Lustre: the target's directory in the next configured home the host has.
        lustre, nfs = self.tmp_path / "lustre", self.tmp_path / "nfs"
        candidates = (lustre / ".agentsdock-server-c", nfs / ".agentsdock-server-c")
        nfs.mkdir()
        found = probe(*candidates)
        assert (found["install_dir"], found["candidate"], found["existing_port"]) == (str(candidates[1]), 1, None)
        # With the first home there as well, the first.
        lustre.mkdir()
        assert probe(*candidates)["candidate"] == 0
        # 2026-11-25: a GCP cluster's image held the first home as a root-owned directory of links into the NFS
        # home. The ssh user cannot create an install there, so the next home.
        lustre.chmod(0o500)
        assert probe(*candidates)["candidate"] == 1
        lustre.chmod(0o700)
        # An install in a later home still wins, so a deploy keeps its chats.
        candidates[1].mkdir()
        (candidates[1] / "env").write_text("export AGENTSDOCK_AGENT_PORT=7999\n")
        found = probe(*candidates)
        assert (found["install_dir"], found["candidate"], found["existing_port"]) == (str(candidates[1]), 1, 7999)
        # When no candidate's home exists, the first: the upload's mkdir then names the missing directory.
        missing = self.tmp_path / "missing"
        assert probe(missing / "a" / "x", missing / "b" / "x")["install_dir"] == str(missing / "a" / "x")

    def test_the_probe_searches_the_hosts_shared_storage_when_no_candidates_home_exists(self) -> None:
        # 2026-11-13: a GCP cluster had no configured home, and its NFS held the user's directory as <mount>/home/<name>.
        nfs, lustre, local = (self.tmp_path / name for name in ("nfs", "lustre", "local"))
        mounts = self.tmp_path / "mounts"
        mounts.write_text(f"overlay / overlay rw 0 0\n/dev/sda1 {local} ext4 rw 0 0\n10.0.0.1:/data {nfs} nfs rw 0 0\nmgs@tcp:/fs {lustre} lustre rw 0 0\n")
        script = rs.PROBE_SCRIPT.read_bytes().replace(b"/proc/mounts", str(mounts).encode())

        def probe(*dirs: Path | str) -> tuple[str, int]:
            proc = subprocess.run(["bash", "-s", "--", *map(str, dirs)], input=script, capture_output=True, timeout=30)
            assert proc.returncode == 0, proc.stderr.decode()
            found = rs.parse_probe(proc.stdout.decode().splitlines())
            return found["install_dir"], found["candidate"]

        configured, search = self.tmp_path / "missing" / "u" / ".agentsdock-server-c", "u/.agentsdock-server-c"
        # A local disk is not shared storage; with nothing found, the first candidate as without a search.
        (local / "u").mkdir(parents=True)
        assert probe(configured, search) == (str(configured), 0)
        (nfs / "home" / "u").mkdir(parents=True)
        (lustre / "u").mkdir(parents=True)
        assert probe(configured, search) == (str(nfs / "home" / "u" / ".agentsdock-server-c"), 1)
        # A directory the ssh user cannot write is passed over.
        (nfs / "home" / "u").chmod(0o500)
        assert probe(configured, search) == (str(lustre / "u" / ".agentsdock-server-c"), 1)
        (nfs / "home" / "u").chmod(0o700)
        # The one holding a Claude or Codex login is the user's home there: that host had <mount>/home/<name>,
        # empty, before <mount>/shared/<name>, which held the logins.
        (lustre / "u" / ".codex").mkdir()
        assert probe(configured, search) == (str(lustre / "u" / ".agentsdock-server-c"), 1)
        # An install wins over both, so a deploy keeps its chats.
        (nfs / "home" / "u" / ".agentsdock-server-c").mkdir()
        (nfs / "home" / "u" / ".agentsdock-server-c" / "env").write_text("export AGENTSDOCK_AGENT_PORT=7999\n")
        assert probe(configured, search) == (str(nfs / "home" / "u" / ".agentsdock-server-c"), 1)
        # A candidate whose home the ssh user cannot write does not end the search.
        configured.parent.mkdir(parents=True)
        configured.parent.chmod(0o500)
        assert probe(configured, search) == (str(nfs / "home" / "u" / ".agentsdock-server-c"), 1)
        configured.parent.chmod(0o700)
        # A candidate whose home is writable is taken without a search.
        assert probe(configured, search) == (str(configured), 0)
        # So is one holding an install, also when the ssh user cannot write its home.
        configured.mkdir()
        (configured / "env").write_text("export AGENTSDOCK_AGENT_PORT=7998\n")
        configured.parent.chmod(0o500)
        assert probe(configured, search) == (str(configured), 0)
        configured.parent.chmod(0o700)

    def test_a_cluster_without_any_configured_home_installs_in_the_directory_its_shared_storage_holds(self) -> None:
        # 2026-11-13: the next cluster on that GCP site failed at the same mkdir, because its home was not yet
        # in the hub's environment.
        self.enterContext(mock.patch.object(rs, "isolated_proxy_args", mock.AsyncMock(return_value=["-o", "ProxyCommand=x"])))
        self.enterContext(mock.patch.dict(os.environ, {"AGENTSDOCK_OCI_HOME": "/mnt/oci/u"}))
        configured, found = "/mnt/oci/u/.agentsdock-server-gcp", "/mnt/nfs/home/u/.agentsdock-server-gcp"

        def last_deploy(calls: Path) -> tuple[list[str], list[str]]:
            probe, _upload, bootstrap = [json.loads(line)["tail"] for line in calls.read_text().splitlines()[-3:]]
            return probe, bootstrap

        calls = self.fake_host(existing_port=None, installs={}, unmounted=["/mnt/oci/u"], shared="/mnt/nfs/home/u")
        manager, job = self.run_job(rs.RemoteDeployRequest(ssh_host="oci@gcp"))
        assert job.done and job.error is None, job.log
        probe, bootstrap = last_deploy(calls)
        # The search asks for the configured home's name.
        assert probe == [configured, "u/.agentsdock-server-gcp"]
        # The found home holds the install and is the server's HOME, as a configured one would have been.
        assert bootstrap[:3] == [found, "7850", "/mnt/nfs/home/u"]
        [server] = rs.load_registry(manager.path)
        assert server.install_dir == found
        assert f"/mnt/oci/u is missing or not writable on oci@gcp; installing in {found}." in [entry["message"] for entry in job.log]

        # A Redeploy keeps the directory the deploy recorded, and a directory the user names is the only one tried.
        async def redeploy() -> rs.DeployJob:
            job = manager.start_deploy(None, redeploy_id=server.id)
            await job.task
            await manager.stop()
            return job

        assert asyncio.run(redeploy()).error is None
        assert last_deploy(calls)[0] == [found]
        self.run_job(rs.RemoteDeployRequest(ssh_host="oci@gcp", install_dir="/data/x/.agentsdock-server"))
        assert last_deploy(calls)[0] == ["/data/x/.agentsdock-server"]

        # A found directory that is another entry's install is refused: a moved entry taking it would list one server twice.
        manager.servers["bbbbbbbbbbbb"] = make_server(id="bbbbbbbbbbbb", name="other", ssh_host="oci@old", install_dir="/mnt/oci/u/.agentsdock-server-old")

        async def move() -> rs.DeployJob:
            _, job = manager.update("bbbbbbbbbbbb", rs.RemoteServerUpdate(ssh_host="oci@gcp"))
            assert job is not None and job.task is not None
            await job.task
            await manager.stop()
            return job

        assert asyncio.run(move()).error == f"{found} on oci@gcp already belongs to the server {server.name}."

        # A found directory's path comes from the host; one the registry could not load again is refused.
        self.fake_host(existing_port=None, installs={}, unmounted=["/mnt/oci/u"], shared="/mnt/my nfs/u")
        _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="oci@gcp"))
        assert job.error == "Invalid remote install directory.", job.log

    def test_a_cluster_without_the_first_configured_home_installs_in_the_next_one_it_has(self) -> None:
        # 2026-11-13: an oci@ target on GCP, which has no OCI Lustre, failed with "mkdir: cannot create directory
        # '/mnt/oci-lustre': Permission denied".
        self.enterContext(mock.patch.object(rs, "isolated_proxy_args", mock.AsyncMock(return_value=["-o", "ProxyCommand=x"])))
        self.enterContext(mock.patch.dict(os.environ, {"AGENTSDOCK_OCI_HOME": "/mnt/oci/u /mnt/nfs/u/"}))
        lustre_dir, nfs_dir = "/mnt/oci/u/.agentsdock-server-gcp", "/mnt/nfs/u/.agentsdock-server-gcp"

        def last_deploy(calls: Path) -> tuple[list[str], list[str]]:
            probe, _upload, bootstrap = [json.loads(line)["tail"] for line in calls.read_text().splitlines()[-3:]]
            return probe, bootstrap

        calls = self.fake_host(existing_port=None, installs={}, unmounted=["/mnt/oci/u"])
        manager, job = self.run_job(rs.RemoteDeployRequest(ssh_host="oci@gcp"))
        assert job.done and job.error is None, job.log
        probe, bootstrap = last_deploy(calls)
        assert probe == [lustre_dir, nfs_dir, "u/.agentsdock-server-gcp"]  # the last is the search for the home's name
        # The second home holds the install and is the server's HOME, as the first would have been.
        assert bootstrap[:3] == [nfs_dir, "7850", "/mnt/nfs/u"]
        assert rs.load_registry(manager.path)[0].install_dir == nfs_dir
        assert f"/mnt/oci/u is missing or not writable on oci@gcp; installing in {nfs_dir}." in [entry["message"] for entry in job.log]

        # A remote pointed at such a cluster gets the same choice: its deploy, not the move, picks the directory.
        manager = rs.RemoteServerManager(self.tmp_path / "moved", source_dir=self.tmp_path, manage_tunnels=False)
        manager.servers["abcdef123456"] = make_server(ssh_host="oci@old", install_dir="/mnt/oci/u/.agentsdock-server-old")

        async def move() -> rs.DeployJob:
            _, job = manager.update("abcdef123456", rs.RemoteServerUpdate(ssh_host="oci@gcp"))
            assert job is not None and job.task is not None
            await job.task
            await manager.stop()
            return job

        assert asyncio.run(move()).error is None
        assert last_deploy(calls)[1][:3] == [nfs_dir, "7850", "/mnt/nfs/u"]

        # Without either home, the first, as before: the upload's mkdir then names the missing directory.
        calls = self.fake_host(existing_port=None, installs={}, unmounted=["/mnt/oci/u", "/mnt/nfs/u"])
        _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="oci@gcp"))
        assert job.error is None, job.log
        assert last_deploy(calls)[1][0] == lustre_dir

    def test_a_deploy_naming_a_registered_install_updates_that_entry_and_keeps_its_id(self) -> None:
        self.fake_host(existing_port=7860)
        manager, _ = self.run_job(rs.RemoteDeployRequest(ssh_host="osmo_9000", install_dir="/mnt/lustre/.agentsdock-server", name="first"))
        [server] = rs.load_registry(manager.path)

        async def main() -> rs.DeployJob:
            await manager.start()
            job = manager.start_deploy(rs.RemoteDeployRequest(ssh_host="osmo_9000", install_dir="/mnt/lustre/.agentsdock-server"))
            await job.task
            await manager.stop()
            return job

        job = asyncio.run(main())
        assert job.error is None, job.log
        # Clients address a remote as /api/remote/<id>; a second entry for the same install
        # would strand every saved profile on the retired id.
        [again] = rs.load_registry(manager.path)
        assert (again.id, again.name) == (server.id, "first")
        assert server.provider_auth_key and again.provider_auth_key and again.provider_auth_key != server.provider_auth_key

    def test_a_rename_during_a_redeploy_survives_its_write_back(self) -> None:
        self.fake_host(existing_port=7860)
        manager, _ = self.run_job(rs.RemoteDeployRequest(ssh_host="osmo_9000", install_dir="/mnt/lustre/.agentsdock-server"))
        [server] = rs.load_registry(manager.path)
        # The redeploy reports a new token, so it writes the entry back.
        host = self.tmp_path / "host" / "host.json"
        host.write_text(json.dumps({"token": "t" * 40, "existing_port": 7860}))
        parse = rs.parse_setup_result

        def rename_then_parse(lines):
            manager.update(server.id, rs.RemoteServerUpdate(name="renamed"))
            return parse(lines)

        async def main() -> rs.DeployJob:
            await manager.start()
            with mock.patch.object(rs, "parse_setup_result", side_effect=rename_then_parse):
                job = manager.start_deploy(None, redeploy_id=server.id)
                await job.task
            await manager.stop()
            return job

        job = asyncio.run(main())
        assert job.error is None, job.log
        [saved] = rs.load_registry(manager.path)
        assert (saved.name, saved.token) == ("renamed", "t" * 40)

    def fake_osmo(self) -> None:
        """Put an ``osmo`` first on PATH that answers ``workflow query``."""
        bin_dir = self.tmp_path / "bin"
        bin_dir.mkdir()
        script = bin_dir / "osmo"
        script.write_text(f"""#!{sys.executable}
import json, sys
workflow = sys.argv[3]
tasks = [dict(name="worker_1", lead=False), dict(name="master", lead=True)]
answers = {{
    "wf-running": dict(status="RUNNING", pool="pool-a-01", groups=[dict(tasks=tasks)]),
    "wf-other": dict(status="RUNNING", pool="pool-b-01", groups=[dict(tasks=tasks)]),
    "wf-done": dict(status="COMPLETED", groups=[dict(tasks=tasks)]),
    "wf-garbled": dict(status="RUNNING", groups=[dict(tasks=[None])]),
}}
if workflow not in answers:
    print("Workflow " + workflow + " not found", file=sys.stderr)
    sys.exit(1)
print(json.dumps(answers[workflow]))
""")
        script.chmod(0o700)
        self.enterContext(mock.patch.dict(os.environ, {"PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}"}))

    def test_cluster_notations_resolve_to_ssh_routes(self) -> None:
        self.fake_osmo()
        plain = asyncio.run(rs.ssh_route("osmo_9000"))
        assert (plain.options, plain.destination) == ([], "osmo_9000")

        route = asyncio.run(rs.ssh_route("osmo@wf-running"))
        osmo = shlex.quote(str(self.tmp_path / "bin" / "osmo"))
        assert route.destination == "root@wf-running"
        assert route.options == [
            "-o", f"ConnectTimeout={rs.SLOW_PROXY_CONNECT_TIMEOUT}",
            "-o", f"ProxyCommand={osmo} workflow exec wf-running master --raw --raw-port 22",
            "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null",
        ]
        for host, message in (("osmo@wf-done", "is COMPLETED"), ("osmo@wf-missing", "not found"),
                              ("osmo@wf-garbled", "unexpected result"), ("osmo@a%b", "Invalid OSMO workflow id"),
                              ("osmo@-x", "Invalid OSMO workflow id")):
            with self.assertRaisesRegex(OSError, message):
                asyncio.run(rs.ssh_route(host))

        ca = self.tmp_path / "sky-ca.pem"
        ca.write_text("ca")
        # `ssh -G` would read the account's own ~/.ssh/config (ssh ignores HOME): no ProxyCommand here.
        with (mock.patch.object(rs, "SKY_CA_BUNDLE", ca),
              mock.patch.object(rs, "write_sky_ssh_entry", mock.AsyncMock()),
              mock.patch.object(rs, "resolved_proxy_command", mock.AsyncMock(return_value="")),
              mock.patch.object(rs, "isolated_proxy_args", mock.AsyncMock(return_value=["-o", "ProxyCommand=x"])) as isolated):
            route = asyncio.run(rs.ssh_route("oci@sky-cluster"))
            isolated.assert_awaited_once_with("sky-cluster")
            assert (route.options, route.destination) == (["-o", f"ConnectTimeout={rs.SLOW_PROXY_CONNECT_TIMEOUT}", "-o", "ProxyCommand=x"], "sky-cluster")
            assert route.env["SSL_CERT_FILE"] == route.env["REQUESTS_CA_BUNDLE"] == str(ca)
            isolated.return_value = []
            with self.assertRaisesRegex(OSError, "no ssh entry"):
                asyncio.run(rs.ssh_route("oci@gone-cluster"))

    def test_deploy_health_wait_outlasts_a_slow_relay(self) -> None:
        # Through an osmo exec relay each request took 3-8 s (0.09 s on the host itself).
        manager = rs.RemoteServerManager(self.tmp_path, source_dir=self.tmp_path, manage_tunnels=False)
        server = rs.RemoteServer(id="abcdefabcdef", name="osmo", ssh_host="osmo@wf-running", install_dir="/mnt/x",
                                 remote_port=7850, local_port=7851, token="t" * 32, created_at="2026-09-30T00:00:00Z")
        answer = httpx.Response(200, json={"version": "1.2.3"})
        get = mock.AsyncMock(side_effect=[httpx.ReadTimeout("slow"), httpx.ConnectError("not yet"), answer])
        self.enterContext(mock.patch.object(manager.http, "get", get))
        self.enterContext(mock.patch.object(rs.asyncio, "sleep", mock.AsyncMock()))

        manager.mark_auth_mismatch(server)
        assert manager.is_auth_mismatched(server)
        assert asyncio.run(manager._wait_health(server)) == {"version": "1.2.3"}
        assert not manager.is_auth_mismatched(server)
        assert all(call.kwargs["timeout"] >= 15 for call in get.await_args_list)

    def test_a_missing_sky_ssh_entry_is_written_by_sky_status_before_giving_up(self) -> None:
        # Sky writes a cluster's ssh entry when `sky status` lists it; a new cluster has none yet.
        bin_dir = self.tmp_path / "sky-bin"
        bin_dir.mkdir()
        calls = self.tmp_path / "sky-calls.jsonl"
        sky = bin_dir / "sky"
        sky.write_text(f"""#!{sys.executable}
import json, os, sys
with open({str(calls)!r}, "a") as out:
    out.write(json.dumps([sys.argv[1:], os.environ.get("SSL_CERT_FILE")]) + "\\n")
""")
        sky.chmod(0o700)
        ca = self.tmp_path / "sky-ca.pem"
        ca.write_text("ca")
        self.enterContext(mock.patch.dict(os.environ, {"PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}"}))
        self.enterContext(mock.patch.object(rs, "SKY_CA_BUNDLE", ca))
        # `ssh -G` would read the account's own ~/.ssh/config (ssh ignores HOME): no ProxyCommand here.
        self.enterContext(mock.patch.object(rs, "resolved_proxy_command", mock.AsyncMock(return_value="")))
        isolated = self.enterContext(mock.patch.object(rs, "isolated_proxy_args", mock.AsyncMock(side_effect=[[], ["-o", "ProxyCommand=x"]])))

        route = asyncio.run(rs.ssh_route("oci@new-cluster"))
        assert (route.options, route.destination) == (["-o", f"ConnectTimeout={rs.SLOW_PROXY_CONNECT_TIMEOUT}", "-o", "ProxyCommand=x"], "new-cluster")
        assert [json.loads(line) for line in calls.read_text().splitlines()] == [[["status", "-u", "--", "new-cluster"], str(ca)]]
        assert isolated.await_count == 2

        isolated.side_effect = [[], []]
        with self.assertRaisesRegex(OSError, "no ssh entry for gone-cluster"):
            asyncio.run(rs.ssh_route("oci@gone-cluster"))

    def test_aws_cluster_route_carries_a_session_the_cluster_relays_once_per_expiry(self) -> None:
        # The fake sky lists aws-cluster and runs an exec script with bash, where python3 answers
        # in boto3's place; the script's own openssl encrypts what it prints.
        bin_dir = self.tmp_path / "sky-bin"
        bin_dir.mkdir()
        calls = self.tmp_path / "sky-calls.jsonl"
        sky = bin_dir / "sky"
        sky.write_text(f"""#!{sys.executable}
import json, os, subprocess, sys
args = sys.argv[1:]
with open({str(calls)!r}, "a") as out:
    out.write(json.dumps([args, os.environ.get("SSL_CERT_FILE"), "AGENTSDOCK_RELAY_KEY" in os.environ]) + "\\n")
if args[0] == "status":
    print("\\x1b[33m⚠ Upgrade your SkyPilot client\\x1b[0m")  # Sky logs warnings to stdout too
    print(json.dumps([dict(name="aws-cluster", workspace="team-ws", status="UP")] if args[-1] == "aws-cluster" else [], indent=2))
else:
    job = subprocess.run(["bash", "-c", args[-1]], stdout=subprocess.PIPE, text=True)
    print("\\n".join("(agentsdock-aws-session, pid=7) " + line for line in job.stdout.splitlines()))
    sys.exit(job.returncode)
""")
        python3 = bin_dir / "python3"
        python3.write_text(f"""#!{sys.executable}
import json, sys
if "get_session_token(DurationSeconds=3600)" in sys.argv[-1]:
    print(json.dumps(dict(AccessKeyId="ASIAFAKE", SecretAccessKey="secret/fake+key", SessionToken="token=fake")))
""")
        # ssh -G as Sky's entry for an AWS cluster resolves.
        ssh = bin_dir / "ssh"
        ssh.write_text(f"""#!{sys.executable}
print("hostname 10.0.0.1\\nproxycommand aws ssm start-session --target i-1 --document-name AWS-StartSSHSession --parameters portNumber=%p")
""")
        for script in (sky, python3, ssh):
            script.chmod(0o700)
        ca = self.tmp_path / "sky-ca.pem"
        ca.write_text("ca")
        # Keys a shell exports would win over the relayed session's profile.
        self.enterContext(mock.patch.dict(os.environ, {"PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}", "AWS_ACCESS_KEY_ID": "AKIAEXPORTED"}))
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(ssh)))
        self.enterContext(mock.patch.object(rs, "SKY_CA_BUNDLE", ca))
        self.enterContext(mock.patch.object(rs, "AWS_SESSION_DIR", self.tmp_path / "aws"))
        self.enterContext(mock.patch.object(rs, "AWS_RELAY_INTERVAL", 0.0))
        self.enterContext(mock.patch.dict(rs.AWS_RELAYS, clear=True))

        route = asyncio.run(rs.ssh_route("aws@aws-cluster"))
        credentials = self.tmp_path / "aws" / "agentsdock-aws-cluster.credentials"
        assert (route.options, route.destination) == (["-o", f"ConnectTimeout={rs.SLOW_PROXY_CONNECT_TIMEOUT}"], "aws-cluster")
        assert (route.env["AWS_SHARED_CREDENTIALS_FILE"], route.env["AWS_PROFILE"], route.env["SSL_CERT_FILE"]) == (str(credentials), "agentsdock", str(ca))
        assert route.env["PATH"] == rs.cli_search_path() and "AWS_ACCESS_KEY_ID" not in route.env
        assert credentials.read_text() == "[agentsdock]\naws_access_key_id=ASIAFAKE\naws_secret_access_key=secret/fake+key\naws_session_token=token=fake\n"
        assert stat.S_IMODE(credentials.stat().st_mode) == 0o600
        # The relay key reaches sky only through its environment, never its argv.
        assert [json.loads(line) for line in calls.read_text().splitlines()] == [
            [["status", "-u", "-o", "json", "--", "aws-cluster"], str(ca), False],
            [["exec", "--config", "active_workspace=team-ws", "--name", "agentsdock-aws-session", "--secret", "AGENTSDOCK_RELAY_KEY",
              "--", "aws-cluster", rs.AWS_RELAY_SCRIPT], str(ca), True],
        ]

        # A fresh session is reused; one near its end is relayed again, once for routes resolved together.
        asyncio.run(rs.ssh_route("aws@aws-cluster"))
        assert len(calls.read_text().splitlines()) == 2
        aged = time.time() - (rs.AWS_SESSION_SECONDS - rs.AWS_SESSION_MARGIN) - 1
        os.utime(credentials, (aged, aged))

        async def reconnect_together() -> None:
            await asyncio.gather(*(rs.ssh_route("aws@aws-cluster") for _ in range(3)))

        asyncio.run(reconnect_together())
        assert len(calls.read_text().splitlines()) == 4
        assert time.time() - credentials.stat().st_mtime < 60  # rewritten by the new relay

        # Only a failure holds the next relay back: a session that is gone is relayed at once.
        credentials.unlink()
        with mock.patch.object(rs, "AWS_RELAY_INTERVAL", 120.0):
            asyncio.run(rs.ssh_route("aws@aws-cluster"))
        assert len(calls.read_text().splitlines()) == 6 and credentials.exists()

        # A relay that failed is not repeated within the interval: the next route raises its error again.
        with mock.patch.object(rs, "AWS_RELAY_INTERVAL", 120.0):
            for _ in range(2):
                with self.assertRaisesRegex(OSError, "does not list gone-cluster"):
                    asyncio.run(rs.ssh_route("aws@gone-cluster"))
        assert [json.loads(line)[0][-1] for line in calls.read_text().splitlines()].count("gone-cluster") == 1

    def test_a_cancelled_waiter_leaves_the_shared_aws_relay_to_the_others(self) -> None:
        self.enterContext(mock.patch.object(rs, "AWS_SESSION_DIR", self.tmp_path))
        self.enterContext(mock.patch.dict(rs.AWS_RELAYS, clear=True))
        relays = []

        async def relay(cluster: str, path: Path, env: dict[str, str]) -> None:
            relays.append(cluster)
            await asyncio.sleep(0.1)
            path.write_text("[agentsdock]\n")

        self.enterContext(mock.patch.object(rs, "relay_aws_session", relay))

        async def main() -> tuple[Path, bool]:
            stopped = asyncio.create_task(rs.aws_session_file("aws-cluster", {}))
            waiting = asyncio.create_task(rs.aws_session_file("aws-cluster", {}))
            await asyncio.sleep(0.01)
            stopped.cancel()
            return await waiting, stopped.cancelled()

        path, cancelled = asyncio.run(main())
        assert cancelled and relays == ["aws-cluster"]
        assert path.read_text() == "[agentsdock]\n"

    def test_an_expired_sky_login_opens_one_login_page_for_all_failing_connections(self) -> None:
        # The fake sky answers `api info` with the status in sky-state; its `api login` stands for the user
        # clicking Authorize and sets the state to healthy.
        bin_dir = self.tmp_path / "sky-bin"
        bin_dir.mkdir()
        calls = self.tmp_path / "sky-calls.jsonl"
        state = self.tmp_path / "sky-state"
        state.write_text("needs_auth")
        sky = bin_dir / "sky"
        sky.write_text(f"""#!{sys.executable}
import json, os, sys
with open({str(calls)!r}, "a") as out:
    out.write(json.dumps([sys.argv[1:], os.environ.get("SSL_CERT_FILE")]) + "\\n")
if sys.argv[1:3] == ["api", "info"]:
    print("\\x1b[33m⚠ Upgrade your SkyPilot client\\x1b[0m")
    print(json.dumps({{"server": {{"url": "https://sky.example", "status": open({str(state)!r}).read()}}}}))
else:
    open({str(state)!r}, "w").write("healthy")
""")
        sky.chmod(0o700)
        ca = self.tmp_path / "sky-ca.pem"
        ca.write_text("ca")
        self.enterContext(mock.patch.dict(os.environ, {"PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}"}))
        self.enterContext(mock.patch.object(rs, "SKY_CA_BUNDLE", ca))
        self.enterContext(mock.patch.object(rs, "SKY_API_INFO", (None, 0.0)))
        self.enterContext(mock.patch.object(rs, "SKY_LOGIN", (None, 0.0)))

        async def main() -> list[str | None]:
            # A plain ssh host is not Sky's: no question to Sky.
            reasons = [await rs.sky_login_reason("lab")]
            # Every Sky server's tunnels fail together; they share one answer and one login page.
            reasons += await asyncio.gather(*(rs.sky_login_reason(host) for host in ("oci@a", "aws@b", "oci@c")))
            login = rs.SKY_LOGIN[0]
            assert login is not None
            await login
            reasons.append(await rs.sky_login_reason("oci@a"))
            # Expired again once the healthy answer has aged out, within SKY_LOGIN_INTERVAL of the first
            # page: the cause is named, and no second page opens.
            state.write_text("needs_auth")
            rs.SKY_API_INFO = (None, 0.0)
            reasons.append(await rs.sky_login_reason("oci@a"))
            return reasons

        assert asyncio.run(main()) == [None, *[rs.SKY_LOGIN_ERROR] * 3, None, rs.SKY_LOGIN_ERROR]
        assert [json.loads(line) for line in calls.read_text().splitlines()] == [
            [["api", "info", "-o", "json"], str(ca)],
            [["api", "login", "-e", "https://sky.example"], str(ca)],
            [["api", "info", "-o", "json"], str(ca)],
            [["api", "info", "-o", "json"], str(ca)],
        ]

    def test_the_revive_command_runs_start_sh_through_the_remote_shell(self) -> None:
        # sshd hands the joined words after the host to the user's shell; unquoted, `bash -lc` got only "exec".
        home = self.tmp_path / "home"
        (home / ".agentsdock-server").mkdir(parents=True)
        (home / ".agentsdock-server" / "start.sh").write_text(f"echo started > '{home}/marker'\n")
        args = rs.revive_args("lab", "~/.agentsdock-server")
        remote_command = " ".join(args[args.index("lab") + 1:])
        subprocess.run(["/bin/sh", "-c", remote_command], env={"HOME": str(home), "PATH": "/usr/bin:/bin"}, check=True, timeout=30)
        assert (home / "marker").read_text() == "started\n"

    def test_a_sky_ssh_entry_is_rewritten_once_per_interval_for_each_cluster(self) -> None:
        write = self.enterContext(mock.patch.object(rs, "write_sky_ssh_entry", mock.AsyncMock()))
        self.enterContext(mock.patch.object(rs, "SKY_ENTRY_REFRESH", {}))

        async def main() -> None:
            # Tunnels of one cluster fail together and share one listing; a plain host has no Sky entry.
            await asyncio.gather(*(REFRESH_SKY_SSH_ENTRY(host) for host in ("oci@a", "oci@a", "aws@b", "lab")))
            await REFRESH_SKY_SSH_ENTRY("oci@a")
            assert sorted(call.args[0] for call in write.await_args_list) == ["a", "b"]
            with mock.patch.object(rs, "SKY_ENTRY_REFRESH_INTERVAL", 0.0):
                await REFRESH_SKY_SSH_ENTRY("oci@a")
            assert write.await_count == 3

        asyncio.run(main())

    def test_a_relaunched_cluster_gets_a_new_sky_ssh_entry_from_its_tunnel_and_its_deploy(self) -> None:
        # A stale entry closes the proxy before it has forwarded a port.
        self.enterContext(mock.patch.object(rs, "sky_login_reason", mock.AsyncMock(return_value=None)))
        refresh = self.refresh_sky_ssh_entry
        script = self.tmp_path / "ssh"
        script.write_text(f"""#!{sys.executable}
import sys, time
time.sleep(0.3)
print("Connection closed by UNKNOWN port 65535", file=sys.stderr)
sys.exit(255)
""")
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        self.enterContext(mock.patch.object(rs, "ssh_route", mock.AsyncMock(return_value=rs.SSHRoute([], "sky-cluster", {}))))
        tunnel = rs.Tunnel(make_server(ssh_host="oci@sky-cluster", local_port=free_port()), None)

        async def failure() -> None:
            tunnel.start()
            try:
                for _ in range(500):
                    if refresh.await_count:
                        return
                    await asyncio.sleep(0.01)
                self.fail(f"the tunnel did not ask for a new entry: {tunnel.status}")
            finally:
                await tunnel.stop()

        asyncio.run(failure())
        refresh.assert_awaited_with("oci@sky-cluster")
        refresh.reset_mock()
        self.fake_host(existing_port=None)
        self.run_job(rs.RemoteDeployRequest(ssh_host="oci@sky-cluster"))
        refresh.assert_awaited_once_with("oci@sky-cluster")

    def test_a_revive_is_refused_while_a_deploy_bootstraps_the_same_install(self) -> None:
        self.fake_host(existing_port=7860)
        revive = mock.AsyncMock()
        manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path, manage_tunnels=False, revive=revive)
        marked: list[list[str]] = []
        run_ssh = manager._run_ssh

        async def recording_run_ssh(job, route, args, **kwargs):
            marked.append(list(manager._bootstrapping))
            return await run_ssh(job, route, args, **kwargs)

        manager._run_ssh = recording_run_ssh
        server = make_server(ssh_host="osmo_9000", install_dir="/mnt/lustre/.agentsdock-server")

        async def main() -> None:
            job = manager.start_deploy(rs.RemoteDeployRequest(ssh_host=server.ssh_host, install_dir=server.install_dir))
            await job.task
            assert job.error is None, job.log
            # The bootstrap stops the server and starts it again; a request in between must not start another.
            manager._bootstrapping.append(server.ssh_host)
            with self.assertRaisesRegex(RuntimeError, "its deployment is restarting it"):
                await manager._revive_unless_bootstrapping(server)
            manager._bootstrapping.remove(server.ssh_host)
            await manager._revive_unless_bootstrapping(server)
            await manager.stop()

        asyncio.run(main())
        # The probe runs unmarked; the bootstrap marks the host while it runs.
        assert marked == [[], [server.ssh_host]]
        revive.assert_awaited_once_with(server)

    def test_a_failed_sky_tunnel_or_deploy_names_the_expired_sky_login(self) -> None:
        states: list[str] = []

        async def expired(ssh_host: str) -> str:
            states.append(tunnel.status["state"])
            return rs.SKY_LOGIN_ERROR

        sky_login_reason = self.enterContext(mock.patch.object(rs, "sky_login_reason", mock.AsyncMock(side_effect=expired)))
        # A slow handshake can still end in a login refusal.
        script = self.tmp_path / "ssh"
        script.write_text(f"""#!{sys.executable}
import sys, time
time.sleep(0.3)
print("Connection closed by UNKNOWN port 65535", file=sys.stderr)
sys.exit(255)
""")
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        route = self.enterContext(mock.patch.object(rs, "ssh_route", mock.AsyncMock(return_value=rs.SSHRoute([], "sky-cluster", {}))))
        tunnel = rs.Tunnel(make_server(ssh_host="oci@sky-cluster", local_port=free_port()), None)

        async def failure() -> str:
            tunnel.start()
            try:
                for _ in range(500):
                    if tunnel.status["last_error"]:
                        return tunnel.status["last_error"]
                    await asyncio.sleep(0.01)
                self.fail(f"the tunnel did not fail: {tunnel.status}")
            finally:
                await tunnel.stop()

        assert asyncio.run(failure()) == rs.SKY_LOGIN_ERROR
        # While Sky was asked, the tunnel was already down, so no request went to its free local port.
        assert states == ["reconnecting"]
        route.side_effect = OSError("sky status failed")
        tunnel = rs.Tunnel(make_server(ssh_host="oci@sky-cluster", local_port=free_port()), None)
        assert asyncio.run(failure()) == f"could not start ssh: {rs.SKY_LOGIN_ERROR}"
        sky_login_reason.assert_awaited_with("oci@sky-cluster")

        self.fake_host(existing_port=None)
        _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="oci@sky-cluster"))
        assert job.error == rs.SKY_LOGIN_ERROR
        sky_login_reason.side_effect = None
        sky_login_reason.return_value = None
        _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="oci@sky-cluster"))
        assert job.error == "sky status failed"

    def test_oci_tunnel_broken_pipe_restarts_without_sky_probe_or_proxy_grace_wait(self) -> None:
        sky_login_reason = self.enterContext(mock.patch.object(rs, "sky_login_reason", mock.AsyncMock(return_value=None)))
        refresh_entry = self.enterContext(mock.patch.object(rs, "refresh_sky_ssh_entry", mock.AsyncMock()))
        self.enterContext(mock.patch.object(rs, "ssh_route", mock.AsyncMock(return_value=rs.SSHRoute([], "sky-cluster", {}))))
        self.enterContext(mock.patch.object(rs, "MIN_BACKOFF", 0.2))
        script = self.tmp_path / "ssh"
        children = self.tmp_path / "children"
        script.write_text(f"""#!{sys.executable}
import subprocess, sys, time
{SSH_LISTENER}
child = subprocess.Popen(["sleep", "30"])
with open({str(children)!r}, "a") as out:
    out.write(f"{{child.pid}}\\n")
if len(open({str(children)!r}).readlines()) == 1:
    time.sleep(0.15)
    print("client_loop: send disconnect: Broken pipe", file=sys.stderr, flush=True)
    sys.exit(255)
time.sleep(30)
""")
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        tunnel = rs.Tunnel(make_server(ssh_host="oci@sky-cluster", local_port=free_port()), None, role="bulk")

        async def main() -> tuple[list[dict], float]:
            started = time.monotonic()
            tunnel.start()
            seen: list[dict] = []
            try:
                for _ in range(300):
                    if not seen or seen[-1] != tunnel.status:
                        seen.append(dict(tunnel.status))
                    if tunnel.status["state"] == "connected" and tunnel.status["restarts"] == 1:
                        break
                    await asyncio.sleep(0.02)
                else:
                    self.fail(f"the oci@ tunnel did not restart: {seen}")
                assert await gone(int(children.read_text().split()[0])), "the ws-proxy child outlived ssh"
                return seen, time.monotonic() - started
            finally:
                await tunnel.stop()

        seen, elapsed = asyncio.run(main())
        assert {"state": "reconnecting", "restarts": 1, "last_error": "client_loop: send disconnect: Broken pipe"} in seen
        assert elapsed < 3.5, f"oci@ restart waited too long ({elapsed:.2f}s); expected no 5s ProxyCommand grace wait"
        assert sky_login_reason.await_count == 0
        assert refresh_entry.await_count == 0

    def test_a_missing_aws_ssh_entry_is_written_by_sky_status_before_giving_up(self) -> None:
        self.enterContext(mock.patch.object(rs, "AWS_SESSION_DIR", self.tmp_path))
        (self.tmp_path / "agentsdock-new-cluster.credentials").write_text("[agentsdock]\n")  # fresh: no relay
        write = self.enterContext(mock.patch.object(rs, "write_sky_ssh_entry", mock.AsyncMock()))
        resolved = self.enterContext(mock.patch.object(rs, "resolved_proxy_command", mock.AsyncMock(side_effect=["", "aws ssm start-session"])))
        assert asyncio.run(rs.ssh_route("aws@new-cluster")).destination == "new-cluster"
        assert write.await_count == 1

        resolved.side_effect = ["", ""]
        with self.assertRaisesRegex(OSError, "no AWS ssh entry for gone-cluster"):
            asyncio.run(rs.ssh_route("aws@gone-cluster"))

    def test_oci_in_front_of_an_aws_cluster_names_the_aws_notation(self) -> None:
        self.enterContext(mock.patch.object(rs, "write_sky_ssh_entry", mock.AsyncMock()))
        self.enterContext(mock.patch.object(rs, "isolated_proxy_args", mock.AsyncMock(return_value=[])))
        self.enterContext(mock.patch.object(rs, "resolved_proxy_command", mock.AsyncMock(return_value="aws ssm start-session")))
        with self.assertRaisesRegex(OSError, "aws-cluster is an AWS cluster; use aws@aws-cluster"):
            asyncio.run(rs.ssh_route("oci@aws-cluster"))

    def test_cluster_alias_preserves_the_verified_host_key_and_isolates_the_interactive_master(self) -> None:
        # A cluster carrier ends on 127.0.0.1. ssh must check the named host, never a shared loopback key.
        config = self.tmp_path / "cluster"
        config.write_text("Host cluster\n  HostName 127.0.0.1\n  User root\n"
                          "  StrictHostKeyChecking yes\n  HostKeyAlias head-1\n"
                          "  UserKnownHostsFile /tmp/known-hosts\n  ProxyCommand ssh -W %h:%p inner\n")
        read = rs.resolved_ssh_options

        async def resolve(host, config_file=None):
            return await read(host, config_file or config)

        async def main():
            with mock.patch.object(rs, "resolved_ssh_options", resolve):
                route = await rs.ssh_route("oci@cluster")
                content = await rs.ssh_alias_content("lab", "oci@cluster", route)
                other = await rs.ssh_alias_content("lab2", "oci@cluster", route)
                moved = await rs.ssh_alias_content("lab", "oci@replacement", route)
            alias = self.tmp_path / "lab"
            alias.write_text(content)
            opts = await read("lab", alias)
            assert opts["hostkeyalias"] == ["head-1"]
            assert opts["stricthostkeychecking"][0] in ("true", "yes")
            assert opts["userknownhostsfile"] == ["/tmp/known-hosts"]
            assert opts["controlmaster"][0] in ("no", "false")
            assert opts["controlpath"][0] != "none"
            for name, block in [("lab2", other), ("lab", moved)]:
                alias.write_text(block)
                assert (await read(name, alias))["controlpath"] != opts["controlpath"]
            assert opts["serveraliveinterval"] == ["10"]
            assert "ssh -S none -o ControlMaster=no -o ControlPath=none" in opts["proxycommand"][0]

        asyncio.run(main())

    def test_ssh_alias_takes_the_route_of_each_host_notation(self) -> None:
        self.fake_osmo()
        osmo = str(self.tmp_path / "bin" / "osmo")
        route = asyncio.run(rs.ssh_route("osmo@wf-running"))
        # Everything comes from the route, except the hub's own connect limit.
        pod = asyncio.run(rs.ssh_alias_content("dev_pod", "osmo@wf-running", route))
        assert pod.split("  ControlMaster")[0] == (
            f"{rs.SSH_ALIAS_MARKER} for the remote server dev_pod (osmo@wf-running). Rewritten when the hub reconnects to it; removed with it.\n"
            "Host dev_pod\n  HostName wf-running\n  User root\n"
            f"  ProxyCommand {shlex.quote(osmo)} workflow exec wf-running master --raw --raw-port 22\n"
            "  StrictHostKeyChecking no\n  UserKnownHostsFile /dev/null\n"
        )

        sky_command = 'aws ssm start-session --target "$(aws ec2 describe-instances --filters Values=%h)" --parameters portNumber=%p'
        resolved = {"hostname": ["10.0.0.7"], "user": ["ubuntu"], "port": ["22"], "identityfile": ["~/.sky/key"],
                    "stricthostkeychecking": ["false"], "serveraliveinterval": ["0"], "proxycommand": [sky_command], "ciphers": ["x"]}
        real_options = rs.resolved_ssh_options

        # The host's options as Sky would resolve them; the check of the finished block runs the real ssh -G.
        async def options(host: str, config_file: Path | None = None) -> dict[str, list[str]]:
            return await real_options(host, config_file) if config_file else resolved

        self.enterContext(mock.patch.object(rs, "resolved_ssh_options", options))
        sky_route = rs.SSHRoute(["-o", "ConnectTimeout=30"], "aws-cluster", {})
        content = asyncio.run(rs.ssh_alias_content("aws_dev", "aws@aws-cluster", sky_route))
        helper = f"{shlex.quote(sys.executable)} {shlex.quote(str(Path(rs.__file__).resolve()))} proxy-command aws@aws-cluster"
        assert content.split("  ControlMaster")[0].splitlines()[1:] == [
            "Host aws_dev", "  HostName 10.0.0.7", "  User ubuntu", "  Port 22", "  IdentityFile ~/.sky/key", "  StrictHostKeyChecking no",
            # Sky's command runs inside the helper, which sets up the hub's route environment; ssh still expands %h and %p.
            f"  ProxyCommand {helper} {shlex.quote(sky_command)}",
        ]
        # ssh itself reads the block back unchanged.
        config = self.tmp_path / "alias"
        config.write_text(content)
        parsed = subprocess.run(["ssh", "-F", str(config), "-G", "aws_dev"], capture_output=True, text=True, check=True).stdout
        assert f"proxycommand {helper} {shlex.quote(sky_command)}" in parsed.splitlines()
        assert all("  ControlPath " in block and "  ControlPersist no" in block for block in (pod, content))
        # ssh -G prints a value without its quotes; a block ssh could not read back, which would stop every ssh, is refused.
        resolved["identityfile"] = ["/keys/My Keys/id"]
        with self.assertRaisesRegex(OSError, "ssh -G failed for aws_dev"):
            asyncio.run(rs.ssh_alias_content("aws_dev", "aws@aws-cluster", sky_route))

    def test_alias_files_are_replaced_whole_and_removed_only_when_the_hub_wrote_them(self) -> None:
        home = self.tmp_path / "home"
        aliases = home / ".agentsdock" / "ssh"
        config = home / ".ssh" / "config"
        self.enterContext(mock.patch.dict(os.environ, {"HOME": str(home)}))
        self.enterContext(mock.patch.object(rs, "SSH_ALIAS_DIR", aliases))
        self.enterContext(mock.patch.object(rs, "SSH_CONFIG", config))
        config.parent.mkdir(parents=True)
        config.write_text("Host *\n  ServerAliveInterval 60\n")
        rs.write_ssh_alias("lab", f"{rs.SSH_ALIAS_MARKER} for lab\nHost lab\n")
        rs.write_ssh_alias("lab", f"{rs.SSH_ALIAS_MARKER} for lab\nHost lab\n  User me\n")
        assert (aliases / "lab").read_text().endswith("  User me\n") and stat.S_IMODE((aliases / "lab").stat().st_mode) == 0o600
        assert sorted(path.name for path in aliases.iterdir()) == ["lab"]
        # The desktop app's line, once, ahead of the user's own blocks.
        assert config.read_text() == "Include ~/.agentsdock/ssh/*\nHost *\n  ServerAliveInterval 60\n"
        (aliases / "desktop").write_text("# Added by AgentsDock for the server \"desktop\"\nHost desktop\n")
        for name in ("lab", "desktop", "missing", "../home"):
            rs.remove_ssh_alias(name)
        assert sorted(path.name for path in aliases.iterdir()) == ["desktop"]

    def test_file_transfers_do_not_share_the_interactive_alias_socket(self) -> None:
        self.fake_osmo()
        route = asyncio.run(rs.ssh_route("osmo@wf-running"))
        config = self.tmp_path / "alias"
        config.write_text(asyncio.run(rs.ssh_alias_content("lab", "osmo@wf-running", route)))

        def socket_for(*args):
            out = subprocess.check_output(["ssh", "-G", "-F", str(config), *args], stderr=subprocess.DEVNULL, text=True)
            return next((line for line in out.splitlines() if line.startswith("controlpath ")), "controlpath none")

        shell = socket_for("lab")
        assert shell != "controlpath none"
        assert socket_for("lab", "uptime") == shell == socket_for("-N", "lab")
        probe = subprocess.run(["ssh", "-G", "-F", "-", "lab"], input="Match command sftp\n", capture_output=True, text=True)
        if probe.returncode == 0:
            assert socket_for("-s", "lab", "sftp") == "controlpath none"
            assert socket_for("lab", "scp -t out") == "controlpath none"
            assert socket_for("lab", "rsync --server -a . out") == "controlpath none"
            assert socket_for("lab", "echo rsync") == shell
        assert socket_for("unrelated") == "controlpath none"

        # A client without Match command support must still be able to parse every included host.
        real = rs.resolved_ssh_options

        async def legacy(host, path):
            if "Match originalhost" in path.read_text():
                raise OSError("unsupported criterion")
            return await real(host, path)

        with mock.patch.object(rs, "resolved_ssh_options", legacy):
            config.write_text(asyncio.run(rs.ssh_alias_content("lab", "osmo@wf-running", route)))
        assert "Match originalhost" not in config.read_text()
        assert socket_for("lab") == shell

    def test_earlier_user_control_path_does_not_start_an_unused_alias_master(self) -> None:
        config = self.tmp_path / "config"
        aliases = self.tmp_path / "aliases"
        self.enterContext(mock.patch.object(rs, "SSH_CONFIG", config))
        self.enterContext(mock.patch.object(rs, "SSH_ALIAS_DIR", aliases))
        config.write_text(f"Host lab\n  ControlPath /tmp/user-%C\nHost *\nInclude {aliases}/*\n")
        content = "Host lab\n  ControlPath /tmp/managed-%C\n  ProxyCommand false\n"
        rs.write_ssh_alias("lab", content)
        asyncio.run(asyncio.wait_for(rs.maintain_alias_master("lab", content), 3))

    def test_wedged_alias_login_without_a_control_socket_is_retried(self) -> None:
        script = self.tmp_path / "ssh"
        trace = self.tmp_path / "trace"
        script.write_text(f"""#!{sys.executable}
import sys, time
if "-G" in sys.argv:
    sys.exit(0)
with open({str(trace)!r}, 'a') as log:
    print('probe' if '-O' in sys.argv else 'start', file=log)
if '-O' in sys.argv:
    sys.exit(255)
time.sleep(30)
""")
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        self.enterContext(mock.patch.object(rs, "SSH_ALIAS_DIR", self.tmp_path))
        self.enterContext(mock.patch.object(rs, "TUNNEL_START_TIMEOUT", 0.5))
        self.enterContext(mock.patch.object(rs, "MIN_BACKOFF", 0.05))
        (self.tmp_path / "lab").write_text("Host lab\n")

        async def main():
            task = asyncio.create_task(rs.maintain_alias_master("lab", "Host lab\n"))
            try:
                await asyncio.wait_for(until(lambda: trace.exists() and trace.read_text().count("start") >= 2,
                                             "alias login retry"), 5)
                assert trace.read_text().splitlines()[:3] == ["start", "probe", "start"]
            finally:
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)

        asyncio.run(main())

    def test_main_tunnel_keeps_the_remote_ssh_alias_through_a_rename_and_its_removal(self) -> None:
        script = self.tmp_path / "ssh"
        launches = self.tmp_path / "masters"
        script.write_text(f"""#!{sys.executable}
import json, os, sys, time
if "ControlMaster=auto" in sys.argv:
    with open({str(launches)!r}, "a") as out:
        print(json.dumps([os.getpid(), sys.argv[1:]]), file=out)
    time.sleep(30)
elif "-N" in sys.argv:
{textwrap.indent(SSH_LISTENER, '    ')}
    time.sleep(30)
""")
        script.chmod(0o700)
        self.fake_osmo()
        aliases = self.tmp_path / "aliases"
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        self.enterContext(mock.patch.object(rs, "SSH_ALIAS_DIR", aliases))
        self.enterContext(mock.patch.object(rs, "SSH_CONFIG", self.tmp_path / "ssh_config"))
        self.enterContext(mock.patch.object(rs, "MIN_BACKOFF", 0.05))
        manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path, ssh_aliases=True)
        rs.save_registry(manager.path, [
            make_server(id="aaaaaaaaaaaa", name="lab", ssh_host="osmo@wf-running", local_port=free_port()),
            # A plain host: `ssh yam09` reaches it through the user's own entry, so the hub's earlier alias goes.
            make_server(id="abcabcabcabc", name="yam_dev", ssh_host="yam09", local_port=free_port()),
            # Named like a host the hub dials (yam_dev's): an alias would take over the hub's own ssh to it.
            make_server(id="bbbbbbbbbbbb", name="yam09", ssh_host="osmo@wf-other", local_port=free_port()),
            make_server(id="cccccccccccc", name="has space", ssh_host="osmo@wf-other", local_port=free_port()),  # not a Host alias
            # One name for two remotes: neither gets the file.
            make_server(id="dddddddddddd", name="twin", ssh_host="osmo@wf-running", local_port=free_port()),
            make_server(id="eeeeeeeeeeee", name="twin", ssh_host="osmo@wf-other", local_port=free_port()),
            make_server(id="ffffffffffff", name="mine", ssh_host="osmo@wf-other", local_port=free_port()),
        ])
        aliases.mkdir()
        (aliases / "yam_dev").write_text(f"{rs.SSH_ALIAS_MARKER} for the remote server yam_dev (yam09).\nHost yam_dev\n")
        # The desktop app's file for the same remote gives way; its file for another server stays.
        (aliases / "lab").write_text('# Added by AgentsDock for the server "lab" (SSH host osmo@wf-running). Reaches its sshd ...\nHost lab\n')
        foreign = '# Added by AgentsDock for the server "mine" (SSH host me@elsewhere.example). ...\nHost mine\n'
        (aliases / "mine").write_text(foreign)

        async def files(expected: list[str]) -> None:
            for _ in range(200):
                if aliases.exists() and sorted(path.name for path in aliases.iterdir()) == expected:
                    return
                await asyncio.sleep(0.05)
            self.fail(f"aliases are {sorted(path.name for path in aliases.iterdir()) if aliases.exists() else None}, not {expected}")

        async def main() -> None:
            def masters():
                return [json.loads(line) for line in launches.read_text().splitlines()] if launches.exists() else []

            await manager.start()
            try:
                await files(["lab", "mine"])
                # Both names exist from the start (the desktop stub and the foreign file), so wait for the
                # hub's rewrite of "lab" itself; under load it takes longer than a fixed pause.
                for _ in range(200):
                    if (aliases / "lab").read_text().startswith(rs.SSH_ALIAS_MARKER):
                        break
                    await asyncio.sleep(0.05)
                await asyncio.sleep(0.5)  # the other remotes' first routes have resolved too
                # The block from the osmo route; test_ssh_alias_takes_the_route_of_each_host_notation checks all of it.
                assert (aliases / "lab").read_text().splitlines()[1:4] == ["Host lab", "  HostName wf-running", "  User root"]
                assert (aliases / "mine").read_text() == foreign and sorted(path.name for path in aliases.iterdir()) == ["lab", "mine"]
                tunnel = manager.tunnels["aaaaaaaaaaaa"]
                assert "  ControlPath " in (aliases / "lab").read_text()
                await until(masters, "interactive master")
                [(pid, args)] = masters()
                assert args[-1] == "lab" and "ControlPersist=no" in args and "ClearAllForwardings=yes" in args
                assert "-C" in args
                assert "-L" not in args and "-R" not in args
                await manager._keep_ssh_alias("aaaaaaaaaaaa", tunnel._route)
                os.kill(pid, 15)
                await until(lambda: len(masters()) == 2, "reconnected interactive master")
                assert masters()[1][0] != pid
                manager.update("aaaaaaaaaaaa", rs.RemoteServerUpdate(name="lab2"))
                await files(["lab2", "mine"])
                await until(lambda: len(masters()) == 3, "renamed interactive master")
                assert masters()[-1][1][-1] == "lab2"
                assert manager.tunnels["aaaaaaaaaaaa"] is tunnel  # renamed from the live tunnel's route, not by reconnecting
                manager.update("aaaaaaaaaaaa", rs.RemoteServerUpdate(hidden=True))
                await files(["lab2", "mine"])  # a hidden remote keeps its alias
                await manager.remove("aaaaaaaaaaaa")
                await files(["mine"])
                # A new remote dialing a host named like a hub alias: the alias goes before the hub connects there.
                rs.write_ssh_alias("newhost", f"{rs.SSH_ALIAS_MARKER} for the remote server newhost (osmo@wf).\nHost newhost\n")
                await manager.add(rs.RemoteServerCreate(ssh_host="me@newhost", install_dir="~/.agentsdock-server", remote_port=7850, token=REMOTE_TOKEN))
                assert not (aliases / "newhost").exists()
            finally:
                await manager.stop()

        asyncio.run(main())

    def test_deploy_warms_a_new_alias_and_reassigns_it_only_to_an_unambiguous_target(self) -> None:
        calls = self.fake_host(existing_port=None)
        self.fake_osmo()
        aliases = self.tmp_path / "aliases"
        self.enterContext(mock.patch.object(rs, "SSH_ALIAS_DIR", aliases))
        self.enterContext(mock.patch.object(rs, "SSH_CONFIG", self.tmp_path / "ssh_config"))
        manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path, ssh_aliases=True)
        alias = aliases / "lab"

        async def main():
            await manager.start()
            try:
                job = manager.start_deploy(rs.RemoteDeployRequest(
                    name="lab", ssh_host="osmo@wf-running", install_dir="/mnt/shared/u/.agentsdock-server",
                ))
                await job.task
                assert job.error is None, job.log
                await until(lambda: "ControlMaster=auto" in calls.read_text(), "master after deployment")
                original = alias.read_text()
                assert "osmo@wf-running" in original
                other = await manager.add(rs.RemoteServerCreate(
                    name="lab", ssh_host="osmo@wf-other", install_dir="~/other", remote_port=7850, token=REMOTE_TOKEN,
                ))
                assert not alias.exists()
                await manager.remove(job.server.id)
                await until(alias.exists, "sole remaining owner")
                assert "osmo@wf-other" in alias.read_text()
                assert alias.read_text().rsplit("ControlPath ", 1)[1] != original.rsplit("ControlPath ", 1)[1]
                await manager.remove(other.id)
                assert not alias.exists()
            finally:
                await manager.stop()

        asyncio.run(main())

    def test_proxy_command_helper_runs_skys_command_in_the_environment_of_the_hub_route(self) -> None:
        home = self.tmp_path / "home"
        bundle = home / ".sky" / "certs" / "requests-ca-bundle.pem"
        bundle.parent.mkdir(parents=True)
        bundle.write_text("ca")
        bin_dir = self.tmp_path / "bin"
        bin_dir.mkdir()
        # ssh -G as Sky's entry for a Kubernetes cluster resolves; none for an AWS one.
        (bin_dir / "ssh").write_text(f"""#!{sys.executable}
import sys
if sys.argv[-1] == "k8s-cluster":
    print("hostname 10.0.0.9\\nproxycommand ssh -W %h:%p jump")
""")
        (bin_dir / "ssh").chmod(0o700)
        env = {**os.environ, "HOME": str(home), "PATH": f"{bin_dir}{os.pathsep}/usr/bin:/bin"}
        helper = [sys.executable, rs.__file__, "proxy-command"]
        ran = subprocess.run([*helper, "oci@k8s-cluster", "printenv SSL_CERT_FILE"], capture_output=True, text=True, env=env, timeout=60)
        assert (ran.returncode, ran.stdout) == (0, f"{bundle}\n"), ran.stderr
        # A route the hub cannot resolve fails with its reason rather than a traceback.
        failed = subprocess.run([*helper, "aws@aws-cluster", "true"], capture_output=True, text=True, env=env, timeout=60)
        assert failed.returncode == 1 and failed.stderr.strip() == (
            "aws@aws-cluster: Sky has no AWS ssh entry for aws-cluster; check that `sky status -u` lists it as UP.")

    def test_osmo_workflow_deploys_and_revives_through_its_proxy_command(self) -> None:
        calls = self.fake_host(existing_port=None)
        self.fake_osmo()
        manager, job = self.run_job(rs.RemoteDeployRequest(ssh_host="osmo@wf-running", install_dir="/mnt/shared/u/.agentsdock-server"))
        assert job.done and job.error is None, job.log
        [server] = rs.load_registry(manager.path)
        # The registry keeps the notation, so every reconnect resolves the workflow's lead task again.
        assert server.ssh_host == "osmo@wf-running"
        assert server.install_dir == "/mnt/shared/u/.agentsdock-server"  # an explicit directory is kept
        asyncio.run(rs.start_remote_server(server))
        route = asyncio.run(rs.ssh_route("osmo@wf-running"))
        records = [json.loads(line) for line in calls.read_text().splitlines()]
        # probe, upload, bootstrap, start.sh: each ssh call goes through the workflow's route.
        assert [record["tail"] is not None for record in records] == [True, False, True, False]
        for record in records:
            argv = record["argv"]
            assert argv[:len(route.options)] == route.options and argv.count("root@wf-running") == 1 and "osmo@wf-running" not in argv

    def test_cluster_installs_default_to_one_install_per_target_in_the_configured_homes(self) -> None:
        calls = self.fake_host(existing_port=7860)
        self.fake_osmo()
        ca = self.tmp_path / "sky-ca.pem"
        ca.write_text("ca")
        self.enterContext(mock.patch.object(rs, "SKY_CA_BUNDLE", ca))
        self.enterContext(mock.patch.object(rs, "isolated_proxy_args", mock.AsyncMock(return_value=["-o", "ProxyCommand=x"])))
        self.enterContext(mock.patch.dict(os.environ, {"AGENTSDOCK_OSMO_HOME": "/mnt/osmo-home/u", "AGENTSDOCK_OCI_HOME": "/mnt/oci-home/u/"}))
        for host, home in (("osmo@wf-running", "/mnt/osmo-home/u"), ("oci@sky-cluster", "/mnt/oci-home/u")):
            manager, job = self.run_job(rs.RemoteDeployRequest(ssh_host=host))
            assert job.done and job.error is None, job.log
            server = next(server for server in rs.load_registry(manager.path) if server.ssh_host == host)
            assert server.install_dir == f"{home}/.agentsdock-server-{host.split('@')[1]}"
        # Sky's websocket proxy runs inside each oci@ ssh call (probe, upload, bootstrap) and needs the CA bundle there.
        records = [json.loads(line) for line in calls.read_text().splitlines()]
        assert [record["ca"] for record in records] == [None] * 3 + [str(ca)] * 3
        # A deploy runs the server with the cluster home even though the probe, finding no login there yet, offered the container's ~.
        _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="oci@sky-cluster"))
        assert job.done and job.error is None, job.log
        assert json.loads(calls.read_text().splitlines()[-1])["tail"][2] == "/mnt/oci-home/u"
        # Without a configured home the usual default stays, and so does the probe's HOME.
        del os.environ["AGENTSDOCK_OSMO_HOME"]
        _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="osmo@wf-running"))
        assert job.done and job.error is None, job.log
        assert json.loads(calls.read_text().splitlines()[-1])["tail"][:3] == [rs.DEFAULT_INSTALL_DIR, "7860", "/h"]

    def test_an_osmo_workflow_gets_the_home_of_its_pool(self) -> None:
        # Pools mount different storage, and a workflow's name need not name its pool.
        calls = self.fake_host(existing_port=None)
        self.fake_osmo()
        # The trailing / and the unmatched entry cover the strip and the split.
        self.enterContext(mock.patch.dict(os.environ, {
            "AGENTSDOCK_OSMO_HOME": "/mnt/b/u", "AGENTSDOCK_OSMO_POOL_HOMES": "pool-a-*=/mnt/a/u/ pool-c-*=/mnt/c/u",
            "AGENTSDOCK_OCI_HOME": "/mnt/oci/u",
        }))
        for workflow, home in (("wf-running", "/mnt/a/u"), ("wf-other", "/mnt/b/u")):
            manager, job = self.run_job(rs.RemoteDeployRequest(ssh_host=f"osmo@{workflow}"))
            assert job.done and job.error is None, job.log
            assert rs.load_registry(manager.path)[0].install_dir == f"{home}/.agentsdock-server-{workflow}"
            # The bootstrap runs the server with that home as HOME.
            assert json.loads(calls.read_text().splitlines()[-1])["tail"][2] == home
        # Pools are OSMO's: an oci@ cluster of the same name keeps its own home.
        assert rs.cluster_homes("oci@wf-running") == ["/mnt/oci/u"]

        # Before a hub's first query of the workflow, a deploy of a registered install updates that entry.
        manager = rs.RemoteServerManager(self.tmp_path / "again", source_dir=self.tmp_path, manage_tunnels=False)
        manager.servers["abcdef123456"] = make_server(ssh_host="osmo@wf-running", install_dir="/mnt/a/u/.agentsdock-server-wf-running")
        rs.OSMO_POOLS.clear()

        async def deploy_again() -> rs.DeployJob:
            job = manager.start_deploy(rs.RemoteDeployRequest(ssh_host="osmo@wf-running"))
            await job.task
            await manager.stop()
            return job

        job = asyncio.run(deploy_again())
        assert job.error is None and job.server is not None and job.server.id == "abcdef123456", job.log
        assert list(manager.servers) == ["abcdef123456"]
        # The bootstrap restarts the registered server, as a Redeploy does.
        assert json.loads(calls.read_text().splitlines()[-1])["tail"][-1] == "restart"

        # A remote moved to another workflow learns that workflow's pool during the deploy.
        rs.OSMO_POOLS.clear()
        manager = rs.RemoteServerManager(self.tmp_path / "moved", source_dir=self.tmp_path, manage_tunnels=False)
        manager.servers["abcdef123456"] = make_server(ssh_host="osmo@wf-other", install_dir="/mnt/b/u/.agentsdock-server-wf-other")

        async def move() -> rs.DeployJob:
            _, job = manager.update("abcdef123456", rs.RemoteServerUpdate(ssh_host="osmo@wf-running"))
            assert job is not None and job.task is not None
            await job.task
            await manager.stop()
            return job

        job = asyncio.run(move())
        assert job.error is None, job.log
        assert rs.load_registry(manager.path)[0].install_dir == "/mnt/a/u/.agentsdock-server-wf-running"

    def test_a_deploy_into_a_pool_home_keeps_the_install_the_target_has_in_the_osmo_home(self) -> None:
        # 2026-10-17: a remote moved back to its workflow got a new, empty install in the pool home, while
        # the install with its chats kept running in AGENTSDOCK_OSMO_HOME.
        pool_dir, earlier_dir = "/mnt/a/u/.agentsdock-server-wf-running", "/mnt/b/u/.agentsdock-server-wf-running"
        calls = self.fake_host(existing_port=None, installs={earlier_dir: 7861})
        self.fake_osmo()
        self.enterContext(mock.patch.dict(os.environ, {"AGENTSDOCK_OSMO_HOME": "/mnt/b/u", "AGENTSDOCK_OSMO_POOL_HOMES": "pool-a-*=/mnt/a/u"}))

        def deploy(manager: rs.RemoteServerManager, start: Callable[[], rs.DeployJob]) -> rs.DeployJob:
            async def main() -> rs.DeployJob:
                job = start()
                await job.task
                await manager.stop()
                return job
            job = asyncio.run(main())
            assert job.error is None, job.log
            return job

        # A move by update(): the install is upgraded in place, with its own port, token and home.
        manager = rs.RemoteServerManager(self.tmp_path / "moved", source_dir=self.tmp_path, manage_tunnels=False)
        manager.servers["abcdef123456"] = make_server(ssh_host="osmo@wf-other", install_dir="/mnt/b/u/.agentsdock-server-wf-other",
                                                      remote_port=7870, token=HUB_TOKEN)
        job = deploy(manager, lambda: manager.update("abcdef123456", rs.RemoteServerUpdate(ssh_host="osmo@wf-running"))[1])
        [server] = rs.load_registry(manager.path)
        assert (server.install_dir, server.remote_port, server.token) == (earlier_dir, 7861, REMOTE_TOKEN)
        assert json.loads(calls.read_text().splitlines()[-1])["tail"][:3] == [earlier_dir, "7861", "/mnt/b/u"]
        assert f"Found an existing install at {earlier_dir}; deploying there to keep its chats." in [entry["message"] for entry in job.log]

        # A new deploy, with the pool already known, updates the entry registered at that install.
        assert rs.OSMO_POOLS == {"wf-running": "pool-a-01"}
        manager = rs.RemoteServerManager(self.tmp_path / "again", source_dir=self.tmp_path, manage_tunnels=False)
        manager.servers["abcdef123456"] = make_server(ssh_host="osmo@wf-running", install_dir=earlier_dir, remote_port=7861)
        job = deploy(manager, lambda: manager.start_deploy(rs.RemoteDeployRequest(ssh_host="osmo@wf-running")))
        assert job.server is not None and job.server.id == "abcdef123456" and list(manager.servers) == ["abcdef123456"]
        assert json.loads(calls.read_text().splitlines()[-1])["tail"] == [earlier_dir, "7861", "/mnt/b/u", "restart"]

        # With an install in both homes, the pool home's wins.
        self.fake_host(existing_port=None, installs={earlier_dir: 7861, pool_dir: 7862})
        manager = rs.RemoteServerManager(self.tmp_path / "both", source_dir=self.tmp_path, manage_tunnels=False)
        job = deploy(manager, lambda: manager.start_deploy(rs.RemoteDeployRequest(ssh_host="osmo@wf-running")))
        [server] = rs.load_registry(manager.path)
        assert (server.install_dir, server.remote_port) == (pool_dir, 7862)
        assert json.loads(calls.read_text().splitlines()[-1])["tail"][:3] == [pool_dir, "7862", "/mnt/a/u"]
        assert not any(entry["message"].startswith("Found an existing install") for entry in job.log)

    def test_a_deploy_into_a_pool_home_reuses_an_earlier_install_only_when_it_is_the_targets_own(self) -> None:
        pool_dir, earlier_dir = "/mnt/a/u/.agentsdock-server-wf-running", "/mnt/b/u/.agentsdock-server-wf-running"
        calls = self.fake_host(existing_port=None, installs={earlier_dir: 7861, rs.DEFAULT_INSTALL_DIR: 7863})
        self.fake_osmo()
        self.enterContext(mock.patch.dict(os.environ, {"AGENTSDOCK_OSMO_HOME": "/mnt/b/u", "AGENTSDOCK_OSMO_POOL_HOMES": "pool-a-*=/mnt/a/u"}))

        def deploy(manager: rs.RemoteServerManager, start: Callable[[], rs.DeployJob]) -> rs.DeployJob:
            async def main() -> rs.DeployJob:
                job = start()
                await job.task
                await manager.stop()
                return job
            job = asyncio.run(main())
            assert job.error is None, job.log
            return job

        # A port asked for with the deploy does not move the reused install off its own.
        manager = rs.RemoteServerManager(self.tmp_path / "port", source_dir=self.tmp_path, manage_tunnels=False)
        deploy(manager, lambda: manager.start_deploy(rs.RemoteDeployRequest(ssh_host="osmo@wf-running", port=7999)))
        assert json.loads(calls.read_text().splitlines()[-1])["tail"][:2] == [earlier_dir, "7861"]

        # An entry moved onto the workflow does not take an install another entry already lists.
        manager = rs.RemoteServerManager(self.tmp_path / "owned", source_dir=self.tmp_path, manage_tunnels=False)
        manager.servers["abcdef123456"] = make_server(ssh_host="osmo@wf-other", install_dir="/mnt/b/u/.agentsdock-server-wf-other")
        manager.servers["fedcba654321"] = make_server(id="fedcba654321", ssh_host="osmo@wf-running", install_dir=earlier_dir, remote_port=7861)
        deploy(manager, lambda: manager.update("abcdef123456", rs.RemoteServerUpdate(ssh_host="osmo@wf-running"))[1])
        assert manager.servers["abcdef123456"].install_dir == pool_dir
        assert json.loads(calls.read_text().splitlines()[-1])["tail"][0] == pool_dir

        # Without AGENTSDOCK_OSMO_HOME the earlier directory would be the shared default, which names no workflow.
        del os.environ["AGENTSDOCK_OSMO_HOME"]
        manager = rs.RemoteServerManager(self.tmp_path / "unset", source_dir=self.tmp_path, manage_tunnels=False)
        deploy(manager, lambda: manager.start_deploy(rs.RemoteDeployRequest(ssh_host="osmo@wf-running")))
        [probe, *_] = [json.loads(line)["tail"] for line in calls.read_text().splitlines()[-3:]]
        assert probe == [pool_dir, "u/.agentsdock-server-wf-running"]
        assert json.loads(calls.read_text().splitlines()[-1])["tail"][0] == pool_dir

    def test_a_redeploy_finishes_a_move_whose_deploy_failed(self) -> None:
        # 2026-10-24: a move to an osmo@ workflow failed, so the entry kept the ~/.agentsdock-server that update()
        # writes until a deploy records its directory, and the Redeploy installed there, in the container's own ~ (/root).
        pool_dir, earlier_dir = "/mnt/a/u/.agentsdock-server-wf-running", "/mnt/b/u/.agentsdock-server-wf-running"
        # Where the move's deploy fails does not matter: only a finished deploy records its directory.
        self.fake_host(existing_port=None, bootstrap_failure=["setup failed"])
        self.fake_osmo()
        self.enterContext(mock.patch.dict(os.environ, {"AGENTSDOCK_OSMO_HOME": "/mnt/b/u", "AGENTSDOCK_OSMO_POOL_HOMES": "pool-a-*=/mnt/a/u"}))
        manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path, manage_tunnels=False)
        manager.servers["abcdef123456"] = make_server(ssh_host="osmo@wf-other", install_dir="/mnt/b/u/.agentsdock-server-wf-other", remote_port=7870)

        async def main(start: Callable[[], rs.DeployJob]) -> rs.DeployJob:
            job = start()
            await job.task
            await manager.stop()
            return job

        assert asyncio.run(main(lambda: manager.update("abcdef123456", rs.RemoteServerUpdate(ssh_host="osmo@wf-running"))[1])).error, "the move's deploy should fail"
        assert manager.servers["abcdef123456"].install_dir == rs.DEFAULT_INSTALL_DIR

        calls = self.fake_host(existing_port=None)
        job = asyncio.run(main(lambda: manager.start_deploy(None, redeploy_id="abcdef123456")))
        assert job.error is None, job.log
        # As the move would have: the pool home, the workflow's earlier install as the fallback, a port of
        # its own instead of the previous workflow's, and the pool home as HOME.
        probe, _upload, bootstrap = [json.loads(line)["tail"] for line in calls.read_text().splitlines()[-3:]]
        assert probe == [pool_dir, earlier_dir, "u/.agentsdock-server-wf-running"], probe
        assert bootstrap == [pool_dir, "7850", "/mnt/a/u", "restart"], bootstrap
        assert rs.load_registry(manager.path)[0].install_dir == pool_dir

    def test_a_deploy_over_a_registered_entry_takes_the_found_installs_port_or_a_free_one(self) -> None:
        # Until a move's deploy finishes, the entry keeps the previous install's port, and the bootstrap stops whatever serves the port it is given.
        self.enterContext(mock.patch.object(rs, "isolated_proxy_args", mock.AsyncMock(return_value=["-o", "ProxyCommand=x"])))
        self.enterContext(mock.patch.dict(os.environ, {"AGENTSDOCK_OCI_HOME": "/mnt/oci/u"}))

        def deploy(manager: rs.RemoteServerManager, start: Callable[[], rs.DeployJob]) -> rs.DeployJob:
            async def main() -> rs.DeployJob:
                job = start()
                await job.task
                await manager.stop()
                return job
            return asyncio.run(main())

        new_dir = "/mnt/oci/u/.agentsdock-server-new"
        for index, (move, installs, bootstrap_head) in enumerate((
            # To another cluster, whose directory in AGENTSDOCK_OCI_HOME holds an install on 7861.
            (rs.RemoteServerUpdate(ssh_host="oci@new"), {new_dir: 7861}, [new_dir, "7861"]),
            # To another directory on the same host, which holds none: the scripted host's free port 7850, not the previous install's 7870.
            (rs.RemoteServerUpdate(install_dir="/mnt/oci/u/other-install"), {}, ["/mnt/oci/u/other-install", "7850"]),
        )):
            with self.subTest(move=move):
                manager = rs.RemoteServerManager(self.tmp_path / f"state-{index}", source_dir=self.tmp_path, manage_tunnels=False)
                manager.servers["abcdef123456"] = make_server(ssh_host="oci@old", install_dir="/mnt/oci/u/.agentsdock-server-old", remote_port=7870)
                self.fake_host(existing_port=None, bootstrap_failure=["setup failed"], installs=installs)
                assert deploy(manager, lambda: manager.update("abcdef123456", move)[1]).error, "the move's deploy should fail"
                assert manager.servers["abcdef123456"].remote_port == 7870

                calls = self.fake_host(existing_port=None, installs=installs)
                job = deploy(manager, lambda: manager.start_deploy(None, redeploy_id="abcdef123456"))
                assert job.error is None, job.log
                bootstrap = json.loads(calls.read_text().splitlines()[-1])["tail"]
                assert bootstrap[:2] == bootstrap_head, bootstrap
                assert rs.load_registry(manager.path)[0].remote_port == int(bootstrap_head[1])

        # A new deploy that finds the registered entry only once the workflow's pool is known updates it on its install's port too.
        pool_dir = "/mnt/a/u/.agentsdock-server-wf-running"
        self.fake_osmo()
        os.environ["AGENTSDOCK_OSMO_POOL_HOMES"] = "pool-a-*=/mnt/a/u"
        calls = self.fake_host(existing_port=None, installs={pool_dir: 7861})
        manager = rs.RemoteServerManager(self.tmp_path / "state-new-deploy", source_dir=self.tmp_path, manage_tunnels=False)
        manager.servers["abcdef123456"] = make_server(ssh_host="osmo@wf-running", install_dir=pool_dir, remote_port=7870)
        job = deploy(manager, lambda: manager.start_deploy(rs.RemoteDeployRequest(ssh_host="osmo@wf-running")))
        assert job.error is None and job.server is not None and job.server.id == "abcdef123456", job.log
        bootstrap = json.loads(calls.read_text().splitlines()[-1])["tail"]
        assert bootstrap[:2] == [pool_dir, "7861"], bootstrap

    def test_a_redeploy_keeps_the_directory_a_deploy_recorded(self) -> None:
        # An install in the shell's ~ (/h on the scripted host), recorded before AGENTSDOCK_OCI_HOME was set: a Redeploy
        # keeps its directory and port, so its chats are not left behind.
        calls = self.fake_host(existing_port=7870)
        self.enterContext(mock.patch.object(rs, "isolated_proxy_args", mock.AsyncMock(return_value=["-o", "ProxyCommand=x"])))
        self.enterContext(mock.patch.dict(os.environ, {"AGENTSDOCK_OCI_HOME": "/mnt/oci/u"}))
        manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path, manage_tunnels=False)
        manager.servers["abcdef123456"] = make_server(ssh_host="oci@sky-cluster", install_dir="/h/.agentsdock-server", remote_port=7870)

        async def main() -> rs.DeployJob:
            job = manager.start_deploy(None, redeploy_id="abcdef123456")
            await job.task
            await manager.stop()
            return job

        assert asyncio.run(main()).error is None
        assert json.loads(calls.read_text().splitlines()[-1])["tail"][:2] == ["/h/.agentsdock-server", "7870"]

    def test_oci_server_tunnel_carries_the_configured_site_forwards(self) -> None:
        script = self.tmp_path / "ssh"
        calls = self.tmp_path / "tunnel-calls.jsonl"
        script.write_text(f"""#!{sys.executable}
import json, sys, time
with open({str(calls)!r}, "a") as out:
    out.write(json.dumps(sys.argv[1:]) + "\\n")
if "-N" in sys.argv:
{textwrap.indent(SSH_LISTENER, '    ')}
    time.sleep(30)
""")
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        self.enterContext(mock.patch.object(rs, "isolated_proxy_args", mock.AsyncMock(return_value=["-o", "ProxyCommand=x"])))
        self.enterContext(mock.patch.dict(os.environ, {"AGENTSDOCK_OCI_TUNNEL_SSH_ARGS": "-R 12052:git.example:12051 -o ExitOnForwardFailure=no"}))
        oci_port = free_port()
        manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path)
        rs.save_registry(manager.path, [
            make_server(id="aaaaaaaaaaaa", ssh_host="oci@sky-cluster", local_port=oci_port),
            make_server(id="bbbbbbbbbbbb", ssh_host="plain-host", local_port=free_port()),
        ])

        async def main() -> None:
            await manager.start()
            try:
                # Two servers, each with its main, bulk, stream and surface tunnel, plus one git rewrite.
                for _ in range(200):
                    if calls.exists() and len(calls.read_text().splitlines()) == 9:
                        return
                    await asyncio.sleep(0.05)
                self.fail("tunnels did not start")
            finally:
                await manager.stop()

        asyncio.run(main())
        records = [json.loads(line) for line in calls.read_text().splitlines()]
        tunnels = [argv for argv in records if "-N" in argv]
        [oci] = [argv for argv in tunnels if argv[-2] == f"127.0.0.1:{oci_port}:127.0.0.1:7850"]
        # Before the tunnel's own options, so ExitOnForwardFailure=no wins over its =yes.
        assert oci[:9] == ["-o", f"ConnectTimeout={rs.SLOW_PROXY_CONNECT_TIMEOUT}", "-o", "ProxyCommand=x", "-R", "12052:git.example:12051", "-o", "ExitOnForwardFailure=no", "-N"]
        # The bulk, stream and surface tunnels must not claim the site forward's remote port a second time.
        oci_others = [argv for argv in tunnels if argv[-1] == "sky-cluster" and argv is not oci]
        assert len(oci_others) == 3 and all(argv[:5] == ["-o", f"ConnectTimeout={rs.SLOW_PROXY_CONNECT_TIMEOUT}", "-o", "ProxyCommand=x", "-N"] for argv in oci_others)
        assert all("-R" not in argv for argv in tunnels if argv[-1] == "plain-host")
        # Once connected, git on the host is pointed at the forward, in the server's HOME.
        [rewrite] = [argv for argv in records if "-N" not in argv]
        assert rewrite[-2] == "sky-cluster" and "-R" not in rewrite
        assert rewrite[-1].startswith("set -a; . /mnt/lustre/.agentsdock-server/env; set +a; ")
        assert "url.ssh://git@127.0.0.1:12052/.insteadOf" in rewrite[-1] and "ssh://git@git.example:12051/" in rewrite[-1]

    def test_osmo_tunnel_forwards_through_the_workflow_and_reports_an_ended_one(self) -> None:
        self.fake_osmo()
        script = self.tmp_path / "ssh"
        calls = self.tmp_path / "tunnel-calls.jsonl"
        script.write_text(f"""#!{sys.executable}
import json, sys, time
with open({str(calls)!r}, "a") as out:
    out.write(json.dumps(sys.argv[1:]) + "\\n")
{SSH_LISTENER}
time.sleep(30)
""")
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path)
        running_port = free_port()
        rs.save_registry(manager.path, [
            make_server(id="aaaaaaaaaaaa", ssh_host="osmo@wf-running", local_port=running_port),
            make_server(id="bbbbbbbbbbbb", ssh_host="osmo@wf-done", local_port=free_port()),
        ])

        async def main() -> dict:
            await manager.start()
            try:
                # The running workflow starts its main, upload, stream and surface tunnels; the ended one never reaches ssh.
                for _ in range(200):
                    running = manager.tunnel_status("aaaaaaaaaaaa")
                    ended = manager.tunnel_status("bbbbbbbbbbbb")
                    if (running["state"] == "connected" and ended["state"] == "reconnecting"
                            and calls.exists() and len(calls.read_text().splitlines()) == 4):
                        return ended
                    await asyncio.sleep(0.05)
                self.fail(f"tunnels did not settle: {running} {ended}")
            finally:
                await manager.stop()

        ended = asyncio.run(main())
        assert "OSMO workflow wf-done is COMPLETED" in ended["last_error"]
        route = asyncio.run(rs.ssh_route("osmo@wf-running"))
        argvs = [json.loads(line) for line in calls.read_text().splitlines()]
        assert all(argv[:len(route.options)] == route.options and argv[-3] == "-L" and argv[-1] == "root@wf-running" for argv in argvs)
        assert sum(argv[-2] == f"127.0.0.1:{running_port}:127.0.0.1:7850" for argv in argvs) == 1

    def test_update_all_without_hub_first_redeploys_each_remote_updates_every_cli_and_restarts_the_hub_last(self) -> None:
        # The order an app from before hub_first gets (Android up to 105). Both remotes are installs on one ssh
        # host, so they may share a home and run one after another.
        order: list[tuple[str, ...]] = []
        timeouts: set[tuple[float, ...]] = set()
        hooks = hub_hooks(hub_running_chat_count=lambda: 2)
        hooks.hub_update_cli.side_effect = lambda backend: order.append(("hub-cli", backend)) or (f"{backend}-hub-9.9", False)
        released = asyncio.Event()

        async def restart(kick: bool = True) -> None:
            order.append(("kick",) if kick else ("restart",))
            if not kick:
                await released.wait()  # holds the job open so the one-job-at-a-time rule can be checked
            return None

        hooks.hub_restart.side_effect = restart
        self.enterContext(mock.patch.object(rs, "HUB_RESTART_DELAY_SECONDS", 0.3))

        async def main() -> None:
            manager, remote, dead, hub_port, close = await hub_with_fake(self.tmp_path, hooks=hooks)
            # Taken before fake_host stubs update_cli for every manager.
            real_update_cli, real_deploy = manager.update_cli, manager._deploy
            self.fake_host(existing_port=7850)

            async def deploy(job, request, redeploy_id, **options):
                order.append(("redeploy", redeploy_id))
                await real_deploy(job, request, redeploy_id, **options)

            async def wait_health(server):
                if server.id == dead.id:
                    # As when a tunnel reconnects for longer than the wait: the deploy fails although its server runs.
                    raise RuntimeError("The remote server did not answer through the tunnel: no response")
                return {"version": "1.2.3"}

            async def update_cli(server, backend, *timeout):
                order.append(("cli", server.id, backend))
                timeouts.add(timeout)
                # The reachable remote answers the real request; the others have no server behind their port.
                return await real_update_cli(server, backend, *timeout)

            probes = mock.AsyncMock(side_effect=lambda server: {"active": ["c1"], "capabilities": {
                "gemini_backend": {"available": True, "version": 1},
            }} if server.id == remote.id else None)
            try:
                async with httpx.AsyncClient(base_url=f"http://127.0.0.1:{hub_port}") as client:
                    with mock.patch.object(manager, "_deploy", deploy), mock.patch.object(manager, "_wait_health", wait_health), \
                            mock.patch.object(manager, "update_cli", update_cli), mock.patch.object(manager, "probe_health", probes):
                        # Without force, the servers whose chats would stop are reported and nothing runs: the hub by
                        # its own count, a remote by its health, an unreachable remote as unknown.
                        blocked = await client.post("/api/admin/remote-servers/update-all", json={})
                        assert blocked.status_code == 200 and blocked.json() == {"running": [
                            {"id": None, "running": 2}, {"id": remote.id, "name": remote.name, "running": 1}, {"id": dead.id, "name": "dead", "running": None},
                        ]}
                        assert order == [] and probes.await_count == 2

                        started = await client.post("/api/admin/remote-servers/update-all", json={"force": True})
                        assert started.status_code == 202, started.text
                        job = manager.jobs[started.json()["job_id"]]
                        while ("restart",) not in order:
                            await asyncio.sleep(0.01)
                        # One job at a time, as for deploys.
                        with self.assertRaises(rs.HTTPException):
                            manager.start_deploy(None, redeploy_id=remote.id)
                        # A client that opens its server list now learns which job to follow.
                        assert (await client.get("/api/admin/remote-servers")).json()["running_job_id"] == job.job_id
                        released.set()
                        with self.assertLogs(rs.logger, "WARNING") as logged:
                            await job.task
                        assert (await client.get("/api/admin/remote-servers")).json()["running_job_id"] is None
                        view = (await client.get(f"/api/admin/remote-servers/deploy/{job.job_id}")).json()
                        # launchd is asked only after the job has ended, so the app reads the finished job first;
                        # until the hub is gone, nothing else starts.
                        assert ("kick",) not in order and manager.hub_restart_pending()
                        await manager._hub_restart
                        assert (await client.post("/api/admin/remote-servers/update-all", json={"force": True})).status_code == 409
            finally:
                await close()
            # Each CLI once per reachable server: inside update-all a redeploy leaves its CLI step to the job,
            # skipping CLIs when both the deploy failed and probe_health confirms the server is unreachable.
            assert order == [
                ("redeploy", remote.id), ("cli", remote.id, "claude"), ("cli", remote.id, "codex"), ("cli", remote.id, "cursor"), ("cli", remote.id, "gemini"),
                ("redeploy", dead.id),
                ("hub-cli", "claude"), ("hub-cli", "codex"), ("hub-cli", "cursor"), ("hub-cli", "gemini"), ("restart",), ("kick",),
            ]
            # With update-all's own wait for a CLI, not a deploy's.
            assert timeouts == {()}
            messages = [entry["message"] for entry in view["log"]]
            assert any(message.startswith(f"{remote.name}: Uploading") for message in messages) and f"{remote.name}: Claude Code claude-2.0" in messages
            assert f"{remote.name}: Installed Codex codex-2.0" in messages
            assert "hub: Codex codex-hub-9.9" in messages
            # The restart line stays the job's last one: an app from before hub_first reads the hub's silence
            # after a line of phase "restart" as the end of the update.
            assert messages[-1] == "Restarting the hub…" and view["phase"] == "restart" and view["done"] and view["restarting"]
            # Each server's lines name it and carry its label apart from the text, for a client that shows every
            # server's progress on its own row; a server's last line says how it ended.
            assert {entry.get("server") for entry in view["log"]} == {remote.id, dead.id, "hub", None}
            assert all(entry["message"].startswith("dead: ") and entry["label"] == "dead" for entry in view["log"] if entry.get("server") == dead.id)
            last = {entry["server"]: (entry["phase"], entry["message"]) for entry in view["log"] if entry.get("server")}
            assert last[remote.id] == ("complete", "osmo: Finished.") and last["hub"] == ("complete", "hub: Finished.")
            assert last[dead.id] == ("failed", "dead: Failed: " + "; ".join(view["results"][dead.id]))
            # A remote's deploy failure is reported without appending a redundant unreachable CLI failure; the hub still restarts.
            assert view["error"] == "dead: The remote server did not answer through the tunnel: no response"
            assert view["results"] == {remote.id: [], "hub": [], dead.id: ["The remote server did not answer through the tunnel: no response"]}
            # The hub restart that follows ends the job: its log keeps what failed.
            assert logged.output == [f"WARNING:agents-server:update-all {job.job_id} ended with failures: {view['error']}"]

        asyncio.run(main())

    def test_update_all_keeps_cli_updates_when_deploy_failed_but_server_is_still_reachable(self) -> None:
        hooks = hub_hooks()
        cli_calls: list[tuple[str, str]] = []

        async def main() -> None:
            manager, remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path, hooks=hooks)
            manager.servers = {remote.id: remote}

            async def failing_deploy(job, request, redeploy_id, **options):
                job.error = "Running work did not finish within 10 minutes; this server was not redeployed."
                job.progress("install", job.error)

            async def update_cli(server, backend, *timeout):
                cli_calls.append((server.id, backend))
                return (f"{backend}-2.0", False)

            probes = mock.AsyncMock(return_value={"active": [], "capabilities": {"gemini_backend": {"available": True, "version": 1}}})
            try:
                async with httpx.AsyncClient(base_url=f"http://127.0.0.1:{hub_port}") as client:
                    with mock.patch.object(manager, "_deploy", failing_deploy), \
                            mock.patch.object(manager, "update_cli", update_cli), \
                            mock.patch.object(manager, "probe_health", probes), \
                            mock.patch.object(rs, "HUB_RESTART_DELAY_SECONDS", 0.0):
                        started = await client.post("/api/admin/remote-servers/update-all", json={"force": True})
                        assert started.status_code == 202, started.text
                        job = manager.jobs[started.json()["job_id"]]
                        await asyncio.wait_for(job.task, 30)
                        if manager._hub_restart is not None:
                            await manager._hub_restart
                        view = (await client.get(f"/api/admin/remote-servers/deploy/{job.job_id}")).json()
            finally:
                await close()
            assert cli_calls == [(remote.id, b) for b in ("claude", "codex", "cursor", "gemini")]
            assert view["results"][remote.id] == ["Running work did not finish within 10 minutes; this server was not redeployed."]

        asyncio.run(main())

    def test_update_all_and_redeploy_cut_over_a_busy_remote_only_when_the_user_confirmed(self) -> None:
        hooks = hub_hooks()

        async def main() -> None:
            manager, remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path, hooks=hooks)
            # The remote's server has running work throughout.
            calls = self.fake_host(existing_port=7850, busy=True)
            manager.servers = {remote.id: remote}

            async def run(path: str, **request) -> rs.DeployJob:
                started = await client.post(f"/api/admin/remote-servers/{path}", **request)
                assert started.status_code == 202, started.text
                job = manager.jobs[started.json()["job_id"]]
                await asyncio.wait_for(job.task, 30)
                return job

            def bootstrap_forced() -> bool:
                return json.loads(calls.read_text().splitlines()[-1])["force"]

            try:
                async with httpx.AsyncClient(base_url=f"http://127.0.0.1:{hub_port}") as client:
                    # Confirmed: the remote is redeployed although it is busy, and the job goes on to the hub restart.
                    job = await run("update-all", json={"force": True})
                    assert bootstrap_forced() and job.error is None and job.restarting, job.log
                    await restart_never_came(manager)
                    assert kicks(hooks) == 1

                    # Not confirmed (the check before the job found nothing running; the work started later): the
                    # remote is reported as not redeployed, and the hub's CLI updates and restart still run.
                    with self.assertLogs(rs.logger, "WARNING"):
                        job = await run("update-all", json={})
                    assert not bootstrap_forced()
                    assert job.error == "osmo: Running work did not finish within 10 minutes; this server was not redeployed.", job.log
                    await restart_never_came(manager)
                    assert job.restarting and kicks(hooks) == 2 and hooks.hub_update_cli.await_count == 8

                    # One server's Redeploy carries the same confirmation; a request without a body (an app from
                    # before the field) waits for the running work as before.
                    job = await run(f"{remote.id}/redeploy", json={"force": True})
                    assert bootstrap_forced() and job.error is None, job.log
                    with self.assertLogs(rs.logger, "WARNING"):
                        job = await run(f"{remote.id}/redeploy")
                    assert not bootstrap_forced() and "this server was not redeployed" in job.error, job.log
            finally:
                await close()

        asyncio.run(main())

    def test_the_question_before_a_deploy_covers_the_work_the_deploy_would_wait_for(self) -> None:
        hooks = hub_hooks()

        def health(active=(), stop_fences=0, **counts) -> dict:
            # As /api/health reports a server's work: remote_deploy_drain.busy reads these counts.
            snapshot = dict.fromkeys(("active_count", "provider_background_count", "restart_blocking_queued_count",
                                      "server_maintenance_count", "mutation_count", "deleting_session_count"), 0)
            snapshot.update({"codex_goals_reconfiguring": False, "active_count": len(active), **counts})
            return {"active": list(active), "claude_stop_fence_count": stop_fences,
                    "capabilities": {"server_restart": {"blocker_snapshot": snapshot}}}

        async def main() -> None:
            manager, remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path, hooks=hooks)
            # The remote's server has work the whole time: its bootstrap waits unless the deploy was confirmed.
            calls = self.fake_host(existing_port=7850, busy=True)
            manager.servers = {remote.id: remote}
            answers: list[dict | None] = []
            try:
                async with httpx.AsyncClient(base_url=f"http://127.0.0.1:{hub_port}") as client:
                    with mock.patch.object(manager, "probe_health", mock.AsyncMock(side_effect=lambda server: answers[0])):
                        async def asked() -> tuple[list, bool | None]:
                            """What the two questions answer: update-all's list, and one server's Redeploy."""
                            status = (await client.get(f"/api/admin/remote-servers/{remote.id}/status")).json()
                            assert status["health"] == answers[0]
                            return await manager.servers_with_running_chats(0), status["deploy_waits"]

                        listed = lambda count: [{"id": remote.id, "name": remote.name, "running": count}]
                        # No running chat, one background agent or shell: the deploy would wait, so both ask.
                        answers[:] = [health(provider_background_count=1)]
                        assert await asked() == (listed(0), True)
                        # The same for the other work the deploy waits for.
                        for work in ({"restart_blocking_queued_count": 1}, {"stop_fences": 1}, {"codex_goals_reconfiguring": True}):
                            answers[:] = [health(**work)]
                            assert await asked() == (listed(0), True), work
                        answers[:] = [health(active=["c1", "c2"], provider_background_count=3)]
                        assert await asked() == (listed(2), True)
                        # Counts the deploy cannot verify would fail it unless it is confirmed.
                        answers[:] = [health(mutation_count=-1)]
                        assert await asked() == (listed(0), True)
                        # An idle server is not asked about; one that does not answer is, as unknown.
                        answers[:] = [health()]
                        assert await asked() == ([], False)
                        answers[:] = [None]
                        assert await asked() == (listed(None), None)
                        # A server from before the counts: its running chats are all that is known.
                        answers[:] = [{"active": ["c1"]}]
                        assert await asked() == (listed(1), True)
                        answers[:] = [{"active": []}]
                        assert await asked() == ([], False)

                        # Update & redeploy all stops at the background work, and once confirmed cuts over.
                        answers[:] = [health(provider_background_count=1)]
                        blocked = await client.post("/api/admin/remote-servers/update-all", json={})
                        assert blocked.status_code == 200 and blocked.json() == {"running": listed(0)} and not manager.jobs
                        started = await client.post("/api/admin/remote-servers/update-all", json={"force": True})
                        assert started.status_code == 202, started.text
                        job = manager.jobs[started.json()["job_id"]]
                        await asyncio.wait_for(job.task, 30)
                    assert json.loads(calls.read_text().splitlines()[-1])["force"] and job.error is None and job.restarting, job.log
            finally:
                await close()

        asyncio.run(main())

    def test_the_hub_restart_route_asks_launchd_and_reports_why_it_cannot(self) -> None:
        hooks = hub_hooks()

        async def main() -> None:
            manager, remote, _, hub_port, close = await hub_with_fake(self.tmp_path, hooks=hooks)
            try:
                async with httpx.AsyncClient(base_url=f"http://127.0.0.1:{hub_port}") as client:
                    # The answer comes first; launchd is asked after the delay, so the app has it before the hub stops.
                    with mock.patch.object(rs, "HUB_RESTART_DELAY_SECONDS", 0.2):
                        started = await client.post("/api/admin/remote-servers/hub/restart")
                        assert started.status_code == 202 and started.json() == {"restarting": True}
                        assert kicks(hooks) == 0 and manager.hub_restart_pending()
                        # Until the hub is gone, a second restart, an update or a deploy would be cut off by the
                        # first: each is refused, during the delay and after launchd was asked.
                        for _ in range(2):
                            for request in ("hub/restart", "update-all", f"{remote.id}/redeploy"):
                                refused = await client.post(f"/api/admin/remote-servers/{request}", json={"force": True, "hub_first": True})
                                assert refused.status_code == 409 and refused.json()["detail"] == "The hub is about to restart; try again when it is back.", request
                            await manager._hub_restart
                        assert kicks(hooks) == 1 and manager.jobs == {}
                    await restart_never_came(manager)
                    hooks.hub_restart.return_value = "This server is not run by launchd, so it cannot restart itself; restart it by hand."
                    refused = await client.post("/api/admin/remote-servers/hub/restart")
                    assert refused.status_code == 409 and refused.json()["detail"] == hooks.hub_restart.return_value
                    # launchctl did not say whether launchd runs the hub: not the same as "it does not".
                    hooks.hub_restart.side_effect = rs.HubRestartUnknown("launchctl did not say whether launchd runs this server (asked twice), so the hub was not restarted.")
                    unknown = await client.post("/api/admin/remote-servers/hub/restart")
                    assert unknown.status_code == 503 and unknown.json()["detail"].startswith("launchctl did not say")
                    hooks.hub_restart.side_effect = None
                    asked = hooks.hub_restart.await_count
                    # A deploy another client started is not cut off.
                    finish = asyncio.Event()
                    deploying = rs.DeployJob(job_id="deploying")
                    deploying.task = asyncio.create_task(finish.wait())
                    manager.jobs[deploying.job_id] = deploying
                    blocked = await client.post("/api/admin/remote-servers/hub/restart")
                    assert blocked.status_code == 409 and "deployment is running" in blocked.json()["detail"]
                    assert hooks.hub_restart.await_count == asked and kicks(hooks) == 1
                    finish.set()
                    await deploying.task
            finally:
                await close()

        asyncio.run(main())

    def test_the_removed_attach_route_answers_older_apps_with_a_reason(self) -> None:
        async def main() -> None:
            manager, _, _, hub_port, close = await hub_with_fake(self.tmp_path)
            try:
                async with httpx.AsyncClient(base_url=f"http://127.0.0.1:{hub_port}") as client:
                    response = await client.post("/api/admin/remote-servers/attach", json={"ssh_host": "mac-a"})
                    assert response.status_code == 410 and "Deploy the server from this hub instead" in response.json()["detail"]
                    assert manager.jobs == {}
            finally:
                await close()

        asyncio.run(main())

    def test_update_all_updates_the_clis_with_the_token_the_redeploy_issued(self) -> None:
        # A redeploy into a directory without an env issues a new token; the CLI update must not send the old one
        # (the fake upstream answers 401 to any token but REMOTE_TOKEN).
        hooks = hub_hooks()
        health_failure = RuntimeError("The remote server did not answer through the tunnel: no response")

        async def main() -> list[str | None]:
            manager, remote, _dead, _hub_port, close = await hub_with_fake(self.tmp_path, hooks=hooks)
            # Taken before fake_host stubs it for every manager. The host's bootstrap issues REMOTE_TOKEN.
            real_update_cli = manager.update_cli
            self.fake_host(existing_port=None)
            errors: list[str | None] = []
            try:
                # The redeploy's own CLI step, then update-all's for a redeploy that failed after it saved the token.
                for failure in (None, health_failure):
                    # Only the reachable remote, holding the token from before its redeploy.
                    manager.servers = {remote.id: remote.model_copy(update={"token": "old-token-" + "o" * 40})}
                    with mock.patch.object(manager, "update_cli", real_update_cli), \
                            mock.patch.object(manager, "_wait_health", mock.AsyncMock(return_value={"version": "1.2.3"}, side_effect=failure)):
                        job = manager.start_update_all(hub_update_cli=hooks.hub_update_cli, hub_restart=hooks.hub_restart)
                        await job.task
                        await restart_never_came(manager)
                    assert f"{remote.name}: Claude Code claude-2.0" in [entry["message"] for entry in job.log], job.log
                    errors.append(job.error)
                return errors
            finally:
                await close()

        assert asyncio.run(main()) == [None, f"osmo: {health_failure}"]

    def test_update_all_cancelled_during_a_remotes_cli_step_ends_as_cancelled(self) -> None:
        hooks = hub_hooks()

        async def main() -> rs.DeployJob:
            manager, remote, _dead, _hub_port, close = await hub_with_fake(self.tmp_path, hooks=hooks)
            self.fake_host(existing_port=7850)
            manager.servers = {remote.id: remote}
            updating = asyncio.Event()

            async def update_cli(server: rs.RemoteServer, backend: str) -> tuple[str, bool]:
                updating.set()
                await asyncio.Event().wait()  # until the job is cancelled

            self.update_cli.side_effect = update_cli
            try:
                job = manager.start_update_all(hub_update_cli=hooks.hub_update_cli, hub_restart=hooks.hub_restart)
                await asyncio.wait_for(updating.wait(), 30)
                assert manager.cancel_job(job.job_id)
                await job.task
                return job
            finally:
                await close()

        job = asyncio.run(main())
        # Unlike a deploy of its own, which stays deployed: the job is cancelled, in the phase it was in, and the
        # only "complete" line is the redeploy's, from before the CLI step.
        assert job.done and job.error == "Update cancelled." and job.phase == "cli" and not job.restarting, job.log
        assert [(entry["phase"], entry["message"]) for entry in job.log[-3:]] == [
            ("complete", "osmo: AgentsServer 1.2.3 is reachable through the hub."),
            ("cli", "osmo: Updating Claude Code…"),
            ("cli", "Update cancelled."),
        ]
        hooks.hub_update_cli.assert_not_awaited()
        hooks.hub_restart.assert_not_awaited()

    def test_update_all_reports_a_hub_that_cannot_restart_itself(self) -> None:
        hooks = hub_hooks(hub_restart=mock.AsyncMock(return_value="not run by launchd"))

        async def main() -> str | None:
            manager, _remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path, hooks=hooks)
            manager.servers.clear()
            try:
                async with httpx.AsyncClient(base_url=f"http://127.0.0.1:{hub_port}") as client:
                    job = manager.jobs[(await client.post("/api/admin/remote-servers/update-all", json={"force": True})).json()["job_id"]]
                    await job.task
                    assert not job.restarting
                    return job.error
            finally:
                await close()

        assert asyncio.run(main()) == "hub: not run by launchd"

    # --- Update & redeploy all with hub_first: the hub restarts first, the next process redeploys the remotes ---

    def hub_process(self, hooks, servers: list[rs.RemoteServer] | None = None, started_at: float | None = None) -> rs.RemoteServerManager:
        """One hub process's manager; each call plays a hub start over the same state directory and registry.

        `started_at`: when that process began (default: now)."""
        state = self.tmp_path / "state"
        (self.tmp_path / "source").mkdir(exist_ok=True)
        if servers is not None:
            rs.save_registry(state / "remote-servers.json", servers)
        self.enterContext(mock.patch.object(rs, "PROCESS_STARTED_AT", time.time() if started_at is None else started_at))
        return rs.RemoteServerManager(state, source_dir=self.tmp_path / "source", manage_tunnels=False, hub_update_cli=hooks.hub_update_cli)

    def stub_deploys(self, behave: Callable | None = None) -> list[str]:
        """Replace each remote's ssh deploy, health probe and CLI update; `behave(job, server_id)` plays one deploy.

        Returns the ids of the servers whose deploy started, in that order."""
        deployed: list[str] = []

        async def deploy(manager, job, request, redeploy_id, **options) -> None:
            deployed.append(redeploy_id)
            # As the real one: it reports its own failure and its own cancellation in its job, and returns.
            try:
                if behave is not None:
                    await behave(job, redeploy_id)
            except asyncio.CancelledError:
                job.error = "Deployment cancelled."
            except RuntimeError as exc:
                job.error = str(exc)
            if job.error:
                job.progress(job.phase, job.error)
            job.done = True

        self.enterContext(mock.patch.object(rs.RemoteServerManager, "_deploy", deploy))
        self.enterContext(mock.patch.object(rs.RemoteServerManager, "probe_health", mock.AsyncMock(return_value=None)))
        self.enterContext(mock.patch.object(rs.RemoteServerManager, "update_cli", mock.AsyncMock(return_value=("2.0", False))))
        return deployed

    def update_all_record(self) -> dict:
        return json.loads((self.tmp_path / "state" / "update-all.json").read_text())["jobs"][0]

    async def restarted_hub(
        self,
        hooks,
        servers: list[rs.RemoteServer],
        age: float = 1.0,
        ready: float | None = None,
        *,
        pin_targets: bool = True,
    ) -> rs.RemoteServerManager:
        """A hub process that begins `age` seconds after an update-all (job "job1") asked for the restart.

        `ready`: how long after the request it is ready to go on with the job (default: when it begins)."""
        asked = rs.DeployJob(job_id="job1", log_limit=5000)
        asked.progress("hub-restart", "Restarting the hub…")
        requested_at = time.time() - (age if ready is None else ready)
        targets = ([{"id": s.id, "ssh_host": s.ssh_host, "install_dir": s.install_dir} for s in servers]
                   if pin_targets else None)
        self.hub_process(hooks, servers)._save_update_all(asked, "restart", True, requested_at, targets)
        hub = self.hub_process(hooks, started_at=requested_at + age)
        await hub.start()
        return hub

    def test_update_all_hub_first_restarts_the_hub_and_the_next_process_redeploys_the_remotes_at_once(self) -> None:
        hooks = hub_hooks()
        # Two ssh hosts: nothing says that these two could share a home.
        first, second = make_server(), make_server(id="bbbbbbbbbbbb", name="second", ssh_host="other_host", local_port=7852)
        release = asyncio.Event()
        states: list[str] = []
        record = self.tmp_path / "state" / "update-all.json"
        seen_by_launchd: list[tuple[bool, str | None]] = []

        async def restart(kick: bool = True) -> None:
            # What is on disk when the hub is asked whether it can restart, and when launchd is asked to do it.
            seen_by_launchd.append((kick, self.update_all_record()["state"] if record.exists() else None))

        hooks.hub_restart.side_effect = restart

        async def deploy(job: rs.DeployJob, server_id: str) -> None:
            states.append(self.update_all_record()["state"])
            job.progress("install", "Installing")
            await release.wait()

        deployed = self.stub_deploys(deploy)

        async def main() -> None:
            old = self.hub_process(hooks, [first, second])
            await old.start()
            job = old.start_update_all(hub_update_cli=hooks.hub_update_cli, hub_restart=hooks.hub_restart, force=True, hub_first=True)
            await until(lambda: kicks(hooks), "the restart request")
            # The record was written before launchd was asked: the process it starts has to find it.
            assert seen_by_launchd == [(False, None), (True, "restart")]
            # The process that asked for the restart waits to be stopped. It has deployed nothing and updated no
            # CLI, and the record the next process needs is private and without a token.
            saved = self.update_all_record()
            assert stat.S_IMODE(record.stat().st_mode) == 0o600 and REMOTE_TOKEN not in record.read_text()
            assert (saved["job_id"], saved["state"], saved["force"]) == (job.job_id, "restart", True)
            assert [entry["message"] for entry in saved["log"]] == ["Restarting the hub…"]
            assert not job.done and job.phase == "hub-restart" and old.job_running() and deployed == []
            hooks.hub_update_cli.assert_not_awaited()
            # launchd stops it. The stop cancels the job, which leaves the record as it is: the next process needs it.
            await old.stop()
            await job.task
            assert job.done and self.update_all_record() == saved

            new = self.hub_process(hooks)
            await new.start()
            continued = new.jobs[job.job_id]
            await until(lambda: len(deployed) == 2 and hooks.hub_update_cli.await_count == 4, "both deploys and the hub's CLI updates beside them")
            # Both remotes' deploys run, and the hub's four CLIs have updated beside them, after the record
            # went to the state from which no process goes on with it again.
            assert deployed == [first.id, second.id] and states == ["remotes", "remotes"]
            assert not continued.done and new.job_running() and continued.results == {"hub": []}
            release.set()
            await asyncio.wait_for(continued.task, 30)
            view = continued.view(None)
            # One job across the restart: the id the client polls, with the lines from before it.
            assert view["job_id"] == job.job_id and view["done"] and view["error"] is None and not view["restarting"]
            assert view["results"] == {"hub": [], first.id: [], second.id: []}
            messages = [(entry.get("server"), entry["message"]) for entry in view["log"]]
            assert messages[:2] == [(None, "Restarting the hub…"), (None, "The hub restarted.")]
            assert {(first.id, "osmo: Installing"), (second.id, "second: Installing"), ("hub", "hub: Codex codex-hub-9.9"),
                    (first.id, "osmo: Finished."), (second.id, "second: Finished."), ("hub", "hub: Finished.")} <= set(messages)
            # Only the first process asked launchd for a restart.
            assert kicks(hooks) == 1 and self.update_all_record()["state"] == "done"
            await new.stop()

            # A later hub start: the finished job is still readable, and nothing is deployed again.
            later = self.hub_process(hooks)
            await later.start()
            assert later.jobs[job.job_id].view(None) == view and not later.job_running() and len(deployed) == 2
            await later.stop()

        asyncio.run(main())

    def test_a_hub_start_goes_on_with_an_update_all_only_in_time_and_only_once(self) -> None:
        hooks = hub_hooks()
        server = make_server()

        async def never_ends(job: rs.DeployJob, server_id: str) -> None:
            await asyncio.Event().wait()

        deployed = self.stub_deploys(never_ends)

        async def main() -> None:
            # A process that began after the limit, and one that began before the request (the clock went back):
            # the job ends as failed and the remotes are left alone.
            for age, shown in ((rs.UPDATE_ALL_RESTART_SECONDS + 1, "191"), (-30.0, "-30")):
                with self.assertLogs(rs.logger, "WARNING"):
                    hub = await self.restarted_hub(hooks, [server], age)
                job = hub.jobs["job1"]
                assert job.done and job.task is None and not hub.job_running() and deployed == []
                assert job.error == (f"The hub came back too late (its new process started {shown} s after the restart was asked for; "
                                     "the limit is 190 s), so the remote servers were not redeployed. Start the update again."), job.error
                assert [entry["message"] for entry in job.log] == ["Restarting the hub…", job.error]
                # The record is finished too: no later process, whenever it begins, goes on with it.
                assert self.update_all_record()["state"] == "done"
                await hub.stop()
                again = self.hub_process(hooks, started_at=self.update_all_record()["restart_requested_at"] + 1)
                await again.start()
                assert again.jobs["job1"].error == job.error and not again.job_running() and deployed == []
                await again.stop()

            # In time: the job goes on. The hub then stops in the middle of the redeploys (a crash, or a restart
            # for another reason), and the next start does not deploy again.
            hub = await self.restarted_hub(hooks, [server], age=rs.UPDATE_ALL_RESTART_SECONDS - 20)
            await until(lambda: deployed, "the continued job's deploy")
            assert hub.job_running() and self.update_all_record()["state"] == "remotes"
            await hub.stop()
            await hub.jobs["job1"].task
            assert self.update_all_record()["state"] == "remotes"
            for _ in range(2):
                with self.assertLogs(rs.logger, "WARNING") if self.update_all_record()["state"] != "done" else contextlib.nullcontext():
                    again = self.hub_process(hooks)
                    await again.start()
                assert again.jobs["job1"].done and not again.job_running() and deployed == [server.id]
                assert again.jobs["job1"].error == "The hub stopped while it was redeploying the remote servers. Start the update again to finish it."
                assert self.update_all_record()["state"] == "done"
                await again.stop()

        asyncio.run(main())

    def test_a_hub_that_loads_slowly_still_goes_on_with_the_update_all_but_not_one_whose_start_hangs(self) -> None:
        hooks = hub_hooks()
        server = make_server()
        deployed = self.stub_deploys()

        async def main() -> None:
            # The new process began 10 s after the request, and loading its chats took until 250 s after it, past
            # the limit for the process's start: what counts for that limit is when the process began.
            hub = await self.restarted_hub(hooks, [server], age=10, ready=250)
            await asyncio.wait_for(hub.jobs["job1"].task, 30)
            assert deployed == [server.id] and hub.jobs["job1"].error is None and self.update_all_record()["state"] == "done"
            await hub.stop()

            # A start that hangs is another matter: with `force` the redeploys would stop chats that began on
            # the remotes long after the user's confirmation. Past the second limit the remotes are left alone.
            with self.assertLogs(rs.logger, "WARNING"):
                hub = await self.restarted_hub(hooks, [server], age=10, ready=rs.UPDATE_ALL_READY_SECONDS + 1)
            job = hub.jobs["job1"]
            assert job.done and job.task is None and not hub.job_running() and deployed == [server.id]
            assert job.error == ("The hub came back too late (it was ready 301 s after the restart was asked for; the limit is 300 s), "
                                 "so the remote servers were not redeployed. Start the update again."), job.error
            assert self.update_all_record()["state"] == "done"
            await hub.stop()

        asyncio.run(main())

    def test_the_restart_limit_covers_the_stopping_hubs_own_bounds(self) -> None:
        # The limit is derived from agent_server's shutdown budget, which this module cannot import: pin the sum.
        source = (Path(rs.__file__).parent / "agent_server.py").read_text("utf-8")
        value = lambda name: float(re.search(rf"^{name} = ([0-9.]+)$", source, re.M).group(1))  # noqa: E731
        stop = value("MAX_UVICORN_GRACEFUL_SHUTDOWN_SECONDS") + value("SERVER_SHUTDOWN_PHASE_COUNT") * value("SERVER_SHUTDOWN_PHASE_TIMEOUT_SECONDS") + 5
        assert stop == 165 and rs.UPDATE_ALL_RESTART_SECONDS == HUB_RESTART_DELAY_SECONDS + stop + 20
        # The second limit leaves the new process time to load, and is what the apps wait for an answer.
        assert rs.UPDATE_ALL_READY_SECONDS == rs.UPDATE_ALL_RESTART_SECONDS + 110 == 300

    def test_only_a_hub_reads_the_update_all_record_and_an_unreadable_one_does_not_stop_its_start(self) -> None:
        hooks = hub_hooks()
        deployed = self.stub_deploys()
        record = self.tmp_path / "state" / "update-all.json"

        async def main() -> None:
            # The SSH forward service is a manager without the hub's CLI update: it leaves the record alone.
            hub = await self.restarted_hub(hub_hooks(hub_update_cli=None), [make_server()])
            assert hub.jobs == {} and self.update_all_record()["state"] == "restart" and deployed == []
            await hub.stop()
            # Read strictly. A record edited by hand is unreadable, not a forced redeploy: "false" is a true
            # value, and neither a text nor a truth value is a time.
            good = self.update_all_record()
            edited = [json.dumps({"version": 1, "jobs": [{**good, **change}]}) for change in (
                {"force": "false"}, {"force": 1}, {"restart_requested_at": str(good["restart_requested_at"])}, {"restart_requested_at": True},
                {"state": "restarting"}, {"job_id": 7}, {"log": {}}, {"results": []}, {"error": 0},
                {"targets": "all"}, {"targets": [{}]}, {"targets": [{"id": "a", "ssh_host": "b", "install_dir": 1}]},
            )]
            for content in ("{", '{"version": 1, "jobs": []}', '{"version": 1, "jobs": [{"job_id": "job1", "state": "restart"}]}', *edited):
                record.write_text(content)
                hub = self.hub_process(hooks)
                with self.assertLogs(rs.logger, "WARNING") as logged:
                    await hub.start()
                assert hub.jobs == {} and deployed == [] and "ignoring the update-all record" in logged.output[0], content
                await hub.stop()
            # The same record as it was written goes on.
            record.write_text(json.dumps({"version": 1, "jobs": [good]}))
            hub = self.hub_process(hooks)
            await hub.start()
            await asyncio.wait_for(hub.jobs["job1"].task, 30)
            assert len(deployed) == 1
            await hub.stop()

        asyncio.run(main())

    def test_the_process_that_asked_for_the_hubs_restart_never_redeploys_the_remotes(self) -> None:
        hooks = hub_hooks()
        deployed = self.stub_deploys()

        async def main() -> None:
            hub = self.hub_process(hooks, [make_server()])
            await hub.start()
            # launchd took the request, and the restart does not come (a kickstart that failed).
            with mock.patch.object(rs, "UPDATE_ALL_RESTART_SECONDS", 0.05), self.assertLogs(rs.logger, "WARNING"):
                job = hub.start_update_all(hub_update_cli=hooks.hub_update_cli, hub_restart=hooks.hub_restart, force=True, hub_first=True)
                await job.task
            assert job.error == "The hub did not restart within 0.05 s, so the remote servers were not redeployed." and deployed == []
            assert self.update_all_record()["state"] == "done" and kicks(hooks) == 1
            await hub.stop()

            # A restart that comes after all finds a finished job and deploys nothing.
            late = self.hub_process(hooks)
            await late.start()
            assert late.jobs[job.job_id].error == job.error and not late.job_running() and deployed == []
            hooks.hub_update_cli.assert_not_awaited()
            await late.stop()

        asyncio.run(main())

    def test_a_cancel_before_launchd_is_asked_calls_the_hubs_restart_off(self) -> None:
        hooks = hub_hooks()
        deployed = self.stub_deploys()

        async def main() -> None:
            hub = self.hub_process(hooks, [make_server()])
            await hub.start()
            start = lambda: hub.start_update_all(hub_update_cli=hooks.hub_update_cli, hub_restart=hooks.hub_restart, force=True, hub_first=True)  # noqa: E731
            # Cancelled within the delay: launchd is never asked, so the hub (and with `force` its running
            # chats) is left alone by an update nobody wants any more.
            with mock.patch.object(rs, "HUB_RESTART_DELAY_SECONDS", 30):
                job = start()
                await until(lambda: (self.tmp_path / "state" / "update-all.json").exists(), "the record")
                assert self.update_all_record()["state"] == "restart" and kicks(hooks) == 0
                assert hub.cancel_job(job.job_id)
                await job.task
            assert job.error == "Update cancelled." and kicks(hooks) == 0 and not hub.hub_restart_pending()
            assert (self.update_all_record()["state"], self.update_all_record()["error"]) == ("done", "Update cancelled.")

            # Started again right away: this update's restart is the only one launchd is asked for. The process
            # launchd starts for it is therefore not stopped by a restart left over from the cancelled update.
            job = start()
            await until(lambda: kicks(hooks) == 1, "the restart request")
            assert self.update_all_record()["job_id"] == job.job_id and self.update_all_record()["state"] == "restart"
            # Cancelled now, the restart cannot be called back: the job says so, and nothing else may start
            # until the hub is gone.
            assert hub.cancel_job(job.job_id)
            await job.task
            assert job.error == "Update cancelled. The hub's restart had been asked for and still happens; no remote server was redeployed."
            assert kicks(hooks) == 1 and hub.hub_restart_pending() and deployed == []
            with self.assertRaises(rs.HTTPException) as refused:
                start()
            assert refused.exception.detail == "The hub is about to restart; try again when it is back."
            await hub.stop()

            # The restart comes: the cancelled job is finished and is not continued.
            late = self.hub_process(hooks)
            await late.start()
            assert late.jobs[job.job_id].error == job.error and not late.job_running() and deployed == []
            await late.stop()

        asyncio.run(main())

    def test_update_all_hub_first_on_a_hub_that_cannot_restart_itself_redeploys_the_remotes_in_the_same_process(self) -> None:
        reason = "This server is not run by launchd, so it cannot restart itself; restart it by hand."
        hooks = hub_hooks(hub_restart=mock.AsyncMock(return_value=reason))
        server = make_server()
        states: list[str] = []

        async def deploy(job: rs.DeployJob, server_id: str) -> None:
            states.append(self.update_all_record()["state"])

        deployed = self.stub_deploys(deploy)

        async def main() -> None:
            hub = self.hub_process(hooks, [server])
            await hub.start()
            with self.assertLogs(rs.logger, "WARNING"):
                job = hub.start_update_all(hub_update_cli=hooks.hub_update_cli, hub_restart=hooks.hub_restart, force=True, hub_first=True)
                await job.task
            # The remotes are redeployed and every CLI updated; the error says that the hub was not restarted.
            assert deployed == [server.id] and states == ["remotes"] and hooks.hub_update_cli.await_count == 4 and kicks(hooks) == 0
            assert job.error == f"hub: {reason}" and job.results == {"hub": [reason], server.id: []} and not job.restarting
            lines = [(entry["phase"], entry["message"]) for entry in job.log]
            assert ("hub-restart", f"{reason} The remote servers are redeployed without it.") in lines and ("failed", f"hub: Failed: {reason}") in lines
            await hub.stop()
            # Restarted by hand afterwards: the job is finished, not continued.
            later = self.hub_process(hooks)
            await later.start()
            assert later.jobs[job.job_id].error == job.error and not later.job_running() and deployed == [server.id]
            await later.stop()

        asyncio.run(main())

    def test_update_all_changes_nothing_when_launchctl_does_not_say_whether_the_hub_can_restart(self) -> None:
        unknown = rs.HubRestartUnknown("launchctl did not say whether launchd runs this server (asked twice), so the hub was not restarted.")
        deployed = self.stub_deploys()

        async def main() -> None:
            # Not knowing is not "this hub cannot restart itself": with hub_first nothing is redeployed from
            # the old process.
            for answers in ([unknown],):
                hooks = hub_hooks(hub_restart=mock.AsyncMock(side_effect=answers))
                hub = self.hub_process(hooks, [make_server()])
                await hub.start()
                with self.assertLogs(rs.logger, "WARNING"):
                    job = hub.start_update_all(hub_update_cli=hooks.hub_update_cli, hub_restart=hooks.hub_restart, force=True, hub_first=True)
                    await job.task
                assert job.error == f"{unknown} No remote server was redeployed; start the update again." and deployed == []
                hooks.hub_update_cli.assert_not_awaited()
                assert not hub.hub_restart_pending() and job.results == {}
                await hub.stop()
                # No later start goes on with it.
                later = self.hub_process(hooks)
                await later.start()
                assert not later.job_running() and deployed == []
                await later.stop()

            # Without hub_first the restart is the last step: the remotes and the CLIs are done, and the hub's
            # result says that it was not restarted.
            hooks = hub_hooks(hub_restart=mock.AsyncMock(side_effect=unknown))
            hub = self.hub_process(hooks, [make_server()])
            await hub.start()
            with self.assertLogs(rs.logger, "WARNING"):
                job = hub.start_update_all(hub_update_cli=hooks.hub_update_cli, hub_restart=hooks.hub_restart, force=True)
                await job.task
            assert job.error == f"hub: {unknown}" and not job.restarting and len(deployed) == 1 and not hub.hub_restart_pending()
            await hub.stop()

        asyncio.run(main())

    def test_update_all_runs_remotes_that_can_share_a_home_one_after_another_and_the_groups_at_once(self) -> None:
        # The hub's environment names /lustre/me as the home of every oci@ target: a deploy uses it as HOME for any
        # install directly in it, whatever the directory is called.
        os.environ["AGENTSDOCK_OCI_HOME"] = "/lustre/me"
        servers = [
            # A target's own directory in that home.
            make_server(name="own", ssh_host="oci@gb-1", install_dir="/lustre/me/.agentsdock-server-gb-1"),
            # Another target, a directory of the user's choice in the same home: the same HOME.
            make_server(id="bbbbbbbbbbbb", name="chosen", ssh_host="oci@gb-9", install_dir="/lustre/me/second"),
            # Moved to a new workflow with its directory kept, in a home the environment does not name (the
            # probe's search found it once): the directory's name still says that its parent is a home.
            make_server(id="cccccccccccc", name="moved", ssh_host="osmo@wf-new", install_dir="/nfs/me/.agentsdock-server-wf-old"),
            # Its neighbour in that home.
            make_server(id="dddddddddddd", name="neighbour", ssh_host="osmo@wf-2", install_dir="/nfs/me/.agentsdock-server-wf-2"),
            # The first host again, with an install in the second home: it links the two homes into one group.
            make_server(id="eeeeeeeeeeee", name="link", ssh_host="oci@gb-1", install_dir="/nfs/me/.agentsdock-server-gb-1"),
            # The first host once more, in a directory that is in no home: one ssh host is one group.
            make_server(id="ffffffffffff", name="custom", ssh_host="oci@gb-1", install_dir="/data/custom"),
            # Nothing in common with any of them.
            make_server(id="aaaaaaaaaaaa", name="alone", ssh_host="far"),
        ]
        own, chosen, moved, neighbour, link, custom, alone = servers
        events: list[tuple[str, str]] = []
        together = asyncio.Barrier(2)
        hooks = hub_hooks()

        async def deploy(job: rs.DeployJob, server_id: str) -> None:
            events.append(("start", server_id))
            if server_id in (own.id, alone.id):
                # Passes only when the first remote of both groups is in its deploy at the same time.
                await asyncio.wait_for(together.wait(), 30)
            if server_id == neighbour.id:
                await asyncio.Event().wait()  # hangs until the job is cancelled
            events.append(("end", server_id))

        deployed = self.stub_deploys(deploy)

        async def main() -> None:
            hub = await self.restarted_hub(hooks, servers)
            job = hub.jobs["job1"]
            await until(lambda: neighbour.id in deployed and alone.id in job.results, "the group to reach the remote that hangs")
            # One group of six, in the registry's order, each beginning when the one before it has ended, CLI
            # updates included; the seventh server ran beside them and has ended.
            assert deployed == [own.id, alone.id, chosen.id, moved.id, neighbour.id] or deployed == [own.id, chosen.id, alone.id, moved.id, neighbour.id], deployed
            group = [server.id for server in (own, chosen, moved, neighbour)]
            assert [event for event in events if event[1] in group] == [
                ("start", own.id), ("end", own.id), ("start", chosen.id), ("end", chosen.id), ("start", moved.id), ("end", moved.id), ("start", neighbour.id)]
            calls = [call.args[0].id for call in rs.RemoteServerManager.update_cli.await_args_list if call.args[0].id in group]
            assert calls == [own.id] * 3 + [chosen.id] * 3 + [moved.id] * 3
            assert set(job.results) == {own.id, chosen.id, moved.id, alone.id, "hub"} and not job.done
            # The remote that hangs holds only the ones after it in its group.
            await asyncio.sleep(0.2)
            assert link.id not in deployed and custom.id not in deployed
            assert hub.cancel_job(job.job_id)
            await asyncio.wait_for(job.task, 30)
            assert job.error == "Update cancelled." and link.id not in deployed and custom.id not in deployed
            assert [entry["message"] for entry in job.log[-2:]] == ["neighbour: Deployment cancelled.", "Update cancelled."]
            assert (self.update_all_record()["state"], self.update_all_record()["error"]) == ("done", "Update cancelled.")
            await hub.stop()

        asyncio.run(main())

    def test_a_hub_restart_that_fails_when_launchd_is_asked_is_reported_and_not_pending(self) -> None:
        deployed = self.stub_deploys()
        # A delay, so that what the caller sees before launchd is asked can be told from what it sees after.
        self.enterContext(mock.patch.object(rs, "HUB_RESTART_DELAY_SECONDS", 0.2))

        async def main() -> None:
            # The question whether the hub can restart was answered with yes; 5 s later launchd cannot be asked.
            for failure in (rs.HubRestartUnknown("launchctl did not say whether launchd runs this server (asked twice), so the hub was not restarted."),
                            OSError("[Errno 35] Resource temporarily unavailable: '/bin/launchctl'")):
                reason = str(failure)

                async def restart(kick: bool = True) -> None:
                    if kick:
                        raise failure

                hooks = hub_hooks(hub_restart=mock.AsyncMock(side_effect=restart))
                deployed.clear()

                # The hub restarts first: the job ends before anything is redeployed, and no later start goes on.
                hub = self.hub_process(hooks, [make_server()])
                await hub.start()
                with self.assertLogs(rs.logger, "WARNING"):
                    job = hub.start_update_all(hub_update_cli=hooks.hub_update_cli, hub_restart=hooks.hub_restart, force=True, hub_first=True)
                    await job.task
                assert job.error == f"{reason} No remote server was redeployed; start the update again." and deployed == []
                assert self.update_all_record()["state"] == "done" and not hub.hub_restart_pending() and kicks(hooks) == 1

                # The hub restarts last: the job has ended with "Restarting the hub…" when the restart fails. Its
                # view is corrected for a client that reads it again, the hub's log says so, and nothing is
                # held back for a restart that does not come.
                job = hub.start_update_all(hub_update_cli=hooks.hub_update_cli, hub_restart=hooks.hub_restart, force=True)
                await job.task
                assert job.done and job.restarting and job.error is None and hub.hub_restart_pending()
                with self.assertLogs(rs.logger, "WARNING") as logged:
                    await hub._hub_restart
                assert logged.output == [f"WARNING:agents-server:the hub's restart was not asked for: {reason}"]
                assert not job.restarting and job.error == f"hub: {reason}" and job.results["hub"] == [reason]
                assert (job.log[-1]["phase"], job.log[-1]["message"]) == ("restart", reason) and not hub.hub_restart_pending()
                await hub.stop()

                # The hub's own Restart: the route has answered 202; the log has the reason, and the next
                # request is taken again.
                manager, _remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path / "route", hooks=hooks)
                try:
                    async with httpx.AsyncClient(base_url=f"http://127.0.0.1:{hub_port}") as client:
                        assert (await client.post("/api/admin/remote-servers/hub/restart")).status_code == 202
                        with self.assertLogs(rs.logger, "WARNING") as logged:
                            await manager._hub_restart
                        assert logged.output == [f"WARNING:agents-server:the hub's restart was not asked for: {reason}"]
                        assert not manager.hub_restart_pending()
                        assert (await client.post("/api/admin/remote-servers/hub/restart")).status_code == 202
                        with self.assertLogs(rs.logger, "WARNING"):
                            await manager._hub_restart
                finally:
                    await close()

        asyncio.run(main())

    def test_update_all_error_names_every_server_that_failed_and_one_failure_holds_no_other_server(self) -> None:
        fine, failing = make_server(), make_server(id="bbbbbbbbbbbb", name="failing", ssh_host="host-b", local_port=7852)
        broken, after_broken = make_server(id="cccccccccccc", name="broken", ssh_host="host-c"), make_server(id="dddddddddddd", name="after", ssh_host="host-c")

        async def hub_update_cli(backend: str) -> tuple[str, bool]:
            if backend == "codex":
                raise RuntimeError("no network")
            return f"{backend}-hub-9.9", False

        hooks = hub_hooks(hub_update_cli=hub_update_cli)

        async def deploy(job: rs.DeployJob, server_id: str) -> None:
            if server_id == failing.id:
                raise RuntimeError("Permission denied (publickey).")

        deployed = self.stub_deploys(deploy)

        async def probe_health(server: rs.RemoteServer) -> None:
            if server.id == broken.id:
                raise ValueError("bad health")  # outside what a deploy and a CLI step report themselves

        self.enterContext(mock.patch.object(rs.RemoteServerManager, "probe_health", mock.AsyncMock(side_effect=probe_health)))

        async def main() -> None:
            with self.assertLogs(rs.logger, "WARNING"):
                hub = await self.restarted_hub(hooks, [fine, failing, broken, after_broken])
                job = hub.jobs["job1"]
                await asyncio.wait_for(job.task, 30)
            # Each failure is with its own server, in the registry's order, the hub last; a server whose part
            # raised outside what a deploy and a CLI step report themselves is one of them, and the remote
            # after it in its group still got its turn.
            assert deployed == [fine.id, failing.id, broken.id, after_broken.id]
            assert job.error == "failing: Permission denied (publickey).; broken: bad health; hub: Codex: no network"
            assert job.results == {fine.id: [], failing.id: ["Permission denied (publickey)."], broken.id: ["bad health"], after_broken.id: [], "hub": ["Codex: no network"]}
            last = {entry["server"]: entry["message"] for entry in job.log if entry.get("server")}
            assert last == {fine.id: "osmo: Finished.", failing.id: "failing: Failed: Permission denied (publickey).", broken.id: "broken: Failed: bad health",
                            after_broken.id: "after: Finished.", "hub": "hub: Failed: Codex: no network"}
            assert self.update_all_record()["error"] == job.error and self.update_all_record()["results"] == job.results
            await hub.stop()

        asyncio.run(main())

    def test_update_all_hub_first_over_http_keeps_the_one_job_rule_while_the_restart_is_awaited(self) -> None:
        hooks = hub_hooks()

        async def main() -> None:
            manager, remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path, hooks=hooks)
            # An app reads this before it words its question.
            assert rs.capability(manager)["update_all_hub_first"] is True
            try:
                async with httpx.AsyncClient(base_url=f"http://127.0.0.1:{hub_port}") as client:
                    started = await client.post("/api/admin/remote-servers/update-all", json={"force": True, "hub_first": True})
                    assert started.status_code == 202, started.text
                    job_id = started.json()["job_id"]
                    await until(lambda: kicks(hooks), "the restart request")
                    assert (await client.get("/api/admin/remote-servers")).json()["running_job_id"] == job_id
                    # No second restart request, update or redeploy beside it.
                    assert (await client.post("/api/admin/remote-servers/hub/restart")).status_code == 409
                    assert (await client.post("/api/admin/remote-servers/update-all", json={"force": True, "hub_first": True})).status_code == 409
                    assert (await client.post(f"/api/admin/remote-servers/{remote.id}/redeploy")).status_code == 409
                    assert kicks(hooks) == 1
                    view = (await client.get(f"/api/admin/remote-servers/deploy/{job_id}")).json()
                    # "hub-restart", not the "restart" an earlier app reads as the end of the update.
                    assert (view["phase"], view["done"], view["restarting"], view["results"]) == ("hub-restart", False, False, {})
                    assert (await client.post(f"/api/admin/remote-servers/deploy/{job_id}/cancel")).json() == {"cancelled": True}
                    await manager.jobs[job_id].task
                    view = (await client.get(f"/api/admin/remote-servers/deploy/{job_id}")).json()
                    assert view["done"] and view["error"].startswith("Update cancelled. The hub's restart had been asked for")
            finally:
                await close()

        asyncio.run(main())

    def test_update_all_bootstraps_two_hosts_at_once_from_one_archive_and_keeps_tokens_out_of_its_record(self) -> None:
        reason = "This server is not run by launchd, so it cannot restart itself; restart it by hand."
        hooks = hub_hooks(hub_restart=mock.AsyncMock(return_value=reason))
        claude_token = "sk-ant-oat01-" + "t" * 40
        self.enterContext(mock.patch.dict(os.environ, {"CLAUDE_CODE_OAUTH_TOKEN": claude_token}))

        async def main() -> None:
            manager, remote, dead, _hub_port, close = await hub_with_fake(self.tmp_path, hooks=hooks)
            # The fake probe reports the same home on both hosts. Independent installs need distinct paths.
            manager.servers[dead.id] = dead = dead.model_copy(update={
                "ssh_host": "osmo_9001", "install_dir": "/mnt/lustre/second/.agentsdock-server",
            })
            calls = self.fake_host(existing_port=7850)
            both = asyncio.Barrier(2)
            marked: list[list[str]] = []
            run_ssh = manager._run_ssh

            async def held_run_ssh(job, route, args, **kwargs):
                if args[-1] == "restart":  # a bootstrap: held until the other host's is marked too
                    await asyncio.wait_for(both.wait(), 30)
                    marked.append(sorted(manager._bootstrapping))
                return await run_ssh(job, route, args, **kwargs)

            try:
                with mock.patch.object(manager, "_run_ssh", held_run_ssh), \
                        mock.patch.object(rs, "build_source_tarball", wraps=rs.build_source_tarball) as build, self.assertLogs(rs.logger, "WARNING"):
                    job = manager.start_update_all(hub_update_cli=hooks.hub_update_cli, hub_restart=hooks.hub_restart, force=True, hub_first=True)
                    await asyncio.wait_for(job.task, 60)
                assert job.error == f"hub: {reason}" and job.results == {remote.id: [], dead.id: [], "hub": [reason]}, job.log
                # Both bootstraps were marked at the same time (a revive of either install is refused), and the mark is gone.
                assert marked == [[remote.ssh_host, dead.ssh_host]] * 2 and manager._bootstrapping == []
                assert build.call_count == 1
                assert sum(1 for line in calls.read_text().splitlines() if (json.loads(line)["tail"] or [None])[-1] == "restart") == 2
                # The record after real deploys went through the job's log: private, and with neither the
                # remotes' token (the bootstrap's result line carries it) nor the hub's Claude token (the
                # bootstrap's first input line).
                record = self.tmp_path / "update-all.json"
                saved = record.read_text()
                assert stat.S_IMODE(record.stat().st_mode) == 0o600 and REMOTE_TOKEN not in saved and claude_token not in saved
                lines = [entry["message"] for entry in json.loads(saved)["jobs"][0]["log"]]
                assert "osmo: Starting AgentsServer on port 7850" in lines and "dead: Finished." in lines
            finally:
                await close()

        asyncio.run(main())

    def test_update_all_goes_on_when_its_archive_cannot_be_built(self) -> None:
        hooks = hub_hooks()

        async def main() -> None:
            manager, remote, dead, _hub_port, close = await hub_with_fake(self.tmp_path, hooks=hooks)
            self.fake_host(existing_port=7850)
            manager.servers = {remote.id: remote}
            try:
                # As before the archive was built once: each remote fails with the reason, and the job still
                # updates the hub's CLIs and restarts the hub.
                with mock.patch.object(rs, "build_source_tarball", side_effect=OSError("No space left on device")), self.assertLogs(rs.logger, "WARNING"):
                    job = manager.start_update_all(hub_update_cli=hooks.hub_update_cli, hub_restart=hooks.hub_restart, force=True)
                    await asyncio.wait_for(job.task, 60)
                assert job.error == "osmo: No space left on device" and job.restarting and hooks.hub_update_cli.await_count == 4
                await manager._hub_restart
                assert kicks(hooks) == 1
            finally:
                await close()

        asyncio.run(main())

    def test_update_all_hub_first_force_does_not_expand_to_remotes_added_or_retargeted_after_confirmation(self) -> None:
        hooks = hub_hooks()
        confirmed = make_server(id="aaaaaaaaaaaa", name="confirmed", ssh_host="host-a", install_dir="/opt/a", local_port=7851)
        retargeted = make_server(id="cccccccccccc", name="retargeted", ssh_host="host-c", install_dir="/opt/c", local_port=7853)
        calls: list[tuple[str | None, bool]] = []

        async def record_deploy(manager, job, request, redeploy_id, *, force=False, **options) -> None:
            calls.append((redeploy_id, force))
            job.done = True

        self.enterContext(mock.patch.object(rs.RemoteServerManager, "_deploy", record_deploy))
        self.enterContext(mock.patch.object(rs.RemoteServerManager, "probe_health", mock.AsyncMock(return_value=None)))
        self.enterContext(mock.patch.object(rs.RemoteServerManager, "update_cli", mock.AsyncMock(return_value=("2.0", False))))

        async def main() -> None:
            old = self.hub_process(hooks, [confirmed, retargeted])
            await old.start()
            job = old.start_update_all(hub_update_cli=hooks.hub_update_cli, hub_restart=hooks.hub_restart, force=True, hub_first=True)
            await until(lambda: kicks(hooks), "the restart request")
            # A remote added after confirmation (during restart delay) must not receive force=True or join the batch.
            added = await old.add(rs.RemoteServerCreate(
                name="added-late", ssh_host="host-b", install_dir="/opt/b", remote_port=7850, token=REMOTE_TOKEN,
            ))
            await old.stop()
            await job.task
            # Simulate a target retargeted on disk before the new Hub starts.
            registry_path = self.tmp_path / "state" / "remote-servers.json"
            on_disk = rs.load_registry(registry_path)
            rs.save_registry(registry_path, [
                server.model_copy(update={"ssh_host": "host-c-other"}) if server.id == retargeted.id else server
                for server in on_disk
            ])

            new = self.hub_process(hooks)
            await new.start()
            await asyncio.wait_for(new.jobs[job.job_id].task, 30)
            await new.stop()
            assert calls == [(confirmed.id, True)], calls
            assert added.id not in [cid for cid, _ in calls]
            assert retargeted.id not in [cid for cid, _ in calls]

            # A legacy/stripped record missing "targets" must fail safe and never apply unpinned force=True.
            calls.clear()
            legacy = await self.restarted_hub(hooks, [confirmed, added], pin_targets=False)
            await asyncio.wait_for(legacy.jobs["job1"].task, 30)
            await legacy.stop()
            assert calls == [(confirmed.id, False), (added.id, False)], calls

        asyncio.run(main())

    def test_update_all_hub_preflight_blocks_on_hub_provider_background_tasks_until_forced(self) -> None:
        blockers_state = [{
            "version": 2,
            "revision": "0" * 64,
            "active_count": 0,
            "restart_blocking_queued_count": 0,
            "provider_background_count": 1,
            "server_maintenance_count": 0,
            "mutation_count": 0,
            "deleting_session_count": 0,
            "codex_goals_reconfiguring": False,
            "tmux_server_in_service_cgroup": False,
            "tmux_server_cgroup_unknown": False,
            "claude_stop_fence_count": 0,
            "has_forceable_blockers": True,
            "has_safety_blockers": False,
            "has_blockers": True,
            "force_restart_available": True,
        }]
        hooks = hub_hooks(
            hub_running_chat_count=lambda: 0,
            hub_restart_blockers=mock.AsyncMock(side_effect=lambda: dict(blockers_state[0])),
        )

        async def main() -> None:
            manager, remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path, hooks=hooks)
            manager.servers = {remote.id: remote}
            self.fake_host(existing_port=7850)
            idle_remote = {
                "active": [],
                "claude_stop_fence_count": 0,
                "capabilities": {"server_restart": {"blocker_snapshot": {
                    "active_count": 0, "provider_background_count": 0, "restart_blocking_queued_count": 0,
                    "server_maintenance_count": 0, "mutation_count": 0, "deleting_session_count": 0,
                    "codex_goals_reconfiguring": False,
                }}},
            }
            try:
                async with httpx.AsyncClient(base_url=f"http://127.0.0.1:{hub_port}") as client:
                    with mock.patch.object(manager, "probe_health", mock.AsyncMock(return_value=idle_remote)):
                        # 0 foreground chats + 1 live Claude background agent on Hub: force=False blocks.
                        blocked = await client.post("/api/admin/remote-servers/update-all", json={"force": False})
                        assert blocked.status_code == 200, blocked.text
                        payload = blocked.json()
                        assert len(payload["running"]) == 1
                        hub_entry = payload["running"][0]
                        assert hub_entry["id"] is None and hub_entry["running"] == 0
                        assert hub_entry["blockers"]["provider_background_count"] == 1
                        assert hub_entry["blockers"]["has_blockers"] is True
                        assert manager.jobs == {} and kicks(hooks) == 0

                        # force=True overrides as confirmed and proceeds.
                        started = await client.post("/api/admin/remote-servers/update-all", json={"force": True})
                        assert started.status_code == 202, started.text
                        job = manager.jobs[started.json()["job_id"]]
                        await asyncio.wait_for(job.task, 30)
                        await restart_never_came(manager)
                        assert job.error is None and kicks(hooks) == 1

                        # Once the background task finishes, force=False proceeds cleanly.
                        blockers_state[0] = {
                            **blockers_state[0],
                            "provider_background_count": 0,
                            "has_forceable_blockers": False,
                            "has_blockers": False,
                        }
                        started_idle = await client.post("/api/admin/remote-servers/update-all", json={"force": False})
                        assert started_idle.status_code == 202, started_idle.text
                        job_idle = manager.jobs[started_idle.json()["job_id"]]
                        await asyncio.wait_for(job_idle.task, 30)
                        await restart_never_came(manager)
                        assert job_idle.error is None and kicks(hooks) == 2
            finally:
                await close()

        asyncio.run(main())

    def test_remote_probe_reports_canonical_remote_home_and_update_all_serializes_shared_probed_home(self) -> None:
        # 1. remote_probe.sh reports canonical realpath remote_home even through symlinks and custom config dirs.
        real_home = self.tmp_path / "real-nfs-home"
        (real_home / ".claude").mkdir(parents=True)
        link_home = self.tmp_path / "home-link"
        link_home.symlink_to(real_home)
        install_a = link_home / "custom-config-a"
        proc = subprocess.run(["bash", "-s", "--", str(install_a)], input=rs.PROBE_SCRIPT.read_bytes(), capture_output=True, timeout=30)
        assert proc.returncode == 0, proc.stderr.decode()
        probed = rs.parse_probe(proc.stdout.decode().splitlines())
        assert probed["remote_home"] == str(real_home.resolve())
        assert probed["install_parent"] == str(real_home.resolve())

        # 2. Real _deploy records remote_home from probe and clears it when moved.
        self.fake_host(existing_port=7860)
        manager, job = self.run_job(rs.RemoteDeployRequest(ssh_host="osmo_9000", install_dir="/opt/custom-dir"))
        assert job.done and job.error is None and job.server is not None, job.log
        assert job.server.remote_home == "/h"

        async def check_move() -> None:
            moved, move_job = manager.update(job.server.id, rs.RemoteServerUpdate(install_dir="/opt/other-dir"))
            assert moved.remote_home is None
            if move_job is not None and move_job.task is not None:
                move_job.task.cancel()
                with contextlib.suppress(asyncio.CancelledError):
                    await move_job.task

        asyncio.run(check_move())

        # 3. Two remotes on different hosts with different non-default config dirs sharing that probed
        #    remote_home are serialized in update-all while an unrelated remote runs in parallel.
        first = make_server(id="111111111111", name="first", ssh_host="host-a", install_dir="/opt/config-a", remote_home="/shared/alice/")
        second = make_server(id="222222222222", name="second", ssh_host="host-b", install_dir="/var/config-b", remote_home="/shared/alice")
        other = make_server(id="333333333333", name="other", ssh_host="host-c", install_dir="/opt/config-c", remote_home="/shared/bob")
        assert first.remote_home == "/shared/alice" and second.remote_home == "/shared/alice"

        events: list[tuple[str, str]] = []
        together = asyncio.Barrier(2)
        hooks = hub_hooks()

        async def deploy(job: rs.DeployJob, server_id: str) -> None:
            events.append(("start", server_id))
            if server_id in (first.id, other.id):
                await asyncio.wait_for(together.wait(), 30)
            events.append(("end", server_id))

        self.stub_deploys(deploy)

        async def main() -> None:
            hub = await self.restarted_hub(hooks, [first, second, other])
            job = hub.jobs["job1"]
            await asyncio.wait_for(job.task, 30)
            await hub.stop()
            shared_events = [event for event in events if event[1] in (first.id, second.id)]
            assert shared_events == [("start", first.id), ("end", first.id), ("start", second.id), ("end", second.id)], events

        asyncio.run(main())

    def test_rust_update_all_deploys_shared_home_distinct_hosts_in_parallel_and_serializes_cli_updates(self) -> None:
        self.enterContext(mock.patch.dict(os.environ, {"AGENTSDOCK_REMOTE_RUST_RELEASE_DIR": str(self.tmp_path / "rust-releases")}))
        first = make_server(id="111111111111", name="oci-a", ssh_host="oci@host-a", install_dir="/lustre/me/.agentsdock-server-host-a", remote_home="/lustre/me")
        second = make_server(id="222222222222", name="oci-b", ssh_host="oci@host-b", install_dir="/lustre/me/.agentsdock-server-host-b", remote_home="/lustre/me")
        same_host = make_server(id="333333333333", name="oci-a-2", ssh_host="oci@host-a", install_dir="/lustre/me/.agentsdock-server-host-a-2", remote_home="/lustre/me")
        other = make_server(id="444444444444", name="other", ssh_host="host-c", install_dir="/data/me/.agentsdock-server", remote_home="/data/me")

        deploy_barrier = asyncio.Barrier(3)  # first, second, other deploy concurrently despite shared /lustre/me
        deploy_events: list[tuple[str, str]] = []
        active_shared_cli = 0
        max_shared_cli = 0

        async def deploy(job: rs.DeployJob, server_id: str) -> None:
            deploy_events.append(("start", server_id))
            if server_id in (first.id, second.id, other.id):
                await asyncio.wait_for(deploy_barrier.wait(), 30)
            deploy_events.append(("end", server_id))

        async def cli_update(_manager: rs.RemoteServerManager, server: rs.RemoteServer, backend: str, timeout: float = 0) -> tuple[str, bool]:
            nonlocal active_shared_cli, max_shared_cli
            if server.id in (first.id, second.id, same_host.id):
                active_shared_cli += 1
                max_shared_cli = max(max_shared_cli, active_shared_cli)
                await asyncio.sleep(0.03)
                active_shared_cli -= 1
            return "1.0", False

        self.stub_deploys(deploy)
        self.enterContext(mock.patch.object(rs.RemoteServerManager, "update_cli", cli_update))

        async def main() -> None:
            hub = await self.restarted_hub(hub_hooks(), [first, second, same_host, other])
            job = hub.jobs["job1"]
            await asyncio.wait_for(job.task, 30)
            await hub.stop()
            assert job.error is None, job.log
            # Distinct hosts sharing /lustre/me deployed concurrently (barrier passed),
            # same ssh_host serialized, and shared-$HOME CLI updates never overlapped.
            same_host_events = [e for e in deploy_events if e[1] in (first.id, same_host.id)]
            assert same_host_events == [("start", first.id), ("end", first.id), ("start", same_host.id), ("end", same_host.id)], deploy_events
            assert max_shared_cli == 1

        asyncio.run(main())

    def test_single_redeploy_allows_distinct_hosts_in_parallel_and_blocks_conflicts(self) -> None:
        self.enterContext(mock.patch.dict(os.environ, {"AGENTSDOCK_REMOTE_RUST_RELEASE_DIR": str(self.tmp_path / "rust-releases")}))
        first = make_server(id="111111111111", name="oci-a", ssh_host="oci@host-a", install_dir="/lustre/me/.agentsdock-server-host-a", remote_home="/lustre/me")
        second = make_server(id="222222222222", name="oci-b", ssh_host="oci@host-b", install_dir="/lustre/me/.agentsdock-server-host-b", remote_home="/lustre/me")
        same_host = make_server(id="333333333333", name="oci-a-2", ssh_host="oci@host-a", install_dir="/lustre/me/.agentsdock-server-host-a-2", remote_home="/lustre/me")
        entered = asyncio.Event()
        release = asyncio.Event()
        both_started = asyncio.Barrier(2)

        async def deploy(job: rs.DeployJob, server_id: str) -> None:
            entered.set()
            await asyncio.wait_for(both_started.wait(), 10)
            await asyncio.wait_for(release.wait(), 10)

        self.stub_deploys(deploy)

        async def main() -> None:
            hub = self.hub_process(hub_hooks(), [first, second, same_host])
            await hub.start()
            try:
                job_a = hub.start_deploy(None, redeploy_id=first.id, force=True)
                await asyncio.wait_for(entered.wait(), 10)
                # Same server id and same ssh_host are rejected with 409.
                with self.assertRaises(rs.HTTPException) as exc_same_id:
                    hub.start_deploy(None, redeploy_id=first.id, force=True)
                assert exc_same_id.exception.status_code == 409
                with self.assertRaises(rs.HTTPException) as exc_same_host:
                    hub.start_deploy(None, redeploy_id=same_host.id, force=True)
                assert exc_same_host.exception.status_code == 409
                # Update-all is still rejected while a single deploy is running.
                with self.assertRaises(rs.HTTPException) as exc_update_all:
                    hub.start_update_all(hub_update_cli=hub_hooks().hub_update_cli, hub_restart=hub_hooks().hub_restart, force=True)
                assert exc_update_all.exception.status_code == 409
                # Distinct ssh_host starts in parallel even on shared /lustre/me in Rust mode.
                job_b = hub.start_deploy(None, redeploy_id=second.id, force=True)
                release.set()
                await asyncio.wait_for(asyncio.gather(job_a.task, job_b.task), 10)
                assert job_a.error is None and job_b.error is None
            finally:
                await hub.stop()

        asyncio.run(main())

    def test_real_probe_locks_a_symlinked_install_across_ssh_aliases(self) -> None:
        install = self.tmp_path / "real" / "agentsdock"
        install.mkdir(parents=True)
        (self.tmp_path / "alias").symlink_to(install.parent)
        (install.parent / "linked-install").symlink_to(install)
        self.fake_host(existing_port=None)
        run_ssh = rs.RemoteServerManager._run_ssh

        async def local_probe(manager, job, route, args, *, stdin, **kwargs):
            if stdin == rs.PROBE_SCRIPT.read_bytes():
                probe = subprocess.run(args[args.index("bash"):], input=stdin, capture_output=True, check=True, timeout=30)
                return probe.stdout.decode().splitlines()
            return await run_ssh(manager, job, route, args, stdin=stdin, **kwargs)

        with mock.patch.object(rs.RemoteServerManager, "_run_ssh", local_probe):
            locks = []
            for i, directory in enumerate([install, self.tmp_path / "alias" / "linked-install", install.parent / "other"]):
                manager, job = self.run_job(rs.RemoteDeployRequest(ssh_host=f"alias-{i}", install_dir=str(directory)))
                self.assertIsNone(job.error, job.log)
                self.assertEqual(job.server.install_dir, str(directory))
                locks.append(set(manager._install_dir_locks))
            self.assertTrue(locks[0] & locks[1], locks)
            self.assertFalse(locks[0] & locks[2], locks)

    def test_rust_parallel_deploys_serialize_same_shared_install_dir_across_distinct_ssh_aliases(self) -> None:
        self.enterContext(mock.patch.dict(os.environ, {"AGENTSDOCK_REMOTE_RUST_RELEASE_DIR": str(self.tmp_path / "rust-releases")}))
        # Two distinct SSH aliases pointing at the SAME shared home and SAME explicit install_dir.
        alias_a = make_server(id="aaaaaaaaaaaa", name="alias-a", ssh_host="host-alias-a", install_dir="/lustre/me/.agentsdock-shared", remote_home="/lustre/me")
        alias_b = make_server(id="bbbbbbbbbbbb", name="alias-b", ssh_host="host-alias-b", install_dir="/lustre/me/.agentsdock-shared", remote_home="/lustre/me")
        independent = make_server(id="cccccccccccc", name="indep", ssh_host="host-alias-c", install_dir="/lustre/me/.agentsdock-indep", remote_home="/lustre/me")

        entered = asyncio.Event()
        release = asyncio.Event()
        indep_barrier = asyncio.Barrier(2)

        async def deploy(job: rs.DeployJob, server_id: str) -> None:
            entered.set()
            if server_id in (alias_a.id, independent.id):
                await asyncio.wait_for(indep_barrier.wait(), 10)
            await asyncio.wait_for(release.wait(), 10)

        self.stub_deploys(deploy)

        async def main() -> None:
            hub = self.hub_process(hub_hooks(), [alias_a, alias_b, independent])
            await hub.start()
            try:
                job_a = hub.start_deploy(None, redeploy_id=alias_a.id, force=True)
                await asyncio.wait_for(entered.wait(), 10)
                # Different SSH alias targeting the SAME shared (home, install_dir) must conflict with 409.
                with self.assertRaises(rs.HTTPException) as exc_same_dir:
                    hub.start_deploy(None, redeploy_id=alias_b.id, force=True)
                assert exc_same_dir.exception.status_code == 409
                # Different install_dir on the same shared home still runs in parallel!
                job_indep = hub.start_deploy(None, redeploy_id=independent.id, force=True)
                release.set()
                await asyncio.wait_for(asyncio.gather(job_a.task, job_indep.task), 10)
                assert job_a.error is None and job_indep.error is None
            finally:
                await hub.stop()

        asyncio.run(main())

        # Also verify update-all serializes alias_a and alias_b while running independent in parallel.
        order_events: list[tuple[str, str]] = []
        par_barrier = asyncio.Barrier(2)

        async def deploy_all(job: rs.DeployJob, server_id: str) -> None:
            order_events.append(("start", server_id))
            if server_id in (alias_a.id, independent.id):
                await asyncio.wait_for(par_barrier.wait(), 10)
            await asyncio.sleep(0.02)
            order_events.append(("end", server_id))

        self.stub_deploys(deploy_all)
        self.enterContext(mock.patch.object(rs.RemoteServerManager, "update_cli", mock.AsyncMock(return_value=("1.0", False))))

        async def run_all() -> None:
            hub = await self.restarted_hub(hub_hooks(), [alias_a, alias_b, independent])
            job = hub.jobs["job1"]
            await asyncio.wait_for(job.task, 30)
            await hub.stop()
            assert job.error is None, job.log
            shared_pair = [e for e in order_events if e[1] in (alias_a.id, alias_b.id)]
            assert shared_pair == [
                ("start", alias_a.id), ("end", alias_a.id),
                ("start", alias_b.id), ("end", alias_b.id),
            ], order_events

        asyncio.run(run_all())

    def test_concurrent_hub_restart_and_update_all_requests_trigger_only_one_kickstart(self) -> None:
        async def main() -> None:
            probing = asyncio.Event()
            release = asyncio.Event()
            probe_calls = 0

            async def slow_restart(kick: bool = True) -> None:
                nonlocal probe_calls
                if not kick:
                    probe_calls += 1
                    probing.set()
                    await release.wait()
                return None

            hooks = hub_hooks(hub_restart=mock.AsyncMock(side_effect=slow_restart))
            manager, _remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path, hooks=hooks)
            try:
                async with httpx.AsyncClient(base_url=f"http://127.0.0.1:{hub_port}") as client:
                    # Sub-case A: Two concurrent /hub/restart requests while hub_restart(kick=False) yields.
                    first_req = asyncio.create_task(client.post("/api/admin/remote-servers/hub/restart"))
                    await asyncio.wait_for(probing.wait(), 10)
                    assert manager.hub_restart_pending()
                    second_resp = await client.post("/api/admin/remote-servers/hub/restart")
                    # Sub-case B: Concurrent /update-all while /hub/restart is probing is also rejected.
                    update_resp = await client.post("/api/admin/remote-servers/update-all", json={"force": True, "hub_first": True})
                    release.set()
                    first_resp = await first_req

                    assert first_resp.status_code == 202 and first_resp.json() == {"restarting": True}
                    assert second_resp.status_code == 409 and second_resp.json()["detail"] == rs.HUB_RESTART_PENDING
                    assert update_resp.status_code == 409 and update_resp.json()["detail"] == rs.HUB_RESTART_PENDING
                    assert probe_calls == 1 and manager.jobs == {}
                    await manager._hub_restart
                    assert kicks(hooks) == 1

                    # Sub-case C: Failed probe (HubRestartUnknown / declined) releases the reservation cleanly.
                    await restart_never_came(manager)
                    hooks.hub_restart.side_effect = rs.HubRestartUnknown("probe timed out")
                    assert (await client.post("/api/admin/remote-servers/hub/restart")).status_code == 503
                    assert not manager.hub_restart_pending()
                    hooks.hub_restart.side_effect = None
                    hooks.hub_restart.return_value = "not run by launchd"
                    assert (await client.post("/api/admin/remote-servers/hub/restart")).status_code == 409
                    assert not manager.hub_restart_pending()
                    hooks.hub_restart.return_value = None
                    recovered = await client.post("/api/admin/remote-servers/hub/restart")
                    assert recovered.status_code == 202
                    await manager._hub_restart
                    assert kicks(hooks) == 2
            finally:
                await close()

        asyncio.run(main())

    def test_hub_claude_token_reaches_the_bootstrap_on_stdin_only(self) -> None:
        calls = self.fake_host(existing_port=7860)
        token = "sk-ant-oat01-" + "t" * 40
        self.enterContext(mock.patch.dict(os.environ, {"CLAUDE_CODE_OAUTH_TOKEN": token}))
        _, job = self.run_job(rs.RemoteDeployRequest(ssh_host="osmo_9000", install_dir="/mnt/lustre/.agentsdock-server"))
        assert job.done and job.error is None, job.log
        probe, upload, bootstrap = [json.loads(line) for line in calls.read_text().splitlines()]
        assert bootstrap["stdin_head"].startswith(f"AGENTSDOCK_CLAUDE_TOKEN={token}\n")
        assert not any(record["stdin_head"].startswith("AGENTSDOCK_CLAUDE_TOKEN") for record in (probe, upload))
        assert all(token not in json.dumps(record["argv"]) for record in (probe, upload, bootstrap))
        assert token not in json.dumps(job.log)

    def test_bootstrap_points_the_env_at_its_install_and_takes_the_hubs_claude_token_once(self) -> None:
        # $HOME/.local/bin is the first PATH entry the script prepends, so fakes
        # placed there shadow the real uv/curl/claude/tmux and record every call.
        home = self.tmp_path / "home"
        bin_dir = home / ".local" / "bin"
        bin_dir.mkdir(parents=True)
        calls = self.tmp_path / "calls.log"
        # node present: the bootstrap then installs nothing.
        for name in ("uv", "curl", "claude", "tmux", "node"):
            (bin_dir / name).write_text(f"#!/bin/sh\necho {name} \"$@\" >> '{calls}'\n")
            (bin_dir / name).chmod(0o700)
        install = self.tmp_path / "install"
        (install / "server" / ".venv" / "bin").mkdir(parents=True)
        (install / "server" / ".venv" / "bin" / "python").symlink_to(sys.executable)
        source = self.tmp_path / "source"
        source.mkdir()
        (source / "agent_server.py").write_text("")
        (source / "VERSION").write_text("1.2.3\n")
        # A moved install's stale config dir, and no final newline (a hand edit).
        (install / "env").write_text(f"export AGENTSDOCK_AGENT_TOKEN={REMOTE_TOKEN}\nexport AGENTS_SERVER_CONFIG_DIR=/old\nexport AGENTSDOCK_AGENT_PORT=59872")
        install.chmod(0o775)  # a host umask of 002

        def bootstrap(prelude: bytes = b"", proof: str = "a" * 64) -> subprocess.CompletedProcess:
            prelude += f"AGENTSDOCK_HUB_PROOF={proof}\n".encode()
            with tarfile.open(install / "upload.tgz", "w:gz") as tar:
                tar.add(source, arcname=".")
                for name in ("remote_deploy_drain.py", "server_instances.py", "execution_http.py"):
                    tar.add(rs.BOOTSTRAP_SCRIPT.parent / name, arcname=name)
            return subprocess.run(
                ["bash", "-s", "--", str(install), "59872", str(home)], input=prelude + rs.BOOTSTRAP_SCRIPT.read_bytes(),
                capture_output=True, env={**os.environ, "HOME": str(home)}, timeout=60,
            )

        proc = bootstrap()
        output = proc.stdout.decode()
        assert proc.returncode == 0, output + proc.stderr.decode()
        result = rs.parse_setup_result(output.splitlines())
        proof_path = install / ".hub-provider-proof"
        assert proof_path.read_text() == "a" * 64 and stat.S_IMODE(proof_path.stat().st_mode) == 0o600
        assert "a" * 64 not in output + proc.stderr.decode() + (install / "env").read_text()
        assert (result["access_token"], result["remote_port"], result["server_version"]) == (REMOTE_TOKEN, 59872, "1.2.3")
        # The new source replaces the running server, the runtime is synced, and start.sh's health check finds it up.
        assert calls.read_text().splitlines() == [
            "uv sync --frozen --quiet --python >=3.11,<3.15",
            f"curl -fsS -m 3 -H Authorization: Bearer {REMOTE_TOKEN} http://127.0.0.1:59872/api/health",
        ]
        # The only env change points the server's own settings writes (a token saved in the app) at this env,
        # whose directory the server writes only when group/others cannot.
        assert (install / "env").read_text() == (
            f"export AGENTSDOCK_AGENT_TOKEN={REMOTE_TOKEN}\nexport AGENTSDOCK_AGENT_PORT=59872\n"
            f"export AGENTS_SERVER_CONFIG_DIR={install}\nexport AGENTSDOCK_HUB_PROVIDER_AUTH=1\n"
        )
        assert stat.S_IMODE(install.stat().st_mode) & 0o022 == 0

        # A token handed over by the hub lands in env once, without echoing it.
        token = "sk-ant-oat01-" + "t" * 40
        for proof in ("b" * 64, "c" * 64):
            proc = bootstrap(f"AGENTSDOCK_CLAUDE_TOKEN={token}\n".encode(), proof)
            assert proc.returncode == 0 and token not in proc.stdout.decode() + proc.stderr.decode(), proc.stderr.decode()
            assert proof_path.read_text() == proof
        assert (install / "env").read_text().count(f"export CLAUDE_CODE_OAUTH_TOKEN={token}\n") == 1
        assert (install / "env").read_text().count("export AGENTS_SERVER_CONFIG_DIR=") == 1
        assert stat.S_IMODE((install / "env").stat().st_mode) == 0o600

    # --- header rewriting -----------------------------------------------------

    def test_upstream_headers_keep_the_clients_credential_family(self) -> None:
        forwarded = rs.upstream_headers(raw(
            ("host", "hub:7850"), ("connection", "keep-alive"), ("x-forwarded-for", "1.2.3.4"), ("cookie", "a=b"),
            ("x-agentsdock-token", HUB_TOKEN), ("content-length", "12"), ("content-type", "application/json"), ("accept", "*/*"),
        ), REMOTE_TOKEN)
        assert forwarded == [("content-length", "12"), ("content-type", "application/json"), ("accept", "*/*"), ("x-agentsdock-token", REMOTE_TOKEN)]
        bearer = rs.upstream_headers(raw(("Authorization", f"Bearer {HUB_TOKEN}"), ("X-AgentsDock-Client", "electron")), REMOTE_TOKEN)
        assert bearer == [("X-AgentsDock-Client", "electron"), ("Authorization", f"Bearer {REMOTE_TOKEN}")]
        legacy = rs.upstream_headers(raw(("x-zenithdock-token", HUB_TOKEN), ("x-zenithdock-token", HUB_TOKEN)), REMOTE_TOKEN)
        assert legacy == [("x-zenithdock-token", REMOTE_TOKEN)]
        assert rs.upstream_headers(raw(("tailscale-user-login", "x"), ("via", "1.1 y")), REMOTE_TOKEN) == []

    def test_swap_token_query_and_ws_protocols(self) -> None:
        assert rs.swap_token_query("after=3&token=" + HUB_TOKEN, REMOTE_TOKEN) == "after=3&token=" + REMOTE_TOKEN
        assert rs.swap_token_query("after=3", REMOTE_TOKEN) == "after=3"
        assert rs.swap_token_query("", REMOTE_TOKEN) == ""
        encoded = base64.urlsafe_b64encode(REMOTE_TOKEN.encode()).decode().rstrip("=")
        assert rs.upstream_ws_protocols(["agentsdock-events-v1", "agentsdock-token.abc"], REMOTE_TOKEN) == (["agentsdock-events-v1", "agentsdock-token." + encoded], "agentsdock-token.abc")
        assert rs.upstream_ws_protocols(["agentsdock-token.abc", "agentsdock-token.def"], REMOTE_TOKEN) == (["agentsdock-token." + encoded], "agentsdock-token.abc")
        assert rs.upstream_ws_protocols(["agentsdock-events-v1"], REMOTE_TOKEN) == (["agentsdock-events-v1"], None)
        assert rs.valid_close_code(None) == 1000 and rs.valid_close_code(1006) == 1000 and rs.valid_close_code(4401) == 4401

    # --- proxy integration (fake upstream, no ssh) ----------------------------

    def test_http_proxy_swaps_credentials_and_streams_bodies(self) -> None:
        async def main() -> None:
            manager, remote, dead, hub_port, close = await hub_with_fake(self.tmp_path)
            base = f"http://127.0.0.1:{hub_port}/api/remote/{remote.id}"
            try:
                async with httpx.AsyncClient() as client:
                    response = await client.get(f"{base}/echo/a/b?x=1&token={HUB_TOKEN}", headers={"X-AgentsDock-Token": HUB_TOKEN, "Cookie": "s=1", "X-Forwarded-For": "9.9.9.9"})
                    body = response.json()
                    assert response.status_code == 200
                    assert body["path"] == "a/b" and body["query"] == f"x=1&token={REMOTE_TOKEN}"
                    assert body["credentials"] == [["x-agentsdock-token", REMOTE_TOKEN]] and body["forwarded"] is None

                    # Multipart upload: bytes identical, Content-Length preserved, no chunking added.
                    payload = bytes(range(256)) * 700
                    response = await client.post(f"{base}/echo/upload", headers={"Authorization": f"Bearer {HUB_TOKEN}"}, files={"file": ("blob.bin", payload, "application/octet-stream")}, data={"note": "hi"})
                    body = response.json()
                    assert body["method"] == "POST" and body["size"] == int(body["content_length"]) and body["transfer_encoding"] is None
                    assert body["credentials"] == [["authorization", f"Bearer {REMOTE_TOKEN}"]]

                    # Exactly-one-header admin route and bearer-only route both see the family they need.
                    assert (await client.get(f"{base}/admin", headers={"X-ZenithDock-Token": HUB_TOKEN})).status_code == 200
                    assert (await client.get(f"{base}/bearer", headers={"Authorization": f"Bearer {HUB_TOKEN}"})).status_code == 200
                    assert (await client.get(f"{base}/bearer", headers={"X-AgentsDock-Token": HUB_TOKEN})).status_code == 401

                    # Streaming body and Range passthrough.
                    assert (await client.get(f"{base}/stream", headers={"X-AgentsDock-Token": HUB_TOKEN})).text == "chunk-0;chunk-1;chunk-2;"
                    response = await client.get(f"{base}/range", headers={"X-AgentsDock-Token": HUB_TOKEN, "Range": "bytes=10-19"})
                    assert response.status_code == 206 and response.content == b"0123456789" and response.headers["content-range"] == "bytes 10-19/100"
                    head = await client.head(f"{base}/range", headers={"X-AgentsDock-Token": HUB_TOKEN})
                    assert head.status_code == 200 and head.headers["content-length"] == "100" and head.content == b""

                    # Identity passthrough and error mapping.
                    assert (await client.get(f"{base}/api/health", headers={"X-AgentsDock-Token": HUB_TOKEN})).json() == {"server_identity": "fake-remote", "token_ok": True}
                    response = await client.get(f"http://127.0.0.1:{hub_port}/api/remote/nope00000000/api/health", headers={"X-AgentsDock-Token": HUB_TOKEN})
                    assert response.status_code == 404 and response.json()["detail"]["code"] == "remote_not_found"
                    response = await client.get(f"http://127.0.0.1:{hub_port}/api/remote/{dead.id}/api/health", headers={"X-AgentsDock-Token": HUB_TOKEN})
                    assert response.status_code == 502 and response.json()["detail"]["code"] == "remote_unreachable"

                    # Admin listing never leaks tokens.
                    listing = (await client.get(f"http://127.0.0.1:{hub_port}/api/admin/remote-servers")).json()
                    assert {entry["id"] for entry in listing["servers"]} == {remote.id, dead.id}
                    assert all("token" not in entry for entry in listing["servers"])
            finally:
                await close()

        asyncio.run(main())

    def test_chat_uploads_take_the_remotes_bulk_tunnel(self) -> None:
        async def main() -> None:
            manager, remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path)
            bulk_server, bulk_task, bulk_port = await serve(fake_upstream(identity="bulk-tunnel"))
            base = f"http://127.0.0.1:{hub_port}/api/remote/{remote.id}/api/sessions/sess_1"
            headers = {"X-AgentsDock-Token": HUB_TOKEN}
            try:
                async with httpx.AsyncClient() as client:
                    payload = bytes(range(256)) * 40

                    async def post_upload() -> dict:
                        response = await client.post(f"{base}/files", headers=headers, files={"file": ("blob.bin", payload, "application/octet-stream")})
                        assert response.status_code == 200, response.text
                        return response.json()

                    # A hub that manages no tunnels keeps uploads on the main tunnel.
                    assert (await post_upload())["identity"] == "fake-remote"

                    # Never started: only its port matters here, and tunnel_status(bulk=True) must read this one.
                    manager.bulk_tunnels[remote.id] = rs.Tunnel(remote.model_copy(update={"local_port": bulk_port}), None, role="bulk")
                    posted = await post_upload()
                    assert posted["identity"] == "bulk-tunnel" and posted["size"] == int(posted["content_length"]) > len(payload)
                    # Listing files, and everything else, stay on the main tunnel.
                    for path in ("files?offset=0&limit=60", "pins"):
                        assert (await client.get(f"{base}/{path}", headers=headers)).json()["identity"] == "fake-remote", path
                    assert (await client.post(f"{base}/turns", headers=headers, json={})).json()["identity"] == "fake-remote"
                    assert manager.tunnel_status(remote.id, bulk=True) == {"state": "starting", "restarts": 0, "last_error": None}
            finally:
                await close()
                await stop(bulk_server, bulk_task)

        asyncio.run(main())

    def test_download_path_rule_matches_file_bodies_only(self) -> None:
        for path in ("api/sessions/s1/files/f1", "api/sessions/s1/links/file", "api/files/f1", "api/sessions/s1/diffs/run_1",
                     "api/sessions/s1/workspace/preview", "api/sessions/s1/workspace/download", "api/sessions/s1/export",
                     "api/sessions/s1/workspace/absolute-preview", "api/sessions/s1/workspace/absolute-download"):
            assert rs.DOWNLOAD_PATH_RE.fullmatch(path), path
        # JSON routes next to them: the file listing, a file's event, text read as JSON, and anything else.
        for path in ("api/sessions/s1/files", "api/sessions/s1/files/f1/event", "api/sessions/s1/workspace/file",
                     "api/sessions/s1/workspace/absolute-file", "api/sessions/s1/pins", "api/files", "api/health"):
            assert rs.DOWNLOAD_PATH_RE.fullmatch(path) is None, path

    def test_file_body_downloads_take_the_remotes_bulk_tunnel(self) -> None:
        async def main() -> None:
            manager, remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path)
            bulk_server, bulk_task, bulk_port = await serve(fake_upstream(identity="bulk-tunnel"))
            base = f"http://127.0.0.1:{hub_port}/api/remote/{remote.id}/api/sessions/sess_1"
            headers = {"X-AgentsDock-Token": HUB_TOKEN}
            try:
                # Never started: only its port matters here.
                manager.bulk_tunnels[remote.id] = rs.Tunnel(remote.model_copy(update={"local_port": bulk_port}), None, role="bulk")
                async with httpx.AsyncClient() as client:
                    for path in ("files/file_1", "links/file?target=notes.md", "diffs/run_1",
                                 "workspace/preview?path=shot.png", "workspace/download?path=build.tgz", "export",
                                 "workspace/absolute-preview?path=%2Ftmp%2Freview.pdf"):
                        assert (await client.get(f"{base}/{path}", headers=headers)).json()["identity"] == "bulk-tunnel", path
                    # The JSON routes beside them stay on the main tunnel, as does a POST to a download path.
                    for path in ("files?offset=0&limit=60", "files/file_1/event", "workspace/file?path=a.py"):
                        assert (await client.get(f"{base}/{path}", headers=headers)).json()["identity"] == "fake-remote", path
                    assert (await client.post(f"{base}/diffs/run_1", headers=headers, json={})).json()["identity"] == "fake-remote"
            finally:
                await close()
                await stop(bulk_server, bulk_task)

        asyncio.run(main())

    def test_bulk_uploads_and_downloads_fall_back_to_main_when_bulk_tunnel_is_down_or_connecting(self) -> None:
        async def main() -> None:
            manager, remote, dead, hub_port, close = await hub_with_fake(self.tmp_path)
            base = f"http://127.0.0.1:{hub_port}/api/remote/{remote.id}/api/sessions/sess_1"
            dead_base = f"http://127.0.0.1:{hub_port}/api/remote/{dead.id}/api/sessions/sess_1"
            headers = {"X-AgentsDock-Token": HUB_TOKEN}
            payload = bytes(range(256)) * 40
            rogue_hits = 0

            drop_mode = "reset"

            async def drop_connection(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
                nonlocal rogue_hits
                rogue_hits += 1
                if drop_mode == "eof":
                    await reader.read(4096)
                writer.close()
                await writer.wait_closed()

            bulk_port = free_port()
            dead_bulk_port = free_port()
            rogue_bulk = await asyncio.start_server(drop_connection, "127.0.0.1", bulk_port)
            rogue_dead_main = await asyncio.start_server(drop_connection, "127.0.0.1", dead.local_port)
            rogue_dead_bulk = await asyncio.start_server(drop_connection, "127.0.0.1", dead_bulk_port)
            try:
                async with httpx.AsyncClient() as client:
                    # 1. Bulk tunnel is down/reconnecting while main is healthy: route straight to main
                    # without touching the process currently holding the bulk port.
                    bulk = rs.Tunnel(remote.model_copy(update={"local_port": bulk_port}), None, role="bulk")
                    bulk._mark_reconnecting("client_loop: send disconnect: Broken pipe")
                    manager.bulk_tunnels[remote.id] = bulk

                    upload = await client.post(f"{base}/files", headers=headers, files={"file": ("photo.jpg", payload, "image/jpeg")})
                    assert upload.status_code == 200, upload.text
                    posted = upload.json()
                    assert posted["identity"] == "fake-remote" and posted["size"] == int(posted["content_length"]) > len(payload)

                    download = await client.get(f"{base}/files/file_1", headers=headers)
                    assert download.status_code == 200 and download.json()["identity"] == "fake-remote"
                    assert rogue_hits == 0

                    # 2. Bulk tunnel accepts then drops without a response (broken ssh pipe):
                    # GET retries on main for both abrupt RST (ReadError) and clean EOF (RemoteProtocolError).
                    bulk.status = {"state": "connected", "restarts": 1, "last_error": None}
                    download_after_rst = await client.get(f"{base}/files/file_1", headers=headers)
                    assert download_after_rst.status_code == 200 and download_after_rst.json()["identity"] == "fake-remote"
                    drop_mode = "eof"
                    download_after_eof = await client.get(f"{base}/files/file_1", headers=headers)
                    assert download_after_eof.status_code == 200 and download_after_eof.json()["identity"] == "fake-remote"
                    assert rogue_hits == 2

                    # 3. Bulk tunnel restarted ssh but has not bound its local port yet (ConnectError):
                    # upload and download fall back to main without losing request body bytes.
                    rogue_bulk.close()
                    await rogue_bulk.wait_closed()
                    bulk.status = {"state": "starting", "restarts": 1, "last_error": None}

                    upload_connecting = await client.post(f"{base}/files", headers=headers, files={"file": ("photo2.jpg", payload, "image/jpeg")})
                    assert upload_connecting.status_code == 200, upload_connecting.text
                    posted_connecting = upload_connecting.json()
                    assert posted_connecting["identity"] == "fake-remote" and posted_connecting["size"] == int(posted_connecting["content_length"]) > len(payload)

                    download_connecting = await client.get(f"{base}/files/file_1", headers=headers)
                    assert download_connecting.status_code == 200 and download_connecting.json()["identity"] == "fake-remote"

                    # 4. When both bulk and main are down, refuse with 502 and send no token to either port.
                    dead_main = rs.Tunnel(dead, None, role="main")
                    dead_main._mark_reconnecting("client_loop: send disconnect: Broken pipe")
                    dead_bulk = rs.Tunnel(dead.model_copy(update={"local_port": dead_bulk_port}), None, role="bulk")
                    dead_bulk._mark_reconnecting("client_loop: send disconnect: Broken pipe")
                    manager.tunnels[dead.id] = dead_main
                    manager.bulk_tunnels[dead.id] = dead_bulk

                    both_down = await client.post(f"{dead_base}/files", headers=headers, files={"file": ("photo3.jpg", payload, "image/jpeg")})
                    assert both_down.status_code == 502
                    detail = both_down.json()["detail"]
                    assert detail["code"] == "remote_unreachable"
                    assert detail["tunnel"]["last_error"] == "client_loop: send disconnect: Broken pipe"
                    assert rogue_hits == 2
            finally:
                rogue_bulk.close()
                rogue_dead_main.close()
                rogue_dead_bulk.close()
                await close()

        asyncio.run(main())

    def test_chat_event_streams_take_the_remotes_stream_tunnel(self) -> None:
        async def main() -> None:
            manager, remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path)
            stream_server, stream_task, stream_port = await serve(fake_upstream(identity="stream-tunnel"))
            base = f"ws://127.0.0.1:{hub_port}/api/remote/{remote.id}/api"
            headers = {"X-AgentsDock-Token": HUB_TOKEN}

            async def identity_of(path: str) -> str:
                async with websocket_connect(f"{base}/{path}", additional_headers=headers) as ws:
                    return json.loads(await ws.recv())["identity"]

            try:
                # A hub that manages no tunnels keeps the streams on the main tunnel.
                assert await identity_of("sessions/sess_1/events?after=0") == "fake-remote"
                # Never started: only its port matters here.
                manager.stream_tunnels[remote.id] = rs.Tunnel(remote.model_copy(update={"local_port": stream_port}), None, role="stream")
                for path in ("sessions/sess_1/events?after=0&visible=true", "session-summaries/events", "emergency-alerts/events"):
                    assert await identity_of(path) == "stream-tunnel", path
                # Port tunnels never take the stream tunnel.
                assert await identity_of("sessions/browser_1/ports/20003/tunnel/ws") == "fake-remote"
            finally:
                await close()
                await stop(stream_server, stream_task)

        asyncio.run(main())

    def test_chat_event_streams_fall_back_to_main_when_stream_tunnel_fails(self) -> None:
        async def main() -> None:
            manager, remote, dead, hub_port, close = await hub_with_fake(self.tmp_path)
            base = f"ws://127.0.0.1:{hub_port}/api/remote/{remote.id}/api"
            dead_base = f"ws://127.0.0.1:{hub_port}/api/remote/{dead.id}/api"
            headers = {"X-AgentsDock-Token": HUB_TOKEN}
            rogue_hits = 0

            async def drop_connection(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
                nonlocal rogue_hits
                rogue_hits += 1
                writer.close()
                await writer.wait_closed()

            stream_port = free_port()
            dead_stream_port = free_port()
            rogue_stream = await asyncio.start_server(drop_connection, "127.0.0.1", stream_port)
            rogue_dead_main = await asyncio.start_server(drop_connection, "127.0.0.1", dead.local_port)
            rogue_dead_stream = await asyncio.start_server(drop_connection, "127.0.0.1", dead_stream_port)

            async def identity_of(url: str) -> str:
                async with websocket_connect(url, additional_headers=headers) as ws:
                    return json.loads(await ws.recv())["identity"]

            try:
                # 1. Down/reconnecting stream tunnel routes directly to main without touching the stream port.
                stream = rs.Tunnel(remote.model_copy(update={"local_port": stream_port}), None, role="stream")
                stream._mark_reconnecting("client_loop: send disconnect: Broken pipe")
                manager.stream_tunnels[remote.id] = stream
                assert await identity_of(f"{base}/sessions/sess_1/events?after=0&visible=true") == "fake-remote"
                assert rogue_hits == 0

                # 2. Stream tunnel marked up whose socket drops during handshake falls back once to main.
                stream.status = {"state": "connected", "restarts": 1, "last_error": None}
                assert await identity_of(f"{base}/sessions/sess_1/events?after=0&visible=true") == "fake-remote"
                assert rogue_hits == 1

                # 3. When both stream and main are down, refuse before connecting to either port.
                dead_main = rs.Tunnel(dead, None, role="main")
                dead_main._mark_reconnecting("client_loop: send disconnect: Broken pipe")
                dead_stream = rs.Tunnel(dead.model_copy(update={"local_port": dead_stream_port}), None, role="stream")
                dead_stream._mark_reconnecting("client_loop: send disconnect: Broken pipe")
                manager.tunnels[dead.id] = dead_main
                manager.stream_tunnels[dead.id] = dead_stream
                with self.assertRaises(websockets.exceptions.InvalidStatus):
                    await identity_of(f"{dead_base}/sessions/sess_1/events?after=0&visible=true")
                assert rogue_hits == 1
            finally:
                rogue_stream.close()
                rogue_dead_main.close()
                rogue_dead_stream.close()
                await close()

        asyncio.run(main())

    def test_browser_surface_port_tunnels_take_the_remotes_surface_tunnel(self) -> None:
        async def main() -> None:
            manager, remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path)
            surface_server, surface_task, surface_port = await serve(fake_upstream(identity="surface-tunnel"))
            base = f"ws://127.0.0.1:{hub_port}/api/remote/{remote.id}/api"
            headers = {"X-AgentsDock-Token": HUB_TOKEN}

            async def identity_of(path: str) -> str:
                async with websocket_connect(f"{base}/{path}", additional_headers=headers) as ws:
                    return json.loads(await ws.recv())["identity"]

            try:
                # A hub that manages no tunnels keeps port tunnels on the main tunnel.
                assert await identity_of("sessions/browser_1/ports/20003/tunnel/ws") == "fake-remote"
                # Never started: only its port matters here.
                manager.surface_tunnels[remote.id] = rs.Tunnel(remote.model_copy(update={"local_port": surface_port}), None, role="surface")
                assert await identity_of("sessions/browser_1/ports/20003/tunnel/ws") == "surface-tunnel"
                # Terminals and event streams stay off it.
                assert await identity_of("sessions/sess_1/terminal/ws") == "fake-remote"
                assert await identity_of("sessions/sess_1/events?after=0") == "fake-remote"
            finally:
                await close()
                await stop(surface_server, surface_task)

        asyncio.run(main())

    def test_a_port_tunnel_is_acknowledged_to_a_remote_that_announces_flow_control(self) -> None:
        seen: dict[str, list[str]] = {"queries": [], "acknowledgements": []}
        tunnel_remote = FastAPI()

        @tunnel_remote.websocket("/api/sessions/{session}/ports/{port}/tunnel/ws")
        async def tunnel(ws: WebSocket, session: str, port: str) -> None:
            await ws.accept()
            seen["queries"].append(ws.url.query)
            if session != "browser_before_flow_control":
                await ws.send_text(rs.PORT_TUNNEL_FLOW_CONTROL)
            await ws.send_bytes(b"12345")
            await ws.send_bytes(b"1234567")
            if session == "browser_reads_acknowledgements":
                seen["acknowledgements"] += [await ws.receive_text(), await ws.receive_text()]
            await ws.close()

        async def main() -> None:
            manager, remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path)
            tunnel_server, tunnel_task, tunnel_port = await serve(tunnel_remote)
            # Never started: only its port matters here.
            manager.surface_tunnels[remote.id] = rs.Tunnel(remote.model_copy(update={"local_port": tunnel_port}), None, role="surface")
            base = f"ws://127.0.0.1:{hub_port}/api/remote/{remote.id}/api/sessions"

            async def frames(path: str) -> list:
                async def read() -> list:
                    async with websocket_connect(f"{base}/{path}", additional_headers={"X-AgentsDock-Token": HUB_TOKEN}) as ws:
                        return [message async for message in ws]
                # A remote that waits for an acknowledgement the hub does not send would wait for ever.
                return await asyncio.wait_for(read(), 5)

            try:
                # The client gets the bytes and not the announcement; the remote gets one acknowledgement a frame.
                assert await frames("browser_reads_acknowledgements/ports/20003/tunnel/ws?host=example.org") == [b"12345", b"1234567"]
                assert seen["acknowledgements"] == ['{"type": "ack", "bytes": 5}', '{"type": "ack", "bytes": 7}']
                # A remote that closed the tunnel takes no acknowledgement; its last frames still reach the client.
                for _ in range(20):
                    assert await frames("browser_closes_at_once/ports/20003/tunnel/ws") == [b"12345", b"1234567"]
                # A remote from before flow control announces nothing, and a text frame would end its tunnel.
                assert await frames("browser_before_flow_control/ports/20003/tunnel/ws") == [b"12345", b"1234567"]
                assert seen["queries"] == ["host=example.org&flow_control=1", *["flow_control=1"] * 21]
                assert len(seen["acknowledgements"]) == 2
                # Only a port tunnel is opened with flow control.
                async with websocket_connect(f"ws://127.0.0.1:{hub_port}/api/remote/{remote.id}/ws", additional_headers={"X-AgentsDock-Token": HUB_TOKEN}) as ws:
                    assert json.loads(await ws.recv())["query"] == ""
            finally:
                await close()
                await stop(tunnel_server, tunnel_task)

        asyncio.run(main())

    def test_a_remote_gets_a_bulk_tunnel_on_its_own_unpersisted_port(self) -> None:
        script = self.tmp_path / "ssh"
        calls = self.tmp_path / "tunnel-calls.jsonl"
        script.write_text(f"""#!{sys.executable}
import json, sys, time
with open({str(calls)!r}, "a") as out:
    out.write(json.dumps(sys.argv[1:]) + "\\n")
time.sleep(30)
""")
        script.chmod(0o700)
        self.enterContext(mock.patch.object(rs, "ssh_binary", return_value=str(script)))
        manager = rs.RemoteServerManager(self.tmp_path / "state", source_dir=self.tmp_path)
        server = make_server(ssh_host="lab", local_port=free_port())
        rs.save_registry(manager.path, [server])

        async def main() -> None:
            await manager.start()
            try:
                for _ in range(200):
                    if calls.exists() and len(calls.read_text().splitlines()) == 4:
                        break
                    await asyncio.sleep(0.05)
                bulk = manager.bulk_tunnels[server.id]
                stream = manager.stream_tunnels[server.id]
                surface = manager.surface_tunnels[server.id]
                ports = (server.local_port, bulk.server.local_port, stream.server.local_port, surface.server.local_port)
                assert len(set(ports)) == 4
                assert manager.bulk_port(server) == bulk.server.local_port
                assert manager.stream_port(server) == stream.server.local_port
                assert manager.surface_port(server) == surface.server.local_port
                assert set(ports[1:]) <= manager._reserved_ports()
                # The registry keeps the one port clients may see; the other ports are this process's business.
                assert rs.load_registry(manager.path) == [server]
                argv = [json.loads(line) for line in calls.read_text().splitlines()]
                forwards = {args[-2]: args for args in argv}
                assert sorted(forwards) == sorted(f"127.0.0.1:{port}:127.0.0.1:7850" for port in ports)
                # JSON and web page tunnels compress, the file-body tunnel does not.
                assert "-C" in forwards[f"127.0.0.1:{server.local_port}:127.0.0.1:7850"]
                assert "-C" in forwards[f"127.0.0.1:{stream.server.local_port}:127.0.0.1:7850"]
                assert "-C" in forwards[f"127.0.0.1:{surface.server.local_port}:127.0.0.1:7850"]
                assert "-C" not in forwards[f"127.0.0.1:{bulk.server.local_port}:127.0.0.1:7850"]
                await manager.remove(server.id)
                assert server.id not in manager.bulk_tunnels and bulk.status["state"] == "stopped"
                assert server.id not in manager.stream_tunnels and stream.status["state"] == "stopped"
                assert server.id not in manager.surface_tunnels and surface.status["state"] == "stopped"
            finally:
                await manager.stop()

        asyncio.run(main())

    def test_hub_proxy_logs_no_traceback_when_the_client_abandons_its_upload(self) -> None:
        # The desktop aborts an upload whose chat closed; the hub used to log a full
        # "Exception in ASGI application" traceback for the ClientDisconnect each time.
        async def main() -> None:
            manager, remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path)
            try:
                with self.assertNoLogs("uvicorn.error", level="ERROR"):
                    _reader, writer = await asyncio.open_connection("127.0.0.1", hub_port)
                    writer.write((
                        f"POST /api/remote/{remote.id}/echo/upload HTTP/1.1\r\nHost: hub\r\nX-AgentsDock-Token: {HUB_TOKEN}\r\n"
                        "Content-Type: application/octet-stream\r\nContent-Length: 100000\r\n\r\n"
                    ).encode() + b"x" * 10)
                    await writer.drain()
                    await asyncio.sleep(0.2)  # the proxy has opened the upstream request and waits for more body
                    writer.close()
                    await writer.wait_closed()
                    await asyncio.sleep(0.5)  # the disconnect surfaces inside the proxy
            finally:
                await close()

        asyncio.run(main())

    def test_hub_proxy_closes_the_upstream_request_when_its_client_leaves(self) -> None:
        # A frozen remote: its ssh forward accepts the connection, the server never answers.
        # The hub kept one upstream socket per abandoned request (clients retry their polls),
        # until it ran out of file descriptors and stopped accepting anyone.
        async def main() -> None:
            manager, _remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path)
            expected_tail = b""
            arrived, upstream_closed = asyncio.Event(), asyncio.Event()

            async def frozen_remote(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
                seen = b""
                while chunk := await reader.read(65536):
                    seen += chunk
                    if seen.endswith(b"\r\n\r\n" + expected_tail):
                        arrived.set()
                upstream_closed.set()
                writer.close()

            frozen_server = await asyncio.start_server(frozen_remote, "127.0.0.1", 0)
            frozen = make_server(id="f0f0f0f0f0f0", name="frozen", local_port=frozen_server.sockets[0].getsockname()[1])
            manager.servers[frozen.id] = frozen
            try:
                with self.assertNoLogs("uvicorn.error", level="ERROR"):
                    for head, expected_tail in ((f"GET /api/remote/{frozen.id}/api/health HTTP/1.1\r\n", b""),
                                                (f"POST /api/remote/{frozen.id}/api/sessions/sess_1/turns HTTP/1.1\r\nContent-Length: 8\r\n", b"body-end")):
                        arrived.clear()
                        upstream_closed.clear()
                        _reader, writer = await asyncio.open_connection("127.0.0.1", hub_port)
                        writer.write(f"{head}Host: hub\r\nX-AgentsDock-Token: {HUB_TOKEN}\r\n\r\n".encode() + expected_tail)
                        await writer.drain()
                        await asyncio.wait_for(arrived.wait(), 5)
                        writer.close()
                        await writer.wait_closed()
                        await asyncio.wait_for(upstream_closed.wait(), 2)
            finally:
                frozen_server.close()
                await close()

        asyncio.run(main())

    def test_hub_pool_forgets_idle_upstream_connections_before_uvicorn_does(self) -> None:
        # The hub must drop idle pooled connections well before the remote's idle
        # keep-alive fires, otherwise a request arriving just before it is written to a
        # connection the remote has already closed. The race needs a real ssh forward
        # (the remote's close arrives late there), so this pins the invariant rather
        # than the race itself. A write is not sent again, so its client stays under
        # uvicorn's default 5 s, which a remote deployed before SERVER_KEEPALIVE_SECONDS
        # still runs.
        manager = rs.RemoteServerManager(self.tmp_path, source_dir=self.tmp_path, manage_tunnels=False)
        try:
            assert manager.http._transport._pool._keepalive_expiry <= uvicorn.Config(FastAPI()).timeout_keep_alive / 2
            assert manager.read_http._transport._pool._keepalive_expiry == rs.READ_KEEPALIVE_SECONDS
            assert rs.READ_KEEPALIVE_SECONDS <= rs.SERVER_KEEPALIVE_SECONDS / 2
        finally:
            asyncio.run(manager.stop())

    def test_hub_proxy_sends_a_read_again_after_a_closed_connection_and_never_a_write(self) -> None:
        async def main() -> None:
            manager, remote, dead, hub_port, close = await hub_with_fake(self.tmp_path)
            received: list[str] = []
            closes_every_request = False

            async def closing_remote(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
                # Answers the first request on a connection and closes under the next one: a remote
                # whose idle keep-alive ran out while the hub still kept the connection.
                answered = False
                try:
                    while head := await reader.readuntil(b"\r\n\r\n"):
                        method = head.split(b" ", 1)[0].decode()
                        length = next((int(line.split(b":")[1]) for line in head.split(b"\r\n") if line.lower().startswith(b"content-length:")), 0)
                        await reader.readexactly(length)
                        received.append(method)
                        if answered or closes_every_request:
                            break
                        answered = True
                        writer.write(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n" + (b"" if method == "HEAD" else b"ok"))
                        await writer.drain()
                except asyncio.IncompleteReadError:
                    pass
                finally:
                    writer.close()

            listener = await asyncio.start_server(closing_remote, "127.0.0.1", 0)
            closing = make_server(id="closingclose", name="closing", local_port=listener.sockets[0].getsockname()[1])
            manager.servers[closing.id] = closing
            sent: list[tuple[str, str]] = []
            for name in ("http", "read_http"):
                def recording(request: httpx.Request, *, name: str = name, send=getattr(manager, name).send, **kwargs):
                    sent.append((name, request.method))
                    return send(request, **kwargs)
                getattr(manager, name).send = recording
            base = f"http://127.0.0.1:{hub_port}/api/remote/{closing.id}"
            headers = {"X-AgentsDock-Token": HUB_TOKEN}
            try:
                async with httpx.AsyncClient() as client:
                    # The second read meets the kept connection as the remote closes it; it is sent again and answered.
                    assert [(await client.get(f"{base}/a", headers=headers)).status_code for _ in range(2)] == [200, 200]
                    assert received == ["GET", "GET", "GET"]
                    # HEAD is a read as well.
                    assert (await client.head(f"{base}/a", headers=headers)).status_code == 200
                    assert received[3:] == ["HEAD", "HEAD"]
                    # Sent again once, not until it succeeds.
                    closes_every_request = True
                    response = await client.get(f"{base}/a", headers=headers)
                    assert response.status_code == 502 and response.json()["detail"]["code"] == "remote_proxy_error"
                    assert received[5:] == ["GET", "GET"]
                    closes_every_request = False
                    # A write is never sent again: the remote may have acted on the first.
                    assert (await client.post(f"{base}/b", headers=headers, content=b"x")).status_code == 200
                    response = await client.post(f"{base}/b", headers=headers, content=b"x")
                    assert response.status_code == 502 and response.json()["detail"]["code"] == "remote_proxy_error"
                    assert received[7:] == ["POST", "POST"]
                # Reads went through the client that keeps connections for READ_KEEPALIVE_SECONDS, writes through the other.
                assert sent == [("read_http", method) for method in received[:7]] + [("http", "POST"), ("http", "POST")]
            finally:
                listener.close()
                await close()

        asyncio.run(main())

    def test_ws_proxy_rewrites_token_subprotocol_and_relays_close_codes(self) -> None:
        async def main() -> None:
            manager, remote, dead, hub_port, close = await hub_with_fake(self.tmp_path)
            hub_protocol = "agentsdock-token." + base64.urlsafe_b64encode(HUB_TOKEN.encode()).decode().rstrip("=")
            remote_protocol = rs.token_subprotocol(REMOTE_TOKEN)
            url = f"ws://127.0.0.1:{hub_port}/api/remote/{remote.id}/ws"
            try:
                # Token protocol first: the fake upstream selects it, the client gets its own protocol echoed back.
                async with websocket_connect(url, subprotocols=[hub_protocol, "agentsdock-events-v1"]) as ws:
                    assert ws.subprotocol == hub_protocol
                    hello = json.loads(await ws.recv())
                    assert hello["protocols"] == [remote_protocol, "agentsdock-events-v1"] and hello["header_token"] is None
                    await ws.send("ping")
                    assert await ws.recv() == "echo:ping"
                    await ws.send(b"\x00\x01\x02")
                    assert await ws.recv() == b"\x02\x01\x00"
                    await ws.send("close")
                    with self.assertRaises(websockets.exceptions.ConnectionClosed) as closed:
                        await ws.recv()
                    assert closed.exception.rcvd.code == 4001 and closed.exception.rcvd.reason == "bye"

                # Query-string token (mobile) is swapped and no header credential is invented.
                async with websocket_connect(f"{url}?after=5&token={HUB_TOKEN}", subprotocols=["agentsdock-events-v1"]) as ws:
                    assert ws.subprotocol == "agentsdock-events-v1"
                    hello = json.loads(await ws.recv())
                    assert hello["query"] == f"after=5&token={REMOTE_TOKEN}" and hello["header_token"] is None

                # Header token (electron) is swapped in place.
                async with websocket_connect(url, additional_headers={"X-AgentsDock-Token": HUB_TOKEN}) as ws:
                    hello = json.loads(await ws.recv())
                    assert hello["header_token"] == REMOTE_TOKEN

                # Unreachable remote closes with 1011 before any frame.
                with self.assertRaises(websockets.exceptions.InvalidStatus):
                    await websocket_connect(f"ws://127.0.0.1:{hub_port}/api/remote/{dead.id}/ws")
            finally:
                await close()

        asyncio.run(main())

    def test_ws_proxy_rejects_unauthenticated_clients(self) -> None:
        async def main() -> None:
            manager, remote, dead, hub_port, close = await hub_with_fake(self.tmp_path, ws_authorized=lambda ws: False)
            try:
                with self.assertRaises(websockets.exceptions.InvalidStatus) as rejected:
                    await websocket_connect(f"ws://127.0.0.1:{hub_port}/api/remote/{remote.id}/ws")
                assert rejected.exception.response.status_code == 403
            finally:
                await close()

        asyncio.run(main())

    def test_ws_proxy_tolerates_client_leaving_during_upstream_handshake(self) -> None:
        # Over a slow tunnel the upstream handshake takes a while; a client that gives
        # up meanwhile used to make ws.accept raise inside the route (a traceback per
        # occurrence) and leak the already-open upstream socket.
        async def main() -> None:
            manager, remote, dead, hub_port, close = await hub_with_fake(self.tmp_path)
            try:
                with self.assertRaises(asyncio.TimeoutError):
                    await asyncio.wait_for(websocket_connect(f"ws://127.0.0.1:{hub_port}/api/remote/{remote.id}/slow-ws"), 0.1)
                await asyncio.sleep(0.6)
            finally:
                await close()

        # uvicorn's loggers propagate to root (log_config=None in serve()), so
        # a root handler at ERROR sees the route's ASGI exception if one leaks.
        records: list[logging.LogRecord] = []
        handler = logging.Handler(level=logging.ERROR)
        handler.emit = records.append
        root = logging.getLogger()
        previous_level = root.level
        root.addHandler(handler)
        root.setLevel(logging.ERROR)
        try:
            asyncio.run(main())
        finally:
            root.removeHandler(handler)
            root.setLevel(previous_level)
        assert not [record for record in records if "Exception in ASGI application" in record.getMessage()]

    def test_http_proxy_reports_remote_auth_mismatch_as_502_and_keeps_route_401s(self) -> None:
        # 2026-11-28: a hub holding a stale remote token relayed the remote's 401 verbatim,
        # which made clients treat a remote credential mismatch as a bad hub token.
        async def main() -> None:
            expected_token = {"value": "other-" + "x" * 32}
            health_status = {"override": None}
            health_hits = {"count": 0}
            upstream = FastAPI()

            @upstream.get("/api/health")
            async def health(request: Request) -> Response:
                health_hits["count"] += 1
                if health_status["override"] is not None:
                    return JSONResponse({"detail": "error"}, status_code=health_status["override"])
                if request.headers.get("x-agentsdock-token") != expected_token["value"]:
                    return JSONResponse({"detail": "unauthorized"}, status_code=401)
                return JSONResponse({"ok": True, "server_identity": "remote-1"})

            @upstream.get("/api/sessions/{rest:path}")
            async def sessions(request: Request, rest: str) -> Response:
                if request.headers.get("x-agentsdock-token") != expected_token["value"]:
                    return JSONResponse({"detail": "unauthorized"}, status_code=401)
                return JSONResponse({"session": rest})

            @upstream.get("/bearer")
            async def bearer(request: Request) -> Response:
                if request.headers.get("authorization") == f"Bearer {expected_token['value']}":
                    return JSONResponse({"ok": True})
                return JSONResponse({"detail": "unauthorized"}, status_code=401)

            manager, remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path, upstream=upstream)
            base = f"http://127.0.0.1:{hub_port}/api/remote/{remote.id}"
            client_auth_re = re.compile(r"\b(?:401|403|unauthori[sz]ed|forbidden|authentication|access token|bad token|invalid token|sign in)\b", re.I)
            try:
                assert not client_auth_re.search(rs.REMOTE_AUTH_MISMATCH_MESSAGE)
                async with httpx.AsyncClient() as client:
                    # /api/health with a swapped token maps straight to 502 without a second probe.
                    response = await client.get(f"{base}/api/health", headers={"X-AgentsDock-Token": HUB_TOKEN})
                    assert response.status_code == 502
                    assert response.json() == {"detail": {"code": "remote_auth_mismatch", "remote_id": remote.id, "message": rs.REMOTE_AUTH_MISMATCH_MESSAGE}}
                    assert health_hits["count"] == 1

                    # Another route's 401 confirms via /api/health and maps to 502 too.
                    response = await client.get(f"{base}/api/sessions/s1", headers={"X-AgentsDock-Token": HUB_TOKEN})
                    assert response.status_code == 502
                    assert response.json()["detail"]["code"] == "remote_auth_mismatch"
                    assert health_hits["count"] == 2

                    # A request carrying no credentials (e.g. unauthenticated hub) keeps 401 and does not probe.
                    assert (await client.get(f"{base}/api/sessions/s1")).status_code == 401
                    assert health_hits["count"] == 2

                    # A non-401 error during the health probe leaves the route's 401 intact.
                    health_status["override"] = 500
                    assert (await client.get(f"{base}/api/sessions/s1", headers={"X-AgentsDock-Token": HUB_TOKEN})).status_code == 401
                    health_status["override"] = None

                    # Once the remote's token matches again, route-specific and credential-less 401s pass through.
                    expected_token["value"] = REMOTE_TOKEN
                    assert (await client.get(f"{base}/api/health", headers={"X-AgentsDock-Token": HUB_TOKEN})).status_code == 200
                    assert (await client.get(f"{base}/bearer", headers={"X-AgentsDock-Token": HUB_TOKEN})).status_code == 401
                    assert (await client.get(f"{base}/api/health")).status_code == 401
            finally:
                await close()

        asyncio.run(main())

    def test_ws_proxy_maps_remote_auth_mismatch_to_1011_and_keeps_route_4401(self) -> None:
        async def main() -> None:
            expected_token = {"value": "other-" + "x" * 32}
            upstream = FastAPI()

            @upstream.get("/api/health")
            async def health(request: Request) -> Response:
                if request.headers.get("x-agentsdock-token") != expected_token["value"]:
                    return JSONResponse({"detail": "unauthorized"}, status_code=401)
                return JSONResponse({"ok": True})

            @upstream.websocket("/ws-4401")
            async def ws_4401(ws: WebSocket) -> None:
                await ws.accept()
                await ws.close(code=4401)

            manager, remote, _dead, hub_port, close = await hub_with_fake(self.tmp_path, upstream=upstream)
            base = f"http://127.0.0.1:{hub_port}/api/remote/{remote.id}"
            url = f"ws://127.0.0.1:{hub_port}/api/remote/{remote.id}/ws-4401"
            client_auth_re = re.compile(r"\b(?:401|403|unauthori[sz]ed|forbidden|authentication|access token|bad token|invalid token|sign in)\b", re.I)
            try:
                assert not client_auth_re.search(rs.REMOTE_AUTH_MISMATCH_WS_REASON)
                # First mismatch closes post-accept with 1011 instead of 4401 so clients do not revoke hub auth.
                async with websocket_connect(url, additional_headers={"X-AgentsDock-Token": HUB_TOKEN}) as ws:
                    with self.assertRaises(websockets.exceptions.ConnectionClosed) as closed:
                        await ws.recv()
                    assert closed.exception.rcvd.code == 1011
                    assert closed.exception.rcvd.reason == rs.REMOTE_AUTH_MISMATCH_WS_REASON

                # Repeat reconnect while mismatch is cached is rejected pre-accept so desktop clients back off.
                with self.assertRaises(websockets.exceptions.InvalidStatus):
                    async with websocket_connect(url, additional_headers={"X-AgentsDock-Token": HUB_TOKEN}):
                        pass

                # A credential-less WebSocket still relays 4401 even while the hub token is mismatched.
                async with websocket_connect(url) as ws:
                    with self.assertRaises(websockets.exceptions.ConnectionClosed) as closed:
                        await ws.recv()
                    assert closed.exception.rcvd.code == 4401

                # Once /api/health accepts the token again, the mismatch cache clears and route 4401 passes through.
                expected_token["value"] = REMOTE_TOKEN
                async with httpx.AsyncClient() as client:
                    assert (await client.get(f"{base}/api/health", headers={"X-AgentsDock-Token": HUB_TOKEN})).status_code == 200
                async with websocket_connect(url, additional_headers={"X-AgentsDock-Token": HUB_TOKEN}) as ws:
                    with self.assertRaises(websockets.exceptions.ConnectionClosed) as closed:
                        await ws.recv()
                    assert closed.exception.rcvd.code == 4401
            finally:
                await close()

        asyncio.run(main())

    def _run_proxy_regression_case(self, run_case) -> None:
        async def main() -> None:
            seen_ws_frames: list[tuple[str, object]] = []
            seen_ws_paths: list[str] = []
            upstream = FastAPI()

            @upstream.get("/api/files/{rest:path}")
            async def files_echo(request: Request, rest: str) -> Response:
                del rest
                raw_path = request.scope.get("raw_path", b"").decode("latin-1")
                raw_query = request.scope.get("query_string", b"").decode("latin-1")
                return JSONResponse({"raw_path": raw_path, "query": raw_query})

            @upstream.websocket("/api/sessions/{session_id}/ports/{port}/tunnel/ws")
            async def port_tunnel(ws: WebSocket, session_id: str, port: int) -> None:
                del session_id, port
                await ws.accept()
                mode = ws.query_params.get("mode", "")
                if mode == "burst":
                    # >16 binary frames burst before upstream closes must not deadlock hub pump_down on ack send.
                    for i in range(24):
                        await ws.send_bytes(f"chunk-{i}".encode())
                    await ws.close(code=1000, reason="done")
                    return
                if mode == "close_on_upload":
                    # Upstream closes with a specific code while the client is concurrently uploading.
                    await ws.send_bytes(b"final-down-frame")
                    await ws.close(code=4502, reason="upstream refused")
                    return
                if mode == "reject_text":
                    try:
                        while True:
                            msg = await ws.receive()
                            if msg["type"] == "websocket.disconnect":
                                break
                            seen_ws_frames.append(("text" if msg.get("text") is not None else "bytes", msg.get("text") or msg.get("bytes")))
                    except Exception:
                        pass
                    return
                await ws.close(code=1000)

            @upstream.websocket("/api/echo/{rest:path}")
            async def echo_ws(ws: WebSocket, rest: str) -> None:
                del rest
                raw_path = ws.scope.get("raw_path", b"").decode("latin-1")
                raw_query = ws.scope.get("query_string", b"").decode("latin-1")
                seen_ws_paths.append(raw_path + ("?" + raw_query if raw_query else ""))
                await ws.accept()
                await ws.send_text("ok")
                await ws.close(code=1000)

            upstream_server, upstream_task, upstream_port = await serve(upstream)
            manager = rs.RemoteServerManager(self.tmp_path, source_dir=self.tmp_path, manage_tunnels=False)
            remote = make_server(local_port=upstream_port)
            manager.servers[remote.id] = remote
            allow_http = {"value": True}
            allow_tunnel = {"value": True}
            hub = FastAPI()
            rs.register_remote_server_routes(
                hub,
                manager=manager,
                authorize_admin=lambda request: None,
                proxy_authorized=lambda request: allow_http["value"],
                websocket_authorized=lambda ws: True,
                port_tunnel_websocket_authorized=lambda ws: allow_tunnel["value"],
                **vars(hub_hooks()),
            )
            hub_server, hub_task, hub_port = await serve(hub)
            base_http = f"http://127.0.0.1:{hub_port}/api/remote/{remote.id}"
            base_ws = f"ws://127.0.0.1:{hub_port}/api/remote/{remote.id}"
            try:
                await run_case(
                    base_http=base_http,
                    base_ws=base_ws,
                    allow_http=allow_http,
                    allow_tunnel=allow_tunnel,
                    seen_ws_frames=seen_ws_frames,
                    seen_ws_paths=seen_ws_paths,
                )
            finally:
                await manager.stop()
                await stop(hub_server, hub_task)
                await stop(upstream_server, upstream_task)

        asyncio.run(main())

    def test_remote_proxy_rejects_unauthorized_http_and_port_tunnel_ws(self) -> None:
        async def run(*, base_http, base_ws, allow_http, allow_tunnel, **_unused) -> None:
            allow_http["value"] = False
            async with httpx.AsyncClient() as client:
                res = await client.get(f"{base_http}/api/files/a")
                self.assertEqual(res.status_code, 401)
            allow_http["value"] = True

            allow_tunnel["value"] = False
            with self.assertRaises(websockets.exceptions.InvalidStatus):
                async with websocket_connect(f"{base_ws}/api/sessions/browser_1/ports/8080/tunnel/ws"):
                    pass

        self._run_proxy_regression_case(run)

    def test_remote_proxy_preserves_percent_encoded_delimiters_in_http_and_ws_paths(self) -> None:
        async def run(*, base_http, base_ws, seen_ws_paths, **_unused) -> None:
            async with httpx.AsyncClient() as client:
                res = await client.get(f"{base_http}/api/files/dir%3Fevil=1%23frag?real=2")
                self.assertEqual(res.status_code, 200)
                body = res.json()
                self.assertIn("%3F", body["raw_path"].upper())
                self.assertIn("%23", body["raw_path"].upper())
                self.assertEqual(body["query"], "real=2")

            async with websocket_connect(f"{base_ws}/api/echo/part%3Fx=1?real=1") as ws:
                self.assertEqual(await ws.recv(), "ok")
            self.assertTrue(any("%3F" in p.upper() and p.endswith("?real=1") for p in seen_ws_paths), seen_ws_paths)

        self._run_proxy_regression_case(run)

    def test_port_tunnel_burst_before_upstream_close_does_not_deadlock(self) -> None:
        async def run(*, base_ws, **_unused) -> None:
            chunks: list[bytes] = []
            async with websocket_connect(f"{base_ws}/api/sessions/browser_1/ports/8080/tunnel/ws?mode=burst") as ws:
                try:
                    while True:
                        chunks.append(await asyncio.wait_for(ws.recv(), timeout=3.0))
                except websockets.exceptions.ConnectionClosed as closed:
                    self.assertEqual(closed.rcvd.code, 1000)
            self.assertEqual(len(chunks), 24)

        self._run_proxy_regression_case(run)

    def test_port_tunnel_preserves_upstream_close_code_and_final_frame_during_upload(self) -> None:
        async def run(*, base_ws, **_unused) -> None:
            received_before_close: list[bytes] = []
            async with websocket_connect(f"{base_ws}/api/sessions/browser_1/ports/8080/tunnel/ws?mode=close_on_upload") as ws:
                try:
                    for _ in range(5):
                        await ws.send(b"upload-data")
                except Exception:
                    pass
                with self.assertRaises(websockets.exceptions.ConnectionClosed) as closed:
                    while True:
                        received_before_close.append(await asyncio.wait_for(ws.recv(), timeout=3.0))
                self.assertEqual(closed.exception.rcvd.code, 4502)
            self.assertIn(b"final-down-frame", received_before_close)

        self._run_proxy_regression_case(run)

    def test_port_tunnel_rejects_client_text_frames_with_4406(self) -> None:
        async def run(*, base_ws, seen_ws_frames, **_unused) -> None:
            async with websocket_connect(f"{base_ws}/api/sessions/browser_1/ports/8080/tunnel/ws?mode=reject_text") as ws:
                await ws.send('{"type":"ack","bytes":99999999}')
                with self.assertRaises(websockets.exceptions.ConnectionClosed) as closed:
                    await asyncio.wait_for(ws.recv(), timeout=3.0)
                self.assertEqual(closed.exception.rcvd.code, 4406)
            await asyncio.sleep(0.05)
            self.assertEqual(seen_ws_frames, [])

        self._run_proxy_regression_case(run)


class SkyProxyFallbackTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp_path = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_rewrite_sky_ws_proxy_command_wraps_native_ws_proxy_and_preserves_custom_commands(self) -> None:
        cli_dir = self.tmp_path / "sky cli dir"
        ws_proxy = cli_dir / "ws-proxy"
        sky_python = cli_dir / "sky-python" / "bin" / "python3"
        sky_python.parent.mkdir(parents=True)
        ws_proxy.write_text("#!/bin/sh\n", encoding="utf-8")
        sky_python.write_text("#!/bin/sh\n", encoding="utf-8")
        ws_proxy.chmod(0o700)
        sky_python.chmod(0o700)

        native = (
            "ssh -tt -i '~/.sky/generated/ssh-keys/c1.key' -o StrictHostKeyChecking=no "
            f"-W '[%h]:%p' sky@127.0.0.1 -o ProxyCommand=\"{shlex.quote(str(ws_proxy))} https://sky.example c1 kubernetes-pod-ssh-proxy\""
        )
        # Unset env leaves Sky's command untouched.
        with mock.patch.dict(os.environ, {rs.SKY_PROXY_JUMP_ENV: ""}):
            self.assertEqual(rs.rewrite_sky_ws_proxy_command(native), native)

        # Configured jump host wraps only Sky's ws-proxy and preserves %h/%p for outer ssh.
        with mock.patch.dict(os.environ, {rs.SKY_PROXY_JUMP_ENV: "jump_box"}):
            rewritten = rs.rewrite_sky_ws_proxy_command(native)
        self.assertIn(str(sky_python), rewritten)
        self.assertIn(str(rs.SKY_WS_PROXY_SCRIPT), rewritten)
        self.assertIn("jump_box", rewritten)
        self.assertIn("[%h]:%p", rewritten)
        # Validate ssh_config parsing and shell quoting round-trip with a path containing spaces.
        cfg = self.tmp_path / "ssh_config"
        cfg.write_text(f"Host c1\n  HostName 10.0.0.1\n  ProxyCommand {rewritten}\n", encoding="utf-8")
        resolved = asyncio.run(rs.resolved_ssh_options("c1", cfg))
        self.assertEqual(resolved["proxycommand"][0], rewritten)
        tokens = shlex.split(rewritten)
        inner_opt = tokens[tokens.index("-o", tokens.index("sky@127.0.0.1")) + 1]
        self.assertTrue(inner_opt.startswith("ProxyCommand="))
        inner_argv = shlex.split(inner_opt.split("=", 1)[1])
        self.assertEqual(
            inner_argv,
            [str(sky_python.resolve()), str(rs.SKY_WS_PROXY_SCRIPT), "jump_box", str(ws_proxy), "https://sky.example", "c1", "kubernetes-pod-ssh-proxy"],
        )

        # An explicit non-ws-proxy override (for example a custom transport script) is left untouched.
        custom = "ssh -W '[%h]:%p' sky@127.0.0.1 -o ProxyCommand=\"/usr/bin/python3 /tmp/custom_proxy.py https://sky.example c1\""
        with mock.patch.dict(os.environ, {rs.SKY_PROXY_JUMP_ENV: "jump_box"}):
            self.assertEqual(rs.rewrite_sky_ws_proxy_command(custom), custom)

        # Invalid jump host fails loudly rather than injecting ssh flags.
        with mock.patch.dict(os.environ, {rs.SKY_PROXY_JUMP_ENV: "-oProxyCommand=evil"}):
            with self.assertRaises(OSError):
                rs.sky_proxy_jump()

    def test_sky_login_reason_reports_unreachable_api_server(self) -> None:
        bin_dir = self.tmp_path / "bin"
        bin_dir.mkdir()
        sky = bin_dir / "sky"
        sky.write_text(
            f"""#!{sys.executable}
import sys
if sys.argv[1:3] == ["api", "info"]:
    print("Could not connect to SkyPilot API server at https://sky.example")
    sys.exit(0)
""",
            encoding="utf-8",
        )
        sky.chmod(0o700)
        cfg = self.tmp_path / "config.yaml"
        cfg.write_text("api_server:\n  endpoint: https://sky.example\n", encoding="utf-8")
        with (
            mock.patch.dict(os.environ, {"PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}", rs.SKY_PROXY_JUMP_ENV: ""}),
            mock.patch.object(rs, "SKY_CONFIG_FILE", cfg),
            mock.patch.object(rs, "SKY_API_INFO", (None, 0.0)),
            mock.patch.object(rs, "SKY_LOGIN", (None, 0.0)),
        ):
            reason = asyncio.run(rs.sky_login_reason("oci@cluster-a"))
        assert reason is not None
        self.assertIn("https://sky.example", reason)
        self.assertIn(rs.SKY_PROXY_JUMP_ENV, reason)

        # Also diagnose timeouts when `sky api info` raises OSError.
        with (
            mock.patch.dict(os.environ, {"PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}", rs.SKY_PROXY_JUMP_ENV: ""}),
            mock.patch.object(rs, "SKY_CONFIG_FILE", cfg),
            mock.patch.object(rs, "SKY_API_INFO", (None, 0.0)),
            mock.patch.object(rs, "SKY_LOGIN", (None, 0.0)),
            mock.patch.object(rs, "cli_output", mock.AsyncMock(side_effect=OSError("sky api timed out."))),
        ):
            timeout_reason = asyncio.run(rs.sky_login_reason("oci@cluster-a"))
        assert timeout_reason is not None
        self.assertIn("https://sky.example", timeout_reason)
        self.assertIn(rs.SKY_PROXY_JUMP_ENV, timeout_reason)

    def test_sky_cli_env_connect_tunnel_scopes_to_api_endpoint_when_direct_tcp_fails(self) -> None:
        cfg = self.tmp_path / "config.yaml"
        cfg.write_text("api_server:\n  endpoint: https://sky.example:8443\n", encoding="utf-8")
        fake_ssh = self.tmp_path / "fake-ssh"
        recorded = self.tmp_path / "ssh-argv.json"
        fake_ssh.write_text(
            f"""#!{sys.executable}
import json, sys
open({str(recorded)!r}, "w").write(json.dumps(sys.argv[1:]))
data = sys.stdin.buffer.read(4)
sys.stdout.buffer.write(b"ECHO:" + data)
sys.stdout.buffer.flush()
""",
            encoding="utf-8",
        )
        fake_ssh.chmod(0o700)

        async def run() -> None:
            with (
                mock.patch.dict(os.environ, {rs.SKY_PROXY_JUMP_ENV: "jump_box"}),
                mock.patch.object(rs, "SKY_CONFIG_FILE", cfg),
                mock.patch.object(rs, "ssh_binary", return_value=str(fake_ssh)),
                mock.patch.object(asyncio, "open_connection", wraps=asyncio.open_connection) as orig_open,
            ):
                real_open = orig_open._mock_wraps

                async def fail_api_only(host, port, *a, **kw):
                    if host == "sky.example" and port == 8443:
                        raise OSError("network unreachable")
                    return await real_open(host, port, *a, **kw)

                with mock.patch.object(asyncio, "open_connection", side_effect=fail_api_only):
                    async with rs.sky_cli_env({"NO_PROXY": "127.0.0.1", "PATH": "/usr/bin"}) as env:
                        proxy_url = env["HTTPS_PROXY"]
                        self.assertNotIn("NO_PROXY", env)
                        port = int(proxy_url.rsplit(":", 1)[1])

                        # Other targets are refused with 403 Forbidden.
                        r1, w1 = await real_open("127.0.0.1", port)
                        w1.write(b"CONNECT evil.example:443 HTTP/1.1\r\nHost: evil.example:443\r\n\r\n")
                        await w1.drain()
                        resp1 = await r1.read(64)
                        w1.close()
                        await w1.wait_closed()
                        self.assertTrue(resp1.startswith(b"HTTP/1.1 403"), resp1)

                        # The configured Sky API endpoint is tunneled over ssh -W to jump_box.
                        r2, w2 = await real_open("127.0.0.1", port)
                        w2.write(b"CONNECT sky.example:8443 HTTP/1.1\r\nHost: sky.example:8443\r\n\r\n")
                        await w2.drain()
                        header = await r2.readuntil(b"\r\n\r\n")
                        self.assertTrue(header.startswith(b"HTTP/1.1 200"), header)
                        w2.write(b"PING")
                        await w2.drain()
                        payload = await r2.read(16)
                        w2.close()
                        await w2.wait_closed()
                        self.assertEqual(payload, b"ECHO:PING")

        asyncio.run(run())
        ssh_argv = json.loads(recorded.read_text(encoding="utf-8"))
        self.assertIn("-W", ssh_argv)
        self.assertEqual(ssh_argv[ssh_argv.index("-W") + 1], "sky.example:8443")
        self.assertEqual(ssh_argv[-1], "jump_box")

    def test_sky_ws_proxy_direct_exec_and_jump_fallback(self) -> None:
        import sky_ws_proxy

        # 1. Direct TCP reachable -> execs native ws-proxy directly.
        class _Exec(BaseException):
            pass

        exec_calls: list[tuple[str, list[str]]] = []

        def fake_execv(path: str, argv: list[str]) -> None:
            exec_calls.append((path, argv))
            raise _Exec()

        with (
            mock.patch.object(sky_ws_proxy, "direct_tcp_reachable", return_value=True),
            mock.patch.object(os, "execv", side_effect=fake_execv),
            self.assertRaises(_Exec),
        ):
            sky_ws_proxy.main(["sky_ws_proxy.py", "jump_box", "/opt/sky/ws-proxy", "https://sky.example", "c1", "kubernetes-pod-ssh-proxy"])
        self.assertEqual(exec_calls, [("/opt/sky/ws-proxy", ["/opt/sky/ws-proxy", "https://sky.example", "c1", "kubernetes-pod-ssh-proxy"])])

        # 2. Direct TCP unreachable -> tunnels matching wss endpoint over ssh -W, hedges silent
        # first-frame stalls without discarding slow-but-progressing attempts, preserves the
        # buffered first frame, and rejects mismatched URIs.
        fake_ssh = self.tmp_path / "fake-ssh"
        fake_ssh.write_text(f"#!{sys.executable}\nimport time\ntime.sleep(30)\n", encoding="utf-8")
        fake_ssh.chmod(0o700)
        captured: dict[str, object] = {}
        attempt_calls: list[dict[str, object]] = []
        closed_attempts: list[int] = []

        class _FakeInvalidStatus(Exception):
            pass

        class _FakeConnClosed(Exception):
            pass

        class _FakeWS:
            def __init__(self, idx: int, frames: list[object]) -> None:
                self.idx = idx
                self._frames = list(frames)

            async def recv(self):
                nxt = self._frames.pop(0)
                if isinstance(nxt, tuple) and nxt[0] == "DELAY":
                    await asyncio.sleep(nxt[1])
                    nxt = nxt[2]
                if isinstance(nxt, BaseException):
                    raise nxt
                return nxt

        class _FakeCM:
            def __init__(self, idx: int, frames: list[object], enter_exc: BaseException | None = None) -> None:
                self.idx = idx
                self.frames = frames
                self.enter_exc = enter_exc

            async def __aenter__(self):
                if self.enter_exc is not None:
                    raise self.enter_exc
                return _FakeWS(self.idx, self.frames)

            async def __aexit__(self, exc_type, exc, tb):
                closed_attempts.append(self.idx)
                return False

        scripted_cms: list[_FakeCM] = []

        class FakeWsClient:
            @staticmethod
            def connect(uri: str, *args, **kwargs):
                attempt_calls.append({"uri": uri, "kwargs": dict(kwargs)})
                return scripted_cms.pop(0)

        fake_pkg = types.ModuleType("websockets")
        fake_asyncio = types.ModuleType("websockets.asyncio")
        fake_exceptions = types.ModuleType("websockets.exceptions")
        fake_exceptions.ConnectionClosed = _FakeConnClosed  # type: ignore[attr-defined]
        fake_asyncio.client = FakeWsClient  # type: ignore[attr-defined]
        fake_pkg.asyncio = fake_asyncio  # type: ignore[attr-defined]
        fake_pkg.exceptions = fake_exceptions  # type: ignore[attr-defined]

        def fake_run_module(name: str, run_name: str):
            captured["module"] = name
            captured["argv"] = list(sys.argv)
            captured["ssl_cert_file"] = os.environ.get("SSL_CERT_FILE")
            with self.assertRaises(OSError):
                FakeWsClient.connect("wss://other.example/ws")

            async def exercise() -> None:
                # Case A (bimodal): attempt 1 stalls, hedge attempt 2 drops with ConnectionClosed,
                # replacement attempt 3 delivers banner + payload, and attempt 1 is cancelled/closed.
                scripted_cms[:] = [
                    _FakeCM(1, [("DELAY", 5.0, b"too-late")]),
                    _FakeCM(2, [_FakeConnClosed("dropped")]),
                    _FakeCM(3, [b"\x00SSH-2.0-test\r\n", b"\x00payload"]),
                ]
                async with FakeWsClient.connect("wss://sky.example/kubernetes-pod-ssh-proxy", open_timeout=60) as ws:
                    captured["first"] = await ws.recv()
                    captured["second"] = await ws.recv()

                # Case B (congested): attempt 1 takes longer than hedge delay so attempt 2 launches,
                # but attempt 1 still finishes first and wins while attempt 2 is cancelled/closed.
                scripted_cms[:] = [
                    _FakeCM(4, [("DELAY", 0.12, b"\x00SSH-2.0-slow-win\r\n")]),
                    _FakeCM(5, [("DELAY", 5.0, b"too-late")]),
                ]
                async with FakeWsClient.connect("wss://sky.example/kubernetes-pod-ssh-proxy", open_timeout=60) as ws:
                    captured["slow_win"] = await ws.recv()

                # Both slots stay silent. The hedge rotates, leaving the first attempt alive.
                before_silent = len(attempt_calls)
                scripted_cms[:] = [
                    _FakeCM(8, [("DELAY", 5.0, b"silent-1")]),
                    _FakeCM(9, [("DELAY", 5.0, b"silent-2")]),
                    _FakeCM(10, [b"\x00SSH-2.0-attempt-3-win\r\n"]),
                ]
                async with asyncio.timeout(1.0):
                    async with FakeWsClient.connect("wss://sky.example/kubernetes-pod-ssh-proxy", open_timeout=60) as ws:
                        captured["silent_recovery"] = await ws.recv()
                captured["silent_attempts"] = len(attempt_calls) - before_silent

                # Every backend is slower than the hedge's rotation interval.
                scripted_cms[:] = [
                    _FakeCM(i, [("DELAY", 0.28, f"slow-{i}")]) for i in (11, 12, 13)
                ]
                async with asyncio.timeout(1.0):
                    async with FakeWsClient.connect("wss://sky.example/kubernetes-pod-ssh-proxy", open_timeout=60) as ws:
                        captured["slow_cluster"] = await ws.recv()

                # Even a last attempt starting after a stall shares the original deadline.
                scripted_cms[:] = [_FakeCM(i, [("DELAY", 0.36, b"too-late")]) for i in (14, 15, 16)]
                with mock.patch.object(sky_ws_proxy, "FIRST_FRAME_TIMEOUT_SECONDS", 0.32):
                    with self.assertRaises(TimeoutError):
                        async with FakeWsClient.connect("wss://sky.example/kubernetes-pod-ssh-proxy", open_timeout=60):
                            self.fail("a silent cluster exceeded the shared deadline")

                # Non-retryable auth/handshake errors fail immediately on attempt 1.
                before = len(attempt_calls)
                scripted_cms[:] = [_FakeCM(6, [], enter_exc=_FakeInvalidStatus("HTTP 403"))]
                with self.assertRaises(_FakeInvalidStatus):
                    async with FakeWsClient.connect("wss://sky.example/kubernetes-pod-ssh-proxy", open_timeout=60):
                        pass
                captured["invalid_status_attempts"] = len(attempt_calls) - before

                # SSL verification errors also fail immediately without retrying.
                import ssl
                before = len(attempt_calls)
                scripted_cms[:] = [_FakeCM(7, [], enter_exc=ssl.SSLCertVerificationError("bad cert"))]
                with self.assertRaises(ssl.SSLError):
                    async with FakeWsClient.connect("wss://sky.example/kubernetes-pod-ssh-proxy", open_timeout=60):
                        pass
                captured["ssl_error_attempts"] = len(attempt_calls) - before

            asyncio.run(exercise())

        ca_bundle = self.tmp_path / "requests-ca-bundle.pem"
        ca_bundle.write_text("ca", encoding="utf-8")
        clean_env = {k: v for k, v in os.environ.items() if k not in ("SSL_CERT_FILE", "REQUESTS_CA_BUNDLE")}
        with (
            mock.patch.dict(os.environ, clean_env, clear=True),
            mock.patch.object(sky_ws_proxy, "SKY_CA_BUNDLE", ca_bundle),
            mock.patch.object(sky_ws_proxy, "direct_tcp_reachable", return_value=False),
            mock.patch.object(sky_ws_proxy, "FIRST_FRAME_HEDGE_DELAY_SECONDS", 0.05),
            mock.patch.object(sky_ws_proxy, "FIRST_FRAME_ATTEMPT_TIMEOUT_SECONDS", 0.16),
            mock.patch.object(sky_ws_proxy, "MAX_HEDGE_CONCURRENCY", 2),
            mock.patch.object(sky_ws_proxy, "MAX_FIRST_FRAME_ATTEMPTS", 3),
            mock.patch.object(shutil, "which", return_value=str(fake_ssh)),
            mock.patch.dict(
                sys.modules,
                {"websockets": fake_pkg, "websockets.asyncio": fake_asyncio, "websockets.exceptions": fake_exceptions},
            ),
            mock.patch.object(sky_ws_proxy.runpy, "run_module", side_effect=fake_run_module),
        ):
            sky_ws_proxy.main(["sky_ws_proxy.py", "jump_box", "/opt/sky/ws-proxy", "https://sky.example", "c1", "kubernetes-pod-ssh-proxy"])

        self.assertEqual(captured["module"], "sky.templates.websocket_proxy")
        self.assertEqual(captured["argv"], ["/opt/sky/ws-proxy", "https://sky.example", "c1", "kubernetes-pod-ssh-proxy"])
        self.assertEqual(captured["ssl_cert_file"], str(ca_bundle))
        self.assertEqual(captured["first"], b"\x00SSH-2.0-test\r\n")
        self.assertEqual(captured["second"], b"\x00payload")
        self.assertEqual(captured["slow_win"], b"\x00SSH-2.0-slow-win\r\n")
        self.assertEqual(captured["silent_recovery"], b"\x00SSH-2.0-attempt-3-win\r\n")
        self.assertEqual(captured["silent_attempts"], 3)
        self.assertEqual(captured["slow_cluster"], "slow-11")
        self.assertEqual(set(closed_attempts), {1, 2, 3, 4, 5, 8, 9, 10, 11, 12, 13, 14, 15, 16})
        self.assertEqual(captured["invalid_status_attempts"], 1)
        self.assertEqual(captured["ssl_error_attempts"], 1)
        self.assertEqual(len(attempt_calls), 16)
        for call in attempt_calls:
            kwargs = call["kwargs"]
            assert isinstance(kwargs, dict)
            self.assertIsNone(kwargs["proxy"])
            self.assertIsInstance(kwargs["sock"], socket.socket)
            kwargs["sock"].close()

    def test_release_manifests_include_sky_ws_proxy_and_unpacked_dir_rewrites_command(self) -> None:
        import importlib.util

        server_dir = Path(__file__).resolve().parents[1]
        pkg_spec = importlib.util.spec_from_file_location("package_release", server_dir / "scripts" / "package_release.py")
        assert pkg_spec and pkg_spec.loader
        pkg_mod = importlib.util.module_from_spec(pkg_spec)
        pkg_spec.loader.exec_module(pkg_mod)
        self.assertIn("sky_ws_proxy.py", pkg_mod.FILES)
        self.assertIn("sky_ws_proxy.py", (server_dir / "install.sh").read_text(encoding="utf-8"))
        self.assertIn("sky_ws_proxy.py", (server_dir / "deploy.sh").read_text(encoding="utf-8"))

        # Simulate an unpacked standard release directory containing remote_servers.py + sky_ws_proxy.py.
        unpacked = self.tmp_path / "unpacked-server"
        unpacked.mkdir()
        shutil.copy2(server_dir / "sky_ws_proxy.py", unpacked / "sky_ws_proxy.py")
        cli_dir = self.tmp_path / "sky-cli"
        ws_proxy = cli_dir / "ws-proxy"
        sky_python = cli_dir / "sky-python" / "bin" / "python3"
        sky_python.parent.mkdir(parents=True)
        ws_proxy.write_text("#!/bin/sh\n", encoding="utf-8")
        sky_python.write_text("#!/bin/sh\n", encoding="utf-8")
        native_cmd = (
            "ssh -tt -W '[%h]:%p' sky@127.0.0.1 "
            f"-o ProxyCommand=\"{shlex.quote(str(ws_proxy))} https://sky.example c1 kubernetes-pod-ssh-proxy\""
        )
        with (
            mock.patch.object(rs, "SKY_WS_PROXY_SCRIPT", unpacked / "sky_ws_proxy.py"),
            mock.patch.dict(os.environ, {rs.SKY_PROXY_JUMP_ENV: "jump_box"}),
        ):
            rewritten = rs.rewrite_sky_ws_proxy_command(native_cmd)
        self.assertIn(str(unpacked / "sky_ws_proxy.py"), rewritten)
        self.assertIn("jump_box", rewritten)


if __name__ == "__main__":
    unittest.main()
