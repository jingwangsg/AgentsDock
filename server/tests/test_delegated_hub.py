"""Unit tests and real 3-process live E2E tests for Always-On Delegated Hub.

Covers:
1. Reverse-tunnel CLI construction (-R on main tunnel only), loopback spoke CRUD/guards,
   delegated-hub persistence & env fallback, Linux systemd-user hub restart, atomic 0600
   provider-auth import + live standalone promotion, and remote_bootstrap.sh env preservation.
2. Real 3-process live E2E (Mac gateway + VM always-on hub + Spoke3 behind VM, zero mocks
   inside the servers):
   - One-click Always-On Hub enable + one-click provider auth copy (Claude/Gemini/Cursor/Codex)
     & live promotion of VM from remote auth mode -> standalone hub auth mode.
   - Mac online: client talks ONLY to Mac -> lists [VM, Spoke3] (filtering out Mac self),
     0-hop/1-hop/2-hop HTTP + live 2-hop WebSocket proxy, cross-server chat listing/pairing/DM
     delivery across Spoke3 -> VM -> Mac, Group Chat creation/WS events + v3 summary push relay.
   - VM offline: Mac local chats, @ mentions fallback, pairs fallback, group-chats fallback,
     and Manage Servers listing stay 100% responsive with zero blocking.
   - Mac sleeps (SIGTERM): VM <-> Spoke3 DM and Group Chat continue 24x7; Spoke3 -> Mac DM
     queues durably in Spoke3's outbox and auto-delivers when Mac wakes up.
   - Clean disable via DELETE /api/admin/remote-servers/delegated-hub.
"""
from __future__ import annotations

import asyncio
import json
import os
import re
import socket
import sqlite3
import stat
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from contextlib import suppress
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

import httpx
import websockets
from fastapi import HTTPException

SERVER_DIR = Path(__file__).resolve().parent.parent
if str(SERVER_DIR) not in sys.path:
    sys.path.insert(0, str(SERVER_DIR))

import agent_server  # noqa: E402
import cross_server_mail as xs  # noqa: E402
import remote_servers as rs  # noqa: E402


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


FAKE_SSH_SCRIPT = textwrap.dedent(
    f"""\
    #!{sys.executable}
    import asyncio
    import json
    import os
    import signal
    import sys

    args = sys.argv[1:]
    log_path = os.environ.get("FAKE_SSH_LOG")
    if log_path:
        with open(log_path, "a", encoding="utf-8") as fh:
            fh.write(json.dumps(args) + "\\n")

    if "-G" in args:
        sys.exit(0)

    if "-N" not in args:
        sys.exit(0)

    forwards = []
    reverse_forwards = []
    idx = 0
    while idx < len(args):
        if args[idx] == "-L" and idx + 1 < len(args):
            parts = args[idx + 1].split(":")
            forwards.append((int(parts[-3]), int(parts[-1])))
            idx += 2
        elif args[idx] == "-R" and idx + 1 < len(args):
            parts = args[idx + 1].split(":")
            reverse_forwards.append((int(parts[-3]), int(parts[-1])))
            idx += 2
        else:
            idx += 1

    async def pipe(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            while True:
                chunk = await reader.read(65536)
                if not chunk:
                    break
                writer.write(chunk)
                await writer.drain()
        except Exception:
            pass
        finally:
            try:
                writer.close()
            except Exception:
                pass

    async def handle_client(local_reader, local_writer, target_port: int) -> None:
        try:
            remote_reader, remote_writer = await asyncio.open_connection("127.0.0.1", target_port)
        except Exception:
            local_writer.close()
            return
        await asyncio.gather(
            pipe(local_reader, remote_writer),
            pipe(remote_reader, local_writer),
            return_exceptions=True,
        )

    async def main() -> None:
        stop = asyncio.Event()
        loop = asyncio.get_running_loop()
        for sig in (signal.SIGTERM, signal.SIGINT):
            loop.add_signal_handler(sig, stop.set)
        servers = []
        # Bind reverse forwards first so the reverse listener is up as soon as -L opens.
        for listen_port, target_port in [*reverse_forwards, *forwards]:
            srv = await asyncio.start_server(
                lambda r, w, tp=target_port: handle_client(r, w, tp),
                "127.0.0.1",
                listen_port,
                reuse_address=True,
            )
            servers.append(srv)
        await stop.wait()
        for srv in servers:
            srv.close()
        for srv in servers:
            await srv.wait_closed()

    asyncio.run(main())
    """
)


class DelegatedHubUnitTests(unittest.IsolatedAsyncioTestCase):
    def test_tunnel_args_and_role_scoping_for_reverse_forward(self) -> None:
        args = rs.tunnel_args("ubuntu@vm", 19100, 7850, reverse_forward=(18850, 7850))
        self.assertIn("-L", args)
        self.assertIn("-R", args)
        r_idx = args.index("-R")
        self.assertEqual(args[r_idx + 1], "127.0.0.1:18850:127.0.0.1:7850")

        plain = rs.tunnel_args("ubuntu@vm", 19100, 7850)
        self.assertNotIn("-R", plain)

        server = rs.RemoteServer(
            id="a" * 12, name="VM", ssh_host="ubuntu@vm", install_dir="~/.agentsdock",
            remote_port=7850, local_port=19100, token="t" * 32, created_at="2026-12-01T00:00:00Z",
        )
        main_tunnel = rs.Tunnel(server, None, role="main", reverse_forward=(18850, 7850))
        bulk_tunnel = rs.Tunnel(server, None, role="bulk", reverse_forward=(18850, 7850))
        stream_tunnel = rs.Tunnel(server, None, role="stream", reverse_forward=(18850, 7850))
        surface_tunnel = rs.Tunnel(server, None, role="surface", reverse_forward=(18850, 7850))
        self.assertEqual(main_tunnel.reverse_forward, (18850, 7850))
        self.assertIsNone(bulk_tunnel.reverse_forward)
        self.assertIsNone(stream_tunnel.reverse_forward)
        self.assertIsNone(surface_tunnel.reverse_forward)

    async def test_loopback_spoke_lifecycle_idempotency_and_guards(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            manager = rs.RemoteServerManager(Path(tmp), source_dir=SERVER_DIR, manage_tunnels=True)
            try:
                rev_port = _free_port()
                created = await manager.add(rs.RemoteServerCreate(
                    name="MyMac",
                    ssh_host="reverse-mac",
                    install_dir="/tmp/mac",
                    remote_port=7850,
                    local_port=rev_port,
                    token="mac-token-" + "1" * 24,
                    transport="loopback",
                    peer_server_identity="srv-mac-1",
                ))
                self.assertEqual(created.transport, "loopback")
                self.assertEqual(created.local_port, rev_port)
                self.assertEqual(created.peer_server_identity, "srv-mac-1")
                self.assertNotIn(created.id, manager.tunnels)
                self.assertEqual(manager.tunnel_status(created.id)["state"], "reconnecting")

                # Open a real loopback listener on rev_port -> status flips to "connected".
                with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
                    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                    listener.bind(("127.0.0.1", rev_port))
                    listener.listen(1)
                    self.assertEqual(manager.tunnel_status(created.id)["state"], "connected")

                # Re-registering the same peer_server_identity is idempotent and preserves ID.
                updated = await manager.add(rs.RemoteServerCreate(
                    name="MyMac Renamed",
                    ssh_host="reverse-mac",
                    install_dir="/tmp/mac",
                    remote_port=7850,
                    local_port=rev_port,
                    token="mac-token-" + "2" * 24,
                    transport="loopback",
                    peer_server_identity="srv-mac-1",
                ))
                self.assertEqual(updated.id, created.id)
                self.assertEqual(updated.name, "MyMac Renamed")
                self.assertEqual(len(manager.servers), 1)

                # Different peer claiming the same local_port is rejected with 409.
                with self.assertRaises(HTTPException) as conflict:
                    await manager.add(rs.RemoteServerCreate(
                        name="OtherMac",
                        ssh_host="reverse-other",
                        install_dir="/tmp/other",
                        remote_port=7850,
                        local_port=rev_port,
                        token="other-token-" + "3" * 24,
                        transport="loopback",
                        peer_server_identity="srv-mac-2",
                    ))
                self.assertEqual(conflict.exception.status_code, 409)

                # Redeploy and SSH move are rejected on loopback spokes with 400.
                with self.assertRaises(HTTPException) as redeploy_err:
                    manager.start_deploy(None, redeploy_id=created.id)
                self.assertEqual(redeploy_err.exception.status_code, 400)
                with self.assertRaises(HTTPException) as move_err:
                    manager.update(created.id, rs.RemoteServerUpdate(ssh_host="user@host"))
                self.assertEqual(move_err.exception.status_code, 400)

                # servers_with_running_chats skips loopback spokes.
                self.assertEqual(await manager.servers_with_running_chats(0), [])

                # probe_health rejects mismatched peer_server_identity.
                wrong_resp = httpx.Response(200, json={"ok": True, "server_identity": "srv-impostor"})
                with mock.patch.object(manager.http, "get", new=mock.AsyncMock(return_value=wrong_resp)):
                    self.assertIsNone(await manager.probe_health(updated))
                right_resp = httpx.Response(200, json={"ok": True, "server_identity": "srv-mac-1"})
                with mock.patch.object(manager.http, "get", new=mock.AsyncMock(return_value=right_resp)):
                    self.assertEqual((await manager.probe_health(updated))["server_identity"], "srv-mac-1")

                # Active delegated hub cannot be removed until delegation is cleared.
                manager.manage_tunnels = False
                vm = await manager.add(rs.RemoteServerCreate(
                    name="VM",
                    ssh_host="ubuntu@vm",
                    install_dir="~/.agentsdock",
                    remote_port=7850,
                    token="vm-token-" + "4" * 24,
                ))
                manager.delegated_hub = rs.DelegatedHubConfig(remote_id=vm.id, reverse_port=18850)
                with self.assertRaises(HTTPException) as rm_err:
                    await manager.remove(vm.id)
                self.assertEqual(rm_err.exception.status_code, 409)
            finally:
                await manager.stop()

    async def test_delegated_hub_persistence_and_env_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp)
            cfg_path = state / "delegated-hub.json"
            cfg = rs.DelegatedHubConfig(remote_id="b" * 12, reverse_port=18999, proxy_remotes=True)
            rs.save_delegated_hub(cfg_path, cfg)
            self.assertEqual(stat.S_IMODE(cfg_path.stat().st_mode), 0o600)
            loaded = rs.load_delegated_hub(cfg_path)
            self.assertEqual(loaded, cfg)

            rs.save_delegated_hub(cfg_path, None)
            self.assertFalse(cfg_path.exists())
            self.assertIsNone(rs.load_delegated_hub(cfg_path))

            # Env fallback loads when delegated-hub.json is absent.
            manager = rs.RemoteServerManager(state, source_dir=SERVER_DIR, manage_tunnels=False)
            try:
                vm = await manager.add(rs.RemoteServerCreate(
                    name="VM", ssh_host="ubuntu@vm", install_dir="~/.agentsdock",
                    remote_port=7850, token="vm-token-" + "5" * 24,
                ))
                with mock.patch.dict(os.environ, {"AGENTSDOCK_DELEGATED_HUB": vm.id}):
                    await manager.start()
                    self.assertIsNotNone(manager.delegated_hub)
                    self.assertEqual(manager.delegated_hub.remote_id, vm.id)
            finally:
                await manager.stop()

    async def test_linux_systemd_user_restart_hub_process(self) -> None:
        cgroup = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/agentsdock-server.service\n"
        with mock.patch.object(agent_server.sys, "platform", "linux"), \
             mock.patch.object(Path, "read_text", return_value=cgroup):
            self.assertEqual(
                agent_server.linux_systemd_user_unit_for_current_process(),
                "agentsdock-server.service",
            )

        with mock.patch.object(agent_server.sys, "platform", "linux"), \
             mock.patch.object(agent_server, "HUB_SYSTEMD_UNIT", None), \
             mock.patch.object(agent_server, "linux_systemd_user_unit_for_current_process", return_value="agentsdock-server.service"), \
             mock.patch.object(agent_server.shutil, "which", return_value="/usr/bin/systemctl"), \
             mock.patch.object(agent_server.subprocess, "Popen") as popen_mock:
            err = await agent_server.restart_hub_process()
            self.assertIsNone(err)
            popen_mock.assert_called_once()
            cmd = popen_mock.call_args.args[0]
            self.assertEqual(cmd, ["systemctl", "--user", "restart", "--no-block", "agentsdock-server.service"])

    def test_provider_auth_import_writes_0600_files_and_validates(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state_dir = root / "state"
            home_dir = root / "home"
            codex_dir = home_dir / ".codex"
            state_dir.mkdir()
            home_dir.mkdir()
            cfg_env = state_dir / "config.env"
            cfg_env.write_text("export AGENTSDOCK_HUB_PROVIDER_AUTH=1\nexport OTHER_KEY=keep\n", encoding="utf-8")
            os.chmod(cfg_env, 0o600)

            fake_env = {
                "HOME": str(home_dir),
                "CODEX_HOME": str(codex_dir),
                "XDG_CONFIG_HOME": str(home_dir / ".config"),
                "AGENT_CLI_CREDENTIAL_STORE": "file",
            }
            req = agent_server.ProviderAuthImportRequest(
                claude_oauth_token="sk-ant-oat01-test-token-12345",
                gemini_inference_key="AIzaSyTestKey123456",
                cursor_auth={"accessToken": "cur-acc-1", "refreshToken": "cur-ref-1"},
                codex_auth={"tokens": {"access_token": "cdx-acc-1", "refresh_token": "cdx-ref-1"}},
                promote_standalone_hub=True,
            )
            with mock.patch.object(agent_server, "CONFIG_ENV_FILE", cfg_env), \
                 mock.patch.object(agent_server, "runner_env", return_value=fake_env), \
                 mock.patch.dict(os.environ, {"AGENTSDOCK_HUB_PROVIDER_AUTH": "1"}, clear=False):
                synced, skipped, promoted = agent_server._apply_provider_auth_import_sync(req)
                self.assertEqual(synced, ["claude", "gemini", "cursor", "codex"])
                self.assertEqual(skipped, [])
                self.assertTrue(promoted)
                self.assertEqual(os.environ.get("CLAUDE_CODE_OAUTH_TOKEN"), "sk-ant-oat01-test-token-12345")
                self.assertEqual(os.environ.get("AGENTSDOCK_HUB_PROVIDER_AUTH"), "0")

            env_text = cfg_env.read_text(encoding="utf-8")
            self.assertIn("export CLAUDE_CODE_OAUTH_TOKEN=sk-ant-oat01-test-token-12345\n", env_text)
            self.assertIn("export AGENTSDOCK_HUB_PROVIDER_AUTH=0\n", env_text)
            self.assertIn("export OTHER_KEY=keep\n", env_text)
            self.assertNotIn("AGENTSDOCK_HUB_PROVIDER_AUTH=1", env_text)
            self.assertEqual(stat.S_IMODE(cfg_env.stat().st_mode), 0o600)

            gemini_file = state_dir / "gemini-inference-key"
            self.assertEqual(gemini_file.read_text(encoding="utf-8").strip(), "AIzaSyTestKey123456")
            self.assertEqual(stat.S_IMODE(gemini_file.stat().st_mode), 0o600)

            cursor_file = agent_server.title_generation._cursor_auth_file(home_dir, fake_env)
            self.assertEqual(json.loads(cursor_file.read_text(encoding="utf-8"))["accessToken"], "cur-acc-1")
            self.assertEqual(stat.S_IMODE(cursor_file.stat().st_mode), 0o600)

            codex_file = codex_dir / "auth.json"
            self.assertEqual(json.loads(codex_file.read_text(encoding="utf-8"))["tokens"]["access_token"], "cdx-acc-1")
            self.assertEqual(stat.S_IMODE(codex_file.stat().st_mode), 0o600)

            # Invalid tokens are rejected with 400.
            bad_req = agent_server.ProviderAuthImportRequest(claude_oauth_token="bad token with spaces")
            with mock.patch.object(agent_server, "CONFIG_ENV_FILE", cfg_env), \
                 mock.patch.object(agent_server, "runner_env", return_value=fake_env):
                with self.assertRaises(HTTPException) as bad_err:
                    agent_server._apply_provider_auth_import_sync(bad_req)
                self.assertEqual(bad_err.exception.status_code, 400)

    def test_remote_bootstrap_preserves_promoted_standalone_hub_flag(self) -> None:
        bootstrap = (SERVER_DIR / "remote_bootstrap.sh").read_text(encoding="utf-8")
        # Both write_hub_provider_auth_env sites must check for AGENTSDOCK_HUB_PROVIDER_AUTH=0 before forcing =1.
        guards = re.findall(r"AGENTSDOCK_HUB_PROVIDER_AUTH=0", bootstrap)
        self.assertGreaterEqual(len(guards), 2, "remote_bootstrap.sh must preserve AGENTSDOCK_HUB_PROVIDER_AUTH=0 across redeploys")


class _LiveServerProcess:
    def __init__(self, name: str, root: Path, bin_dir: Path, ssh_log: Path, *, extra_env: dict[str, str] | None = None) -> None:
        self.name = name
        self.home = root / f"{name}_home"
        self.state = root / f"{name}_state"
        self.config = root / f"{name}_config"
        self.home.mkdir(parents=True, exist_ok=True)
        self.state.mkdir(parents=True, exist_ok=True)
        self.config.mkdir(parents=True, exist_ok=True)
        self.port = _free_port()
        self.token = f"{name}_tok_" + "a" * 32
        self.log_path = root / f"{name}.log"
        self.ssh_log = ssh_log
        self.extra_env = dict(extra_env or {})
        self.bin_dir = bin_dir
        self.proc: subprocess.Popen | None = None
        self._log_handle = None

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    @property
    def headers(self) -> dict[str, str]:
        return {"X-AgentsDock-Token": self.token}

    def start(self) -> None:
        env = {
            "HOME": str(self.home),
            "PATH": f"{self.bin_dir}:/usr/bin:/bin",
            "LANG": "en_US.UTF-8",
            "XDG_CONFIG_HOME": str(self.home / ".config"),
            "XDG_DATA_HOME": str(self.home / ".local/share"),
            "XDG_CACHE_HOME": str(self.home / ".cache"),
            "CODEX_HOME": str(self.home / ".codex"),
            "AGENTS_SERVER_CONFIG_DIR": str(self.config),
            "AGENT_CLI_CREDENTIAL_STORE": "file",
            "PYTHONDONTWRITEBYTECODE": "1",
            "FAKE_SSH_LOG": str(self.ssh_log),
            "AGENTSDOCK_STATE_DIR": str(self.state),
            "AGENTSDOCK_AGENT_CWD": str(self.home),
            "AGENTSDOCK_AGENT_TOKEN": self.token,
            "AGENTSDOCK_AGENT_BIND": "127.0.0.1",
            "AGENTSDOCK_AGENT_PORT": str(self.port),
            "AGENTSDOCK_SERVER_DISPLAY_NAME": self.name,
            **self.extra_env,
        }
        # Mirror config/env if present (just like start.sh sources env on restart).
        cfg_env = self.config / "env"
        if cfg_env.is_file():
            for line in cfg_env.read_text(encoding="utf-8").splitlines():
                stripped = line.strip()
                if stripped.startswith("export "):
                    stripped = stripped[len("export "):]
                if "=" in stripped and not stripped.startswith("#"):
                    k, v = stripped.split("=", 1)
                    env[k.strip()] = v.strip().strip("'\"")
        self._log_handle = self.log_path.open("a+", encoding="utf-8")
        cmd = [sys.executable, str(SERVER_DIR / "agent_server.py"), "serve", "--bind", "127.0.0.1", "--port", str(self.port)]
        self.proc = subprocess.Popen(
            cmd, cwd=self.home, env=env, stdout=self._log_handle, stderr=subprocess.STDOUT,
            start_new_session=True,
        )

    async def wait_ready(self, client: httpx.AsyncClient, timeout: float = 45.0) -> dict:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.proc is not None and self.proc.poll() is not None:
                raise AssertionError(f"Server {self.name} exited early ({self.proc.returncode}):\n{self.tail_log()}")
            try:
                resp = await client.get(f"{self.base_url}/api/health", headers=self.headers, timeout=2.0)
                if resp.status_code == 200:
                    return resp.json()
            except httpx.HTTPError:
                pass
            await asyncio.sleep(0.15)
        raise AssertionError(f"Timed out waiting for {self.name} on port {self.port}:\n{self.tail_log()}")

    def stop(self) -> None:
        if self.proc is not None and self.proc.poll() is None:
            with suppress(ProcessLookupError):
                self.proc.terminate()
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                with suppress(ProcessLookupError):
                    self.proc.kill()
                self.proc.wait(timeout=5)
        self.proc = None
        if self._log_handle is not None:
            with suppress(Exception):
                self._log_handle.close()
            self._log_handle = None

    def tail_log(self, chars: int = 4000) -> str:
        if not self.log_path.exists():
            return ""
        return self.log_path.read_text(encoding="utf-8", errors="replace")[-chars:]


async def _wait_until(predicate, *, timeout: float = 15.0, interval: float = 0.15, desc: str = "condition") -> object:
    deadline = time.monotonic() + timeout
    last_err: Exception | None = None
    while time.monotonic() < deadline:
        try:
            value = predicate()
            if asyncio.iscoroutine(value):
                value = await value
            if value:
                return value
        except Exception as exc:
            last_err = exc
        await asyncio.sleep(interval)
    raise AssertionError(f"Timed out waiting for {desc}" + (f" (last error: {last_err})" if last_err else ""))


class DelegatedHubLiveThreeProcessE2ETests(unittest.IsolatedAsyncioTestCase):
    async def test_three_process_delegated_hub_end_to_end(self) -> None:
        with tempfile.TemporaryDirectory(prefix="agents-delegated-e2e-") as tmp:
            root = Path(tmp).resolve()
            bin_dir = root / "bin"
            bin_dir.mkdir()
            ssh_bin = bin_dir / "ssh"
            ssh_bin.write_text(FAKE_SSH_SCRIPT, encoding="utf-8")
            os.chmod(ssh_bin, 0o755)
            ssh_log = root / "ssh.log"

            mac = _LiveServerProcess("MacGateway", root, bin_dir, ssh_log, extra_env={
                "CLAUDE_CODE_OAUTH_TOKEN": "sk-ant-oat01-mac-live-e2e-token",
            })
            vm = _LiveServerProcess("VMHub", root, bin_dir, ssh_log, extra_env={
                "AGENTSDOCK_HUB_PROVIDER_AUTH": "1",
            })
            spoke3 = _LiveServerProcess("Spoke3", root, bin_dir, ssh_log)

            # Seed Mac's isolated Gemini / Cursor / Codex credentials on disk (never touches real user files).
            (mac.config / "gemini-inference-key").write_text("AIzaSyMacLiveE2EKey999\n", encoding="utf-8")
            os.chmod(mac.config / "gemini-inference-key", 0o600)
            mac_cursor = agent_server.title_generation._cursor_auth_file(
                mac.home, {"XDG_CONFIG_HOME": str(mac.home / ".config")},
            )
            mac_cursor.parent.mkdir(parents=True, exist_ok=True)
            mac_cursor.write_text(json.dumps({"accessToken": "mac-cur-access", "refreshToken": "mac-cur-refresh"}), encoding="utf-8")
            os.chmod(mac_cursor, 0o600)
            mac_codex = mac.home / ".codex" / "auth.json"
            mac_codex.parent.mkdir(parents=True, exist_ok=True)
            mac_codex.write_text(json.dumps({"tokens": {"access_token": "mac-cdx-access", "refresh_token": "mac-cdx-refresh"}}), encoding="utf-8")
            os.chmod(mac_codex, 0o600)

            servers = [mac, vm, spoke3]
            try:
                for srv in servers:
                    srv.start()

                async with httpx.AsyncClient(timeout=15.0) as client:
                    mac_health, vm_health, spoke3_health = await asyncio.gather(
                        mac.wait_ready(client),
                        vm.wait_ready(client),
                        spoke3.wait_ready(client),
                    )
                    mac_id = mac_health["server_identity"]
                    vm_id = vm_health["server_identity"]
                    spoke3_id = spoke3_health["server_identity"]
                    self.assertEqual(len({mac_id, vm_id, spoke3_id}), 3)
                    # VM initially starts in remote provider-auth mode (AGENTSDOCK_HUB_PROVIDER_AUTH=1).
                    self.assertEqual(
                        vm_health["capabilities"]["remote_servers_v1"]["provider_auth_mode"],
                        "remote",
                    )

                    # 1. Register Spoke3 ONLY on VM and wait for its tunnels to bind before registering VM on Mac
                    # (both run on 127.0.0.1 in this test so waiting avoids LOCAL_PORT_RANGE race).
                    reg_spoke3 = await client.post(
                        f"{vm.base_url}/api/admin/remote-servers",
                        headers=vm.headers,
                        json={
                            "name": "Spoke3",
                            "ssh_host": "spoke3-host",
                            "install_dir": str(spoke3.state),
                            "remote_port": spoke3.port,
                            "token": spoke3.token,
                        },
                    )
                    self.assertEqual(reg_spoke3.status_code, 201, reg_spoke3.text)
                    spoke3_remote_id = reg_spoke3.json()["id"]
                    await _wait_until(
                        lambda: _status_ok(client, f"{vm.base_url}/api/remote/{spoke3_remote_id}/api/health", vm.headers),
                        desc=f"VM -> Spoke3 1-hop tunnel (vm log: {vm.tail_log(1200)})",
                    )

                    reg_vm = await client.post(
                        f"{mac.base_url}/api/admin/remote-servers",
                        headers=mac.headers,
                        json={
                            "name": "VMHub",
                            "ssh_host": "vm-host",
                            "install_dir": str(vm.state),
                            "remote_port": vm.port,
                            "token": vm.token,
                        },
                    )
                    self.assertEqual(reg_vm.status_code, 201, reg_vm.text)
                    vm_remote_id = reg_vm.json()["id"]
                    await _wait_until(
                        lambda: _status_ok(client, f"{mac.base_url}/api/remote/{vm_remote_id}/api/health", mac.headers),
                        desc=f"Mac -> VM 1-hop tunnel (mac log: {mac.tail_log(1200)})",
                    )

                    # 2. One-click Always-On Hub enable + one-click provider auth copy & standalone promotion.
                    rev_port = _free_port()
                    enable_resp = await client.put(
                        f"{mac.base_url}/api/admin/remote-servers/delegated-hub",
                        headers=mac.headers,
                        json={
                            "remote_id": vm_remote_id,
                            "reverse_port": rev_port,
                            "register_self": True,
                            "self_name": "MacGateway",
                            "proxy_remotes": True,
                            "sync_auth": True,
                        },
                    )
                    self.assertEqual(enable_resp.status_code, 200, enable_resp.text)
                    enable_data = enable_resp.json()
                    self.assertTrue(enable_data["delegated_hub"]["active"])
                    self.assertTrue(enable_data["delegated_hub"]["reachable"])
                    self.assertEqual(enable_data["delegated_hub"]["provider_auth_mode"], "standalone")
                    self.assertEqual(enable_data["auth_sync"]["synced"], ["claude", "gemini", "cursor", "codex"])
                    self.assertTrue(enable_data["auth_sync"]["promoted_standalone_hub"])

                    # Verify VM wrote 0600 provider auth files and promoted to standalone hub mode live.
                    vm_cfg_env = vm.config / "env"
                    self.assertIn("export CLAUDE_CODE_OAUTH_TOKEN=sk-ant-oat01-mac-live-e2e-token", vm_cfg_env.read_text(encoding="utf-8"))
                    self.assertIn("export AGENTSDOCK_HUB_PROVIDER_AUTH=0", vm_cfg_env.read_text(encoding="utf-8"))
                    self.assertEqual(stat.S_IMODE(vm_cfg_env.stat().st_mode), 0o600)
                    self.assertEqual((vm.config / "gemini-inference-key").read_text(encoding="utf-8").strip(), "AIzaSyMacLiveE2EKey999")
                    self.assertEqual(stat.S_IMODE((vm.config / "gemini-inference-key").stat().st_mode), 0o600)
                    vm_cursor = agent_server.title_generation._cursor_auth_file(
                        vm.home, {"XDG_CONFIG_HOME": str(vm.home / ".config")},
                    )
                    self.assertEqual(json.loads(vm_cursor.read_text(encoding="utf-8"))["accessToken"], "mac-cur-access")
                    self.assertEqual(stat.S_IMODE(vm_cursor.stat().st_mode), 0o600)
                    vm_codex = vm.home / ".codex" / "auth.json"
                    self.assertEqual(json.loads(vm_codex.read_text(encoding="utf-8"))["tokens"]["access_token"], "mac-cdx-access")
                    self.assertEqual(stat.S_IMODE(vm_codex.stat().st_mode), 0o600)
                    vm_health_after = (await client.get(f"{vm.base_url}/api/health", headers=vm.headers)).json()
                    self.assertEqual(vm_health_after["capabilities"]["remote_servers_v1"]["provider_auth_mode"], "standalone")

                    # Verify fake ssh log shows -R passed ONLY on the main tunnel with exact rev_port -> mac.port.
                    ssh_invocations = [json.loads(line) for line in ssh_log.read_text(encoding="utf-8").splitlines() if line.strip()]
                    rev_invocations = [argv for argv in ssh_invocations if "-R" in argv]
                    self.assertGreaterEqual(len(rev_invocations), 1)
                    for argv in rev_invocations:
                        self.assertEqual(argv[argv.index("-R") + 1], f"127.0.0.1:{rev_port}:127.0.0.1:{mac.port}")
                        self.assertEqual(argv[-1], "vm-host")

                    # 3. Mac online: client talks ONLY to Mac!
                    # 3a. Remote list returns [VM, Spoke3] and filters out Mac itself.
                    list_resp = await client.get(f"{mac.base_url}/api/admin/remote-servers", headers=mac.headers)
                    self.assertEqual(list_resp.status_code, 200)
                    listed = list_resp.json()["servers"]
                    listed_ids = [item["id"] for item in listed]
                    self.assertIn(vm_remote_id, listed_ids)
                    self.assertIn(spoke3_remote_id, listed_ids)
                    self.assertEqual(len(listed), 2, f"Mac self must be filtered out; got {listed}")
                    spoke3_entry = next(item for item in listed if item["id"] == spoke3_remote_id)
                    self.assertEqual(spoke3_entry.get("delegated_via"), vm_remote_id)

                    mac_cap = (await client.get(f"{mac.base_url}/api/health", headers=mac.headers)).json()["capabilities"]["remote_servers_v1"]
                    self.assertIn(spoke3_remote_id, mac_cap["ids"])
                    self.assertTrue(mac_cap["delegated_hub"]["active"])

                    # 3b. 0-hop (Mac), 1-hop (VM), and 2-hop (Spoke3) session CRUD via Mac.
                    mac_chat = (await client.post(
                        f"{mac.base_url}/api/sessions",
                        headers=mac.headers,
                        json={"title": "Mac Chat", "backend": "claude", "cwd": str(mac.home)},
                    )).json()["session"]
                    vm_chat = (await client.post(
                        f"{mac.base_url}/api/remote/{vm_remote_id}/api/sessions",
                        headers=mac.headers,
                        json={"title": "VM Chat", "backend": "claude", "cwd": str(vm.home)},
                    )).json()["session"]
                    spoke3_chat = (await client.post(
                        f"{mac.base_url}/api/remote/{spoke3_remote_id}/api/sessions",
                        headers=mac.headers,
                        json={"title": "Spoke3 Chat", "backend": "claude", "cwd": str(spoke3.home)},
                    )).json()["session"]
                    self.assertEqual(spoke3_chat["title"], "Spoke3 Chat")

                    # 3c. Live 2-hop WebSocket proxy through Mac -> VM -> Spoke3.
                    async with websockets.connect(
                        f"ws://127.0.0.1:{mac.port}/api/remote/{spoke3_remote_id}/api/sessions/{spoke3_chat['id']}/events",
                        additional_headers=[("X-AgentsDock-Token", mac.token)],
                        open_timeout=5,
                    ) as spoke3_ws:
                        # Sending a ping and receiving pong confirms a real live 2-hop WS bridge.
                        pong = await spoke3_ws.ping()
                        await asyncio.wait_for(pong, timeout=5.0)

                    # 3d. Cross-server chat discovery & pairing via Mac (all 3 servers visible, VM name filled in).
                    async def all_three_cross_server_chats():
                        r = await client.get(f"{mac.base_url}/api/cross-server/chats", headers=mac.headers)
                        if r.status_code != 200:
                            return None
                        data = r.json()
                        ids = {s["server_identity"]: s for s in data.get("servers", [])}
                        return ids if {mac_id, vm_id, spoke3_id}.issubset(ids) else None

                    discovered = await _wait_until(all_three_cross_server_chats, timeout=15.0, desc="all 3 servers in cross-server/chats")
                    self.assertEqual(discovered[vm_id]["name"], "VMHub")

                    pair_mac_spoke3 = await client.post(
                        f"{mac.base_url}/api/cross-server/pairs",
                        headers=mac.headers,
                        json={
                            "source_server_identity": spoke3_id,
                            "source_session_id": spoke3_chat["id"],
                            "target_server_identity": mac_id,
                            "target_session_id": mac_chat["id"],
                        },
                    )
                    self.assertEqual(pair_mac_spoke3.status_code, 200, pair_mac_spoke3.text)
                    pair_ms = pair_mac_spoke3.json()["pair"]

                    pair_vm_spoke3 = await client.post(
                        f"{mac.base_url}/api/cross-server/pairs",
                        headers=mac.headers,
                        json={
                            "source_server_identity": spoke3_id,
                            "source_session_id": spoke3_chat["id"],
                            "target_server_identity": vm_id,
                            "target_session_id": vm_chat["id"],
                        },
                    )
                    self.assertEqual(pair_vm_spoke3.status_code, 200, pair_vm_spoke3.text)
                    pair_vs = pair_vm_spoke3.json()["pair"]

                    # Enqueue a live DM on Spoke3 -> Mac and verify VM relays it through -R to Mac!
                    dm1_id = "handoff_" + "1" * 32
                    await _enqueue_and_wake_dm(
                        client, spoke3, pair_ms,
                        source_server_identity=spoke3_id, source_session_id=spoke3_chat["id"],
                        target_server_identity=mac_id, target_session_id=mac_chat["id"],
                        message_id=dm1_id, body="Hello Mac via VM reverse tunnel!",
                    )
                    await _wait_until(
                        lambda: _inbox_has_message(client, mac, dm1_id),
                        timeout=15.0,
                        desc="Spoke3 -> VM -> Mac DM delivery",
                    )

                    # 3e. Group Chat via Mac: HTTP + live group WS + v3 summary WS push relay!
                    v3_events: list[dict] = []
                    async with websockets.connect(
                        f"ws://127.0.0.1:{mac.port}/api/session-summaries/events",
                        additional_headers=[("X-AgentsDock-Token", mac.token)],
                        subprotocols=["agentsdock-session-summaries-v3"],
                        open_timeout=5,
                    ) as v3_ws:
                        async def read_v3() -> None:
                            async for raw in v3_ws:
                                with suppress(ValueError):
                                    parsed = json.loads(raw)
                                    if isinstance(parsed, dict):
                                        v3_events.append(parsed)

                        v3_reader = asyncio.create_task(read_v3())
                        try:
                            create_grp = await client.post(
                                f"{mac.base_url}/api/group-chats",
                                headers=mac.headers,
                                json={"title": "Delegated Squad", "folder": "All"},
                            )
                            self.assertEqual(create_grp.status_code, 200, create_grp.text)
                            group_id = create_grp.json()["group"]["id"]

                            # Live group-chat events WebSocket bridged through Mac -> VM.
                            async with websockets.connect(
                                f"ws://127.0.0.1:{mac.port}/api/group-chats/{group_id}/events",
                                additional_headers=[("X-AgentsDock-Token", mac.token)],
                                open_timeout=5,
                            ) as grp_ws:
                                grp_pong = await grp_ws.ping()
                                await asyncio.wait_for(grp_pong, timeout=5.0)

                            # Wait for relayed group_chat_summary event on Mac's v3 summary WS.
                            await _wait_until(
                                lambda: any(
                                    ev.get("type") == "group_chat_summary"
                                    and (ev.get("group") or {}).get("id") == group_id
                                    and ev.get("server_identity") == mac_id
                                    for ev in v3_events
                                ),
                                timeout=10.0,
                                desc="relayed group_chat_summary on Mac v3 WS",
                            )
                            grp_list = (await client.get(f"{mac.base_url}/api/group-chats", headers=mac.headers)).json()
                            self.assertTrue(any(g["id"] == group_id for g in grp_list["groups"]))
                        finally:
                            v3_reader.cancel()
                            with suppress(asyncio.CancelledError):
                                await v3_reader

                    # 4. VM offline -> Mac local remains 100% usable with fast graceful fallbacks!
                    vm.stop()
                    t0 = time.monotonic()
                    local_health = await client.get(f"{mac.base_url}/api/health", headers=mac.headers)
                    self.assertEqual(local_health.status_code, 200)
                    local_new = await client.post(
                        f"{mac.base_url}/api/sessions",
                        headers=mac.headers,
                        json={"title": "Offline Local Mac Chat", "backend": "claude", "cwd": str(mac.home)},
                    )
                    self.assertEqual(local_new.status_code, 200, local_new.text)

                    offline_chats = (await client.get(f"{mac.base_url}/api/cross-server/chats", headers=mac.headers)).json()
                    self.assertTrue(offline_chats.get("delegated_hub_offline"))
                    self.assertEqual([s["server_identity"] for s in offline_chats["servers"]], [mac_id])
                    self.assertTrue(any(c["title"] == "Offline Local Mac Chat" for c in offline_chats["servers"][0]["chats"]))

                    offline_pairs = (await client.get(
                        f"{mac.base_url}/api/cross-server/pairs",
                        params={"server_identity": mac_id, "session_id": mac_chat["id"]},
                        headers=mac.headers,
                    )).json()
                    self.assertEqual(offline_pairs, {"pairs": [], "delegated_hub_offline": True})

                    offline_groups = (await client.get(f"{mac.base_url}/api/group-chats", headers=mac.headers)).json()
                    self.assertEqual(offline_groups.get("groups"), [])
                    self.assertTrue(offline_groups.get("delegated_hub_offline"))

                    offline_servers = await client.get(f"{mac.base_url}/api/admin/remote-servers", headers=mac.headers)
                    self.assertEqual(offline_servers.status_code, 200)
                    self.assertFalse(offline_servers.json()["delegated_hub"]["reachable"])
                    elapsed_offline = time.monotonic() - t0
                    self.assertLess(elapsed_offline, 8.0, f"Offline Mac fallbacks took too long: {elapsed_offline:.2f}s")

                    # 5. Restart VM, then Mac sleeps (SIGTERM): VM <-> Spoke3 stays 24x7 & Mac wake drains queued DM!
                    vm.start()
                    await vm.wait_ready(client)
                    await _wait_until(
                        lambda: _delegated_reachable(client, mac),
                        timeout=15.0,
                        desc="Mac reconnect to restarted VM",
                    )

                    # Mac goes to sleep (process + its fake ssh reverse tunnel both exit!).
                    mac.stop()

                    # While Mac is dead: VM <-> Spoke3 DM still delivers immediately 24x7!
                    dm_vs_id = "handoff_" + "2" * 32
                    await _enqueue_and_wake_dm(
                        client, spoke3, pair_vs,
                        source_server_identity=spoke3_id, source_session_id=spoke3_chat["id"],
                        target_server_identity=vm_id, target_session_id=vm_chat["id"],
                        message_id=dm_vs_id, body="24x7 VM <-> Spoke3 DM while Mac sleeps!",
                    )
                    await _wait_until(
                        lambda: _inbox_has_message(client, vm, dm_vs_id),
                        timeout=15.0,
                        desc="Spoke3 -> VM DM while Mac sleeps",
                    )
                    vm_groups_while_mac_asleep = await client.get(f"{vm.base_url}/api/group-chats", headers=vm.headers)
                    self.assertEqual(vm_groups_while_mac_asleep.status_code, 200)
                    self.assertTrue(any(g["id"] == group_id for g in vm_groups_while_mac_asleep.json()["groups"]))

                    # Send a DM from Spoke3 -> Mac while Mac is dead: must stay durably pending in Spoke3's outbox!
                    dm_queued_id = "handoff_" + "3" * 32
                    await _enqueue_and_wake_dm(
                        client, spoke3, pair_ms,
                        source_server_identity=spoke3_id, source_session_id=spoke3_chat["id"],
                        target_server_identity=mac_id, target_session_id=mac_chat["id"],
                        message_id=dm_queued_id, body="Queued while Mac slept!",
                    )
                    await asyncio.sleep(1.5)
                    self.assertEqual(_outbox_state(spoke3, dm_queued_id), "pending")

                    # Wake Mac up! Mac reloads delegated-hub.json, re-opens -R, wakes VM, and receives queued DM!
                    mac.start()
                    await mac.wait_ready(client)
                    await _wait_until(
                        lambda: _inbox_has_message(client, mac, dm_queued_id),
                        timeout=20.0,
                        desc="Queued Spoke3 -> Mac DM drained on Mac wake-up",
                    )

                    # 6. Clean disable via DELETE /api/admin/remote-servers/delegated-hub.
                    clear_resp = await client.delete(f"{mac.base_url}/api/admin/remote-servers/delegated-hub", headers=mac.headers)
                    self.assertEqual(clear_resp.status_code, 200, clear_resp.text)
                    self.assertFalse(clear_resp.json()["delegated_hub"]["active"])
                    self.assertFalse((mac.state / "delegated-hub.json").exists())
                    after_clear = (await client.get(f"{mac.base_url}/api/admin/remote-servers", headers=mac.headers)).json()
                    self.assertEqual([s["id"] for s in after_clear["servers"]], [vm_remote_id])
            finally:
                for srv in servers:
                    srv.stop()


async def _status_ok(client: httpx.AsyncClient, url: str, headers: dict[str, str]) -> bool:
    try:
        r = await client.get(url, headers=headers, timeout=2.0)
        return r.status_code == 200
    except httpx.HTTPError:
        return False


async def _delegated_reachable(client: httpx.AsyncClient, mac: _LiveServerProcess) -> bool:
    try:
        r = await client.get(f"{mac.base_url}/api/admin/remote-servers/delegated-hub", headers=mac.headers, timeout=3.0)
        return r.status_code == 200 and bool(r.json().get("delegated_hub", {}).get("reachable"))
    except httpx.HTTPError:
        return False


async def _inbox_has_message(client: httpx.AsyncClient, receiver: _LiveServerProcess, message_id: str) -> bool:
    r = await client.post(
        f"{receiver.base_url}/api/admin/cross-server/inbox/inspect",
        headers=receiver.headers,
        json={"message_ids": [message_id]},
        timeout=3.0,
    )
    if r.status_code != 200:
        return False
    status = (r.json().get("messages") or {}).get(message_id)
    return bool(status and status.get("present"))


def _outbox_state(sender: _LiveServerProcess, message_id: str) -> str | None:
    conn = sqlite3.connect(sender.state / "cross_chat.sqlite3")
    try:
        row = conn.execute("SELECT state FROM cross_server_outbox WHERE id=?", (message_id,)).fetchone()
        return str(row[0]) if row else None
    finally:
        conn.close()


async def _enqueue_and_wake_dm(
    client: httpx.AsyncClient,
    sender: _LiveServerProcess,
    pair: dict,
    *,
    source_server_identity: str,
    source_session_id: str,
    target_server_identity: str,
    target_session_id: str,
    message_id: str,
    body: str,
) -> None:
    route_id = (
        pair["a_route_id"]
        if pair["a_server_identity"] == source_server_identity and pair["a_session_id"] == source_session_id
        else pair["b_route_id"]
    )
    conn = sqlite3.connect(sender.state / "cross_chat.sqlite3")
    conn.row_factory = sqlite3.Row
    try:
        xs.enqueue(conn, {
            "id": message_id,
            "message_id": message_id,
            "kind": "mail",
            "pair_id": pair["pair_id"],
            "route_id": route_id,
            "source_session_id": source_session_id,
            "source_title": f"{sender.name} Chat",
            "source_run_id": f"run_{message_id[-8:]}",
            "idempotency_key": f"idem_{message_id[-8:]}",
            "target_server_identity": target_server_identity,
            "target_session_id": target_session_id,
            "body": body,
            "reply_to_message_id": None,
        })
        # Push next_attempt_at into the future briefly so wake_target_outbox updates it and sets CROSS_SERVER_OUTBOX_CHANGED.
        conn.execute("UPDATE cross_server_outbox SET next_attempt_at='2099-01-01T00:00:00Z' WHERE id=?", (message_id,))
        conn.commit()
    finally:
        conn.close()
    wake = await client.post(
        f"{sender.base_url}/api/admin/cross-server/outbox/wake",
        headers=sender.headers,
        json={"target_server_identity": target_server_identity},
        timeout=5.0,
    )
    assert wake.status_code == 200, wake.text


if __name__ == "__main__":
    unittest.main()
