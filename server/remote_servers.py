"""Hub for remote AgentsServers that are reachable only over SSH.

The hub keeps a registry of remote servers, holds an ``ssh -L`` tunnel open to
each one, deploys or updates the server source on demand, and reverse-proxies
``/api/remote/{id}/...`` (HTTP and WebSocket) to the tunnel so clients only ever
hold the hub's URL and token; phones, which have neither ssh nor the server
source, get the same capability. Hosts are ssh destinations or the cluster
notations ``oci@<sky-cluster>``, ``aws@<sky-cluster>`` and ``osmo@<workflow>`` (see ``ssh_route``).
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import fnmatch
import gzip
import hashlib
import io
import json
import logging
import os
import posixpath
import re
import secrets
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tarfile
import tempfile
import time
from collections import Counter
from contextlib import asynccontextmanager, suppress
from dataclasses import dataclass, field, replace
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, AsyncIterator, Awaitable, Callable, Literal, Mapping
from urllib.parse import parse_qsl, quote, unquote, urlencode, urlsplit

import httpx
import websockets
import websockets.protocol

import gemini_gateway
import hub_antigravity_skills
import hub_provider_auth
import remote_deploy_drain
import rust_release_builder
from fastapi import FastAPI, HTTPException, Request, Response, WebSocket, WebSocketDisconnect
from fastapi.responses import JSONResponse, StreamingResponse
from fastapi.routing import APIRoute
from pydantic import BaseModel, Field, field_validator
from starlette.background import BackgroundTask
from starlette.requests import ClientDisconnect
from websockets.asyncio.client import connect as websocket_connect

logger = logging.getLogger("agents-server")

SERVER_DIR = Path(__file__).resolve().parent
PROBE_SCRIPT = SERVER_DIR / "remote_probe.sh"
BOOTSTRAP_SCRIPT = SERVER_DIR / "remote_bootstrap.sh"
PROBE_PREFIX = "AGENTSDOCK_TUNNEL_PROBE="
RESULT_PREFIX = "AGENTSDOCK_SETUP_RESULT="
SETUP_LOG_PREFIX = "[AgentsDock setup] "
# The line remote_bootstrap.sh prints each minute while a step runs: progress, not a step of its own.
SETUP_ALIVE_LINE = SETUP_LOG_PREFIX + "Setup is still running"
TOKEN_SUBPROTOCOL_PREFIX = "agentsdock-token."
PROXY_PREFIX = "/api/remote"
ADMIN_PATH = "/api/admin/remote-servers"

# Same syntax as electron/src/main/settings.ts. Only the hub resolves oci@/aws@/osmo@ (ssh_route);
# elsewhere ssh_host is a literal ssh destination.
SSH_HOST_RE = re.compile(r"^[A-Za-z0-9_.@%+:\[\]-]+$")
REMOTE_DIR_RE = re.compile(r"^[A-Za-z0-9_.~/-]+$")
REMOTE_ID_RE = re.compile(r"^[a-z0-9]{12}$")
LOCAL_PORT_RANGE = range(7851, 8000)
MIN_BACKOFF = 2.0
# A refused connect costs nothing, and the user's own ssh forward (the usual
# cause) tends to return within seconds; a 30 s cap kept the remote offline
# for half a minute after ssh was already back.
MAX_BACKOFF = 10.0
REVIVE_INTERVAL = 120.0
SSH_FORWARD_PROBE_INTERVAL = 10.0
# Measured through an osmo exec relay: 20-40 s to open an ssh session, then 3-8 s per request
# (0.09 s on the host itself). A deploy waits DEPLOY_HEALTH_WAIT_SECONDS for the tunnel and a fresh server.
HEALTH_REQUEST_TIMEOUT = 20.0
# The idle keep-alive agent_server.main gives uvicorn on every server.
SERVER_KEEPALIVE_SECONDS = 75
# How long the hub keeps an idle connection to a remote for the next read (a proxied GET or HEAD). A new
# connection costs a second round trip, 0.2-0.5 s to a remote behind a cluster proxy (measured
# 2026-11-13: reads 5 s apart took 1.0 s each on new connections and 0.5 s on a kept one).
# load-bearing: at most half of SERVER_KEEPALIVE_SECONDS. The remote starts its idle timer when it
# sends a response and the hub when that response arrives, so 30 s leaves the response 45 s to cross a
# slow forward.
READ_KEEPALIVE_SECONDS = 30.0
DEPLOY_HEALTH_WAIT_SECONDS = 120.0
# start.sh waits up to 180 s for cold imports on shared storage; allow SSH connect time on top.
START_REMOTE_SERVER_TIMEOUT = 240.0
# Shown when the remote rejects the hub's own token (wording avoids client auth-error keywords so
# desktop and mobile do not mistake a remote credential mismatch for a rejected hub token).
REMOTE_AUTH_MISMATCH_MESSAGE = (
    "The remote server rejected the hub's credentials. "
    "Redeploy this server from the hub to resync."
)
REMOTE_AUTH_MISMATCH_WS_REASON = "remote rejected hub credentials"
# How long a confirmed hub-to-remote token mismatch rejects repeat WebSocket handshakes
# before accept so clients back off instead of resetting backoff on every open/1011.
REMOTE_AUTH_MISMATCH_TTL = 15.0
# HTTP timeout for a remote's /api/admin/runtimes/{backend}/update: the remote itself stops the CLI
# after 10 minutes (RUNTIME_CLI_UPDATE_TIMEOUT_SECONDS), so its answer arrives before this fires.
CLI_UPDATE_REQUEST_TIMEOUT = 11 * 60.0
# The same wait in a deploy's CLI step: a deploy holds the hub's one job slot, and a Redeploy has no cancel.
# Measured 2026-11-28: an install took 7-38 s, the update of a current CLI 1-5 s.
DEPLOY_CLI_UPDATE_TIMEOUT = 3 * 60.0
# A server's answer (409) to a CLI update while it runs another: it runs one at a time.
CLI_UPDATE_RUNNING = "A CLI update is already running on this server."
CLI_PRODUCT_NAMES = {"claude": "Claude Code", "codex": "Codex", "cursor": "Cursor"}


def serves_gemini(health: dict) -> bool:
    """Whether a server offers Gemini chats, which run the Antigravity CLI: its CLI step updates that CLI too."""
    capability = (health.get("capabilities") or {}).get("gemini_backend") or {}
    return capability.get("available") is True and capability.get("version") == 1
SSH_FORWARD_PROBE_TIMEOUT = 30.0
SSH_FORWARD_PROBE_FAILURES = 3
UPLOAD_CHUNK = 256 * 1024
# Forwarded ssh hops drop mid-transfer; each retry appends from the byte count
# the host reports, so a hop that flaps every couple of minutes still finishes
# a multi-minute upload instead of restarting it.
UPLOAD_RETRIES = 8
UPLOAD_RETRY_DELAY = 5.0

DEFAULT_INSTALL_DIR = "~/.agentsdock-server"
SKY_CA_BUNDLE = Path.home() / ".sky" / "certs" / "requests-ca-bundle.pem"
SKY_CONFIG_FILE = Path.home() / ".sky" / "config.yaml"
SKY_PROXY_JUMP_ENV = "AGENTSDOCK_SKY_PROXY_JUMP"
SKY_WS_PROXY_SCRIPT = SERVER_DIR / "sky_ws_proxy.py"
SKY_DIRECT_PROBE_TIMEOUT = 2.0
# An aws@ cluster's ssh entry opens an AWS SSM session, which needs AWS credentials: a temporary
# STS session that the cluster itself mints (see aws_session_file); one credentials file per cluster.
AWS_SESSION_DIR = Path.home() / ".aws"
AWS_SESSION_SECONDS = 3600
# An STS session is replaced this long before it ends: a deploy resolves its route once and
# opens its later ssh connections with that route's credentials.
AWS_SESSION_MARGIN = 1800
# A failed relay is repeated only after this long: tunnels retry a failed connection every
# few seconds, and a relay that keeps failing must not flood the cluster's job queue.
AWS_RELAY_INTERVAL = 120.0
# When SkyPilot's API server login on the hub's machine expires, every oci@ ssh fails at Sky's websocket
# proxy and every `sky` call (ssh entry listing, aws@ session relay) with HTTP 401. A failed oci@ or aws@
# connection then asks Sky whether it needs a login; tunnels fail together and share one answer this long.
SKY_API_INFO_INTERVAL = 60.0
# A login page opens again only after this long, so a page the user ignores is not followed by one per retry.
SKY_LOGIN_INTERVAL = 600.0
# `sky api login` polls for the Authorize click for 300 s, then falls back to Sky's older localhost-callback
# login, which opens a second page; it is killed before that.
SKY_LOGIN_TIMEOUT = 290.0
# Sky rewrites a cluster's ssh entry only when it lists the cluster. A relaunched cluster runs in a new pod
# with a new address, and the old entry ends every ssh with "Connection closed by UNKNOWN port 65535" until
# the next listing. Such a tunnel exit and every deploy have Sky list the cluster (5-7 s, measured 2026-10-16);
# tunnels fail together and share one listing this long.
SKY_ENTRY_REFRESH_INTERVAL = 60.0
SKY_LOGIN_ERROR = ("SkyPilot on the hub's machine needs a new login. Click Authorize on the newest SkyPilot login "
                   "page in that machine's browser (the hub opens one at most every 10 minutes), or run `sky api login` there.")
# A cluster container's own ~ does not outlive it. When the hub's environment names
# the persistent cluster home where the Claude and Codex logins are kept, a default
# install goes there, one per cluster or workflow (see home_install_dir); mount points are
# site-specific, so they stay out of the source. Sites mount different storage (an oci@ target can
# be a SkyPilot cluster on GCP, without OCI's Lustre), so a variable may name several homes,
# space-separated: a default deploy takes the first that holds the target's install, else the
# first the ssh user can write, else a directory on the host's NFS or Lustre mounts named like the first
# home's last path component, normally the user name (see remote_probe.sh).
CLUSTER_HOME_ENV = {"oci@": "AGENTSDOCK_OCI_HOME", "osmo@": "AGENTSDOCK_OSMO_HOME"}
# workflow -> OSMO pool, recorded by osmo_lead_task on every tunnel and deploy query. Pools mount different
# storage and a workflow's name need not name its pool, so cluster_homes matches AGENTSDOCK_OSMO_POOL_HOMES
# ("<pool glob>=<home>", space-separated, first match wins) against it; a pool that matches no entry, or is
# not recorded yet, gets AGENTSDOCK_OSMO_HOME.
OSMO_POOLS: dict[str, str] = {}
# No leading "-": workflow and task names are passed to the osmo CLI as arguments.
OSMO_NAME_RE = re.compile(r"^[A-Za-z0-9_][A-Za-z0-9_.-]*$")
# `ssh <remote name>` from this machine: one alias file per oci@, aws@ or osmo@ remote (see _keep_ssh_alias), in the
# directory where the desktop app keeps its own aliases and that ~/.ssh/config includes.
SSH_ALIAS_DIR = Path.home() / ".agentsdock" / "ssh"
SSH_CONFIG = Path.home() / ".ssh" / "config"
# First line of every alias file the hub writes; the desktop app leaves such a file to the hub
# (hubKeepsSshHost in electron/src/main/ssh-hosts.ts).
SSH_ALIAS_MARKER = "# Added by the AgentsDock hub"
# A name ssh_config takes as a Host pattern and a file name (SSH_HOST_ALIAS_PATTERN on the desktop).
SSH_ALIAS_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$")

NO_MULTIPLEX = ["-o", "ControlMaster=no", "-o", "ControlPath=none"]
SSH_BATCH_OPTIONS = ["-o", "BatchMode=yes", "-o", "ConnectTimeout=15", "-o", "StrictHostKeyChecking=accept-new", *NO_MULTIPLEX]
# Measured 2026-12-08: covers SkyPilot OCI pod-proxy sessions (hedged at 12 s for fast
# recovery on bimodal stalls while still fitting 30-45 s cluster-wide congestion).
SLOW_PROXY_CONNECT_TIMEOUT = 60
# ConnectTimeout does not bound the authentication phase or a wedged proxy after key exchange.
TUNNEL_START_TIMEOUT = SLOW_PROXY_CONNECT_TIMEOUT + 10


def validate_ssh_host(value: str) -> str:
    host = value.strip()
    if not host or host.startswith("-") or not SSH_HOST_RE.match(host):
        raise ValueError("Invalid SSH host.")
    return host


def validate_remote_dir(value: str) -> str:
    directory = value.strip()
    if not directory or directory.startswith("-") or not REMOTE_DIR_RE.match(directory):
        raise ValueError("Invalid remote install directory.")
    return directory


def cluster_homes(ssh_host: str, *, by_pool: bool = True) -> list[str]:
    """The persistent homes the hub's environment names for this cluster target, in order, without a trailing /.

    An osmo@ target gets its pool's home only once osmo_lead_task recorded the pool; by_pool=False
    gives the homes it had before AGENTSDOCK_OSMO_POOL_HOMES named its pool."""
    pool = OSMO_POOLS.get(ssh_host.removeprefix("osmo@"), "") if by_pool and ssh_host.startswith("osmo@") else ""
    for entry in os.environ.get("AGENTSDOCK_OSMO_POOL_HOMES", "").split():
        pattern, _, home = entry.partition("=")
        if pool and home and fnmatch.fnmatchcase(pool, pattern):
            return [home.rstrip("/")]
    name = next((name for prefix, name in CLUSTER_HOME_ENV.items() if ssh_host.startswith(prefix)), "")
    return [home.rstrip("/") for home in os.environ.get(name, "").split()] if name else []


def home_install_dir(home: str, ssh_host: str) -> str:
    """The home of a cluster target is shared storage: one install per target keeps each
    machine's chats apart, and no two servers ever write one state directory. The install
    stays a direct child of the home, which the deploy then uses as HOME."""
    return validate_remote_dir(f"{home}/.agentsdock-server-{ssh_host.split('@', 1)[1]}")


def default_install_dir(ssh_host: str, *, by_pool: bool = True) -> str:
    """The hub's first choice; a default deploy lets the probe take the target's directory in another home (see _deploy)."""
    homes = cluster_homes(ssh_host, by_pool=by_pool)
    return home_install_dir(homes[0], ssh_host) if homes else DEFAULT_INSTALL_DIR


def cluster_home(ssh_host: str, install_dir: str) -> str | None:
    """The install's parent directory when it is one of the target's cluster homes, else None.

    A deploy then uses that directory as HOME (_deploy), whatever the install's own directory is called, and
    update-all takes two such installs for neighbours in one home (_update_all)."""
    parent = install_dir.rpartition("/")[0]
    return parent if parent in {*cluster_homes(ssh_host), *cluster_homes(ssh_host, by_pool=False)} else None


def validate_port(value: int) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or not 1024 <= value <= 65535:
        raise ValueError("Ports must be between 1024 and 65535.")
    return value


def validate_remote_port(value: int) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or not 1 <= value <= 65535:
        raise ValueError("Remote port must be between 1 and 65535.")
    return value


def validate_token(value: str) -> str:
    if not 32 <= len(value) <= 256 or any(character.isspace() for character in value):
        raise ValueError("Invalid access token.")
    return value


class RemoteServer(BaseModel):
    id: str
    name: str
    ssh_host: str
    install_dir: str
    remote_port: int
    local_port: int
    token: str
    created_at: str
    provider_auth_key: str | None = Field(default=None, repr=False, pattern="^[a-f0-9]{64}$")
    # Canonical probed HOME directory on the remote host (used to serialize update-all across shared homes).
    remote_home: str | None = None
    # Left out of the lists clients offer for choosing a server; Settings still lists it, and its tunnels,
    # chats and ssh alias stay as they are.
    hidden: bool = False
    # "ssh": hub maintains ssh -L tunnels to ssh_host. "loopback": remote connects inward to hub's 127.0.0.1:local_port
    # (for example a laptop's ssh -R reverse forward into an always-on VM hub); hub spawns no SSH tunnels for it.
    transport: Literal["ssh", "loopback"] = "ssh"
    # Optional known server_identity of a loopback spoke so a delegating gateway can exclude itself deterministically.
    peer_server_identity: str | None = None

    @field_validator("peer_server_identity")
    @classmethod
    def _peer_server_identity(cls, value: str | None) -> str | None:
        if value is None:
            return None
        cleaned = value.strip()
        return cleaned[:128] if cleaned else None

    @field_validator("remote_home")
    @classmethod
    def _remote_home(cls, value: str | None) -> str | None:
        if value is None:
            return None
        home = value.strip()
        if not home:
            return None
        return home.rstrip("/") or "/"

    @field_validator("id")
    @classmethod
    def _id(cls, value: str) -> str:
        if not REMOTE_ID_RE.match(value):
            raise ValueError("Invalid remote server id.")
        return value

    @field_validator("name")
    @classmethod
    def _name(cls, value: str) -> str:
        if not value.strip():
            raise ValueError("Name is required.")
        # Trimmed again after the cut: clients trim the names they store, and must store the one saved here.
        return value.strip()[:120].strip()

    _host = field_validator("ssh_host")(classmethod(lambda cls, value: validate_ssh_host(value)))
    _dir = field_validator("install_dir")(classmethod(lambda cls, value: validate_remote_dir(value)))
    _ports = field_validator("remote_port", "local_port")(classmethod(lambda cls, value: validate_port(value)))
    _token = field_validator("token")(classmethod(lambda cls, value: validate_token(value)))


class RemoteServerCreate(BaseModel):
    """Register a server that already runs on the host (no deployment)."""

    ssh_host: str
    install_dir: str
    remote_port: int
    token: str
    name: str | None = None
    transport: Literal["ssh", "loopback"] = "ssh"
    local_port: int | None = None
    peer_server_identity: str | None = None

    _host = field_validator("ssh_host")(classmethod(lambda cls, value: validate_ssh_host(value)))
    _dir = field_validator("install_dir")(classmethod(lambda cls, value: validate_remote_dir(value)))
    _port = field_validator("remote_port")(classmethod(lambda cls, value: validate_port(value)))
    _token = field_validator("token")(classmethod(lambda cls, value: validate_token(value)))

    @field_validator("local_port")
    @classmethod
    def _local_port(cls, value: int | None) -> int | None:
        return None if value is None else validate_port(value)

    @field_validator("peer_server_identity")
    @classmethod
    def _peer_server_identity(cls, value: str | None) -> str | None:
        if value is None:
            return None
        cleaned = value.strip()
        return cleaned[:128] if cleaned else None


DEFAULT_DELEGATED_REVERSE_PORT = 17850
DELEGATED_HUB_SYNC_INTERVAL = 15.0
DELEGATED_HUB_REQUEST_TIMEOUT = 15.0


class DelegatedHubConfig(BaseModel):
    """Control-plane delegation: this server keeps its own local chats & gateway entry while an
    always-on remote server acts as the authoritative Hub for cross-server DM, group chats, and remotes."""

    remote_id: str
    reverse_port: int | None = None
    proxy_remotes: bool = True

    @field_validator("remote_id")
    @classmethod
    def _remote_id(cls, value: str) -> str:
        if not REMOTE_ID_RE.fullmatch(value):
            raise ValueError("Invalid remote server id.")
        return value

    @field_validator("reverse_port")
    @classmethod
    def _reverse_port(cls, value: int | None) -> int | None:
        return None if value is None else validate_port(value)


class DelegatedHubUpdateRequest(BaseModel):
    remote_id: str
    reverse_port: int | None = None
    proxy_remotes: bool = True
    register_self: bool = True
    self_name: str | None = None
    sync_auth: bool = False

    @field_validator("remote_id")
    @classmethod
    def _remote_id(cls, value: str) -> str:
        if not REMOTE_ID_RE.fullmatch(value):
            raise ValueError("Invalid remote server id.")
        return value

    @field_validator("reverse_port")
    @classmethod
    def _reverse_port(cls, value: int | None) -> int | None:
        return None if value is None else validate_port(value)


class DelegatedHubSyncAuthRequest(BaseModel):
    remote_id: str | None = None
    promote_standalone_hub: bool = True

    @field_validator("remote_id")
    @classmethod
    def _remote_id(cls, value: str | None) -> str | None:
        if value is None:
            return None
        if not REMOTE_ID_RE.fullmatch(value):
            raise ValueError("Invalid remote server id.")
        return value


class SSHForward(BaseModel):
    id: str
    name: str
    ssh_host: str
    local_port: int
    remote_port: int
    bind_mode: Literal["ipv4", "dual"] = "ipv4"
    channel_timeout: Literal["direct-tcpip=2m"] | None = None
    ca_bundle_path: str | None = None
    created_at: str

    _host = field_validator("ssh_host")(classmethod(lambda cls, value: validate_ssh_host(value)))
    _local_port = field_validator("local_port")(classmethod(lambda cls, value: validate_port(value)))

    @field_validator("name")
    @classmethod
    def _name(cls, value: str) -> str:
        if not value.strip():
            raise ValueError("Name is required.")
        return value.strip()[:120]

    @field_validator("remote_port")
    @classmethod
    def _remote_port(cls, value: int) -> int:
        return validate_remote_port(value)

    @field_validator("ca_bundle_path")
    @classmethod
    def _ca_bundle_path(cls, value: str | None) -> str | None:
        if value is not None and not Path(value).is_absolute():
            raise ValueError("CA bundle path must be absolute.")
        return value

    @field_validator("id")
    @classmethod
    def _id(cls, value: str) -> str:
        if not REMOTE_ID_RE.fullmatch(value):
            raise ValueError("Invalid forward id.")
        return value


class RemoteServerUpdate(BaseModel):
    """Change a registered server in place; its id, and so every client profile, stays valid."""

    name: str | None = None
    ssh_host: str | None = None
    install_dir: str | None = None
    hidden: bool | None = None

    _name = field_validator("name")(classmethod(lambda cls, value: RemoteServer._name(value) if value is not None else None))
    _host = field_validator("ssh_host")(classmethod(lambda cls, value: validate_ssh_host(value) if value is not None else None))
    _dir = field_validator("install_dir")(classmethod(lambda cls, value: validate_remote_dir(value) if value is not None else None))


class RemoteServerOrder(BaseModel):
    ids: list[str]


class RemoteDeployRequest(BaseModel):
    ssh_host: str
    install_dir: str = DEFAULT_INSTALL_DIR
    name: str | None = None
    port: int = 0  # 0 = let the host pick (or keep an existing install's port)
    # Used once to install this hub's SSH key on the host; never stored (see RemoteServerManager._install_key).
    password: str | None = Field(default=None, repr=False)

    _host = field_validator("ssh_host")(classmethod(lambda cls, value: validate_ssh_host(value)))
    _dir = field_validator("install_dir")(classmethod(lambda cls, value: validate_remote_dir(value)))

    @field_validator("port")
    @classmethod
    def _port(cls, value: int) -> int:
        return value if value == 0 else validate_port(value)


def now_iso() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")


def load_registry(path: Path) -> list[RemoteServer]:
    if not path.exists():
        return []
    raw = json.loads(path.read_text("utf-8"))
    servers = []
    for item in raw.get("servers", []):
        # load-bearing: the removed attach registered another hub's or Mac's install. Loaded as this hub's
        # own, Redeploy and Update all would overwrite it, so it is not loaded, and the next save removes it from
        # the file (2026-11-11).
        if item.get("attached"):
            logger.warning("dropping remote %s (%s): it was attached from another hub's install", item.get("name"), item.get("ssh_host"))
            continue
        servers.append(RemoteServer.model_validate(item))
    return servers


def load_forward_registry(path: Path) -> list[SSHForward]:
    if not path.exists():
        return []
    raw = json.loads(path.read_text("utf-8"))
    if raw.get("version") != 1 or "forwards" not in raw:
        raise ValueError("Invalid SSH forward registry.")
    return [SSHForward.model_validate(item) for item in raw["forwards"]]


def save_registry(path: Path, servers: list[RemoteServer]) -> None:
    """Atomic private write: the registry holds every remote's access token."""

    _save_private_registry(path, "servers", [server.model_dump() for server in servers])


def save_forward_registry(path: Path, forwards: list[SSHForward]) -> None:
    _save_private_registry(path, "forwards", [forward.model_dump() for forward in forwards])


def _save_private_registry(path: Path, key: str, entries: list[dict[str, Any]]) -> None:

    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    tmp = path.with_name(f".{path.name}.{os.getpid()}.{secrets.token_hex(4)}.tmp")
    descriptor = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as stream:
            json.dump({"version": 1, key: entries}, stream, indent=2)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(tmp, path)
    except BaseException:
        with suppress(OSError):
            os.unlink(tmp)
        raise


def load_delegated_hub(path: Path) -> DelegatedHubConfig | None:
    if not path.exists():
        return None
    raw = json.loads(path.read_text("utf-8"))
    if not isinstance(raw, dict):
        raise ValueError("Invalid delegated hub configuration.")
    data = raw.get("delegated_hub") if "delegated_hub" in raw else raw
    if data is None:
        return None
    return DelegatedHubConfig.model_validate(data)


def save_delegated_hub(path: Path, config: DelegatedHubConfig | None) -> None:
    if config is None:
        with suppress(FileNotFoundError):
            path.unlink()
        return
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    tmp = path.with_name(f".{path.name}.{os.getpid()}.{secrets.token_hex(4)}.tmp")
    descriptor = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as stream:
            json.dump({"version": 1, "delegated_hub": config.model_dump()}, stream, indent=2)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(tmp, path)
    except BaseException:
        with suppress(OSError):
            os.unlink(tmp)
        raise


def public_view(server: RemoteServer, tunnel: dict[str, Any] | None) -> dict[str, Any]:
    view: dict[str, Any] = {
        "id": server.id,
        "name": server.name,
        "ssh_host": server.ssh_host,
        "install_dir": server.install_dir,
        "remote_port": server.remote_port,
        "local_port": server.local_port,
        "created_at": server.created_at,
        "hidden": server.hidden,
        "transport": server.transport,
        "proxy_path": f"{PROXY_PREFIX}/{server.id}",
        "tunnel": tunnel,
    }
    if server.peer_server_identity is not None:
        view["peer_server_identity"] = server.peer_server_identity
    return view


# --- ssh ------------------------------------------------------------------


def ssh_binary() -> str:
    return shutil.which("ssh") or "/usr/bin/ssh"


def remote_shell_args(ssh_host: str) -> list[str]:
    """argv that feeds a script on stdin to ``bash -s -- <args>`` on the host."""

    return [*SSH_BATCH_OPTIONS, validate_ssh_host(ssh_host), "bash", "-s", "--"]


def tunnel_args(
    ssh_host: str,
    local_port: int,
    remote_port: int,
    *,
    bind_mode: Literal["ipv4", "dual"] = "ipv4",
    channel_timeout: Literal["direct-tcpip=2m"] | None = None,
    connect_timeout: int = 10,
    verbose: bool = False,
    compress: bool = False,
    reverse_forward: tuple[int, int] | None = None,
) -> list[str]:
    args = [
        "-N",
        "-o", "BatchMode=yes",
        "-o", "ExitOnForwardFailure=yes",
        "-o", f"ConnectTimeout={connect_timeout}",
        # A Sky websocket hop stalled for ~50 s on 2026-10-07 with every request on the
        # connection timing out while ssh, probing every 30 s, never noticed. Three missed
        # probes 10 s apart end such a connection in 30 s and the supervisor reconnects.
        "-o", "ServerAliveInterval=10",
        "-o", "ServerAliveCountMax=3",
        "-o", "StrictHostKeyChecking=accept-new",
        *NO_MULTIPLEX,
    ]
    if compress:
        # Measured 2026-10-07 on oci_dev through the Sky proxy, two rounds each: an
        # 800 KB JSON page 104-133 KiB/s plain, 351 KiB/s with -C; /api/health 1.5 s
        # plain, 1.0 s with -C. Random bytes gain nothing, so file-body tunnels skip it.
        args.append("-C")
    if verbose:
        args.append("-v")
    if channel_timeout is not None:
        args.extend(["-o", f"ChannelTimeout={channel_timeout}"])
    local_binding = f"127.0.0.1:{validate_port(local_port)}" if bind_mode == "ipv4" else str(validate_port(local_port))
    forwards = ["-L", f"{local_binding}:127.0.0.1:{validate_remote_port(remote_port)}"]
    if reverse_forward is not None:
        rev_remote_port, rev_local_port = reverse_forward
        forwards.extend(["-R", f"127.0.0.1:{validate_port(rev_remote_port)}:127.0.0.1:{validate_port(rev_local_port)}"])
    return [*args, *forwards, validate_ssh_host(ssh_host)]


async def resolved_proxy_command(ssh_host: str) -> str:
    """The ProxyCommand ssh resolves for the host; empty when it has none."""
    return (await resolved_ssh_options(ssh_host)).get("proxycommand", [""])[0]


async def resolved_ssh_options(ssh_host: str, config_file: Path | None = None) -> dict[str, list[str]]:
    """`ssh -G`: every option as ssh would use it for the host, keyed in lower case; from `config_file` alone when given."""
    config = await asyncio.create_subprocess_exec(
        ssh_binary(), *(["-F", str(config_file)] if config_file else []), "-G", ssh_host, stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    try:
        output, _ = await asyncio.wait_for(config.communicate(), timeout=15)
    except asyncio.TimeoutError:
        config.kill()
        await config.wait()
        raise
    if config.returncode:
        raise OSError(f"ssh -G failed for {ssh_host}")
    options: dict[str, list[str]] = {}
    for line in output.decode("utf-8", "replace").splitlines():
        key, _, value = line.partition(" ")
        if key and value:
            options.setdefault(key, []).append(value)
    return options


def sky_proxy_jump() -> str | None:
    """Optional SSH jump host for SkyPilot API/ws-proxy egress fallback when direct TCP fails."""
    raw = os.environ.get(SKY_PROXY_JUMP_ENV, "").strip()
    if not raw:
        return None
    try:
        return validate_ssh_host(raw)
    except ValueError as exc:
        raise OSError(f"Invalid {SKY_PROXY_JUMP_ENV}: {exc}") from None


def sky_api_endpoint() -> tuple[str, str, int] | None:
    """The configured SkyPilot API server `(scheme, host, port)` from ~/.sky/config.yaml, or None."""
    try:
        text = SKY_CONFIG_FILE.read_text("utf-8", errors="replace")
    except OSError:
        return None
    in_api_server = False
    for raw_line in text.splitlines():
        stripped = raw_line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if not raw_line[0].isspace():
            in_api_server = stripped == "api_server:"
            continue
        if in_api_server and stripped.startswith("endpoint:"):
            value = stripped.split(":", 1)[1].split("#", 1)[0].strip().strip("'\"")
            parsed = urlsplit(value)
            if parsed.scheme in ("http", "https") and parsed.hostname:
                port = parsed.port or (443 if parsed.scheme == "https" else 80)
                if 1 <= port <= 65535:
                    return parsed.scheme, parsed.hostname, port
            return None
    return None


def rewrite_sky_ws_proxy_command(command: str, jump_host: str | None = None) -> str:
    """Wrap Sky's inner `ws-proxy` ProxyCommand with direct-first + SSH jump fallback when configured."""
    jump = sky_proxy_jump() if jump_host is None else jump_host
    if not jump or not command:
        return command
    try:
        tokens = shlex.split(command)
    except ValueError:
        return command
    for index, token in enumerate(tokens):
        lower = token.lower()
        if token == "-o" and index + 1 < len(tokens) and tokens[index + 1].lower().startswith("proxycommand="):
            target_index = index + 1
            prefix, inner = tokens[target_index].split("=", 1)
            prefix += "="
        elif lower.startswith("-oproxycommand="):
            target_index = index
            prefix, inner = token.split("=", 1)
            prefix += "="
        else:
            continue
        try:
            inner_tokens = shlex.split(inner)
        except ValueError:
            return command
        if len(inner_tokens) < 2 or Path(inner_tokens[0]).name != "ws-proxy" or not inner_tokens[1].startswith(("https://", "http://")):
            return command
        ws_path = Path(inner_tokens[0]).expanduser()
        sky_python = next(
            (candidate for candidate in (
                ws_path.resolve().parent / "sky-python" / "bin" / "python3",
                ws_path.parent / "sky-python" / "bin" / "python3",
            ) if candidate.is_file()),
            None,
        )
        if sky_python is None or not SKY_WS_PROXY_SCRIPT.is_file():
            return command
        # Escape literal `%` twice because both outer and inner ssh expand `%` tokens on ProxyCommand.
        wrapper = [part.replace("%", "%%%%") for part in (str(sky_python), str(SKY_WS_PROXY_SCRIPT), jump)]
        tokens[target_index] = prefix + shlex.join([*wrapper, *inner_tokens])
        return shlex.join(tokens)
    return command


@asynccontextmanager
async def sky_cli_env(env: dict[str, str]) -> AsyncIterator[dict[str, str]]:
    """Run a `sky` CLI call through an ephemeral loopback CONNECT tunnel over `AGENTSDOCK_SKY_PROXY_JUMP` when direct TCP fails."""
    jump = sky_proxy_jump()
    endpoint = sky_api_endpoint() if jump else None
    if not jump or endpoint is None:
        yield env
        return
    scheme, host, port = endpoint
    try:
        _, probe_writer = await asyncio.wait_for(asyncio.open_connection(host, port), timeout=SKY_DIRECT_PROBE_TIMEOUT)
    except (OSError, asyncio.TimeoutError):
        pass
    else:
        probe_writer.close()
        with suppress(OSError):
            await probe_writer.wait_closed()
        yield env
        return

    expected_target = f"[{host}]:{port}" if ":" in host else f"{host}:{port}"
    children: list[asyncio.subprocess.Process] = []

    async def handle_connect(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        proc: asyncio.subprocess.Process | None = None
        try:
            request = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), timeout=10)
            first_line = request.splitlines()[0].decode("ascii", "replace").split()
            if len(first_line) < 2 or first_line[0].upper() != "CONNECT" or first_line[1] != expected_target:
                writer.write(b"HTTP/1.1 403 Forbidden\r\n\r\n")
                await writer.drain()
                return
            proc = await asyncio.create_subprocess_exec(
                ssh_binary(), "-T", "-S", "none", *NO_MULTIPLEX,
                "-o", "BatchMode=yes", "-o", "ForwardAgent=no", "-o", "ConnectTimeout=8",
                "-W", expected_target, jump,
                stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL,
            )
            children.append(proc)
            assert proc.stdin is not None and proc.stdout is not None
            writer.write(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            await writer.drain()

            async def client_to_ssh() -> None:
                assert proc is not None and proc.stdin is not None
                try:
                    while chunk := await reader.read(65536):
                        proc.stdin.write(chunk)
                        await proc.stdin.drain()
                except (OSError, asyncio.CancelledError):
                    pass
                finally:
                    with suppress(OSError):
                        proc.stdin.close()

            async def ssh_to_client() -> None:
                assert proc is not None and proc.stdout is not None
                try:
                    while chunk := await proc.stdout.read(65536):
                        writer.write(chunk)
                        await writer.drain()
                except (OSError, asyncio.CancelledError):
                    pass
                finally:
                    with suppress(OSError):
                        writer.close()

            await asyncio.gather(client_to_ssh(), ssh_to_client(), return_exceptions=True)
        except (OSError, asyncio.IncompleteReadError, asyncio.LimitOverrunError, asyncio.TimeoutError, asyncio.CancelledError):
            pass
        finally:
            with suppress(OSError):
                writer.close()
            if proc is not None and proc.returncode is None:
                with suppress(ProcessLookupError):
                    proc.terminate()

    server = await asyncio.start_server(handle_connect, "127.0.0.1", 0)
    proxy_port = server.sockets[0].getsockname()[1]
    proxy_url = f"http://127.0.0.1:{proxy_port}"
    call_env = {k: v for k, v in env.items() if k.lower() not in ("no_proxy", "http_proxy", "https_proxy", "all_proxy")}
    if scheme == "https":
        call_env["HTTPS_PROXY"] = call_env["https_proxy"] = proxy_url
    else:
        call_env["HTTP_PROXY"] = call_env["http_proxy"] = proxy_url
    try:
        yield call_env
    finally:
        server.close()
        with suppress(OSError):
            await server.wait_closed()
        for child in children:
            if child.returncode is None:
                with suppress(ProcessLookupError):
                    child.terminate()
                try:
                    await asyncio.wait_for(child.wait(), timeout=1)
                except asyncio.TimeoutError:
                    with suppress(ProcessLookupError):
                        child.kill()
                    with suppress(OSError):
                        await child.wait()


async def isolated_proxy_args(ssh_host: str) -> list[str]:
    # Sky-generated aliases have an inner ssh hop; the outer -o options do not isolate it.
    command = await resolved_proxy_command(ssh_host)
    if not command.startswith("ssh "):
        return []
    command = rewrite_sky_ws_proxy_command(command)
    return [
        "-o",
        f"ProxyCommand=ssh -S none -o ControlMaster=no -o ControlPath=none -o ConnectTimeout={SLOW_PROXY_CONNECT_TIMEOUT} "
        + command.removeprefix("ssh "),
    ]


@dataclass
class SSHRoute:
    """ssh options, destination and environment that reach a registered host."""

    options: list[str]
    destination: str
    env: dict[str, str]


def cli_search_path() -> str:
    # launchd starts the hub with a minimal PATH; the osmo, sky and aws CLIs install into one of these.
    return os.pathsep.join([os.environ.get("PATH", ""), "/usr/local/bin", "/opt/homebrew/bin", str(Path.home() / ".local" / "bin")])


def cluster_cli(name: str) -> str | None:
    return shutil.which(name, path=cli_search_path())


async def write_sky_ssh_entry(cluster: str, env: dict[str, str]) -> None:
    """Have Sky write the cluster's ssh entry, which it does for every cluster ``sky status`` lists.

    A cluster launched since the last listing (or from another machine) has none yet. A plain
    listing, unlike ``sky status -r``, needs no workspace and never drops other entries.
    """

    sky = cluster_cli("sky")
    if sky is None:
        return
    async with sky_cli_env(env) as call_env:
        listing = await asyncio.create_subprocess_exec(
            sky, "status", "-u", "--", cluster, env=call_env,
            stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL,
        )
        try:
            await asyncio.wait_for(listing.wait(), timeout=90)
        finally:
            if listing.returncode is None:  # timed out, or the tunnel or deploy was cancelled
                listing.kill()
                await listing.wait()


# Per cluster: the running or last ssh entry listing, and when it started.
SKY_ENTRY_REFRESH: dict[str, tuple[asyncio.Task[None], float]] = {}


async def refresh_sky_ssh_entry(ssh_host: str) -> None:
    """Have Sky rewrite the ssh entry of an oci@ or aws@ host, at most once per SKY_ENTRY_REFRESH_INTERVAL per cluster."""

    if not ssh_host.startswith(("oci@", "aws@")):
        return
    cluster = ssh_host.split("@", 1)[1]
    listing, started = SKY_ENTRY_REFRESH.get(cluster, (None, 0.0))
    # A listing still running (up to write_sky_ssh_entry's 90 s) is joined, not started again.
    if listing is None or (listing.done() and time.monotonic() - started >= SKY_ENTRY_REFRESH_INTERVAL):
        logger.info("asking Sky for a new ssh entry for %s", cluster)
        env = ssh_env()
        if SKY_CA_BUNDLE.exists():
            env["SSL_CERT_FILE"] = env["REQUESTS_CA_BUNDLE"] = str(SKY_CA_BUNDLE)
        listing = asyncio.create_task(write_sky_ssh_entry(cluster, env), name=f"sky-ssh-entry:{cluster}")
        SKY_ENTRY_REFRESH[cluster] = (listing, time.monotonic())
    # A cancelled waiter (a stopped tunnel or deploy) leaves the running listing to the others. A failed
    # listing does not fail the caller; the ssh that follows reports the problem.
    with suppress(OSError, asyncio.TimeoutError):
        await asyncio.shield(listing)


async def osmo_lead_task(workflow: str) -> tuple[str, str]:
    """The osmo CLI path and the lead task of a running workflow."""

    if not OSMO_NAME_RE.fullmatch(workflow):
        raise OSError(f"Invalid OSMO workflow id: {workflow}")
    osmo = cluster_cli("osmo")
    if osmo is None:
        raise OSError("The osmo CLI is not installed on this server.")
    # load-bearing: Tunnel._supervise retries only OSError; any other exception ends the tunnel task.
    query = await asyncio.create_subprocess_exec(
        osmo, "workflow", "query", workflow, "-t", "json",
        stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
    )
    try:
        output, error = await asyncio.wait_for(query.communicate(), timeout=60)
    except asyncio.TimeoutError:
        raise OSError(f"osmo workflow query {workflow} timed out.") from None
    finally:
        if query.returncode is None:  # timed out, or the tunnel or deploy was cancelled
            query.kill()
            await query.wait()
    if query.returncode:
        raise OSError(last_line(error.decode("utf-8", "replace")) or f"osmo workflow query {workflow} failed.")
    try:
        data = json.loads(output)
        if isinstance(data.get("pool"), str):
            OSMO_POOLS[workflow] = data["pool"]
        status = data["status"]
        leads = [task["name"] for group in data["groups"] for task in group["tasks"] if task.get("lead")]
    except (ValueError, LookupError, TypeError, AttributeError):
        raise OSError(f"osmo workflow query {workflow} returned an unexpected result.") from None
    if status != "RUNNING":
        raise OSError(f"OSMO workflow {workflow} is {status}.")
    lead = next((name for name in leads if isinstance(name, str) and OSMO_NAME_RE.fullmatch(name)), None)
    if lead is None:
        raise OSError(f"OSMO workflow {workflow} has no lead task.")
    return osmo, lead


async def cli_output(argv: list[str], env: dict[str, str], timeout: float, stdin: bytes | None = None) -> str:
    """stdout of a CLI run; a failure or timeout raises OSError, which Tunnel._supervise retries."""

    proc = await asyncio.create_subprocess_exec(
        *argv, env=env, stdin=asyncio.subprocess.DEVNULL if stdin is None else asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
    )
    name = f"{Path(argv[0]).name} {argv[1]}"
    try:
        output, error = await asyncio.wait_for(proc.communicate(stdin), timeout)
    except asyncio.TimeoutError:
        raise OSError(f"{name} timed out.") from None
    finally:
        if proc.returncode is None:  # timed out, or the tunnel or deploy was cancelled
            proc.kill()
            await proc.wait()
    if proc.returncode:
        raise OSError(last_line(error.decode("utf-8", "replace")) or last_line(output.decode("utf-8", "replace"))
                      or f"{name} exited {proc.returncode}.")
    return output.decode("utf-8", "replace")


# Runs on an aws@ cluster under `sky exec`. The cluster's own AWS keys mint the STS session. Sky
# keeps job logs, so the job prints the session only encrypted, with a key made for this run that
# reaches the job as a Sky secret. python3 on a base image may lack boto3.
AWS_RELAY_SCRIPT = f"""\
set -euo pipefail
python3 -c 'import boto3' 2>/dev/null || python3 -m pip install --quiet --user boto3
session=$(python3 -c '
import json, boto3
credentials = boto3.client("sts").get_session_token(DurationSeconds={AWS_SESSION_SECONDS})["Credentials"]
print(json.dumps({{key: credentials[key] for key in ("AccessKeyId", "SecretAccessKey", "SessionToken")}}))
' | openssl enc -aes-256-cbc -pbkdf2 -a -A -pass env:AGENTSDOCK_RELAY_KEY)
echo "AGENTSDOCK_AWS_SESSION=$session"
"""
# Per cluster, the running or last relay and when it started. The tunnels of one server
# reconnect together; they wait on one relay.
AWS_RELAYS: dict[str, tuple[asyncio.Task[None], float]] = {}


async def relay_aws_session(cluster: str, path: Path, env: dict[str, str]) -> None:
    """Have the cluster mint an STS session and save it to ``path`` as profile ``agentsdock``.

    The hub's machine usually holds no AWS keys; the cluster does, since Sky set it up with them.
    """

    sky = cluster_cli("sky")
    if sky is None:
        raise OSError("The sky CLI is not installed on this server.")
    async with sky_cli_env(env) as call_env:
        # `sky exec` refuses a cluster outside the active workspace.
        listing = await cli_output([sky, "status", "-u", "-o", "json", "--", cluster], call_env, timeout=90)
        # Sky logs warnings to stdout too; the JSON starts at the line that opens the list.
        start = re.search(r"^\[", listing, re.MULTILINE)
        try:
            records = json.JSONDecoder().raw_decode(listing, start.start())[0] if start else []
            workspace = next((record["workspace"] for record in records if record["name"] == cluster), None)
        except (ValueError, LookupError, TypeError):
            raise OSError(f"`sky status -u` returned an unexpected result for {cluster}.") from None
        if workspace is None:
            raise OSError(f"`sky status -u` does not list {cluster}.")

        # --secret takes the key from this environment, so it is in neither argv nor the job log.
        relay_env = {**call_env, "AGENTSDOCK_RELAY_KEY": secrets.token_urlsafe(32)}
        # Measured on 2026-10-11: status and exec took 31 s together and the job itself ran 3 s;
        # the timeout leaves room for a busy job queue on the cluster.
        output = await cli_output(
            [sky, "exec", "--config", f"active_workspace={workspace}", "--name", "agentsdock-aws-session",
             "--secret", "AGENTSDOCK_RELAY_KEY", "--", cluster, AWS_RELAY_SCRIPT],
            relay_env, timeout=300,
        )
    sealed = re.search(r"AGENTSDOCK_AWS_SESSION=([A-Za-z0-9+/=]+)", output)
    if sealed is None:
        raise OSError(f"The AWS session relay on {cluster} printed no session.")
    opened = await cli_output(
        ["openssl", "enc", "-d", "-aes-256-cbc", "-pbkdf2", "-a", "-A", "-pass", "env:AGENTSDOCK_RELAY_KEY"],
        relay_env, timeout=30, stdin=sealed.group(1).encode() + b"\n",
    )
    try:
        session = json.loads(opened)
        content = (f"[agentsdock]\naws_access_key_id={session['AccessKeyId']}\n"
                   f"aws_secret_access_key={session['SecretAccessKey']}\naws_session_token={session['SessionToken']}\n")
    except (ValueError, LookupError, TypeError):
        raise OSError(f"The AWS session relay on {cluster} returned an unexpected result.") from None
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    # Replaced whole: the ssh connections of the other tunnels may read the file meanwhile.
    tmp = path.with_name(f".{path.name}.{secrets.token_hex(4)}.tmp")
    tmp.touch(mode=0o600)
    tmp.write_text(content, "utf-8")
    os.replace(tmp, path)


async def aws_session_file(cluster: str, env: dict[str, str]) -> Path:
    """The credentials file for the cluster's SSM ProxyCommand, relayed again when its STS session nears its end."""

    path = AWS_SESSION_DIR / f"agentsdock-{cluster}.credentials"
    with suppress(FileNotFoundError):
        if time.time() - path.stat().st_mtime < AWS_SESSION_SECONDS - AWS_SESSION_MARGIN:
            return path
    relay, started = AWS_RELAYS.get(cluster, (None, 0.0))
    if relay is None or relay.done():
        # A relay that failed within the interval is not repeated; awaiting it raises its error again.
        failed = relay is not None and not relay.cancelled() and relay.exception() is not None
        if not failed or time.monotonic() - started >= AWS_RELAY_INTERVAL:
            relay = asyncio.create_task(relay_aws_session(cluster, path, env))
            AWS_RELAYS[cluster] = (relay, time.monotonic())
    # A cancelled waiter (a stopped tunnel or deploy) leaves a running relay to the others.
    await asyncio.shield(relay)
    return path


# The running or last `sky api info` and `sky api login`, and when each started.
SKY_API_INFO: tuple[asyncio.Task[str] | None, float] = (None, 0.0)
SKY_LOGIN: tuple[asyncio.Task[str] | None, float] = (None, 0.0)


def _sky_unreachable_error(text: str) -> str | None:
    lowered = text.lower()
    markers = ("could not connect to skypilot api server", "cannot reach api server", "timed out", "client.timeout")
    if not any(marker in lowered for marker in markers):
        return None
    match = re.search(r"https?://[^\s'\"<>]+", text)
    url = match.group(0).rstrip(".,:;") if match else None
    if url is None and (endpoint := sky_api_endpoint()) is not None:
        scheme, host, port = endpoint
        default_port = 443 if scheme == "https" else 80
        host_part = f"[{host}]" if ":" in host else host
        url = f"{scheme}://{host_part}" if port == default_port else f"{scheme}://{host_part}:{port}"
    target = f" ({url})" if url else ""
    return (
        f"SkyPilot API server{target} is unreachable from the hub. "
        f"Check network/VPN connectivity or set {SKY_PROXY_JUMP_ENV} to a reachable SSH jump host."
    )


async def _run_sky_cli(argv: list[str], env: dict[str, str], timeout: float) -> str:
    async with sky_cli_env(env) as call_env:
        return await cli_output(argv, call_env, timeout=timeout)


async def sky_login_reason(ssh_host: str) -> str | None:
    """SKY_LOGIN_ERROR when Sky's API server answers needs_auth, an unreachable-API diagnosis when Sky cannot be reached, else None.

    Called after a connection to the host failed. On needs_auth it also starts `sky api login`, which opens
    Sky's login page in this machine's browser, at most once per SKY_LOGIN_INTERVAL.
    """

    global SKY_API_INFO, SKY_LOGIN
    if not ssh_host.startswith(("oci@", "aws@")) or (sky := cluster_cli("sky")) is None:
        return None
    env = ssh_env()
    if SKY_CA_BUNDLE.exists():
        env["SSL_CERT_FILE"] = env["REQUESTS_CA_BUNDLE"] = str(SKY_CA_BUNDLE)
    probe, started = SKY_API_INFO
    if probe is None or time.monotonic() - started >= SKY_API_INFO_INTERVAL:
        probe = asyncio.create_task(_run_sky_cli([sky, "api", "info", "-o", "json"], env, timeout=20))
        SKY_API_INFO = (probe, time.monotonic())
    try:
        # A cancelled waiter (a stopped tunnel or deploy) leaves the running probe to the others.
        output = await asyncio.shield(probe)
        start = output.find("{")
        if start < 0:
            return _sky_unreachable_error(output)
        # Sky logs warnings to stdout too.
        server = json.loads(output[start:])["server"]
        if server["status"] != "needs_auth":
            return None
        url = server["url"]
    except OSError as exc:
        return _sky_unreachable_error(str(exc))
    except (ValueError, LookupError, TypeError):
        return None
    login, started = SKY_LOGIN
    if login is None or (login.done() and time.monotonic() - started >= SKY_LOGIN_INTERVAL):
        logger.warning("SkyPilot needs a new login; opening its login page for %s", url)
        login = asyncio.create_task(_run_sky_cli([sky, "api", "login", "-e", url], env, timeout=SKY_LOGIN_TIMEOUT))
        login.add_done_callback(sky_login_finished)
        SKY_LOGIN = (login, time.monotonic())
    return SKY_LOGIN_ERROR


def sky_login_finished(login: asyncio.Task[str]) -> None:
    global SKY_API_INFO
    if login.cancelled():
        return
    if login.exception() is not None:
        logger.warning("SkyPilot login did not complete: %s", login.exception())
        return
    logger.info("SkyPilot login completed")
    # The next failed connection asks again instead of reading the cached needs_auth.
    SKY_API_INFO = (None, 0.0)


async def ssh_route(ssh_host: str) -> SSHRoute:
    """Resolve the cluster notations; any other host is a plain ssh destination.

    ``oci@<cluster>``: a Sky-generated alias. Its inner hop needs isolation, and Sky's
    websocket proxy needs Sky's CA bundle, which a launchd-started hub does not inherit.
    ``aws@<cluster>``: a Sky-generated alias whose ProxyCommand opens an AWS SSM session
    with the credentials of an STS session the cluster mints (see aws_session_file).
    ``osmo@<workflow>``: sshd in the workflow's lead task, reached as root with
    ``osmo workflow exec --raw`` as the ProxyCommand.
    """

    env = ssh_env()
    # Cluster proxies (SkyPilot/OSMO) routinely take 10-55 s across retries; the 10-15 s
    # ConnectTimeout used elsewhere is too short. Route options come first, so this wins.
    slow_proxy = ["-o", f"ConnectTimeout={SLOW_PROXY_CONNECT_TIMEOUT}"]
    if ssh_host.startswith("oci@"):
        cluster = ssh_host.removeprefix("oci@")
        if SKY_CA_BUNDLE.exists():
            env["SSL_CERT_FILE"] = env["REQUESTS_CA_BUNDLE"] = str(SKY_CA_BUNDLE)
        options = await isolated_proxy_args(cluster)
        if not options:
            await write_sky_ssh_entry(cluster, env)
            options = await isolated_proxy_args(cluster)
        if not options:
            if (await resolved_proxy_command(cluster)).startswith("aws ssm "):
                raise OSError(f"{cluster} is an AWS cluster; use aws@{cluster}.")
            raise OSError(f"Sky has no ssh entry for {cluster}; check that `sky status -u` lists it as UP.")
        return SSHRoute([*slow_proxy, *options], cluster, env)
    if ssh_host.startswith("aws@"):
        cluster = ssh_host.removeprefix("aws@")
        # For the sky CLI; the aws CLI then trusts this bundle alone, and it holds the public roots too.
        if SKY_CA_BUNDLE.exists():
            env["SSL_CERT_FILE"] = env["REQUESTS_CA_BUNDLE"] = str(SKY_CA_BUNDLE)
        command = await resolved_proxy_command(cluster)
        if not command.startswith("aws ssm "):
            await write_sky_ssh_entry(cluster, env)
            command = await resolved_proxy_command(cluster)
        if not command.startswith("aws ssm "):
            raise OSError(f"Sky has no AWS ssh entry for {cluster}; check that `sky status -u` lists it as UP.")
        credentials = await aws_session_file(cluster, env)
        # The ProxyCommand runs the aws CLI, which runs session-manager-plugin; both install into this PATH.
        env.update(AWS_SHARED_CREDENTIALS_FILE=str(credentials), AWS_PROFILE="agentsdock", PATH=cli_search_path())
        # Keys exported in the environment win over AWS_PROFILE; a shell running an alias's ProxyCommand may have some.
        for name in ("AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"):
            env.pop(name, None)
        return SSHRoute(slow_proxy, cluster, env)
    if ssh_host.startswith("osmo@"):
        workflow = ssh_host.removeprefix("osmo@")
        osmo, task = await osmo_lead_task(workflow)
        return SSHRoute([
            *slow_proxy,
            # The shell runs ProxyCommand after ssh expands % tokens; workflow and task match OSMO_NAME_RE.
            "-o", f"ProxyCommand={shlex.quote(osmo).replace('%', '%%')} workflow exec {workflow} {task} --raw --raw-port 22",
            # Every task pod has its own host key; OSMO already authenticated the exec channel.
            "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null",
        ], f"root@{workflow}", env)
    return SSHRoute([], ssh_host, env)


# The options Sky writes for a cluster, in its order, as `ssh -G` names them (COPIED_OPTIONS on the desktop).
SSH_ALIAS_OPTIONS = [
    ("hostname", "HostName"), ("user", "User"), ("port", "Port"), ("identityfile", "IdentityFile"),
    ("identitiesonly", "IdentitiesOnly"), ("forwardagent", "ForwardAgent"), ("stricthostkeychecking", "StrictHostKeyChecking"),
    ("hostkeyalias", "HostKeyAlias"), ("userknownhostsfile", "UserKnownHostsFile"), ("globalknownhostsfile", "GlobalKnownHostsFile"), ("setenv", "SetEnv"),
    ("serveraliveinterval", "ServerAliveInterval"), ("proxyjump", "ProxyJump"), ("proxycommand", "ProxyCommand"),
]


async def ssh_alias_content(name: str, ssh_host: str, route: SSHRoute) -> str:
    """The ssh_config block that makes `ssh <name>` take the route the hub's tunnels take."""

    lines = [f"{SSH_ALIAS_MARKER} for the remote server {name} ({ssh_host}). Rewritten when the hub reconnects to it; removed with it.",
             f"Host {name}"]
    if ssh_host.startswith("osmo@"):
        # The route names everything: root in the workflow's lead task, through `osmo workflow exec`.
        user, host = route.destination.split("@", 1)
        lines += [f"  HostName {host}", f"  User {user}"]
        for option in route.options[1::2]:
            key, value = option.split("=", 1)
            # The hub's own connect limit; an interactive login waits for the pod as long as its user does.
            if key != "ConnectTimeout":
                lines.append(f"  {key} {value}")
    else:  # oci@ or aws@ (_keep_ssh_alias writes no alias for a plain host): Sky's entry, as ssh -G resolves it
        resolved = await resolved_ssh_options(route.destination)
        if ssh_host.startswith("oci@") and resolved.get("serveraliveinterval", ["0"]) == ["0"]:
            lines += ["  ServerAliveInterval 10", "  ServerAliveCountMax 3"]
        for key, option in SSH_ALIAS_OPTIONS:
            for value in resolved.get(key, []):
                # ssh -G prints StrictHostKeyChecking as true/false; the config file wants yes/no.
                value = {"true": "yes", "false": "no"}.get(value, value) if key == "stricthostkeychecking" else value
                if value == "none" or (key == "serveraliveinterval" and value == "0"):
                    continue
                if key == "proxycommand":
                    # Keep the same inner SSH isolation as the tunnel, even for interactive logins.
                    value = next((opt.removeprefix("ProxyCommand=") for opt in route.options
                                  if opt.startswith("ProxyCommand=")), value)
                    # Sky's proxy needs the environment the hub's route sets: Sky's CA bundle, and for aws@ the
                    # STS session, relayed again when it nears its end. This file's __main__ sets it up and runs
                    # the command; ssh still expands the command's % tokens.
                    helper = [sys.executable, str(Path(__file__).resolve()), "proxy-command", ssh_host]
                    value = " ".join(shlex.quote(part).replace("%", "%%") for part in helper) + f" {shlex.quote(value)}"
                lines.append(f"  {option} {value}")
    content = "\n".join(lines) + "\n"
    # %C alone collides when two Sky routes both end at root@127.0.0.1:22.
    # Include the alias and its route, but keep the socket short even for a 64-character name.
    route_key = hashlib.sha256(content.encode()).hexdigest()[:16]
    control = SSH_CONFIG.parent / f"ad-{route_key}-%C"
    content += "  ControlMaster no\n  ControlPersist no\n"
    # File transfers would queue keystrokes behind buffered data on the same TCP stream.
    bulk = (f'Match originalhost {name} command "sftp,sftp-server,*/sftp-server,scp *,*/scp *,rsync *,*/rsync *"\n'
            f'  ControlPath none\nMatch originalhost {name}\n')
    socket_line = f'  ControlPath "{control}"\n'
    # The Include comes first in ~/.ssh/config, so a block ssh cannot read would stop every ssh on this machine.
    # ssh -G prints values without their quotes, such as a key path with a space.
    with tempfile.TemporaryDirectory(prefix="agentsdock-alias-") as directory:
        check = Path(directory, name)
        check.write_text(content + bulk + socket_line, "utf-8")
        try:
            await resolved_ssh_options(name, check)
        except OSError:
            # Older OpenSSH versions reject Match command even for unrelated hosts.
            bulk = ""
            check.write_text(content + socket_line, "utf-8")
            await resolved_ssh_options(name, check)
    return content + bulk + socket_line


def write_ssh_alias(name: str, content: str) -> None:
    """Replace the alias file atomically and add the Include if it is missing.

    Any ssh started meanwhile reads every file the Include matches, so it must never see a partial one.
    """

    SSH_ALIAS_DIR.mkdir(parents=True, exist_ok=True, mode=0o700)
    path = SSH_ALIAS_DIR / name
    # A leading dot keeps the temporary file out of the Include's `*`.
    tmp = path.with_name(f".{name}.{secrets.token_hex(4)}.tmp")
    tmp.touch(mode=0o600)
    tmp.write_text(content, "utf-8")
    os.replace(tmp, path)
    # The Include goes first, as SkyPilot's does: an Include after a matching Host block would not apply to
    # it. The same line as the desktop app's (ensureSshConfigInclude), so the two never add it twice.
    home = Path.home()
    alias_dir = f"~/{SSH_ALIAS_DIR.relative_to(home)}" if SSH_ALIAS_DIR.is_relative_to(home) else str(SSH_ALIAS_DIR)
    include = f"Include {alias_dir}/*"
    existing = SSH_CONFIG.read_text("utf-8") if SSH_CONFIG.exists() else ""
    if include not in (line.strip() for line in existing.splitlines()):
        SSH_CONFIG.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        SSH_CONFIG.write_text(f"{include}\n{existing}", "utf-8")
        SSH_CONFIG.chmod(0o600)


def remove_ssh_alias(name: str) -> None:
    """Remove the alias file if the hub wrote it; a file of that name from anyone else stays."""

    path = SSH_ALIAS_DIR / name
    with suppress(OSError):
        if SSH_ALIAS_RE.fullmatch(name) and path.read_text("utf-8").startswith(SSH_ALIAS_MARKER):
            path.unlink()


def revive_args(ssh_host: str, install_dir: str) -> list[str]:
    # ssh joins its arguments with spaces for the remote shell, so the -c command is quoted
    # as one word: unquoted, `bash -lc` got only "exec" and the server never started.
    # install_dir is validated to [A-Za-z0-9_.~/-], so the inner shell can take it unquoted and expand a leading ~.
    return [*SSH_BATCH_OPTIONS, validate_ssh_host(ssh_host), "bash", "-lc", shlex.quote(f"exec bash {validate_remote_dir(install_dir)}/start.sh")]


def needs_revive(stderr_line: str) -> bool:
    # ssh reports a per-connection forward failure without exiting when the
    # remote AgentsServer is not listening.
    return "open failed: connect failed" in stderr_line.lower()


def next_backoff(current: float) -> float:
    return min(MAX_BACKOFF, current * 2)


def local_port_free(port: int) -> bool:
    with socket.socket() as probe:
        # Match OpenSSH's bind. A closing connection in TIME_WAIT must not move a saved port on restart.
        probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            probe.bind(("127.0.0.1", port))
        except OSError:
            return False
    return True


def find_free_local_port(reserved: set[int]) -> int:
    for port in LOCAL_PORT_RANGE:
        if port not in reserved and local_port_free(port):
            return port
    raise RuntimeError(f"No free local port between {LOCAL_PORT_RANGE.start} and {LOCAL_PORT_RANGE.stop - 1}.")


def ssh_env() -> dict[str, str]:
    return {**os.environ, "LC_ALL": "C", "LANG": "C"}


async def start_remote_server(server: RemoteServer) -> None:
    """Run ``<install_dir>/start.sh`` on the host; used when the forward finds no listener."""

    route = await ssh_route(server.ssh_host)
    proc = await asyncio.create_subprocess_exec(
        ssh_binary(), *route.options, *revive_args(route.destination, server.install_dir),
        stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.STDOUT, env=route.env,
        start_new_session=True,
    )
    try:
        async with ssh_process_group(proc):
            output, _ = await asyncio.wait_for(proc.communicate(), START_REMOTE_SERVER_TIMEOUT)
    except asyncio.TimeoutError:
        raise RuntimeError(f"start.sh did not finish within {START_REMOTE_SERVER_TIMEOUT:g}s.")
    if proc.returncode != 0:
        raise RuntimeError(last_line(output.decode("utf-8", "replace")) or f"start.sh exited {proc.returncode}")


async def hub_public_key(route: SSHRoute) -> str:
    """This hub's public key for the host: the first identity `ssh -G` resolves with a .pub file, else its ed25519 key (derived or generated)."""

    proc = await asyncio.create_subprocess_exec(
        ssh_binary(), *route.options, "-G", route.destination,
        stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL, env=route.env,
    )
    output, _ = await asyncio.wait_for(proc.communicate(), 30)
    # ssh -G leaves percent tokens (%d, %u, …) of an ssh_config IdentityFile unexpanded.
    identities = [Path(os.path.expanduser(line.split(None, 1)[1].strip()))
                  for line in output.decode("utf-8", "replace").splitlines()
                  if line.startswith("identityfile ") and "%" not in line]
    if not identities:
        raise RuntimeError("ssh resolved no identity file for the host.")
    for identity in identities:
        public = identity.with_name(identity.name + ".pub")
        if public.exists():
            return public.read_text("utf-8").strip()
    identity = next((candidate for candidate in identities if candidate.name == "id_ed25519"), identities[0])
    if identity.exists():
        # A private key without its .pub: derive it rather than let ssh-keygen stop at "Overwrite?".
        keygen = await asyncio.create_subprocess_exec(
            "ssh-keygen", "-y", "-f", str(identity),
            stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
        )
        public_key, error = await asyncio.wait_for(keygen.communicate(), 60)
        if keygen.returncode != 0:
            raise RuntimeError(f"ssh-keygen failed: {error.decode('utf-8', 'replace').strip() or keygen.returncode}")
        return public_key.decode("utf-8").strip()
    identity.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    keygen = await asyncio.create_subprocess_exec(
        "ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(identity), "-C", "agentsdock-hub",
        stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.PIPE,
    )
    _, error = await asyncio.wait_for(keygen.communicate(), 60)
    if keygen.returncode != 0:
        raise RuntimeError(f"ssh-keygen failed: {error.decode('utf-8', 'replace').strip() or keygen.returncode}")
    return identity.with_name(identity.name + ".pub").read_text("utf-8").strip()


class SSHConnectionLost(RuntimeError):
    """ssh exited 255: the connection itself failed rather than the remote command."""


def last_line(text: str) -> str:
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    return lines[-1] if lines else ""


def kill_process_group(proc: asyncio.subprocess.Process) -> None:
    """SIGKILL the process group of an ssh started with start_new_session=True, ssh included if it still runs.

    ssh's ProxyCommand children are in that group. One that outlives ssh, as Sky's websocket proxy
    does after a failed connect, keeps its connection and ssh's output pipes open indefinitely. A group
    id is not reused while any member lives, so this is safe after ssh itself was reaped.
    """
    # macOS answers EPERM, not ESRCH, for a group whose members have all exited but are not reaped yet.
    with suppress(ProcessLookupError, PermissionError):
        os.killpg(proc.pid, signal.SIGKILL)


# Source of a helper process that SIGKILLs the ssh process groups the hub has not killed once the hub has
# exited; a SIGKILLed hub runs no shutdown. launchd ends only the hub's own process group, and each ssh has
# a session of its own. Lines on stdin: "+pgid" when an ssh starts, "-pgid" once its group is killed, so a
# group id reused later is never killed. End of file on stdin means the hub has exited, however it ended.
GROUP_KILLER_SOURCE = """
import os, signal, sys
groups = set()
for line in sys.stdin:
    if line[0] == "+":
        groups.add(int(line[1:]))
    else:
        groups.discard(int(line[1:]))
for pgid in groups:
    try:
        os.killpg(pgid, signal.SIGKILL)
    except OSError:
        pass
"""
_group_killer: subprocess.Popen[bytes] | None = None


def tell_group_killer(line: str) -> None:
    global _group_killer
    # The helper not starting or having exited costs only this safety net, never the caller.
    with suppress(OSError):
        if _group_killer is None:
            # In a session of its own, so launchd's kill of the hub's process group does not reach it.
            _group_killer = subprocess.Popen([sys.executable, "-I", "-c", GROUP_KILLER_SOURCE], stdin=subprocess.PIPE,
                                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
            # A stopped helper must not hold up the event loop once the pipe is full.
            os.set_blocking(_group_killer.stdin.fileno(), False)
        os.write(_group_killer.stdin.fileno(), f"{line}\n".encode())


@asynccontextmanager
async def ssh_process_group(proc: asyncio.subprocess.Process) -> AsyncIterator[None]:
    """Kill the process group of a one-shot ssh (started with start_new_session=True) when the block is left,
    and also 5 s after ssh exits if the block is still running then.

    The block reads ssh's output until end of file, and a ProxyCommand child that outlives ssh keeps that
    output open until the block's own timeout; the kill 5 s after the exit ends the read. While the block
    runs, the group is registered with the group killer in case the hub exits.
    """

    async def kill_after_exit() -> None:
        # The exit status, not proc.wait(): wait() also waits for end of file on ssh's pipes, which the child keeps open.
        while proc.returncode is None:
            await asyncio.sleep(1)
        # Let the children exit by themselves first, as Tunnel._supervise does: a killed AWS SSM plugin
        # leaves its session on the host for about 20 minutes.
        await asyncio.sleep(5)
        kill_process_group(proc)

    tell_group_killer(f"+{proc.pid}")
    watcher = asyncio.create_task(kill_after_exit(), name=f"ssh-group:{proc.pid}")
    try:
        yield
    finally:
        watcher.cancel()
        kill_process_group(proc)
        tell_group_killer(f"-{proc.pid}")


async def maintain_alias_master(name: str, content: str) -> None:
    """Keep terminal sessions off the Hub's forwarding and provider-auth connections."""
    path = SSH_ALIAS_DIR / name
    delay = MIN_BACKOFF
    while True:
        started = time.monotonic()
        try:
            if not path.exists():
                write_ssh_alias(name, content)
            elif path.read_text("utf-8") != content:
                return
            # An earlier user Host block can select a different master. A second one
            # would consume bandwidth without ever serving a terminal.
            managed, effective = await asyncio.gather(
                resolved_ssh_options(name, path), resolved_ssh_options(name, SSH_CONFIG),
            )
            if effective.get("controlpath") != managed.get("controlpath"):
                return
            # Only this child may create the master. Interactive ssh can still log in
            # directly during a reconnect. -F prevents unrelated user forwards from running.
            proc = await asyncio.create_subprocess_exec(
                ssh_binary(), "-F", str(path), "-N", "-T", "-C", "-o", "ControlMaster=auto", "-o", "ControlPersist=no",
                "-o", "ClearAllForwardings=yes", "-o", "BatchMode=yes", "-o", f"ConnectTimeout={SLOW_PROXY_CONNECT_TIMEOUT}",
                "-o", "ServerAliveInterval=10", "-o", "ServerAliveCountMax=3", name,
                stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL,
                start_new_session=True, env=ssh_env(),
            )
            async with ssh_process_group(proc):
                try:
                    await asyncio.wait_for(proc.wait(), TUNNEL_START_TIMEOUT)
                except asyncio.TimeoutError:
                    # ConnectTimeout does not cover a stalled authentication. Check the
                    # local socket once, then rely on SSH keepalives for the live connection.
                    await cli_output([ssh_binary(), "-F", str(path), "-O", "check", name], ssh_env(), 5)
                    await proc.wait()
                finally:
                    # Let OpenSSH unlink its own socket before reaping any stranded proxy children.
                    if proc.returncode is None:
                        with suppress(ProcessLookupError, asyncio.TimeoutError):
                            proc.terminate()
                            await asyncio.wait_for(proc.wait(), 3)
        except (OSError, asyncio.TimeoutError) as exc:
            logger.warning("interactive ssh for %s unavailable: %s", name, exc)
        if time.monotonic() - started >= TUNNEL_START_TIMEOUT:
            delay = MIN_BACKOFF
        await asyncio.sleep(delay)
        delay = next_backoff(delay)


class Tunnel:
    """Keeps one ``ssh -N -L`` forward alive with backoff and optional remote revival."""

    def __init__(
        self, server: RemoteServer | SSHForward, revive: Callable[[RemoteServer], Awaitable[None]] | None,
        *, role: Literal["main", "bulk", "stream", "surface"] = "main",
        on_route: Callable[[SSHRoute], Awaitable[None]] | None = None,
        on_connected: Callable[[], None] | None = None,
        on_gemini_grant: Callable[[], Awaitable[Any]] | None = None,
        provider_auth_source=None,
        reverse_forward: tuple[int, int] | None = None,
    ):
        self.server = server
        self.role = role
        self.reverse_forward = reverse_forward if role == "main" else None
        # Awaited with each route resolved before ssh starts; it must not raise.
        self._issue_provider_grant = provider_auth_source
        self._on_route = on_route
        self._on_connected = on_connected
        self._on_gemini_grant = on_gemini_grant
        self.label = server.id if role == "main" else f"{server.id} ({role})"
        # The route of the running ssh; the forward probe logs in with its destination and options.
        self._route: SSHRoute | None = None
        self.status: dict[str, Any] = {"state": "starting", "restarts": 0, "last_error": None}
        self._revive = revive
        self._task: asyncio.Task[None] | None = None
        self._revive_task: asyncio.Task[None] | None = None
        self._monitor_task: asyncio.Task[None] | None = None
        self._git_task: asyncio.Task[None] | None = None
        self._auth_channel: asyncio.Task[None] | None = None
        self._site_args: list[str] = []
        self._master_proc: asyncio.subprocess.Process | None = None
        self._proc: asyncio.subprocess.Process | None = None
        self._stopped = False
        # Chat sends wait for a managed listener. Standalone forwards keep their existing schedule.
        self._initial_backoff, self._max_backoff = (0.25, 2.0) if isinstance(server, RemoteServer) else (MIN_BACKOFF, MAX_BACKOFF)
        self._backoff = self._initial_backoff
        self._last_revive = 0.0

    def start(self) -> None:
        self._task = asyncio.create_task(self._supervise(), name=f"ssh-tunnel:{self.label}")

    async def _supervise(self) -> None:
        while not self._stopped:
            try:
                route = await ssh_route(self.server.ssh_host)
                if self._on_route is not None:
                    await self._on_route(route)
                env = route.env
                if isinstance(self.server, SSHForward):
                    args = tunnel_args(
                        route.destination, self.server.local_port, self.server.remote_port,
                        bind_mode=self.server.bind_mode, channel_timeout=self.server.channel_timeout,
                        connect_timeout=30, verbose=True,
                    )
                    # Forwards registered by a bare Sky alias still get their inner hop isolated.
                    options = route.options or await isolated_proxy_args(route.destination)
                    if self.server.ca_bundle_path is not None:
                        env["SSL_CERT_FILE"] = self.server.ca_bundle_path
                        env["REQUESTS_CA_BUNDLE"] = self.server.ca_bundle_path
                else:
                    # ssh binds its -L port only after the full connect, and a taken port then ends it
                    # (ExitOnForwardFailure). Failing here costs no connection and keeps the tunnel down
                    # (see RemoteServerManager.tunnel_down_on), so no remote's token goes to whoever holds
                    # the port. Match ssh's SO_REUSEADDR here as in local_port_free.
                    with socket.socket() as probe:
                        probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                        try:
                            probe.bind(("127.0.0.1", self.server.local_port))
                        except OSError as exc:
                            raise OSError(f"local port {self.server.local_port}: {exc.strerror}") from exc
                    # The main and stream tunnels carry JSON and the surface tunnel mostly web pages,
                    # which ssh compresses well; the bulk tunnel carries file bodies, mostly already compressed.
                    args = tunnel_args(
                        route.destination, self.server.local_port, self.server.remote_port,
                        compress=self.role in ("main", "stream", "surface"), verbose=True,
                        reverse_forward=self.reverse_forward if self.role == "main" else None,
                    )
                    # Site forwards the cluster's chats need, e.g. a git server that only this
                    # Mac can reach, ride on this long-lived tunnel; never on the short deploy
                    # connections or the other tunnels: sshd binds a remote port for one connection,
                    # a second -R for it fails and ExitOnForwardFailure ends that ssh.
                    self._site_args = (shlex.split(os.environ.get("AGENTSDOCK_OCI_TUNNEL_SSH_ARGS", ""))
                                       if self.role == "main" and self.server.ssh_host.startswith("oci@") else [])
                    options = [*route.options, *self._site_args]
                self._route = route
                proc = await asyncio.create_subprocess_exec(
                    ssh_binary(), *options, *args,
                    stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.DEVNULL,
                    stderr=asyncio.subprocess.PIPE, env=env, start_new_session=True,
                )
            except (OSError, asyncio.TimeoutError) as exc:
                # With Sky's login expired, ssh_route fails as "Sky has no ssh entry for …" or in the aws@ relay.
                retry_at = time.monotonic() + self._backoff
                diagnosis = None
                with suppress(asyncio.TimeoutError):
                    diagnosis = await asyncio.wait_for(sky_login_reason(self.server.ssh_host), self._backoff)
                reason = f"could not start ssh: {diagnosis or exc}"
                # Logged only when the reason changes: a taken port or an ended OSMO workflow fails here on every retry.
                if reason != self.status["last_error"]:
                    logger.warning("ssh tunnel %s %s", self.label, reason)
                self._mark_reconnecting(reason)
                await asyncio.sleep(max(0, retry_at - time.monotonic()))
                self._backoff = min(self._max_backoff, self._backoff * 2)
                continue
            self._proc = proc
            tell_group_killer(f"+{proc.pid}")
            logger.info("ssh tunnel %s started (pid %d)", self.label, proc.pid)
            deadline = time.monotonic() + TUNNEL_START_TIMEOUT
            tail = ""

            async def read_stderr() -> None:
                nonlocal tail
                assert proc.stderr is not None
                binding = False
                async for raw in proc.stderr:
                    line = raw.decode("utf-8", "replace").strip()
                    # OpenSSH prints "listening" before bind(), even on EADDRINUSE. Only the
                    # matching new listener proves ownership, especially with optional -R forwards.
                    if line.startswith("debug1: Local forwarding listening on "):
                        binding = line == f"debug1: Local forwarding listening on 127.0.0.1 port {self.server.local_port}."
                    elif binding and line.startswith("debug1: channel ") and (
                        ": new port-listener" in line or ": new [port listener]" in line
                    ):
                        binding = False
                        self._mark_connected(proc)
                    elif binding and line.startswith(("bind [", "channel_setup_fwd_listener_tcpip: cannot listen")):
                        tail = line
                        kill_process_group(proc)
                        return
                    # Debug output can contain the proxy command. Never expose it in tunnel status.
                    if line.startswith(("debug1:", "debug2:", "debug3:", "Authenticated to ", "Transferred:", "Bytes per second:")):
                        continue
                    tail = (tail + line + "\n")[-4000:]
                    if needs_revive(line):
                        self._schedule_revive()

            reader = asyncio.create_task(read_stderr(), name=f"ssh-tunnel-stderr:{self.label}")
            try:
                # Poll the exit status, which is set as soon as ssh exits. stderr's EOF, which proc.wait()
                # also waits for, comes only when every holder of the pipe has exited, and a ProxyCommand
                # child can outlive ssh.
                while proc.returncode is None:
                    if self.status["state"] != "connected" and time.monotonic() >= deadline:
                        tail = f"ssh did not open local port {self.server.local_port} within {TUNNEL_START_TIMEOUT:g}s"
                        kill_process_group(proc)
                    # EOF normally wakes us immediately. A ProxyCommand may keep the pipe open after ssh exits.
                    if reader.done():
                        await asyncio.sleep(0.05)
                    else:
                        await asyncio.wait({reader}, timeout=1)
                if self.server.ssh_host.startswith("oci@"):
                    # Sky's websocket proxy holds no remote SSM session and may never exit on its own;
                    # kill the process group right away so stderr reaches EOF and the tunnel restarts quickly.
                    kill_process_group(proc)
                    await asyncio.wait({reader}, timeout=1)
                else:
                    # Let AWS SSM ProxyCommand children exit by themselves first: a killed SSM plugin leaves
                    # its session on the host for about 20 minutes, and the tunnel's remote port stays taken.
                    await asyncio.wait({reader}, timeout=5)
            finally:
                # Also on stop(), whose terminate() reaches ssh but not its ProxyCommand children.
                kill_process_group(proc)
                tell_group_killer(f"-{proc.pid}")
                reader.cancel()
                if self._auth_channel is not None:
                    self._auth_channel.cancel()
                    await asyncio.gather(self._auth_channel, return_exceptions=True)
                    self._auth_channel = None
            code = proc.returncode
            if self._monitor_task is not None:
                self._monitor_task.cancel()
                await asyncio.gather(self._monitor_task, return_exceptions=True)
                self._monitor_task = None
            self._proc = None
            if self._stopped:
                return
            connected = self.status["state"] == "connected"
            self._mark_reconnecting(last_line(tail) or f"ssh exited ({code})")
            # A dropped working connection gets a fresh attempt before any Sky CLI diagnostics.
            # Keep shared probes running, but never let a 90 s listing hold up the next retry.
            retry_at = time.monotonic() + self._backoff
            if not connected and "port 65535" in self.status["last_error"]:
                with suppress(asyncio.TimeoutError):
                    reason = await asyncio.wait_for(sky_login_reason(self.server.ssh_host), self._backoff)
                    if reason:
                        self.status = {**self.status, "last_error": reason}
                    else:
                        await asyncio.wait_for(refresh_sky_ssh_entry(self.server.ssh_host), max(0, retry_at - time.monotonic()))
            delay = max(0, retry_at - time.monotonic())
            logger.warning("ssh tunnel %s exited; restarting in %.2fs: %s", self.label, delay, self.status["last_error"])
            await asyncio.sleep(delay)
            self._backoff = min(self._max_backoff, self._backoff * 2)

    async def _serve_provider_auth(self, route: SSHRoute) -> None:
        directory = validate_remote_dir(self.server.install_dir)
        # Prefer the standalone stdlib relay deployed alongside Rust binaries; fall back to legacy Python venv installs.
        command = (
            f'cd {directory} && if [ -f hub_provider_auth.py ]; then '
            'exec python3 -I hub_provider_auth.py "$PWD"; '
            'else exec server/.venv/bin/python -I server/hub_provider_auth.py "$PWD"; fi'
        )
        config_dir = Path(os.environ.get("AGENTS_SERVER_CONFIG_DIR") or Path.home() / ".config/agents-server")
        delay = MIN_BACKOFF
        while True:
            proc = None
            # This private master lets the verified peer request a loopback-only
            # Gemini forward. SSH reports the allocated remote port on stdout.
            resources = contextlib.ExitStack()
            control = str(Path(resources.enter_context(tempfile.TemporaryDirectory(prefix="ad-auth-", dir="/tmp"))) / "ssh")
            gemini_access = None
            active_skill_sync: asyncio.Task[Any] | None = None

            async def issue(backend, previous, refresh):
                nonlocal gemini_access, active_skill_sync
                if backend != "gemini":
                    return await self._issue_provider_grant(backend, previous, refresh)
                if self._on_gemini_grant is not None:
                    # load-bearing: skill sync must never consume forward_requests's grant
                    # budget or head-of-line block other auth requests on this SSH relay.
                    on_grant = self._on_gemini_grant
                    if active_skill_sync is None or active_skill_sync.done():
                        async def _run_skill_sync():
                            with suppress(Exception):
                                await on_grant()

                        active_skill_sync = asyncio.create_task(_run_skill_sync())
                        with suppress(Exception):
                            await asyncio.wait_for(asyncio.shield(active_skill_sync), 2.5)
                if gemini_access is None:
                    with contextlib.ExitStack() as opening:
                        gateway = opening.enter_context(gemini_gateway.open_gateway(config_dir))
                        forward = await asyncio.create_subprocess_exec(
                            ssh_binary(), "-F", "/dev/null", "-S", control, "-O", "forward", "-R",
                            f"127.0.0.1:0:127.0.0.1:{gateway['port']}", route.destination,
                            stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE,
                            stderr=asyncio.subprocess.DEVNULL, env=route.env)
                        try:
                            output, _ = await asyncio.wait_for(forward.communicate(), 15)
                        finally:
                            if forward.returncode is None:
                                forward.kill()
                                await forward.wait()
                        if forward.returncode or not output.strip().isdigit() or not 1 <= int(output) <= 65535:
                            raise OSError("Gemini SSH forward unavailable")
                        gemini_access = {**gateway, "port": int(output)}
                        resources.enter_context(opening.pop_all())
                grant = dict(gemini_access)
                if os.environ.get("AGENTSDOCK_HUB_GEMINI_DIRECT_AUTH", "1").strip().lower() not in {"0", "false", "no", "off"}:
                    with suppress(gemini_gateway.GatewayError):
                        if direct_key := gemini_gateway.credential(config_dir):
                            grant["directKey"] = direct_key
                return grant

            try:
                proc = await asyncio.create_subprocess_exec(
                    ssh_binary(), "-T", "-S", control, "-o", "ControlMaster=yes", "-o", "ControlPersist=no",
                    "-o", "ClearAllForwardings=yes",
                    # This connection is silent between login requests and Gemini traffic. On 2026-11-26 one died
                    # without a close reaching the hub: the remote's relay had ended, ssh kept waiting, and every
                    # provider login on that remote failed until this ssh was ended by hand. With the tunnels'
                    # keepalive, ssh ends within 30 s and this loop starts the relay again.
                    "-o", "ServerAliveInterval=10", "-o", "ServerAliveCountMax=3",
                    *route.options, *SSH_BATCH_OPTIONS,
                    route.destination, "bash", "-c", shlex.quote(command),
                    env=route.env, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                    stderr=asyncio.subprocess.DEVNULL, start_new_session=True)
                tell_group_killer(f"+{proc.pid}")
                await hub_provider_auth.forward_requests(proc, self.server.provider_auth_key, issue)
            except (OSError, ValueError, asyncio.TimeoutError, hub_provider_auth.HubLoginError):
                pass
            finally:
                resources.close()
                if proc is not None:
                    kill_process_group(proc)
                    await proc.wait()
                    tell_group_killer(f"-{proc.pid}")
            await asyncio.sleep(delay)
            delay = next_backoff(delay)

    def _mark_connected(self, proc: asyncio.subprocess.Process) -> None:
        if self._proc is proc and proc.returncode is None:
            self.status = {**self.status, "state": "connected", "last_error": None}
            self._backoff = self._initial_backoff
            if self._issue_provider_grant and isinstance(self.server, RemoteServer) and self.role == "main" and self.server.provider_auth_key:
                assert self._route is not None
                self._auth_channel = asyncio.create_task(self._serve_provider_auth(self._route))
            if self._on_connected is not None:
                self._on_connected()
            if self._site_args and (self._git_task is None or self._git_task.done()):
                self._git_task = asyncio.create_task(self._point_git_at_forwards(self._route), name=f"ssh-tunnel-git:{self.server.id}")
            if isinstance(self.server, SSHForward) and self.server.remote_port == 22 and self._monitor_task is None:
                self._monitor_task = asyncio.create_task(self._monitor_forward(proc), name=f"ssh-forward-health:{self.server.id}")

    async def _monitor_forward(self, outer: asyncio.subprocess.Process) -> None:
        assert isinstance(self.server, SSHForward) and self._route is not None
        host, port = self._route.destination, str(self.server.local_port)
        control_args = [
            "-o", "BatchMode=yes", "-o", "ProxyCommand=none", "-o", "HostName=127.0.0.1",
            "-o", "ConnectTimeout=30", "-o", "ConnectionAttempts=1", "-o", "LogLevel=ERROR",
            "-p", port,
            # After ProxyCommand=none, which therefore still wins; carries osmo@'s host-key options.
            *self._route.options,
        ]
        healthy_once = False
        failures = 0
        probe: asyncio.subprocess.Process | None = None
        try:
            while not self._stopped and self._proc is outer and outer.returncode is None:
                await asyncio.sleep(SSH_FORWARD_PROBE_INTERVAL)
                probe = await asyncio.create_subprocess_exec(
                    ssh_binary(), "-S", "none", *NO_MULTIPLEX, *control_args,
                    host, "exit", "0", stdin=asyncio.subprocess.DEVNULL,
                    stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL,
                )
                try:
                    code = await asyncio.wait_for(probe.wait(), SSH_FORWARD_PROBE_TIMEOUT)
                except asyncio.TimeoutError:
                    probe.kill()
                    await probe.wait()
                    code = 124
                probe = None
                if code == 0:
                    healthy_once = True
                    failures = 0
                    if self._master_proc is None or self._master_proc.returncode is not None:
                        check = await asyncio.create_subprocess_exec(
                            ssh_binary(), *control_args, "-O", "check", host,
                            stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.DEVNULL,
                            stderr=asyncio.subprocess.DEVNULL,
                        )
                        if await check.wait() != 0:
                            self._master_proc = await asyncio.create_subprocess_exec(
                                ssh_binary(), *control_args, "-N", "-o", "ControlMaster=auto",
                                "-o", "ControlPersist=no", "-o", "ServerAliveInterval=15",
                                "-o", "ServerAliveCountMax=3", host,
                                stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.DEVNULL,
                                stderr=asyncio.subprocess.DEVNULL,
                            )
                elif healthy_once:
                    failures += 1
                    if failures >= SSH_FORWARD_PROBE_FAILURES:
                        logger.info("SSH forward %s probe failed %d times; reconnecting", self.server.id, failures)
                        outer.terminate()
                        return
        finally:
            if probe is not None and probe.returncode is None:
                probe.kill()
                await probe.wait()
            master, self._master_proc = self._master_proc, None
            if master is not None and master.returncode is None:
                master.terminate()
                try:
                    await asyncio.wait_for(master.wait(), timeout=5)
                except asyncio.TimeoutError:
                    master.kill()
                    await master.wait()

    async def _point_git_at_forwards(self, route: SSHRoute) -> None:
        """Send git on the host through each `-R port:host:hostport` this tunnel carries.

        A forge whose ssh port only this Mac reaches is then reachable from the host's
        chats with repository URLs unchanged. The rewrite goes into the global git config
        of the server's HOME on every connect, so a new cluster, a new home or a reset
        gitconfig needs no setup.
        """
        assert isinstance(self.server, RemoteServer)
        commands = []
        for flag, spec in zip(self._site_args, self._site_args[1:]):
            forward = re.fullmatch(r"(\d+):([A-Za-z0-9.-]+):(\d+)", spec) if flag == "-R" else None
            if forward:
                port, host, host_port = forward.groups()
                key = shlex.quote(f"url.ssh://git@127.0.0.1:{port}/.insteadOf")
                value = shlex.quote(f"ssh://git@{host}:{host_port}/")
                commands.append(f"{{ git config --global --get-all {key} | grep -qxF {value} || git config --global --add {key} {value}; }}")
        if not commands:
            return
        # The install's env file sets the HOME whose git config the server's chats read.
        script = f"set -a; . {validate_remote_dir(self.server.install_dir)}/env; set +a; " + " && ".join(commands)
        proc = await asyncio.create_subprocess_exec(
            ssh_binary(), *route.options, *SSH_BATCH_OPTIONS, route.destination, script,
            stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.PIPE, env=route.env,
            start_new_session=True,
        )
        try:
            async with ssh_process_group(proc):
                _, error = await asyncio.wait_for(proc.communicate(), 120)
        except asyncio.TimeoutError:
            error = b"timed out"
        # None after the timeout: ssh was killed when the block was left and may not be reaped yet. Waiting
        # for it would also wait for its pipes, which a child outside its group can keep open.
        if proc.returncode != 0:
            logger.warning("git forward rewrite failed for %s: %s", self.server.id, last_line(error.decode("utf-8", "replace")))

    def _mark_reconnecting(self, reason: str) -> None:
        self.status = {"state": "reconnecting", "restarts": self.status["restarts"] + 1, "last_error": reason}

    def _schedule_revive(self) -> None:
        if self._revive is None:
            return
        now = time.monotonic()
        if now - self._last_revive < REVIVE_INTERVAL or (self._revive_task and not self._revive_task.done()):
            return
        self._last_revive = now
        self._revive_task = asyncio.create_task(self._run_revive(), name=f"ssh-tunnel-revive:{self.server.id}")

    async def _run_revive(self) -> None:
        try:
            assert self._revive is not None
            assert isinstance(self.server, RemoteServer)
            await self._revive(self.server)
            logger.info("remote server start requested for %s", self.server.id)
        except Exception as exc:  # noqa: BLE001 - reported, never fatal for the tunnel
            logger.warning("remote server revival failed for %s: %s", self.server.id, exc)

    async def stop(self) -> None:
        self._stopped = True
        proc = self._proc
        if proc is not None and proc.returncode is None:
            with suppress(ProcessLookupError):
                proc.terminate()
        tasks = [task for task in (self._task, self._revive_task, self._monitor_task, self._git_task) if task is not None]
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        if proc is not None and proc.returncode is None:
            try:
                await asyncio.wait_for(proc.wait(), timeout=5)
            except asyncio.TimeoutError:
                proc.kill()
                await proc.wait()
        self.status = {**self.status, "state": "stopped"}


# --- deployment -------------------------------------------------------------


@dataclass
class DeployJob:
    job_id: str
    phase: str = "connect"
    done: bool = False
    error: str | None = None
    log: list[dict[str, str]] = field(default_factory=list)
    server: RemoteServer | None = None
    task: asyncio.Task[None] | None = None
    proc: asyncio.subprocess.Process | None = None
    # Update & redeploy all: the hub is restarting, so the client waits for a new server instance.
    restarting: bool = False
    # Clients read new log entries by count, so a log that reaches its cap stops showing progress;
    # update-all collects every remote's lines and gets a larger one.
    log_limit: int = 500
    # What the CLI step could not do on a server that is up, as sentences for the user. It does not fail a
    # deploy: clients show it beside "deployed", and update-all adds it to its error.
    cli_failures: list[str] = field(default_factory=list)
    # Update & redeploy all: what failed on each server that has finished, a sentence each (an empty list:
    # nothing), by remote id and "hub". Its error is these sentences with the servers' names; a client marks
    # its rows from them.
    results: dict[str, list[str]] = field(default_factory=dict)
    # Concurrency scope: "update-all" and "hub-restart" are exclusive; "deploy" jobs for distinct hosts can run in parallel.
    kind: str = "deploy"
    target_server_id: str | None = None
    target_ssh_host: str = ""
    target_homes: set[str] = field(default_factory=set)
    target_installs: set[str] = field(default_factory=set)

    def progress(self, phase: str, message: str, server: str = "", label: str = "") -> None:
        self.phase = phase
        # `label`: a client that shows the line on the server's own row cuts it off the message, whatever the
        # server is called on that client by now.
        self.log.append({"phase": phase, "message": f"{label}: {message}" if server else message, "at": now_iso(),
                         **({"server": server, "label": label} if server else {})})
        del self.log[:-self.log_limit]

    def view(self, tunnel: dict[str, Any] | None) -> dict[str, Any]:
        return {
            "job_id": self.job_id,
            "phase": self.phase,
            "done": self.done,
            "error": self.error,
            "log": list(self.log),
            "server": public_view(self.server, tunnel) if self.server else None,
            "restarting": self.restarting,
            "cli_failures": list(self.cli_failures),
            "results": dict(self.results),
        }


@dataclass(kw_only=True)
class ChildDeployJob(DeployJob):
    """One server's part of a parent job (update-all): its progress also lands in the parent's log, labelled."""

    parent: DeployJob
    label: str
    # The remote's id, or "hub": update-all's servers progress at once, and a client shows each one's lines on its row.
    server_id: str

    def progress(self, phase: str, message: str) -> None:
        super().progress(phase, message)
        self.parent.progress(phase, message, self.server_id, self.label)


# When this process began, as early as this module can tell: agent_server imports it among its first statements.
PROCESS_STARTED_AT = time.time()
# A restart of the hub that was asked for waits this long before launchd is asked. The client's next poll
# (every 1.5 s, plus the link's latency) then reads the restart line, or the finished job, before the hub
# stops; and until the delay ends the restart can be called off, so a cancelled update does not restart the hub.
HUB_RESTART_DELAY_SECONDS = 5.0
# Update & redeploy all restarts the hub before the remotes are redeployed, and the process launchd starts then
# continues the job from its record (RemoteServerManager.start). That process goes on only when it began within
# this limit of the request, so that a hub started later (a kickstart that failed, the next login) leaves the
# remotes alone. The limit is the longest a restart that works can take to begin a new process:
#     5 s  HUB_RESTART_DELAY_SECONDS
#   165 s  the stopping process's own bound: uvicorn's wait for open connections (20 s, at most 60 s by
#          configuration), 20 shutdown phases of 5 s each, 5 s (agent_server's shutdown budget; launchd's
#          default ends it after 20 s already)
#    20 s  launchd starting the new process, and that process reaching this module's import
# What the new process needs after that to load its chats does not count against this limit: start() compares
# the request with PROCESS_STARTED_AT. The process that asked waits the same limit before it fails the job:
# its own stop cancels the job well inside it, so one that still waits was not stopped by launchd.
UPDATE_ALL_RESTART_SECONDS = 190.0
# A second limit, from the request to the moment that process is ready to go on (start() runs): a process that
# began in time but whose start hangs must not redeploy long afterwards, when with `force` it would stop chats
# that began on the remotes after the user's confirmation. 300 s: the limit above and 110 s to load. The one
# start of a hub with many chats that was measured (2026-11-29, right after a reboot) took 40 s from the
# process's start to this point. The apps wait as long for an answer of the hub (their window for polls
# without one), so a job that goes on is one its app still follows.
UPDATE_ALL_READY_SECONDS = 300.0


class HubRestartUnknown(RuntimeError):
    """`hub_restart` could not find out whether launchd runs this hub, so it asked for no restart.

    Not the same as its error result, which says that the hub cannot restart itself."""


# The answer to a deploy, an update or a restart asked for while hub_restart_pending().
HUB_RESTART_PENDING = "The hub is about to restart; try again when it is back."


class UpdateAllRequest(BaseModel):
    force: bool = False
    # The hub restarts first and the remotes are redeployed after it, by the new process. An app that does not
    # send it (Android up to 105) gets the hub's restart last: it reads a hub that stops answering after a
    # "restart" line as the end of the update. Remove the earlier order once those apps are gone.
    hub_first: bool = False


class RedeployRequest(BaseModel):
    # The user confirmed that the server's running chats stop. Without it the deploy waits for them.
    force: bool = False


def deploy_waits(health: dict[str, Any]) -> bool:
    """Whether a deploy nobody confirmed would wait for work on the server with this health.

    remote_deploy_drain.busy is the wait's own test, so the question a client asks before a deploy and the
    wait cover the same work: running chats, and background agents, shells and queued messages without one."""
    try:
        return bool(remote_deploy_drain.busy(health))
    except RuntimeError:
        # Counts the drain cannot verify: a deploy nobody confirmed fails on them, a confirmed one does not read them.
        return True
    except (KeyError, TypeError):
        # A server from before these counts were part of its health: only its running chats are known.
        return bool(health.get("active"))


def parse_probe(lines: list[str]) -> dict[str, Any]:
    for line in lines:
        if line.startswith(PROBE_PREFIX):
            data = json.loads(line[len(PROBE_PREFIX):])
            if not isinstance(data.get("home"), str) or not isinstance(data.get("free_port"), int):
                raise RuntimeError("The host probe returned an unexpected result.")
            return data
    raise RuntimeError("The host probe did not report its environment.")


def parse_setup_result(lines: list[str]) -> dict[str, Any]:
    for line in lines:
        if line.startswith(RESULT_PREFIX):
            data = json.loads(line[len(RESULT_PREFIX):])
            if not isinstance(data.get("access_token"), str) or not isinstance(data.get("remote_port"), int) or not isinstance(data.get("install_dir"), str):
                raise RuntimeError("The remote bootstrap returned an unexpected result.")
            return data
    raise RuntimeError("The remote bootstrap did not report its result.")


def _hub_claude_account_profile() -> bytes:
    """Read non-secret Claude account routing/entitlement metadata from the hub's ~/.claude.json.

    Never reads email, names, tokens, or credentials: only the org/account/tier IDs
    Claude Code uses to evaluate model picker entitlements on hub-authenticated remotes.
    """
    allowed = (
        "accountUuid", "organizationUuid", "organizationType", "billingType",
        "seatTier", "organizationRateLimitTier", "userRateLimitTier", "hasExtraUsageEnabled",
    )
    path = Path.home() / ".claude.json"
    with suppress(OSError, ValueError):
        if path.is_file() and path.stat().st_size <= 2 * 1024 * 1024:
            data = json.loads(path.read_text(encoding="utf-8"))
            oa = data.get("oauthAccount") if isinstance(data, dict) else None
            if isinstance(oa, dict):
                profile = {k: oa[k] for k in allowed if k in oa and oa[k] is not None}
                if profile.get("accountUuid"):
                    return json.dumps(profile, separators=(",", ":")).encode("utf-8")
    return b""


def setup_log_message(line: str) -> str | None:
    return line[len(SETUP_LOG_PREFIX):] if line.startswith(SETUP_LOG_PREFIX) else None


TOP_LEVEL_EXCLUDES = {".venv", ".git", "tests", ".pytest_cache"}


def build_source_tarball(source_dir: Path) -> bytes:
    """gzip tarball of the server source, same exclusions as the Electron upload."""

    def keep(info: tarfile.TarInfo) -> tarfile.TarInfo | None:
        parts = Path(info.name).parts
        if not parts or parts[0] in TOP_LEVEL_EXCLUDES or "__pycache__" in parts or info.name.endswith((".pyc", ".DS_Store")):
            return None
        info.uid = info.gid = 0
        info.uname = info.gname = ""
        return info

    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as tar:
        for child in sorted(source_dir.iterdir()):
            tar.add(child, arcname=child.name, filter=keep)
    return buffer.getvalue()


# --- proxy helpers ----------------------------------------------------------

HOP_BY_HOP_HEADERS = {"connection", "keep-alive", "proxy-authenticate", "proxy-authorization", "te", "trailer", "transfer-encoding", "upgrade"}
# The remote rejects requests that look like they came through an identity-hiding proxy.
PROXY_IDENTITY_HEADERS = {"forwarded", "via", "x-forwarded-for", "x-forwarded-host", "x-forwarded-proto", "x-real-ip"}
TOKEN_HEADERS = ("x-agentsdock-token", "x-zenithdock-token")
WS_HANDSHAKE_HEADERS = {"sec-websocket-key", "sec-websocket-version", "sec-websocket-protocol", "sec-websocket-extensions"}
# A chat upload shares the remote's tunnel with every other request and the event
# stream. Measured 2026-10-02 through a Sky websocket proxy: the tunnel moves ~27 KiB/s,
# and ssh queues up to its 2 MiB channel window ahead of the next request, so one upload
# held every other request past the desktop's 30 s deadline. Bulk transfers therefore get
# a tunnel of their own; they stay slow, the rest of the chat no longer waits on them.
# A GET whose response is a file body (attachment, diff, workspace file, export) fills the
# connection the same way on the way back, so it takes the bulk tunnel too; one extra ssh
# connection per remote serves both directions. JSON routes beside them stay on the main tunnel.
UPLOAD_PATH_RE = re.compile(r"api/sessions/[^/]+/files")
DOWNLOAD_PATH_RE = re.compile(
    r"api/sessions/[^/]+/(files/[^/]+|links/file|diffs/[^/]+|workspace/(absolute-)?(preview|download)|export)"
    r"|api/files/[^/]+"
)
# The live event streams (a chat's timeline, the sidebar summaries, emergency alerts) take the
# stream tunnel. Terminals stay on the main one.
STREAM_PATH_RE = re.compile(r"api/sessions/[^/]+/events|api/session-summaries/events|api/emergency-alerts/events")
# Browser-surface port tunnels (dashboards, web apps) take the surface tunnel; see _ensure_tunnel.
PORT_TUNNEL_PATH_RE = re.compile(r"api/sessions/[^/]+/ports/\d+/tunnel/ws")
# The first frame of a port tunnel a hub opened with flow_control=1, from a remote that then expects the hub's
# acknowledgements (agent_server.PORT_TUNNEL_WINDOW_BYTES).
PORT_TUNNEL_FLOW_CONTROL = '{"type": "flow_control"}'


def upstream_headers(raw_headers: list[tuple[bytes, bytes]], token: str, *, drop: set[str] = frozenset()) -> list[tuple[str, str]]:
    """Client headers with the hub credential swapped for the remote token in place.

    The remote's privileged routes check header *shape* (exactly one token header of
    one family, no cookies, no proxy-identity headers), so the credential family the
    client used is kept instead of injecting a canonical header.
    """

    forwarded: list[tuple[str, str]] = []
    families: list[str] = []
    for raw_name, raw_value in raw_headers:
        name = raw_name.decode("latin-1")
        lower = name.lower()
        if lower == "host" or lower == "cookie" or lower in HOP_BY_HOP_HEADERS or lower in PROXY_IDENTITY_HEADERS or lower.startswith("tailscale-user-") or lower in drop:
            continue
        if lower == "authorization" or lower in TOKEN_HEADERS:
            if lower not in families:
                families.append(lower)
            continue
        forwarded.append((name, raw_value.decode("latin-1")))
    for family in families:
        forwarded.append(("Authorization", f"Bearer {token}") if family == "authorization" else (family, token))
    return forwarded


def swap_token_query(query: str, token: str) -> str:
    pairs = parse_qsl(query, keep_blank_values=True)
    if not any(key == "token" for key, _ in pairs):
        return query
    return urlencode([(key, token if key == "token" else value) for key, value in pairs])


def raw_proxy_path(scope: Mapping[str, Any], remote_id: str, path: str) -> str:
    """Return the percent-encoded path tail after `{PROXY_PREFIX}/{remote_id}/`."""
    raw = scope.get("raw_path")
    if isinstance(raw, (bytes, bytearray)):
        raw_text = bytes(raw).decode("latin-1")
    elif isinstance(raw, str):
        raw_text = raw
    else:
        raw_text = ""
    prefix = f"{PROXY_PREFIX}/{remote_id}/"
    if raw_text.startswith(prefix):
        tail = raw_text[len(prefix):].lstrip("/")
        # Guard against unencoded query/fragment delimiters in synthetic scopes.
        return quote(tail, safe="%/:@!$&'()*+,;=-._~")
    return quote(path, safe="/:@!$&'()*+,;=-._~").lstrip("/")


def raw_query_string(scope: Mapping[str, Any], fallback: str) -> str:
    """Return the raw ASGI query string without Starlette's decoded-path resplitting."""
    raw = scope.get("query_string")
    if isinstance(raw, (bytes, bytearray)):
        return bytes(raw).decode("latin-1")
    if isinstance(raw, str):
        return raw
    return fallback


def has_upstream_credential(headers: list[tuple[str, str]], query: str) -> bool:
    return (
        any(name.lower() == "authorization" or name.lower() in TOKEN_HEADERS for name, _ in headers)
        or any(key == "token" for key, _ in parse_qsl(query, keep_blank_values=True))
    )


def downstream_headers(headers: httpx.Headers) -> list[tuple[str, str]]:
    return [(name, value) for name, value in headers.multi_items() if name.lower() not in HOP_BY_HOP_HEADERS]


def token_subprotocol(token: str) -> str:
    return TOKEN_SUBPROTOCOL_PREFIX + base64.urlsafe_b64encode(token.encode("utf-8")).decode("ascii").rstrip("=")


def upstream_ws_protocols(offered: list[str], token: str) -> tuple[list[str], str | None]:
    """Subprotocols to offer upstream, plus the client's token protocol to echo on accept."""

    protocols: list[str] = []
    echo: str | None = None
    for protocol in offered:
        if protocol.startswith(TOKEN_SUBPROTOCOL_PREFIX):
            if echo is None:
                echo = protocol
                protocols.append(token_subprotocol(token))
            continue
        protocols.append(protocol)
    return protocols, echo


def offered_protocols(ws: WebSocket) -> list[str]:
    values: list[str] = []
    for header in ws.headers.getlist("sec-websocket-protocol"):
        values.extend(part.strip() for part in header.split(",") if part.strip())
    return values


def valid_close_code(code: int | None) -> int:
    if code is None or code in (1005, 1006, 1015) or not 1000 <= code <= 4999:
        return 1000
    return code


# --- manager ------------------------------------------------------------------


class RemoteServerManager:
    def __init__(
        self,
        state_dir: Path,
        *,
        source_dir: Path,
        manage_tunnels: bool = True,
        revive: Callable[[RemoteServer], Awaitable[None]] = start_remote_server,
        ssh_aliases: bool = False,
        provider_auth_source=None,
        hub_update_cli: Callable[[str], Awaitable[tuple[str, bool]]] | None = None,
        local_server_identity: Callable[[], str] | None = None,
        local_server_port: Callable[[], int] | None = None,
        local_agent_token: Callable[[], str] | None = None,
        local_server_name: Callable[[], str] | None = None,
        export_provider_auth: Callable[[], Awaitable[dict[str, Any]]] | None = None,
        on_delegated_group_event: Callable[[dict[str, Any]], Awaitable[None] | None] | None = None,
    ) -> None:
        self.provider_auth_source = provider_auth_source
        # Only the hub passes it (the SSH forward service is a manager too): start() then reads the record of
        # an Update & redeploy all and may continue it, updating the hub's CLIs through this.
        self.hub_update_cli = hub_update_cli
        self._local_server_identity = local_server_identity
        self._local_server_port = local_server_port
        self._local_agent_token = local_agent_token
        self._local_server_name = local_server_name
        self._export_provider_auth = export_provider_auth
        self._on_delegated_group_event = on_delegated_group_event
        self.update_all_path = state_dir / "update-all.json"
        self.delegated_hub_path = state_dir / "delegated-hub.json"
        self.delegated_hub: DelegatedHubConfig | None = None
        self._delegated_remotes: list[dict[str, Any]] = []
        self._delegated_hub_identity: str | None = None
        self._delegated_hub_provider_auth_mode: str | None = None
        self._delegated_group_chats_revision: int = 0
        self._delegated_running_job_id: str | None = None
        self._delegated_hub_reachable: bool = False
        self._delegated_synced_once: bool = False
        self._delegated_sync_task: asyncio.Task[None] | None = None
        self._delegated_events_task: asyncio.Task[None] | None = None
        self._stopping = False
        # A restart of the hub outside a hub-first update: the task that waits out HUB_RESTART_DELAY_SECONDS.
        self._hub_restart: asyncio.Task[str | None] | None = None
        # True while a hub/restart request is awaiting launchd ownership proof before scheduling _hub_restart.
        self._hub_restart_probing = False
        # time.monotonic() when launchd was last asked for a restart (see hub_restart_pending).
        self._hub_restart_asked: float | None = None
        self.path = state_dir / "remote-servers.json"
        self.forward_path = state_dir / "ssh-forwards.json"
        self.source_dir = source_dir
        self.manage_tunnels = manage_tunnels
        self._revive = revive
        # The ssh hosts deploys are bootstrapping: each stops and restarts that server itself. The host alone, since an
        # entry update() moved still names the default directory until the deploy finishes. A list: update-all
        # deploys remotes of different groups at once, and two installs on one host can be in different groups
        # (a target's own directory in a cluster home, and any other directory).
        self._bootstrapping: list[str] = []
        # Keep an ssh alias per oci@, aws@ or osmo@ remote in SSH_ALIAS_DIR (see _keep_ssh_alias).
        self.ssh_aliases = ssh_aliases
        self._alias_masters: dict[str, tuple[str, asyncio.Task[None]]] = {}
        self.servers: dict[str, RemoteServer] = {}
        self.tunnels: dict[str, Tunnel] = {}
        self.bulk_tunnels: dict[str, Tunnel] = {}
        self.stream_tunnels: dict[str, Tunnel] = {}
        self.surface_tunnels: dict[str, Tunnel] = {}
        self.forwards: dict[str, SSHForward] = {}
        self.forward_tunnels: dict[str, Tunnel] = {}
        self.jobs: dict[str, DeployJob] = {}
        self._background_tasks: set[asyncio.Task[Any]] = set()
        self._antigravity_skills_digests: dict[str, str] = {}
        self._antigravity_skills_unsupported: set[str] = set()
        self._antigravity_skills_locks: dict[str, asyncio.Lock] = {}
        # Shared-$HOME lock for steps that mutate $HOME/.local or $HOME/.gemini/skills during concurrent deploys.
        self._home_cli_locks: dict[str, asyncio.Lock] = {}
        # Per-(shared-home, canonical install_dir) lock serializing upload + bootstrap when distinct
        # SSH aliases resolve to the same shared installation directory.
        self._install_dir_locks: dict[str, asyncio.Lock] = {}
        # remote_id -> (rejected_token, monotonic deadline); invalidated immediately if the token changes.
        self._auth_mismatch: dict[str, tuple[str, float]] = {}
        http_options: dict[str, Any] = {
            "timeout": httpx.Timeout(connect=5.0, read=None, write=None, pool=5.0),
            "trust_env": False,
            "event_hooks": {"request": [self._refuse_down_tunnel]},
        }
        # Proxied writes and the hub's own requests. None of them is sent again when it meets a
        # connection the remote has closed ("Server disconnected without sending a response"), so
        # the connection is kept 2 s: under half of uvicorn's default 5 s, which a remote deployed
        # before SERVER_KEEPALIVE_SECONDS still runs. READ_KEEPALIVE_SECONDS explains the half.
        self.http = httpx.AsyncClient(limits=httpx.Limits(keepalive_expiry=2.0), **http_options)
        # Proxied GET and HEAD. Only these are sent again (remote_servers_proxy_http): a read
        # changes nothing on the remote, a write may already have been acted on.
        self.read_http = httpx.AsyncClient(limits=httpx.Limits(keepalive_expiry=READ_KEEPALIVE_SECONDS), **http_options)
        # Forward exactly the client's headers: httpx's defaults would change the
        # Accept-Encoding the remote sees and add a User-Agent the client never sent.
        for http in (self.http, self.read_http):
            for name in ("accept", "accept-encoding", "connection", "user-agent"):
                http.headers.pop(name, None)

    async def start(self) -> None:
        for forward in load_forward_registry(self.forward_path):
            self.forwards[forward.id] = forward
        # Load every server before moving any: a replacement port must avoid the
        # ports of servers later in the registry too.
        self.servers = {server.id: server for server in load_registry(self.path)}
        try:
            loaded_delegated = load_delegated_hub(self.delegated_hub_path)
        except Exception as exc:  # noqa: BLE001 - unreadable config must not block server boot
            logger.warning("ignoring delegated hub config %s: %r", self.delegated_hub_path, exc)
            loaded_delegated = None
        if loaded_delegated is not None and loaded_delegated.remote_id in self.servers:
            self.delegated_hub = loaded_delegated
        elif loaded_delegated is not None:
            logger.warning("ignoring delegated hub config pointing to unknown remote %s", loaded_delegated.remote_id)
        else:
            env_delegated = os.environ.get("AGENTSDOCK_DELEGATED_HUB", "").strip()
            if env_delegated:
                matched = self.servers.get(env_delegated) or next(
                    (item for item in self.servers.values() if item.name == env_delegated and item.transport == "ssh"),
                    None,
                )
                if matched is not None and matched.transport == "ssh":
                    self.delegated_hub = DelegatedHubConfig(
                        remote_id=matched.id,
                        reverse_port=DEFAULT_DELEGATED_REVERSE_PORT,
                        proxy_remotes=True,
                    )
        changed = False
        for server in self.servers.values():
            if server.transport == "loopback":
                # Loopback spokes bind on the peer's reverse forward port; never reassign it.
                continue
            if self.manage_tunnels and not local_port_free(server.local_port):
                # Another process took the port while we were down; keep the
                # registry truthful before the tunnel binds.
                server.local_port = find_free_local_port(self._reserved_ports())
                changed = True
        if changed:
            save_registry(self.path, list(self.servers.values()))
        if self.manage_tunnels:
            for server in self.servers.values():
                self._ensure_tunnel(server)
                if server.transport == "loopback":
                    self.schedule_antigravity_skills_sync(server, force_probe=True)
            for forward in self.forwards.values():
                self._ensure_forward(forward)
        if self.delegated_hub is not None:
            self._start_delegated_hub_tasks()
        if self.hub_update_cli is not None:
            # An Update & redeploy all restarted the hub before it redeployed the remotes (see _update_all), and
            # this is the only place where its job goes on. A hub start must not redeploy remotes nobody asked
            # for: the job goes on only from state "restart" and within the limit, and _update_all first puts
            # the record in a state from which it never goes on again. Any other unfinished record ends here
            # as failed. A finished one stays readable for a client that comes back after the restart.
            try:
                record = json.loads(self.update_all_path.read_text("utf-8"))["jobs"][0]
                state, force, requested_at = record["state"], record["force"], record["restart_requested_at"]
                # Read strictly: a record edited by hand must end as unreadable, not as a forced redeploy
                # ("force": "false" is a true value) or with a time that is not one.
                if not (state in ("restart", "remotes", "done") and type(force) is bool and type(requested_at) in (int, float)
                        and isinstance(record["job_id"], str) and isinstance(record["phase"], str)
                        and (record["error"] is None or isinstance(record["error"], str))
                        and isinstance(record["log"], list) and isinstance(record["results"], dict)):
                    raise ValueError("unexpected fields")
                targets: list[dict[str, str]] | None = None
                if "targets" in record:
                    raw_targets = record["targets"]
                    if not (isinstance(raw_targets, list) and all(
                        isinstance(item, dict)
                        and set(item.keys()) == {"id", "ssh_host", "install_dir"}
                        and all(type(item[key]) is str for key in ("id", "ssh_host", "install_dir"))
                        for item in raw_targets
                    )):
                        raise ValueError("unexpected fields")
                    targets = raw_targets
                job = DeployJob(job_id=record["job_id"], phase=record["phase"], done=True, error=record["error"],
                                log=record["log"], results=record["results"], log_limit=5000, kind="update-all")
            except FileNotFoundError:
                pass
            except Exception as exc:  # noqa: BLE001 - an unreadable record must not keep the hub from starting
                logger.warning("ignoring the update-all record %s: %r", self.update_all_path, exc)
            else:
                self.jobs[job.job_id] = job
                # Two limits (see UPDATE_ALL_RESTART_SECONDS): from the request to this process's start, so that
                # what it needed to load since then does not count against it, and a wider one to this line. A
                # process that began before the request is not the one launchd started for it.
                age, ready = PROCESS_STARTED_AT - requested_at, time.time() - requested_at
                began_in_time = 0 <= age <= UPDATE_ALL_RESTART_SECONDS
                if state == "restart" and began_in_time and ready <= UPDATE_ALL_READY_SECONDS:
                    job.done = False
                    # Never apply unpinned force=True to arbitrary remotes (e.g. legacy or stripped record).
                    if force and targets is None:
                        logger.warning(
                            "update-all %s resumed with force=True but no confirmed targets; downgrading to force=False",
                            job.job_id,
                        )
                    resumed_force = force and targets is not None
                    job.task = asyncio.create_task(
                        self._update_all(job, self.hub_update_cli, None, resumed_force, True, requested_at, targets=targets),
                        name=f"remote-update-all:{job.job_id}",
                    )
                elif state != "done":
                    late = (f"it was ready {ready:.0f} s after the restart was asked for; the limit is {UPDATE_ALL_READY_SECONDS:g} s" if began_in_time else
                            f"its new process started {age:.0f} s after the restart was asked for; the limit is {UPDATE_ALL_RESTART_SECONDS:g} s")
                    job.error = (f"The hub came back too late ({late}), so the remote servers were not redeployed. Start the update again."
                                 if state == "restart" else
                                 "The hub stopped while it was redeploying the remote servers. Start the update again to finish it.")
                    job.progress(job.phase, job.error)
                    logger.warning("update-all %s was not continued: %s", job.job_id, job.error)
                    with suppress(OSError):  # the next start then reads the same record and ends it the same way
                        self._save_update_all(job, "done", force, requested_at, targets)

    async def stop(self) -> None:
        # Read by an update-all this cancels: its record stays as it is for the next process (see _update_all).
        self._stopping = True
        masters = [task for _, task in self._alias_masters.values()]
        self._alias_masters.clear()
        for master in masters:
            master.cancel()
        await asyncio.gather(*masters, return_exceptions=True)
        await self._stop_delegated_hub_tasks()
        if self._hub_restart is not None:
            self._hub_restart.cancel()
        for job in list(self.jobs.values()):
            if job.task is not None and not job.task.done():
                job.task.cancel()
        await asyncio.gather(*(tunnel.stop() for tunnel in [*self.tunnels.values(), *self.bulk_tunnels.values(), *self.stream_tunnels.values(),
                                                              *self.surface_tunnels.values(), *self.forward_tunnels.values()]),
                             return_exceptions=True)
        self.tunnels.clear()
        self.bulk_tunnels.clear()
        self.stream_tunnels.clear()
        self.surface_tunnels.clear()
        self.forward_tunnels.clear()
        await self.http.aclose()
        await self.read_http.aclose()

    def _reserved_ports(self) -> set[int]:
        return ({server.local_port for server in self.servers.values()}
                | {tunnel.server.local_port for tunnel in [*self.bulk_tunnels.values(), *self.stream_tunnels.values(),
                                                           *self.surface_tunnels.values()]}
                | {forward.local_port for forward in self.forwards.values()})

    def _desired_reverse_forward(self, server: RemoteServer) -> tuple[int, int] | None:
        if (
            self.delegated_hub is None
            or self.delegated_hub.remote_id != server.id
            or self.delegated_hub.reverse_port is None
            or self._local_server_port is None
        ):
            return None
        local_port = self._local_server_port()
        if not isinstance(local_port, int) or not (1 <= local_port <= 65535):
            return None
        return (self.delegated_hub.reverse_port, local_port)

    def _ensure_tunnel(self, server: RemoteServer) -> None:
        if server.transport == "loopback":
            for stale in (self.tunnels.pop(server.id, None), self.bulk_tunnels.pop(server.id, None),
                          self.stream_tunnels.pop(server.id, None), self.surface_tunnels.pop(server.id, None)):
                if stale is not None:
                    task = asyncio.create_task(stale.stop())
                    self._background_tasks.add(task)
                    task.add_done_callback(self._background_tasks.discard)
            return
        if not self.manage_tunnels:
            return
        desired_reverse = self._desired_reverse_forward(server)
        current = self.tunnels.get(server.id)
        if current is not None and current.server == server and current.reverse_forward == desired_reverse:
            return
        for stale in (current, self.bulk_tunnels.pop(server.id, None), self.stream_tunnels.pop(server.id, None),
                      self.surface_tunnels.pop(server.id, None)):
            if stale is not None:
                task = asyncio.create_task(stale.stop())
                self._background_tasks.add(task)
                task.add_done_callback(self._background_tasks.discard)
        on_route = (lambda route, remote_id=server.id: self._keep_ssh_alias(remote_id, route)) if self.ssh_aliases else None
        on_connected = lambda remote_id=server.id: self._on_main_tunnel_connected(remote_id)
        on_gemini_grant = lambda remote_id=server.id: self._sync_antigravity_skills_for_id(remote_id, timeout=15.0)
        tunnel = Tunnel(
            server, self._revive_unless_bootstrapping,
            on_route=on_route, on_connected=on_connected, on_gemini_grant=on_gemini_grant,
            provider_auth_source=self.provider_auth_source,
            reverse_forward=desired_reverse,
        )
        self.tunnels[server.id] = tunnel
        if desired_reverse is not None:
            logger.info(
                "ssh tunnel starting for %s (%s, local %d -> remote %d, reverse %d -> local %d)",
                server.id, server.ssh_host, server.local_port, server.remote_port, desired_reverse[0], desired_reverse[1],
            )
        else:
            logger.info("ssh tunnel starting for %s (%s, local %d -> remote %d)", server.id, server.ssh_host, server.local_port, server.remote_port)
        tunnel.start()
        # The bulk tunnel's port is private to this hub process (only the proxy routes to
        # it), so it is not in the registry. The main tunnel already revives the remote.
        bulk = Tunnel(server.model_copy(update={"local_port": find_free_local_port(self._reserved_ports())}), None, role="bulk")
        self.bulk_tunnels[server.id] = bulk
        logger.info("ssh tunnel starting for %s (%s, local %d -> remote %d)", bulk.label, server.ssh_host, bulk.server.local_port, server.remote_port)
        bulk.start()
        # The chat event streams get a connection of their own too, so a large JSON page or a
        # burst of requests queued on the main connection no longer stalls the live timeline.
        stream = Tunnel(server.model_copy(update={"local_port": find_free_local_port(self._reserved_ports())}), None, role="stream")
        self.stream_tunnels[server.id] = stream
        logger.info("ssh tunnel starting for %s (%s, local %d -> remote %d)", stream.label, server.ssh_host, stream.server.local_port, server.remote_port)
        stream.start()
        # Browser-surface port tunnels get a connection of their own: a dashboard pulls megabytes
        # at once, and ssh lets 2 MB per channel queue ahead of everything else on its connection.
        # Through `osmo workflow exec --raw` the OSMO router closes a connection whose keepalive pong
        # waits 20 s behind such a queue. Measured 2026-10-11 under four dashboard pulls: the loaded
        # connection's ping round trip reached 23.7 s while a sibling connection stayed at 1.1 s.
        surface = Tunnel(server.model_copy(update={"local_port": find_free_local_port(self._reserved_ports())}), None, role="surface")
        self.surface_tunnels[server.id] = surface
        logger.info("ssh tunnel starting for %s (%s, local %d -> remote %d)", surface.label, server.ssh_host, surface.server.local_port, server.remote_port)
        surface.start()

    def _ssh_alias_owners(self) -> dict[str, RemoteServer]:
        # Host patterns are case insensitive. Never shadow a host the Hub itself dials.
        reserved = {entry.ssh_host.split("@")[-1].lower() for entry in [*self.servers.values(), *self.forwards.values()]}
        counts = Counter(server.name.lower() for server in self.servers.values())
        return {
            server.name: server for server in self.servers.values()
            if server.transport == "ssh" and server.ssh_host.startswith(("oci@", "aws@", "osmo@"))
            and SSH_ALIAS_RE.fullmatch(server.name) and counts[server.name.lower()] == 1 and server.name.lower() not in reserved
        }

    def _drop_ssh_alias(self, name: str) -> None:
        if previous := self._alias_masters.pop(name, None):
            previous[1].cancel()
        remove_ssh_alias(name)

    async def _keep_ssh_alias(self, remote_id: str, route: SSHRoute) -> None:
        """Point `ssh <name>` at the route the remote's main tunnel resolved; a failure leaves the tunnel alone."""
        server = self.servers.get(remote_id)
        if server is None or self._stopping:
            return
        if self._ssh_alias_owners().get(server.name) is not server:
            self._drop_ssh_alias(server.name)
            return
        try:
            content = await ssh_alias_content(server.name, server.ssh_host, route)
            # A move, rename or second registration may have invalidated this resolution.
            if self._stopping or self._ssh_alias_owners().get(server.name) is not server:
                return
            with suppress(FileNotFoundError):
                first_line = (SSH_ALIAS_DIR / server.name).read_text("utf-8").partition("\n")[0]
                # Only a desktop stub for this same server can give way to the Hub's file.
                if not first_line.startswith(SSH_ALIAS_MARKER) and f"(SSH host {server.ssh_host})" not in first_line:
                    logger.info("no ssh alias for remote %s: the file belongs to another server", server.name)
                    return
            write_ssh_alias(server.name, content)
            previous = self._alias_masters.get(server.name)
            if previous and previous[0] == content and not previous[1].done():
                return
            if previous:
                previous[1].cancel()
            task = asyncio.create_task(maintain_alias_master(server.name, content), name=f"ssh-alias:{server.name}")
            self._alias_masters[server.name] = (content, task)
        except Exception as exc:  # noqa: BLE001 - the tunnel awaits this; an alias must never stop it
            logger.warning("ssh alias for %s not written: %s", server.name, exc)

    def _ensure_forward(self, forward: SSHForward) -> None:
        if not self.manage_tunnels:
            return
        tunnel = Tunnel(forward, None)
        self.forward_tunnels[forward.id] = tunnel
        logger.info("ssh forward starting for %s (%s, local %d -> remote %d)",
                    forward.id, forward.ssh_host, forward.local_port, forward.remote_port)
        tunnel.start()

    def list_forwards(self) -> list[dict[str, Any]]:
        return [{**forward.model_dump(), "tunnel": dict(self.forward_tunnels[forward.id].status)
                 if forward.id in self.forward_tunnels else None}
                for forward in self.forwards.values()]

    def tunnel_status(self, remote_id: str, *, bulk: bool = False) -> dict[str, Any] | None:
        server = self.servers.get(remote_id)
        if server is not None and server.transport == "loopback":
            online = False
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
                probe.settimeout(0.05)
                online = probe.connect_ex(("127.0.0.1", server.local_port)) == 0
            return {
                "state": "connected" if online else "reconnecting",
                "restarts": 0,
                "last_error": None if online else "reverse tunnel offline",
                "transport": "loopback",
            }
        tunnel = (self.bulk_tunnels if bulk else self.tunnels).get(remote_id)
        return dict(tunnel.status) if tunnel else None

    def tunnel_down_on(self, port: int | None) -> Tunnel | None:
        """Refuse the port until ssh owns its listener and as soon as ssh exits.

        No ssh holds the port then, so a listener there is another process: no request carrying a
        remote's token may go to it.
        """
        # Not the SSH forwards: no remote's token goes to them.
        tunnels = [*self.tunnels.values(), *self.bulk_tunnels.values(), *self.stream_tunnels.values(), *self.surface_tunnels.values()]
        return next((tunnel for tunnel in tunnels if tunnel.server.local_port == port and (
            # An exited ssh stays in _proc while its ProxyCommand children get time to exit by themselves.
            tunnel.status["state"] == "reconnecting"
            or (tunnel._task is not None and tunnel.status["state"] != "connected")
            or (tunnel._proc is not None and tunnel._proc.returncode is not None))), None)

    async def _refuse_down_tunnel(self, request: httpx.Request) -> None:
        # Every user of these clients (the proxy, health probes, CLI updates, the cross-server mail relay)
        # sends a remote's token to a tunnel port, so the check sits here and not at each call site;
        # each already treats ConnectError as the remote being unreachable.
        if (tunnel := self.tunnel_down_on(request.url.port)) is not None:
            raise httpx.ConnectError(f"ssh tunnel {tunnel.label} is down: {tunnel.status['last_error']}", request=request)

    def bulk_port(self, server: RemoteServer) -> int:
        tunnel = self.bulk_tunnels.get(server.id)
        # Without a managed bulk tunnel (manage_tunnels=False, tests) the registered port serves everything.
        if tunnel is None:
            return server.local_port
        # A down bulk tunnel falls back to main while main is up; when both are down, keep bulk so
        # _refuse_down_tunnel reports the bulk tunnel's own failure rather than touching main's port.
        if self.tunnel_down_on(tunnel.server.local_port) is not None and self.tunnel_down_on(server.local_port) is None:
            return server.local_port
        return tunnel.server.local_port

    def stream_port(self, server: RemoteServer) -> int:
        tunnel = self.stream_tunnels.get(server.id)
        if tunnel is None:
            return server.local_port
        # A down stream tunnel falls back to main while main is up; when both are down, keep stream so
        # tunnel_down_on reports the stream tunnel's failure without touching main's port.
        if self.tunnel_down_on(tunnel.server.local_port) is not None and self.tunnel_down_on(server.local_port) is None:
            return server.local_port
        return tunnel.server.local_port

    def surface_port(self, server: RemoteServer) -> int:
        tunnel = self.surface_tunnels.get(server.id)
        return tunnel.server.local_port if tunnel is not None else server.local_port

    def get(self, remote_id: str) -> RemoteServer | None:
        return self.servers.get(remote_id)

    def list(self) -> list[dict[str, Any]]:
        return [public_view(server, self.tunnel_status(server.id)) for server in self.servers.values()]

    def _save(self) -> None:
        save_registry(self.path, list(self.servers.values()))
        if not self.ssh_aliases or not self.manage_tunnels:
            return
        # A rename or conflict resolution need not restart a healthy main tunnel.
        owners = self._ssh_alias_owners()
        for server in self.servers.values():
            if server.name not in owners:
                self._drop_ssh_alias(server.name)
            elif server.name not in self._alias_masters and (tunnel := self.tunnels.get(server.id)):
                if tunnel.server.ssh_host == server.ssh_host and tunnel._route is not None:
                    task = asyncio.create_task(self._keep_ssh_alias(server.id, tunnel._route))
                    self._background_tasks.add(task)
                    task.add_done_callback(self._background_tasks.discard)

    async def _revive_unless_bootstrapping(self, server: RemoteServer) -> None:
        # A request during a redeploy finds no server and asks for a revive; its start.sh beside the bootstrap's
        # could restart the server mid-install or end the bootstrap's start.sh with a tmux error.
        if server.ssh_host in self._bootstrapping:
            raise RuntimeError("its deployment is restarting it")
        await self._revive(server)

    def _unshadow(self, ssh_host: str) -> None:
        """Remove the hub's alias named like a host the hub is about to dial (see _keep_ssh_alias)."""
        if self.ssh_aliases:
            self._drop_ssh_alias(ssh_host.split("@")[-1])

    async def add(self, request: RemoteServerCreate) -> RemoteServer:
        if request.transport == "loopback":
            existing = (
                next(
                    (
                        item
                        for item in self.servers.values()
                        if item.transport == "loopback"
                        and request.peer_server_identity is not None
                        and item.peer_server_identity == request.peer_server_identity
                    ),
                    None,
                )
                if request.peer_server_identity is not None
                else None
            )
            if request.local_port is not None:
                taken_by = next(
                    (
                        other
                        for other in self.servers.values()
                        if other.local_port == request.local_port and (existing is None or other.id != existing.id)
                    ),
                    None,
                )
                if taken_by is not None:
                    raise HTTPException(
                        status_code=409,
                        detail=f"Local port {request.local_port} is already assigned to remote server {taken_by.name}.",
                    )
                local_port = request.local_port
            elif existing is not None:
                local_port = existing.local_port
            else:
                local_port = find_free_local_port(self._reserved_ports())
            if existing is not None:
                server = existing.model_copy(
                    update={
                        "name": request.name or existing.name,
                        "ssh_host": request.ssh_host,
                        "install_dir": request.install_dir,
                        "remote_port": request.remote_port,
                        "local_port": local_port,
                        "token": request.token,
                    }
                )
            else:
                server = RemoteServer(
                    id=secrets.token_hex(6),
                    name=request.name or request.ssh_host,
                    ssh_host=request.ssh_host,
                    install_dir=request.install_dir,
                    remote_port=request.remote_port,
                    local_port=local_port,
                    token=request.token,
                    created_at=now_iso(),
                    transport="loopback",
                    peer_server_identity=request.peer_server_identity,
                )
            self._auth_mismatch.pop(server.id, None)
            self.servers[server.id] = server
            self._save()
            self._ensure_tunnel(server)
            self.schedule_antigravity_skills_sync(server, force_probe=True)
            return server
        self._unshadow(request.ssh_host)
        server = RemoteServer(
            id=secrets.token_hex(6),
            name=request.name or request.ssh_host,
            ssh_host=request.ssh_host,
            install_dir=request.install_dir,
            remote_port=request.remote_port,
            local_port=find_free_local_port(self._reserved_ports()),
            token=request.token,
            created_at=now_iso(),
            peer_server_identity=request.peer_server_identity,
        )
        self.servers[server.id] = server
        self._save()
        self._ensure_tunnel(server)
        return server

    async def remove(self, remote_id: str) -> None:
        if self.delegated_hub is not None and self.delegated_hub.remote_id == remote_id:
            raise HTTPException(
                status_code=409,
                detail="This remote server is configured as the delegated hub. Disable delegated hub first.",
            )
        server = self.servers.pop(remote_id, None)
        if server is None:
            raise HTTPException(status_code=404, detail="Unknown remote server.")
        self._auth_mismatch.pop(remote_id, None)
        self._antigravity_skills_digests.pop(remote_id, None)
        self._antigravity_skills_unsupported.discard(remote_id)
        self._antigravity_skills_locks.pop(remote_id, None)
        for tunnel in (self.tunnels.pop(remote_id, None), self.bulk_tunnels.pop(remote_id, None), self.stream_tunnels.pop(remote_id, None),
                       self.surface_tunnels.pop(remote_id, None)):
            if tunnel is not None:
                await tunnel.stop()
        self._save()
        if self.ssh_aliases and all(other.name != server.name for other in self.servers.values()):
            self._drop_ssh_alias(server.name)

    def reorder(self, ids: list[str]) -> None:
        """The listed servers take this order. A client lists what it has synced so far: servers it does not
        know yet keep their relative order after those, and ids it still holds for removed ones are skipped."""
        ordered = [remote_id for remote_id in ids if remote_id in self.servers]
        ordered += [remote_id for remote_id in self.servers if remote_id not in ordered]
        self.servers = {remote_id: self.servers[remote_id] for remote_id in ordered}
        self._save()

    def update(self, remote_id: str, request: RemoteServerUpdate) -> tuple[RemoteServer, DeployJob | None]:
        """A new host or install dir redeploys there. Chats belong to their machine: a new host
        gets its target's fresh install unless install_dir is given. The previous server keeps
        running and keeps its chats."""
        server = self.servers.get(remote_id)
        if server is None:
            raise HTTPException(status_code=404, detail="Unknown remote server.")
        changes = {key: value for key, value in request.model_dump(exclude_none=True).items() if getattr(server, key) != value}
        if changes.keys() == {"hidden"}:
            # Only what clients list changes. The entry stays the same object, so the mail relay keeps its end
            # for it: cross_server_mail.Relay.refresh drops and probes again an entry that was replaced.
            server.hidden = changes["hidden"]
            self._save()
            return server, None
        if "ssh_host" in changes and request.install_dir is None:
            try:
                default_install_dir(changes["ssh_host"])  # a target name no directory can carry is refused now
            except ValueError as exc:
                raise HTTPException(status_code=422, detail=str(exc)) from None
            # The deploy picks the directory: a cluster's home depends on its pool and on the storage the cluster
            # mounts, which only the deploy's osmo workflow query and probe learn.
            changes["install_dir"] = DEFAULT_INSTALL_DIR
        previous_name = server.name
        moved = "ssh_host" in changes or "install_dir" in changes
        if moved and server.transport == "loopback":
            raise HTTPException(status_code=400, detail="Loopback reverse-tunnel servers cannot be redeployed over SSH.")
        if moved:
            # Enroll the new SSH destination only after its own bootstrap succeeds.
            changes["provider_auth_key"] = None
            changes["remote_home"] = None
        server = server.model_copy(update=changes)
        # load-bearing order: start_deploy raises (409 busy, 503 no ssh) before the registry
        # changes, and its task reads the entry only after this synchronous method returns.
        job = self.start_deploy(None, redeploy_id=remote_id) if moved else None
        self.servers[remote_id] = server
        if self.ssh_aliases and ("name" in changes or "ssh_host" in changes):
            self._drop_ssh_alias(previous_name)
        self._save()
        if moved:
            self._ensure_tunnel(server)
        elif remote_id in self.tunnels:
            # A rename keeps the live forward; restarting it would drop every connection through it.
            self.tunnels[remote_id].server = server
        return server, job

    async def probe_health(self, server: RemoteServer) -> dict[str, Any] | None:
        try:
            response = await self.http.get(
                f"http://127.0.0.1:{server.local_port}/api/health",
                headers={"X-AgentsDock-Token": server.token}, timeout=HEALTH_REQUEST_TIMEOUT,
            )
        except httpx.HTTPError:
            return None
        if response.status_code != 200:
            return None
        self.clear_auth_mismatch(server.id)
        with suppress(ValueError):
            data = response.json()
            if not isinstance(data, dict):
                return None
            # Loopback reverse-tunnel ports are bound dynamically by an inward peer; verify the answering
            # server's identity matches the registered spoke so an unrelated local listener is rejected.
            if (
                server.peer_server_identity is not None
                and isinstance(data.get("server_identity"), str)
                and data["server_identity"] != server.peer_server_identity
            ):
                logger.warning(
                    "remote %s health server_identity mismatch on loopback port %d: expected %s, got %s",
                    server.id, server.local_port, server.peer_server_identity, data.get("server_identity"),
                )
                return None
            return data
        return None

    def mark_auth_mismatch(self, server: RemoteServer) -> None:
        self._auth_mismatch[server.id] = (server.token, time.monotonic() + REMOTE_AUTH_MISMATCH_TTL)

    def clear_auth_mismatch(self, remote_id: str) -> None:
        self._auth_mismatch.pop(remote_id, None)

    def is_auth_mismatched(self, server: RemoteServer) -> bool:
        entry = self._auth_mismatch.get(server.id)
        if entry is None:
            return False
        rejected_token, until = entry
        if rejected_token != server.token or time.monotonic() >= until:
            self._auth_mismatch.pop(server.id, None)
            return False
        return True

    async def remote_token_rejected(self, server: RemoteServer, *, port: int | None = None) -> bool:
        """True when the remote rejects this entry's own token on /api/health."""
        url = f"http://127.0.0.1:{server.local_port if port is None else port}/api/health"
        headers = {"X-AgentsDock-Token": server.token}
        try:
            try:
                response = await self.http.get(url, headers=headers, timeout=HEALTH_REQUEST_TIMEOUT)
            except httpx.RemoteProtocolError:
                response = await self.http.get(url, headers=headers, timeout=HEALTH_REQUEST_TIMEOUT)
        except httpx.HTTPError:
            return False
        if response.status_code == 401:
            self.mark_auth_mismatch(server)
            return True
        if response.status_code == 200:
            self.clear_auth_mismatch(server.id)
        return False

    # -- deploy ---------------------------------------------------------------

    @staticmethod
    def _target_homes(ssh_host: str, install_dir: str, remote_home: str | None = None) -> set[str]:
        parent, _, directory = install_dir.rpartition("/")
        inferred = cluster_home(ssh_host, install_dir) or (
            parent if directory.startswith(".agentsdock-server-") else None
        )
        return {home.rstrip("/") or "/" for home in (remote_home, inferred) if home}

    @staticmethod
    def _target_install_keys(ssh_host: str, install_dir: str, remote_home: str | None = None) -> set[str]:
        homes = RemoteServerManager._target_homes(ssh_host, install_dir, remote_home)
        clean_dir = install_dir.strip()
        keys: set[str] = set()
        for home in homes:
            if clean_dir == "~":
                resolved = home
            elif clean_dir.startswith("~/"):
                resolved = posixpath.normpath(f"{home}/{clean_dir[2:]}")
            elif clean_dir.startswith("/"):
                resolved = posixpath.normpath(clean_dir)
            else:
                resolved = posixpath.normpath(f"{home}/{clean_dir}")
            keys.add(f"{home}:{resolved}")
        return keys

    @asynccontextmanager
    async def _home_cli_lock(self, homes: set[str]) -> AsyncIterator[None]:
        locks = [self._home_cli_locks.setdefault(home, asyncio.Lock()) for home in sorted(homes)]
        async with contextlib.AsyncExitStack() as stack:
            for lock in locks:
                await stack.enter_async_context(lock)
            yield

    @asynccontextmanager
    async def _install_dir_lock(self, install_keys: set[str]) -> AsyncIterator[None]:
        locks = [self._install_dir_locks.setdefault(key, asyncio.Lock()) for key in sorted(install_keys)]
        async with contextlib.AsyncExitStack() as stack:
            for lock in locks:
                await stack.enter_async_context(lock)
            yield

    def start_deploy(self, request: RemoteDeployRequest | None, *, redeploy_id: str | None = None, force: bool = False) -> DeployJob:
        if self.hub_restart_pending():
            raise HTTPException(status_code=409, detail=HUB_RESTART_PENDING)
        if redeploy_id is not None and redeploy_id not in self.servers:
            raise HTTPException(status_code=404, detail="Unknown remote server.")
        if redeploy_id is not None and self.servers[redeploy_id].transport == "loopback":
            raise HTTPException(status_code=400, detail="Loopback reverse-tunnel servers cannot be redeployed over SSH.")
        target_host = ""
        target_homes: set[str] = set()
        target_installs: set[str] = set()
        if redeploy_id is not None:
            existing = self.servers[redeploy_id]
            target_host = existing.ssh_host
            target_homes = self._target_homes(existing.ssh_host, existing.install_dir, existing.remote_home)
            target_installs = self._target_install_keys(existing.ssh_host, existing.install_dir, existing.remote_home)
        elif isinstance(request, RemoteDeployRequest):
            # A deploy naming a host and directory that already hold a registered server
            # is that server's update: keep its id (clients address it as /api/remote/<id>)
            # instead of registering a second entry and retiring the first.
            install_dir = default_install_dir(request.ssh_host) if request.install_dir == DEFAULT_INSTALL_DIR else request.install_dir
            same_install = [server for server in self.servers.values()
                            if server.ssh_host == request.ssh_host and server.install_dir == install_dir]
            if same_install:
                redeploy_id = same_install[0].id
                target_homes = self._target_homes(same_install[0].ssh_host, same_install[0].install_dir, same_install[0].remote_home)
                target_installs = self._target_install_keys(same_install[0].ssh_host, same_install[0].install_dir, same_install[0].remote_home)
            else:
                target_homes = self._target_homes(request.ssh_host, install_dir)
                target_installs = self._target_install_keys(request.ssh_host, install_dir)
            target_host = request.ssh_host
        rust_remote_mode = bool(os.environ.get("AGENTSDOCK_REMOTE_RUST_RELEASE_DIR"))
        for running in self.jobs.values():
            if running.task is None or running.task.done():
                continue
            if (
                running.kind != "deploy"
                or (running.target_server_id is None and not running.target_ssh_host)
                or (redeploy_id is not None and running.target_server_id == redeploy_id)
                or (target_host and running.target_ssh_host == target_host)
                or (not rust_remote_mode and bool(target_homes & running.target_homes))
                or (rust_remote_mode and bool(target_installs & running.target_installs))
            ):
                raise HTTPException(status_code=409, detail="Another remote deployment is already running.")
        if not shutil.which("ssh") and not Path(ssh_binary()).exists():
            raise HTTPException(status_code=503, detail="ssh is not installed on this server.")
        job = DeployJob(
            job_id=secrets.token_hex(8),
            kind="deploy",
            target_server_id=redeploy_id,
            target_ssh_host=target_host,
            target_homes=target_homes,
            target_installs=target_installs,
        )
        self.jobs[job.job_id] = job
        del_ids = [job_id for job_id, old in list(self.jobs.items()) if old.done][:-20]
        for job_id in del_ids:
            self.jobs.pop(job_id, None)
        job.task = asyncio.create_task(self._deploy(job, request, redeploy_id, force=force), name=f"remote-deploy:{job.job_id}")
        return job

    def job(self, job_id: str) -> DeployJob | None:
        return self.jobs.get(job_id)

    def job_running(self) -> bool:
        return any(job.task is not None and not job.task.done() for job in self.jobs.values())

    def hub_restart_pending(self) -> bool:
        """A restart of this hub waits out its delay, or launchd has been asked for it: it would cut off a deploy
        or an update started now, and a second restart would stop the process the first one starts. A restart
        launchd could not be asked for is not pending."""
        return (self._hub_restart_probing
                or (self._hub_restart is not None and not self._hub_restart.done())
                or (self._hub_restart_asked is not None and time.monotonic() - self._hub_restart_asked < UPDATE_ALL_RESTART_SECONDS))

    async def _restart_hub(self, hub_restart: Callable[..., Awaitable[str | None]]) -> str | None:
        """Ask launchd for the hub's restart once HUB_RESTART_DELAY_SECONDS have passed; returns why it was not asked.

        A cancel of the awaiting task before that calls the restart off. After it the restart is on its way.
        A request that fails (launchctl cannot be started, or `hub_restart` raises) is a reason too: the
        caller reports it, since the hub then goes on running."""
        await asyncio.sleep(HUB_RESTART_DELAY_SECONDS)
        try:
            error = await hub_restart()
        except Exception as exc:  # noqa: BLE001 - whatever kept launchd from being asked is the reason
            error = str(exc) or exc.__class__.__name__
        if not error:
            self._hub_restart_asked = time.monotonic()
        return error

    def restart_hub_later(self, hub_restart: Callable[..., Awaitable[str | None]], job: DeployJob | None = None) -> None:
        """The restart of a hub that can restart itself (`hub_restart(kick=False)` said so), after the caller has answered.

        The answer said "restarting". If launchd then cannot be asked, the hub's log says so, and `job` (an
        update that ended with its restart line) is corrected: a client that reads it again finds that the
        hub was not restarted."""
        if self._hub_restart is not None and not self._hub_restart.done():
            raise HTTPException(status_code=409, detail=HUB_RESTART_PENDING)

        async def restart() -> None:
            error = await self._restart_hub(hub_restart)
            if error:
                logger.warning("the hub's restart was not asked for: %s", error)
                if job is not None:
                    job.restarting = False
                    job.results["hub"] = [*job.results.get("hub", []), error]
                    job.error = "; ".join([*([job.error] if job.error else []), f"hub: {error}"])
                    job.progress("restart", error)

        self._hub_restart = asyncio.create_task(restart(), name="hub-restart")

    async def request_hub_restart(self, hub_restart: Callable[..., Awaitable[str | None]]) -> DeployJob | None:
        """Atomically reserve the hub restart slot across the launchd ownership probe so concurrent callers cannot double-kickstart."""
        if self.job_running():
            raise HTTPException(status_code=409, detail="A remote deployment is running; restart the hub after it finishes.")
        if self.hub_restart_pending():
            raise HTTPException(status_code=409, detail=HUB_RESTART_PENDING)
        self._hub_restart_probing = True
        try:
            try:
                error = await hub_restart(kick=False)
            except HubRestartUnknown as exc:
                raise HTTPException(status_code=503, detail=str(exc)) from None
            if error:
                raise HTTPException(status_code=409, detail=error)
            if self._stopping:
                raise HTTPException(status_code=409, detail=HUB_RESTART_PENDING)
            if rust_release_builder.auto_build_enabled() and rust_release_builder.configured_hub_binary() is not None:
                job = DeployJob(job_id=secrets.token_hex(8), kind="hub-restart")
                self.jobs[job.job_id] = job
                del_ids = [job_id for job_id, old in list(self.jobs.items()) if old.done][:-20]
                for job_id in del_ids:
                    self.jobs.pop(job_id, None)

                async def build_and_restart() -> None:
                    try:
                        await rust_release_builder.ensure_local_hub_binary(
                            fallback_repo_root=self.source_dir.parent,
                            on_progress=lambda msg: job.progress("hub-restart", msg),
                        )
                        job.progress("restart", "Restarting the hub…")
                        job.restarting = True
                        restart_err = await self._restart_hub(hub_restart)
                        if restart_err:
                            logger.warning("the hub's restart was not asked for: %s", restart_err)
                            job.restarting = False
                            job.error = restart_err
                            job.progress("restart", restart_err)
                    except asyncio.CancelledError:
                        job.error = "Hub restart cancelled."
                        job.progress(job.phase, job.error)
                    except Exception as exc:  # noqa: BLE001 - surfaced to the polling client
                        job.error = str(exc) or exc.__class__.__name__
                        job.progress(job.phase, job.error)
                        logger.warning("hub rebuild before restart failed: %s", job.error)
                    finally:
                        job.done = True

                task = asyncio.create_task(build_and_restart(), name=f"hub-restart:{job.job_id}")
                job.task = task
                self._hub_restart = task
                return job
            self.restart_hub_later(hub_restart)
            return None
        finally:
            self._hub_restart_probing = False

    # -- update all -----------------------------------------------------------

    async def servers_with_running_chats(
        self,
        hub_running_count: int,
        hub_blockers: dict[str, Any] | None = None,
    ) -> list[dict[str, Any]]:
        """Servers an update-all would interrupt: the hub with its running chats or blockers, and every remote whose redeploy would wait.

        `running` is the server's running chat count: None for a remote that cannot be reached, 0 for one
        with no running chat but other work its deploy would wait for (see deploy_waits).
        The remotes are probed at once: a frozen remote holds its probe for HEALTH_REQUEST_TIMEOUT, and
        the client's request has its own 30 s limit."""
        hub_blocked = bool(hub_running_count)
        hub_count = hub_running_count
        if hub_blockers is not None:
            active_count = hub_blockers.get("active_count", 0)
            if type(active_count) is int and active_count > hub_count:
                hub_count = active_count
            if (hub_blockers.get("has_blockers") is True
                    or hub_blockers.get("snapshot_degraded") is True
                    or any(hub_blockers.get(flag) is True for flag in (
                        "codex_goals_reconfiguring", "tmux_server_in_service_cgroup", "tmux_server_cgroup_unknown",
                    ))
                    or any(type(hub_blockers.get(name, 0)) is not int or hub_blockers.get(name, 0) != 0 for name in (
                        "active_count", "provider_background_count", "restart_blocking_queued_count",
                        "server_maintenance_count", "mutation_count", "deleting_session_count", "claude_stop_fence_count",
                    ))):
                hub_blocked = True
        running: list[dict[str, Any]] = []
        if hub_blocked:
            hub_entry: dict[str, Any] = {"id": None, "running": hub_count}
            if hub_blockers is not None:
                hub_entry["blockers"] = hub_blockers
            running.append(hub_entry)
        redeployed = [server for server in self.servers.values() if server.transport != "loopback"]
        for server, health in zip(redeployed, await asyncio.gather(*(self.probe_health(server) for server in redeployed))):
            count = len(health.get("active") or []) if health is not None else None
            if count != 0 or deploy_waits(health):
                running.append({"id": server.id, "name": server.name, "running": count})
        return running

    def start_update_all(self, *, hub_update_cli: Callable[[str], Awaitable[tuple[str, bool]]],
                         hub_restart: Callable[..., Awaitable[str | None]], force: bool = False, hub_first: bool = False) -> DeployJob:
        """One job: restart the hub, redeploy every remote and update the CLIs on all of them.

        `hub_first`: the hub restarts first, and the process launchd starts then goes on with this job under
        its id (see _update_all and start). Without it (an app from before the field) the remotes come first
        and the hub restarts last: the client sees the job finish, then waits for a new server instance.
        `hub_update_cli(backend)` returns the version the update left installed ("" if unknown) and whether it
        installed a missing CLI. `hub_restart()` asks launchd for the restart now and returns an error message
        when this process cannot restart itself; `hub_restart(kick=False)` only says whether it can; either
        raises HubRestartUnknown when launchd does not say. `force`: the user confirmed that running chats
        stop, so no remote's redeploy waits for them.
        """
        if any(job.task is not None and not job.task.done() for job in self.jobs.values()):
            raise HTTPException(status_code=409, detail="A deployment or update is already running.")
        if self.hub_restart_pending():
            raise HTTPException(status_code=409, detail=HUB_RESTART_PENDING)
        # Pin the exact target identities confirmed at job start so a remote added or retargeted before
        # post-restart resume does not inherit force=True (or join an already-confirmed batch).
        targets = [{"id": server.id, "ssh_host": server.ssh_host, "install_dir": server.install_dir}
                   for server in self.servers.values() if server.transport != "loopback"]
        job = DeployJob(job_id=secrets.token_hex(8), log_limit=5000, kind="update-all")
        self.jobs[job.job_id] = job
        job.task = asyncio.create_task(
            self._update_all(job, hub_update_cli, hub_restart, force, hub_first, targets=targets),
            name=f"remote-update-all:{job.job_id}",
        )
        return job

    async def update_cli(self, server: RemoteServer, backend: str, timeout: float = CLI_UPDATE_REQUEST_TIMEOUT) -> tuple[str, bool]:
        """Run the CLI update on a remote through its tunnel (the remote installs a missing CLI); returns the version it reports ("" if none) and whether it installed."""
        try:
            response = await self.http.post(
                f"http://127.0.0.1:{server.local_port}/api/admin/runtimes/{backend}/update",
                headers={"X-AgentsDock-Token": server.token}, timeout=timeout,
            )
        except httpx.ReadTimeout:
            # httpx's own message is empty. The remote does not stop with the request: only its own limit ends the CLI.
            raise httpx.ReadTimeout(f"no answer within {timeout / 60:g} minutes; the update still runs on the server") from None
        if response.status_code != 200:
            detail = ""
            with suppress(ValueError):
                detail = str((response.json() or {}).get("detail") or "")
            raise RuntimeError(detail or f"HTTP {response.status_code}")
        result = response.json()
        # load-bearing: .get - a not-yet-redeployed remote runs a server that sends no "action".
        return str((result.get("diagnostic") or {}).get("version") or ""), result.get("action") == "install"

    async def _update_clis(self, job: DeployJob, run: Callable[[str], Awaitable[tuple[str, bool]]], *, gemini: bool) -> None:
        """Update each agent CLI of one server through `run`, which installs a missing one: a log line per CLI and per result.

        A CLI that fails goes into `job.cli_failures` and the next one still runs, unless it would fail the same way."""
        products = {**CLI_PRODUCT_NAMES, "gemini": "Antigravity CLI"} if gemini else CLI_PRODUCT_NAMES
        transient_markers = (
            "curl: (22)", "curl: (28)", "curl: (35)", "curl: (52)", "curl: (56)", "curl: (7)",
            "exit status: 22", "returned error: 404", "returned error: 429",
            "returned error: 500", "returned error: 502", "returned error: 503", "returned error: 504",
            "connection reset", "timed out", "temporary failure in name resolution",
        )
        retry_delays = (2.0, 5.0)
        for backend, product in products.items():
            # The hub learns that a CLI was missing only from the server's answer, so this line says "Updating"
            # and the result line says "Installed".
            job.progress("cli", f"Updating {product}…")
            attempt = 0
            while True:
                try:
                    version, installed = await run(backend)
                    if installed:
                        job.progress("cli", f"Installed {product} {version}".rstrip())
                    else:
                        job.progress("cli", f"{product} {version or 'updated'}")
                    break
                except asyncio.CancelledError:
                    # For a deploy, which stays deployed and reports this; update-all ends as cancelled.
                    job.cli_failures.append(f"CLI update cancelled at {product}.")
                    raise
                except Exception as exc:  # noqa: BLE001 - the job view carries the message
                    detail = str(getattr(exc, "detail", None) or exc or exc.__class__.__name__)
                    # The next CLI would fail the same way: the server cannot be reached, or it still runs an update.
                    stopped = isinstance(exc, httpx.TransportError) or detail == CLI_UPDATE_RUNNING
                    lowered = detail.lower()
                    # curl 22 also covers authorization failures. Only the last host's result is final.
                    denied = lowered.rstrip().endswith(("returned error: 401", "returned error: 403"))
                    if not stopped and not denied and attempt < len(retry_delays) and any(m in lowered for m in transient_markers):
                        delay = retry_delays[attempt]
                        attempt += 1
                        job.progress("cli", f"{product}: transient download error; retrying in {int(delay)}s…")
                        await asyncio.sleep(delay)
                        continue
                    failure = f"CLI update stopped at {product}: {detail}" if stopped else f"{product}: {detail}"
                    job.cli_failures.append(failure)
                    job.progress("cli", failure)
                    if stopped:
                        return
                    break

    def _save_update_all(
        self,
        job: DeployJob,
        state: str,
        force: bool,
        restart_requested_at: float,
        targets: list[dict[str, str]] | None = None,
    ) -> None:
        """Write the record of a hub-first update-all, which start() reads in the process that follows this one.

        `state`: "restart" (the restart was asked for; a new process may go on with the job), "remotes" (a
        process is redeploying the remotes; never continued again) or "done". The log is what a client is
        shown, so it holds no token; the file is private like the registry beside it.
        """
        entry: dict[str, Any] = {
            "job_id": job.job_id, "state": state, "force": force, "restart_requested_at": restart_requested_at,
            "phase": job.phase, "error": job.error, "results": job.results, "log": job.log,
        }
        if targets is not None:
            entry["targets"] = targets
        _save_private_registry(self.update_all_path, "jobs", [entry])

    async def _update_all(self, job: DeployJob, hub_update_cli: Callable[[str], Awaitable[tuple[str, bool]]],
                          hub_restart: Callable[..., Awaitable[str | None]] | None, force: bool, hub_first: bool,
                          restart_requested_at: float | None = None,
                          targets: list[dict[str, str]] | None = None) -> None:
        """`restart_requested_at`: from start(), in the process that goes on with a hub-first job after the restart."""
        if targets is None:
            servers = [server for server in self.servers.values() if server.transport != "loopback"]
        else:
            confirmed = {(item["id"], item["ssh_host"], item["install_dir"]) for item in targets}
            servers = [server for server in self.servers.values()
                       if server.transport != "loopback" and (server.id, server.ssh_host, server.install_dir) in confirmed]
        hub = ChildDeployJob(job_id=f"{job.job_id}:hub", parent=job, label="hub", server_id="hub")
        # What kept the hub from restarting, if anything: part of the hub's result.
        hub_failures: list[str] = []
        tarball: bytes | None = None
        restart_asked = False

        def finish(child: ChildDeployJob, failures: list[str]) -> None:
            # The server's last line and its result, as soon as it has ended: a client marks it finished or
            # failed then, not when the slowest server ends, which shows the user what still holds the job.
            child.progress("failed" if failures else "complete", f"Failed: {'; '.join(failures)}" if failures else "Finished.")
            job.results[child.server_id] = failures
            if hub_first:
                # What is done so far, with the log: a process that stops before the job ends leaves them readable.
                self._save_update_all(job, "remotes", force, restart_requested_at, targets)

        async def redeploy(server: RemoteServer) -> None:
            child = ChildDeployJob(job_id=f"{job.job_id}:{server.id}", parent=job, label=server.name, server_id=server.id)
            try:
                # cli_step=False: this job runs each server's CLI step itself, below. When a deploy fails
                # (for example, running work did not finish in time), the old server may still be reachable
                # behind its tunnel; skip the CLI step when probe_health confirms the server is unreachable
                # so update-all does not append a redundant connection error.
                await self._deploy(child, None, server.id, cli_step=False, force=force, tarball=tarball)
                # _deploy swallows its own cancellation; a cancelled update-all must not go on to the server's CLIs.
                task = asyncio.current_task()
                if task is not None and task.cancelling():
                    raise asyncio.CancelledError
                # The entry the deploy saved: it may carry a new token.
                server = self.servers.get(server.id, server)
                health = await self.probe_health(server)
                if child.error is None or health is not None:
                    async with self._home_cli_lock(self._target_homes(server.ssh_host, server.install_dir, server.remote_home)):
                        await self._update_clis(child, lambda backend: self.update_cli(server, backend), gemini=serves_gemini(health or {}))
                failures = [*([child.error] if child.error else []), *child.cli_failures]
            except Exception as exc:  # noqa: BLE001 - this server's failure: the next one of its group still gets its turn
                failures = [str(exc) or exc.__class__.__name__]
            finish(child, failures)

        async def redeploy_one_after_another(group: list[RemoteServer]) -> None:
            for server in group:
                await redeploy(server)

        async def update_hub_clis() -> None:
            await self._update_clis(hub, hub_update_cli, gemini=True)
            finish(hub, [*hub_failures, *hub.cli_failures])

        try:
            if hub_first and restart_requested_at is None:
                # First whether this hub can restart itself. Not knowing ends the job before anything is changed.
                try:
                    restart_error = await hub_restart(kick=False)
                except HubRestartUnknown as exc:
                    raise RuntimeError(f"{exc} No remote server was redeployed; start the update again.") from None
                restart_requested_at = time.time()
                if restart_error:
                    # A hub that launchd does not run cannot restart itself. Its remotes are redeployed all the
                    # same, by this process: stopping here would take the function from such a hub, and the
                    # job's error says that the hub was not restarted.
                    hub_failures.append(restart_error)
                    job.progress("hub-restart", f"{restart_error} The remote servers are redeployed without it.")
                else:
                    if rust_release_builder.auto_build_enabled() and rust_release_builder.configured_hub_binary() is not None:
                        await rust_release_builder.ensure_local_hub_binary(
                            fallback_repo_root=self.source_dir.parent,
                            on_progress=lambda msg: hub.progress("hub-restart", msg),
                        )
                    # Refresh after the Hub build completes so a multi-minute compile does not
                    # consume UPDATE_ALL_RESTART_SECONDS before launchd even kicks the new process.
                    restart_requested_at = time.time()
                    job.progress("hub-restart", "Restarting the hub…")
                    # Before launchd is asked: the process it starts has to find the record.
                    self._save_update_all(job, "restart", force, restart_requested_at, targets)
                    restart_error = await self._restart_hub(hub_restart)
                    if restart_error:
                        raise RuntimeError(f"{restart_error} No remote server was redeployed; start the update again.")
                    restart_asked = True
                    # Only the process launchd starts redeploys the remotes; this one is stopped within seconds.
                    # If it still runs after the limit (the kickstart failed) the job fails here, and the
                    # record written below keeps a restart that comes later from going on with it.
                    await asyncio.sleep(UPDATE_ALL_RESTART_SECONDS)
                    raise RuntimeError(f"The hub did not restart within {UPDATE_ALL_RESTART_SECONDS:g} s, so the remote servers were not redeployed.")
            elif hub_first:
                job.progress("hub-restart", "The hub restarted.")
            if hub_first:
                # Before the first deploy: start() never goes on with a record in this state, so a hub that
                # crashes and starts over and over deploys once.
                self._save_update_all(job, "remotes", force, restart_requested_at, targets)
            # One archive for every remote. If it cannot be built, each deploy builds its own and fails with the
            # reason, as it did before: the job still goes on to the hub's CLIs and, hub last, to its restart.
            if not os.environ.get("AGENTSDOCK_REMOTE_RUST_RELEASE_DIR"):
                with suppress(Exception):
                    tarball = await asyncio.to_thread(build_source_tarball, self.source_dir)
            # In legacy Python mode, bootstrap unpacks Node into $HOME/.local, so remotes sharing a home
            # run one after another across both deploy and CLI updates. In Rust remote deploy mode
            # (AGENTSDOCK_REMOTE_RUST_RELEASE_DIR), remote_rust_bootstrap.py isolates all writes inside each
            # server's install_dir, so distinct ssh hosts deploy in parallel even on shared NFS/Lustre homes,
            # while shared-$HOME skill sync and CLI updates serialize via _home_cli_lock.
            rust_remote_mode = bool(os.environ.get("AGENTSDOCK_REMOTE_RUST_RELEASE_DIR"))
            groups: list[tuple[set[tuple[str, str]], list[RemoteServer]]] = []
            for server in servers:
                links: set[tuple[str, str]] = {("host", server.ssh_host)}
                if rust_remote_mode:
                    install_keys = self._target_install_keys(server.ssh_host, server.install_dir, server.remote_home)
                    links |= {("install", key) for key in install_keys}
                else:
                    homes = self._target_homes(server.ssh_host, server.install_dir, server.remote_home)
                    links |= {("home", home) for home in homes}
                members = [server]
                for linked in [group for group in groups if group[0] & links]:
                    groups.remove(linked)
                    links |= linked[0]
                    members = linked[1] + members
                # In the registry's order, also where this server joined two groups.
                groups.append((links, sorted(members, key=servers.index)))
            # A hub that restarted first updates its CLIs beside the remotes: the restart came at the user's
            # confirmation, not after CLI updates of up to CLI_UPDATE_REQUEST_TIMEOUT each, the new code runs
            # them, and they add no time. New turns start on an updated CLI without another restart.
            parts = [redeploy_one_after_another(members) for _links, members in groups]
            for outcome in await asyncio.gather(*parts, *([update_hub_clis()] if hub_first else []), return_exceptions=True):
                if isinstance(outcome, BaseException):
                    raise outcome
            if not hub_first:
                await self._update_clis(hub, hub_update_cli, gemini=True)
                try:
                    restart_error = await hub_restart(kick=False)
                except HubRestartUnknown as exc:
                    restart_error = str(exc)
                if not restart_error and rust_release_builder.auto_build_enabled() and rust_release_builder.configured_hub_binary() is not None:
                    try:
                        await rust_release_builder.ensure_local_hub_binary(
                            fallback_repo_root=self.source_dir.parent,
                            on_progress=lambda msg: hub.progress("hub-restart", msg),
                        )
                    except Exception as exc:  # noqa: BLE001 - report hub build failure without kicking launchd
                        restart_error = str(exc) or exc.__class__.__name__
                finish(hub, [*hub.cli_failures, *([restart_error] if restart_error else [])])
                # load-bearing: the restart line is this job's last one. An app from before hub_first reads a
                # hub that stops answering after a line of phase "restart" as the end of the update.
                job.progress("restart", restart_error or "Restarting the hub…")
                if not restart_error:
                    job.restarting = True
                    self.restart_hub_later(hub_restart, job)
            names = {**{server.id: server.name for server in servers}, "hub": "hub"}
            failures = [f"{name}: {failure}" for key, name in names.items() for failure in job.results.get(key, [])]
            if failures:
                job.error = "; ".join(failures)
                # Without hub_first the job is in memory only, and the hub restart that follows ends it: the log keeps what failed.
                logger.warning("update-all %s ended with failures: %s", job.job_id, job.error)
        except asyncio.CancelledError:
            # Once launchd was asked, a cancel cannot call the restart back.
            job.error = ("Update cancelled. The hub's restart had been asked for and still happens; no remote server was redeployed."
                         if restart_asked else "Update cancelled.")
            job.progress(job.phase, job.error)
        except Exception as exc:  # noqa: BLE001 - the job view carries the message
            job.error = str(exc) or exc.__class__.__name__
            job.progress(job.phase, job.error)
            logger.warning("update-all %s failed: %s", job.job_id, job.error)
        finally:
            job.done = True
            # A hub that is stopping cancelled this job, not the user (launchd's restart, or any other stop):
            # the record stays as it is for start() in the next process, which goes on with a restart that
            # was asked for and reports a redeploy that was cut off.
            if hub_first and restart_requested_at is not None and not self._stopping:
                try:
                    self._save_update_all(job, "done", force, restart_requested_at, targets)
                except OSError as exc:
                    logger.warning("update-all %s could not save its result: %s", job.job_id, exc)

    def cancel_job(self, job_id: str) -> bool:
        job = self.jobs.get(job_id)
        if job is None or job.task is None or job.task.done():
            return False
        job.task.cancel()
        return True

    async def _deploy(self, job: DeployJob, request: RemoteDeployRequest | None, redeploy_id: str | None, *,
                      cli_step: bool = True, force: bool = False, tarball: bytes | None = None) -> None:
        ssh_host = ""  # the except reads it; the lookups below can raise first, and "" names no Sky host
        try:
            existing = self.servers[redeploy_id] if redeploy_id else None
            if existing is not None:
                # During a move the registry still has the old install's port. Keep the target
                # install on its own port, or choose a free one if it has never run.
                # A deploy records the expanded directory it installed to: only a move whose deploy did not finish,
                # or an entry added through POST ADMIN_PATH, still names the default.
                ssh_host, install_dir = existing.ssh_host, existing.install_dir
                requested_port = 0
            else:
                assert request is not None
                ssh_host, install_dir = request.ssh_host, request.install_dir
                requested_port = request.port

            if request is not None and request.password and ssh_host.startswith(("oci@", "aws@", "osmo@")):
                raise RuntimeError("oci@, aws@ and osmo@ targets are reached through the cluster CLI; leave the password empty.")
            self._unshadow(ssh_host)
            job.progress("connect", f"Probing {ssh_host}…")
            # A relaunched cluster keeps its name but not its address; its old ssh entry would fail the deploy.
            await refresh_sky_ssh_entry(ssh_host)
            route = await ssh_route(ssh_host)
            # After the route, whose osmo workflow query records the pool an osmo@ home can depend on. A Redeploy
            # keeps a directory a deploy recorded; only a new deploy, a move, or a Redeploy of an unfinished move
            # (see above) arrives with the default.
            from_default = install_dir == DEFAULT_INSTALL_DIR
            if from_default:
                install_dir = default_install_dir(ssh_host)
            # A default deploy also offers the probe the target's directories in the other configured homes: its
            # earlier install in a home named before its pool got one (it holds the target's chats), and the next
            # homes, as not every cluster mounts the first (a GCP cluster has no OCI Lustre). Without
            # AGENTSDOCK_OSMO_HOME there is no earlier directory: the shared ~/.agentsdock-server names no target
            # and may hold another workflow's install.
            homes = cluster_homes(ssh_host)
            probe_dirs = [install_dir]
            # Another entry owns such an install: a moved entry taking it too would list one server twice.
            owned = {other.install_dir: other.name for other in self.servers.values()
                     if existing is not None and other.id != existing.id and other.ssh_host == ssh_host}
            if from_default:
                for home in [*homes[1:], *cluster_homes(ssh_host, by_pool=False)]:
                    directory = home_install_dir(home, ssh_host)
                    if directory not in probe_dirs and directory not in owned:
                        probe_dirs.append(directory)
                if homes:
                    # Last, a search (see remote_probe.sh) for a site whose home the environment does not name
                    # yet: a directory on the host's shared storage named like the first home's last path
                    # component, normally the user name.
                    probe_dirs.append(home_install_dir(homes[0].rpartition("/")[2], ssh_host))
            if request is not None and request.password:
                job.progress("connect", f"Installing this hub's SSH key on {ssh_host} with the password…")
                await self._install_key(job, route, request.password)
            probe_lines = await self._run_ssh(job, route, [*remote_shell_args(route.destination), *probe_dirs], stdin=PROBE_SCRIPT.read_bytes(), idle_timeout=75)
            probe = parse_probe(probe_lines)
            if probe["candidate"] > 0:
                if probe["existing_port"] is not None:
                    # Upgraded in place as a Redeploy of that directory would be: it keeps its port, its token
                    # and the home it was installed with. A requested port would start a second server on its state.
                    requested_port = 0
                    job.progress("connect", f"Found an existing install at {probe['install_dir']}; deploying there to keep its chats.")
                else:
                    job.progress("connect", f"{install_dir.rpartition('/')[0]} is missing or not writable on {ssh_host}; installing in {probe['install_dir']}.")
                # load-bearing: a found directory's path comes from the host's mount table, not from validated
                # hub input. Unvalidated, it would go unquoted into the upload's shell command, and the registry
                # would fail to load its whole file.
                install_dir = validate_remote_dir(probe["install_dir"])
                if install_dir in owned:  # only a found directory: the configured candidates left these out
                    raise RuntimeError(f"{install_dir} on {ssh_host} already belongs to the server {owned[install_dir]}.")
            if from_default and existing is None:
                # start_deploy looked for this install before the pool was known: a registered one is updated.
                existing = next((server for server in self.servers.values()
                                 if server.ssh_host == ssh_host and server.install_dir == install_dir), None)
                if existing is not None:
                    requested_port = 0  # its install's port, as for a Redeploy (see above)
            # The probe takes the install's parent as HOME only once it holds a Claude or Codex
            # login. A fresh cluster home has none yet; the container's own ~ (often /root) would
            # then receive the CLIs and logins, and the next container drops them. An earlier install in a
            # home named before its pool got one (by_pool=False) keeps that home. A candidate after the first
            # is a direct child of a cluster home too: a configured one (cluster_home) or the one the
            # search found, which only candidate > 0 covers.
            if cluster_home(ssh_host, install_dir) or probe["candidate"] > 0:
                probe["home"] = install_dir.rpartition("/")[0]
                probed_home = probe.get("install_parent") or probe["home"]
            else:
                probed_home = probe.get("remote_home") or probe["home"]
            resolved_home = (probed_home.strip().rstrip("/") or "/") if isinstance(probed_home, str) and probed_home.strip() else None
            remote_port = requested_port or probe.get("existing_port") or probe["free_port"]
            job.progress("connect", f"Host: {probe.get('os')} {probe.get('arch')}, uid {probe.get('uid')}, home {probe['home']}; remote port {remote_port}.")

            if not probe.get("tmux"):
                job.progress("connect", "tmux is not installed on the host; setup will try to install it.")
            rust_dir = os.environ.get("AGENTSDOCK_REMOTE_RUST_RELEASE_DIR")
            rust_digest = None
            if rust_dir:
                system, arch = str(probe.get("os", "")).lower(), str(probe.get("arch", "")).lower()
                if system != "linux" or arch not in ("x86_64", "aarch64"):
                    raise RuntimeError(f"No Rust remote package for {system}/{arch}.")
                binary = Path(rust_dir) / f"agentsdock-server-rs-linux-{arch}"
                if rust_release_builder.auto_build_enabled():
                    await rust_release_builder.ensure_remote_rust_binary(
                        system=system,
                        arch=arch,
                        dest=binary,
                        fallback_repo_root=self.source_dir.parent,
                        on_progress=lambda msg: job.progress("download", msg),
                    )
                if not binary.is_file():
                    raise RuntimeError(f"The hub has no Rust remote package for {system}/{arch}.")
                job.progress("download", f"Uploading the Rust AgentsServer for {system}/{arch} to {ssh_host}…")
                payload = await asyncio.to_thread(binary.read_bytes)
                rust_digest = hashlib.sha256(payload).hexdigest()
                tarball = await asyncio.to_thread(gzip.compress, payload, 3)
            else:
                job.progress("download", f"Uploading AgentsServer source to {ssh_host}…")
                # update-all passes the one archive it built for all its remotes.
                tarball = tarball or await asyncio.to_thread(build_source_tarball, self.source_dir)
            # Lock the remote path after symlink resolution, keeping the configured path for bootstrap and the registry.
            probed_install_keys = self._target_install_keys(ssh_host, probe.get("canonical_install_dir") or install_dir, resolved_home)
            job.target_installs |= probed_install_keys
            async with self._install_dir_lock(probed_install_keys):
                await self._upload(job, route, install_dir, tarball)
                job.progress("install", f"Installing AgentsServer on {ssh_host}…")
                args = [*remote_shell_args(route.destination), install_dir, str(remote_port), probe["home"]]
                if existing is not None:
                    args.append("restart")
                # The hub's own long-lived Claude token (`claude setup-token`) rides at the head of the
                # script on stdin: never in argv, ps output or the job log.
                # When AGENTS_SERVER_CONFIG_DIR is configured (e.g. Rust hub's delegated SSH worker),
                # read the latest token from its env file so live token updates propagate without restarting the worker.
                token = ""
                cfg_dir_env = os.environ.get("AGENTS_SERVER_CONFIG_DIR", "").strip()
                if cfg_dir_env:
                    env_file = Path(cfg_dir_env).expanduser() / "env"
                    with suppress(OSError):
                        if env_file.is_file():
                            for raw_line in env_file.read_text(encoding="utf-8", errors="replace").splitlines():
                                m = re.match(r"^\s*(?:export\s+)?CLAUDE_CODE_OAUTH_TOKEN\s*=\s*(.*)$", raw_line)
                                if m:
                                    vals = shlex.split(m[1], comments=True)
                                    if len(vals) == 1 and vals[0]:
                                        token = vals[0]
                if not token:
                    token = os.environ.get("CLAUDE_CODE_OAUTH_TOKEN", "")
                prelude = f"AGENTSDOCK_CLAUDE_TOKEN={shlex.quote(token)}\n".encode() if token else b""
                provider_auth_key = secrets.token_hex(32)
                prelude += f"AGENTSDOCK_HUB_PROOF={provider_auth_key}\n".encode()
                if force:
                    # The user confirmed that this server's running chats stop: remote_deploy_drain.py then signals
                    # the running server without waiting for them. Unset, it waits, at most its IDLE_WAIT_SECONDS.
                    prelude += b"AGENTSDOCK_DEPLOY_FORCE=1\n"
                if rust_digest:
                    relay_b64 = base64.b64encode((SERVER_DIR / "hub_provider_auth.py").read_bytes()).decode("ascii")
                    prelude = (
                        f"export AGENTSDOCK_HUB_PROOF={provider_auth_key} "
                        f"AGENTSDOCK_RUST_SHA256={rust_digest} "
                        f"AGENTSDOCK_HUB_AUTH_RELAY_B64={relay_b64}\n"
                    ).encode()
                    if token:
                        prelude += f"export AGENTSDOCK_CLAUDE_TOKEN={shlex.quote(token)}\n".encode()
                        claude_acct = _hub_claude_account_profile()
                        if claude_acct:
                            acct_b64 = base64.b64encode(claude_acct).decode("ascii")
                            prelude += f"export AGENTSDOCK_CLAUDE_ACCOUNT_B64={acct_b64}\n".encode()
                    if force:
                        prelude += b"export AGENTSDOCK_DEPLOY_FORCE=1\n"
                    bootstrap = b'exec python3 - "$@" <<\'AGENTSDOCK_RUST_INSTALLER\'\n' + (
                        SERVER_DIR / "remote_rust_bootstrap.py"
                    ).read_bytes() + b"\nAGENTSDOCK_RUST_INSTALLER\n"
                else:
                    bootstrap = BOOTSTRAP_SCRIPT.read_bytes()
                self._bootstrapping.append(ssh_host)
                try:
                    result_lines = await self._run_ssh(
                        job, route, args, stdin=prelude + bootstrap, idle_timeout=180,
                        on_line=lambda line: job.progress("install", setup_log_message(line) or "") if setup_log_message(line) else None,
                    )
                finally:
                    self._bootstrapping.remove(ssh_host)
            result = parse_setup_result(result_lines)
            if rust_digest and not str(result.get("server_version", "")).startswith("2."):
                raise RuntimeError("The remote installer did not report a Rust 2.x server.")

            job.progress("service", "Opening the SSH tunnel…")
            if existing is not None:
                # The registry entry as it is now: a rename (or removal) may have happened while this ran.
                server = self.servers.get(existing.id)
                if server is None:
                    raise RuntimeError("The remote server was removed during the deployment.")
                server = server.model_copy(update={"provider_auth_key": provider_auth_key, "remote_port": result["remote_port"],
                                                   "install_dir": result["install_dir"], "token": result["access_token"],
                                                   "remote_home": resolved_home})
                self.servers[server.id] = server
                self._save()
                self._ensure_tunnel(server)
            else:
                server = RemoteServer(
                    id=secrets.token_hex(6),
                    name=(request.name if request and request.name else ssh_host),
                    ssh_host=ssh_host,
                    install_dir=result["install_dir"],
                    remote_port=result["remote_port"],
                    local_port=find_free_local_port(self._reserved_ports()),
                    token=result["access_token"],
                    provider_auth_key=provider_auth_key,
                    remote_home=resolved_home,
                    created_at=now_iso(),
                )
                self.servers[server.id] = server
                self._save()
                self._ensure_tunnel(server)

            job.progress("health", "Waiting for the server behind the tunnel…")
            health = await self._wait_health(server)
            if rust_digest and health.get("server_version") != result["server_version"]:
                raise RuntimeError("The server behind the SSH tunnel differs from the installed Rust release.")
            job.server = server
            self._antigravity_skills_digests.pop(server.id, None)
            self._antigravity_skills_unsupported.discard(server.id)
            server_homes = self._target_homes(server.ssh_host, server.install_dir, server.remote_home)
            async with self._home_cli_lock(server_homes):
                await self.sync_antigravity_skills(server, force_probe=True, timeout=30.0)
                if cli_step:
                    # The server is up: from here a CLI that fails, or a cancel, leaves the deploy successful. The last
                    # line and the job's view state it, as a client keeps only the latest line.
                    with suppress(asyncio.CancelledError):
                        await self._update_clis(job, lambda backend: self.update_cli(server, backend, DEPLOY_CLI_UPDATE_TIMEOUT),
                                                gemini=serves_gemini(health))
            reachable = f"AgentsServer {health.get('version') or ''} is reachable through the hub.".replace("  ", " ")
            job.progress("complete", f"{reachable} {'; '.join(job.cli_failures)}".rstrip())
            if job.cli_failures:
                # The job is in memory and the app's row note lasts while its list is open: the log keeps them.
                logger.warning("remote deployment %s left CLI failures on %s (%s): %s", job.job_id, server.id, server.ssh_host, "; ".join(job.cli_failures))
        except asyncio.CancelledError:
            job.error = "Deployment cancelled."
            job.progress(job.phase, job.error)
        except Exception as exc:  # noqa: BLE001 - the job view carries the message
            job.error = str(exc) or exc.__class__.__name__
            # Set first: a cancellation during the Sky check still leaves the job its error.
            job.error = await sky_login_reason(ssh_host) or job.error
            job.progress(job.phase, job.error)
            logger.warning("remote deployment %s failed: %s", job.job_id, job.error)
        finally:
            job.done = True
            if job.proc is not None and job.proc.returncode is None:
                with suppress(ProcessLookupError):
                    job.proc.kill()
            job.proc = None

    async def _install_key(self, job: DeployJob, route: SSHRoute, password: str) -> None:
        """Append this hub's public key to the host's authorized_keys, authenticating once with the password.

        Every other ssh here (probe, upload, bootstrap, the tunnels) runs with BatchMode and
        needs key authentication. The password reaches ssh through an SSH_ASKPASS helper that
        reads a 0600 file in a private temporary directory, never argv or the job log.
        """
        public_key = await hub_public_key(route)
        with tempfile.TemporaryDirectory(prefix="agentsdock-askpass-") as directory:
            password_file = Path(directory, "password")
            password_file.write_text(password + "\n", "utf-8")
            password_file.chmod(0o600)
            askpass = Path(directory, "askpass.sh")
            askpass.write_text(f"#!/bin/sh\ncat {shlex.quote(str(password_file))}\n", "utf-8")
            askpass.chmod(0o700)
            # Without a tty, ssh (8.4+) consults SSH_ASKPASS only when forced.
            env = {**route.env, "SSH_ASKPASS": str(askpass), "SSH_ASKPASS_REQUIRE": "force"}
            # One quoted argument: ssh joins its arguments with spaces for the remote shell.
            command = shlex.quote("umask 077 && mkdir -p ~/.ssh && cat >> ~/.ssh/authorized_keys")
            try:
                await self._run_ssh(
                    job, replace(route, env=env),
                    # The command line wins over the user's ssh_config: no BatchMode, password and
                    # keyboard-interactive on, one prompt per method so a wrong password is not retried.
                    ["-o", "ConnectTimeout=15", "-o", "StrictHostKeyChecking=accept-new", *NO_MULTIPLEX, "-o", "BatchMode=no",
                     "-o", "PubkeyAuthentication=no", "-o", "PasswordAuthentication=yes", "-o", "KbdInteractiveAuthentication=yes",
                     "-o", "NumberOfPasswordPrompts=1", route.destination, command],
                    # The leading blank line keeps the key off an unterminated last line; sshd skips blank lines.
                    stdin=b"\n" + public_key.encode("utf-8") + b"\n", idle_timeout=60,
                )
            except SSHConnectionLost as exc:
                detail = str(exc)
                if detail.endswith("(publickey)."):
                    raise RuntimeError(f"{route.destination} does not accept passwords; install a key there by hand.") from None
                if "Permission denied" in detail:
                    raise RuntimeError(f"{route.destination} did not accept the password.") from None
                raise RuntimeError(f"Could not install the SSH key on {route.destination}: {detail}") from None
        job.progress("connect", "SSH key installed; the password is not kept.")

    async def _run_ssh(self, job: DeployJob, route: SSHRoute, args: list[str], *, stdin: bytes, idle_timeout: float,
                       on_line: Callable[[str], None] | None = None) -> list[str]:
        proc = await asyncio.create_subprocess_exec(
            ssh_binary(), *route.options, *args,
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.STDOUT, env=route.env,
            start_new_session=True,
        )
        job.proc = proc
        lines: list[str] = []
        assert proc.stdin is not None and proc.stdout is not None
        try:
            async with ssh_process_group(proc):
                # SSH can reject the host before reading the script. Keep its diagnostic
                # instead of replacing it with asyncio's generic "Connection lost".
                input_error = None
                try:
                    proc.stdin.write(stdin)
                    await proc.stdin.drain()
                except (BrokenPipeError, ConnectionResetError) as exc:
                    input_error = exc
                proc.stdin.close()
                while True:
                    try:
                        raw = await asyncio.wait_for(proc.stdout.readline(), idle_timeout)
                    except asyncio.TimeoutError:
                        raise RuntimeError(f"No output from the host for {idle_timeout:.0f}s.") from None
                    if not raw:
                        break
                    line = raw.decode("utf-8", "replace").rstrip("\r\n")
                    lines.append(line)
                    if on_line is not None:
                        on_line(line)
                code = await proc.wait()
        finally:
            job.proc = None
        if code != 0:
            # One printed after a step's error output must not pass for the step announced last.
            lines = [line for line in lines if not line.startswith(SETUP_ALIVE_LINE)]
            detail = next((line for line in reversed(lines) if line.strip() and not line.startswith((PROBE_PREFIX, RESULT_PREFIX))), "")
            if code == 255:
                raise SSHConnectionLost(detail or "ssh exited 255")
            # The host script failed in the step it announced last; what follows that
            # "[AgentsDock setup]" line is the step's own output (uv's build error, a tar error,
            # the server log tail). Its last 200 lines go into the job log, under log_limit so the
            # earlier phases stay visible; the PROBE and RESULT lines stay out, the latter carries
            # the access token. The error is the step's first error line: uv opens its block with
            # "error: Failed to build `<package>`" (older releases: an indented "× Failed to build")
            # and the "hint:" line it ends with says nothing about the cause.
            start = max((index + 1 for index, line in enumerate(lines) if line.startswith(SETUP_LOG_PREFIX)), default=0)
            step_output = [line for line in lines[start:] if line.strip() and not line.startswith((PROBE_PREFIX, RESULT_PREFIX))]
            for line in step_output[-200:]:
                job.progress(job.phase, line)
            detail = next((line.strip() for line in step_output if line.startswith("error") or line.lstrip().startswith("×")), detail)
            raise RuntimeError(detail or f"ssh exited {code}")
        if input_error is not None:
            raise input_error
        return lines

    async def _upload(self, job: DeployJob, route: SSHRoute, install_dir: str, data: bytes) -> None:
        offset, attempts = 0, 0
        while True:
            try:
                if attempts:
                    offset = await self._uploaded_bytes(job, route, install_dir)
                    if offset > len(data):
                        offset = 0  # the host holds more than was sent: start over rather than append to it
                await self._upload_from(job, route, install_dir, data, offset)
                if attempts:
                    held = await self._uploaded_bytes(job, route, install_dir)
                    if held != len(data):
                        raise RuntimeError(f"Uploading the server source failed: the host holds {held} of {len(data)} bytes.")
                return
            except SSHConnectionLost as exc:
                attempts += 1
                if attempts > UPLOAD_RETRIES:
                    raise
                job.progress("download", f"{exc}; resuming the upload ({attempts}/{UPLOAD_RETRIES})…")
                await asyncio.sleep(UPLOAD_RETRY_DELAY)

    async def _uploaded_bytes(self, job: DeployJob, route: SSHRoute, install_dir: str) -> int:
        lines = await self._run_ssh(
            job, route, [*SSH_BATCH_OPTIONS, route.destination, f"wc -c < {install_dir}/upload.tgz 2>/dev/null || echo 0"],
            stdin=b"", idle_timeout=75,
        )
        # ssh warnings share the stream; the byte count is the last all-digit line.
        return next((int(line) for line in reversed(lines) if line.strip().isdigit()), 0)

    async def _upload_from(self, job: DeployJob, route: SSHRoute, install_dir: str, data: bytes, offset: int) -> None:
        # install_dir is validated to [A-Za-z0-9_.~/-]; unquoted so ~ expands on the host.
        target = f"{install_dir}/upload.tgz"
        command = f"mkdir -p {install_dir} && cat > {target}" if offset == 0 else f"cat >> {target}"
        proc = await asyncio.create_subprocess_exec(
            ssh_binary(), *route.options, *SSH_BATCH_OPTIONS, route.destination, command,
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.STDOUT, env=route.env,
            start_new_session=True,
        )
        job.proc = proc
        assert proc.stdin is not None
        output = b""
        try:
            async with ssh_process_group(proc):
                last_report = time.monotonic()
                view = memoryview(data)
                try:
                    for pos in range(offset, len(data), UPLOAD_CHUNK):
                        proc.stdin.write(view[pos:pos + UPLOAD_CHUNK])
                        await asyncio.wait_for(proc.stdin.drain(), 120)
                        if time.monotonic() - last_report > 2:
                            last_report = time.monotonic()
                            job.progress("download", f"Uploading AgentsServer source… {min(len(data), pos + UPLOAD_CHUNK) / 1048576:.1f} MB")
                    proc.stdin.close()
                except (BrokenPipeError, ConnectionResetError):
                    pass  # ssh died first; its exit code and output carry the reason
                output, _ = await asyncio.wait_for(proc.communicate(), 120)
        except asyncio.TimeoutError:
            raise RuntimeError("Uploading the server source stalled.") from None
        finally:
            job.proc = None
        if proc.returncode != 0:
            detail = last_line(output.decode("utf-8", "replace")) or f"ssh exited {proc.returncode}"
            if proc.returncode == 255:
                raise SSHConnectionLost(f"Uploading the server source failed: {detail}")
            raise RuntimeError(f"Uploading the server source failed: {detail}")

    async def _wait_health(self, server: RemoteServer, timeout: float = DEPLOY_HEALTH_WAIT_SECONDS) -> dict[str, Any]:
        deadline = time.monotonic() + timeout
        last_error = "no response"
        while time.monotonic() < deadline:
            try:
                response = await self.http.get(f"http://127.0.0.1:{server.local_port}/api/health", headers={"X-AgentsDock-Token": server.token}, timeout=HEALTH_REQUEST_TIMEOUT)
                if response.status_code == 200:
                    self.clear_auth_mismatch(server.id)
                    data = response.json()
                    return data if isinstance(data, dict) else {}
                last_error = f"health returned {response.status_code}"
            except httpx.HTTPError as exc:
                last_error = str(exc) or exc.__class__.__name__
            await asyncio.sleep(1)
        raise RuntimeError(f"The remote server did not answer through the tunnel: {last_error}")


    # -- Antigravity Hub skills sync ------------------------------------------

    def _on_main_tunnel_connected(self, remote_id: str) -> None:
        self._antigravity_skills_digests.pop(remote_id, None)
        self._antigravity_skills_unsupported.discard(remote_id)
        if (server := self.servers.get(remote_id)) is not None:
            self.schedule_antigravity_skills_sync(server, force_probe=True)

    async def _sync_antigravity_skills_for_id(self, remote_id: str, *, timeout: float = 15.0) -> bool:
        server = self.servers.get(remote_id)
        if server is None:
            return False
        return await self.sync_antigravity_skills(server, timeout=timeout)

    def schedule_antigravity_skills_sync(self, server: RemoteServer, *, force_probe: bool = False) -> None:
        if self._stopping:
            return
        task = asyncio.create_task(
            self.sync_antigravity_skills(server, force_probe=force_probe),
            name=f"antigravity-skills-sync:{server.id}",
        )
        self._background_tasks.add(task)
        task.add_done_callback(self._background_tasks.discard)

    def schedule_antigravity_skills_sync_all(self, *, force_probe: bool = False) -> None:
        for server in list(self.servers.values()):
            self.schedule_antigravity_skills_sync(server, force_probe=force_probe)

    async def sync_antigravity_skills(
        self,
        server: RemoteServer,
        *,
        force_probe: bool = False,
        timeout: float = 30.0,
    ) -> bool:
        """Push the Hub's Antigravity skills bundle to ``server`` when its digest differs."""
        if self._stopping:
            return False
        try:
            bundle = await asyncio.to_thread(
                hub_antigravity_skills.build_skills_bundle,
                Path.home(),
                self.path.parent,
            )
        except Exception as exc:  # noqa: BLE001 - skill sync must never fail a tunnel or turn
            logger.warning("could not build Antigravity Hub skills bundle: %s", exc)
            return False
        # Avoid wiping a remote's skills from an unpopulated hub that has no local skills and
        # has never synced a bundle to this remote; deletions after a prior sync still propagate.
        if (
            bundle.file_count == 0
            and server.id not in self._antigravity_skills_digests
            and hub_antigravity_skills.synced_skills_status(self.path.parent)["digest"] is None
        ):
            return False
        if not force_probe and self._antigravity_skills_digests.get(server.id) == bundle.digest:
            return True
        if not force_probe and server.id in self._antigravity_skills_unsupported:
            return False

        lock = self._antigravity_skills_locks.setdefault(server.id, asyncio.Lock())
        async with lock:
            if self._stopping:
                return False
            current = self.servers.get(server.id, server)
            if not force_probe and self._antigravity_skills_digests.get(current.id) == bundle.digest:
                return True
            if not force_probe and current.id in self._antigravity_skills_unsupported:
                return False
            if self.tunnel_down_on(current.local_port) is not None:
                return False
            headers = {"X-AgentsDock-Token": current.token}
            try:
                status_resp = await self.read_http.get(
                    f"http://127.0.0.1:{current.local_port}/api/admin/antigravity-skills/status",
                    headers=headers,
                    timeout=min(timeout, 8.0),
                )
            except httpx.HTTPError:
                return False
            if status_resp.status_code == 404:
                self._antigravity_skills_unsupported.add(current.id)
                logger.info("remote %s does not support Antigravity Hub skills sync yet", current.name)
                return False
            if status_resp.status_code == 200:
                with suppress(ValueError):
                    remote_status = status_resp.json()
                    if isinstance(remote_status, dict) and remote_status.get("digest") == bundle.digest:
                        self._antigravity_skills_digests[current.id] = bundle.digest
                        self._antigravity_skills_unsupported.discard(current.id)
                        return True
            elif status_resp.status_code in (401, 403):
                return False

            put_headers = {
                **headers,
                "Content-Type": "application/gzip",
                "X-AgentsDock-Skills-Digest": bundle.digest,
            }
            upload_port = self.bulk_port(current)
            try:
                put_resp = await self.http.put(
                    f"http://127.0.0.1:{upload_port}/api/admin/antigravity-skills",
                    headers=put_headers,
                    content=bundle.tarball,
                    timeout=timeout,
                )
            except (httpx.ConnectError, httpx.ConnectTimeout):
                if upload_port == current.local_port or self.tunnel_down_on(current.local_port) is not None:
                    return False
                try:
                    put_resp = await self.http.put(
                        f"http://127.0.0.1:{current.local_port}/api/admin/antigravity-skills",
                        headers=put_headers,
                        content=bundle.tarball,
                        timeout=timeout,
                    )
                except httpx.HTTPError:
                    return False
            except httpx.HTTPError:
                return False
            if put_resp.status_code == 404:
                self._antigravity_skills_unsupported.add(current.id)
                return False
            if put_resp.status_code != 200:
                logger.warning(
                    "Antigravity Hub skills sync to %s returned HTTP %d",
                    current.name, put_resp.status_code,
                )
                return False
            self._antigravity_skills_digests[current.id] = bundle.digest
            self._antigravity_skills_unsupported.discard(current.id)
            logger.info(
                "synced %d Antigravity Hub skills to %s",
                len(bundle.skill_names), current.name,
            )
            return True

    # -- delegated hub --------------------------------------------------------

    def set_provider_auth_source(self, source: Any) -> None:
        """Enable or replace the hub provider-auth issuer live (e.g. after promoting a VM to standalone hub)."""
        self.provider_auth_source = source
        for tunnel in self.tunnels.values():
            tunnel._issue_provider_grant = source
            if (
                source is not None
                and isinstance(tunnel.server, RemoteServer)
                and tunnel.role == "main"
                and tunnel.server.provider_auth_key
                and tunnel._route is not None
                and (tunnel._auth_channel is None or tunnel._auth_channel.done())
            ):
                tunnel._auth_channel = asyncio.create_task(tunnel._serve_provider_auth(tunnel._route))

    def delegated_hub_server(self) -> RemoteServer | None:
        if self.delegated_hub is None:
            return None
        return self.servers.get(self.delegated_hub.remote_id)

    def delegated_hub_identity(self) -> str | None:
        return self._delegated_hub_identity if self.delegated_hub is not None else None

    def delegated_hub_status(self) -> dict[str, Any]:
        vm = self.delegated_hub_server()
        if self.delegated_hub is None or vm is None:
            return {
                "active": False,
                "remote_id": None,
                "remote_name": None,
                "reverse_port": None,
                "proxy_remotes": False,
                "reachable": False,
                "hub_identity": None,
                "provider_auth_mode": None,
                "delegated_remote_count": 0,
            }
        return {
            "active": True,
            "remote_id": vm.id,
            "remote_name": vm.name,
            "reverse_port": self.delegated_hub.reverse_port,
            "proxy_remotes": self.delegated_hub.proxy_remotes,
            "reachable": self._delegated_hub_reachable,
            "hub_identity": self._delegated_hub_identity,
            "provider_auth_mode": self._delegated_hub_provider_auth_mode,
            "delegated_remote_count": len(self._delegated_remotes),
        }

    def effective_list(self) -> list[dict[str, Any]]:
        """Local servers plus non-self remotes hosted by the delegated hub when proxy_remotes is enabled."""
        local_views = self.list()
        if self.delegated_hub is None or not self.delegated_hub.proxy_remotes or self.delegated_hub_server() is None:
            return local_views
        seen = set(self.servers)
        merged = list(local_views)
        for item in self._delegated_remotes:
            remote_id = item.get("id")
            if isinstance(remote_id, str) and remote_id not in seen:
                seen.add(remote_id)
                merged.append(dict(item))
        return merged

    def effective_group_chats_revision(self, local_revision: int) -> int:
        if self.delegated_hub_server() is not None:
            return self._delegated_group_chats_revision
        return local_revision

    def resolve_proxy_target(self, remote_id: str) -> tuple[RemoteServer, str] | None:
        """Resolve where `/api/remote/{remote_id}/...` goes: local direct remote first, else 2-hop via delegated hub."""
        local = self.servers.get(remote_id)
        if local is not None:
            return local, ""
        vm = self.delegated_hub_server()
        if vm is not None and self.delegated_hub is not None and self.delegated_hub.proxy_remotes:
            if any(item.get("id") == remote_id for item in self._delegated_remotes):
                return vm, f"api/remote/{remote_id}/"
        return None

    def _start_delegated_hub_tasks(self) -> None:
        if self._delegated_sync_task is None or self._delegated_sync_task.done():
            self._delegated_sync_task = asyncio.create_task(
                self._sync_delegated_hub_loop(), name="delegated-hub-sync",
            )
        if self._on_delegated_group_event is not None and (
            self._delegated_events_task is None or self._delegated_events_task.done()
        ):
            self._delegated_events_task = asyncio.create_task(
                self._relay_delegated_group_events_loop(), name="delegated-hub-events",
            )

    async def _stop_delegated_hub_tasks(self) -> None:
        tasks = [task for task in (self._delegated_sync_task, self._delegated_events_task) if task is not None]
        self._delegated_sync_task = None
        self._delegated_events_task = None
        for task in tasks:
            task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)

    async def _sync_delegated_hub_loop(self) -> None:
        while not self._stopping and self.delegated_hub is not None:
            with suppress(Exception):
                await self.refresh_delegated_hub(timeout=HEALTH_REQUEST_TIMEOUT)
            await asyncio.sleep(DELEGATED_HUB_SYNC_INTERVAL)

    async def _relay_delegated_group_events_loop(self) -> None:
        backoff = MIN_BACKOFF
        while not self._stopping and self.delegated_hub is not None:
            vm = self.delegated_hub_server()
            if vm is None:
                await asyncio.sleep(2.0)
                continue
            port = self.stream_port(vm)
            if self.tunnel_down_on(port) is not None:
                await asyncio.sleep(backoff)
                backoff = next_backoff(backoff)
                continue
            url = f"ws://127.0.0.1:{port}/api/session-summaries/events"
            try:
                async with websocket_connect(
                    url,
                    additional_headers=[("x-agentsdock-token", vm.token)],
                    subprotocols=["agentsdock-session-summaries-v3"],
                    open_timeout=5,
                    max_size=None,
                ) as upstream:
                    backoff = MIN_BACKOFF
                    async for raw in upstream:
                        if not isinstance(raw, str):
                            continue
                        with suppress(ValueError):
                            event = json.loads(raw)
                            if not isinstance(event, dict):
                                continue
                            event_type = event.get("type")
                            if event_type in ("group_chat_summary", "group_chat_deleted"):
                                rev = event.get("group_chats_revision")
                                if isinstance(rev, int) and rev > self._delegated_group_chats_revision:
                                    self._delegated_group_chats_revision = rev
                                if self._on_delegated_group_event is not None:
                                    result = self._on_delegated_group_event(event)
                                    if asyncio.iscoroutine(result):
                                        await result
            except asyncio.CancelledError:
                raise
            except Exception:
                await asyncio.sleep(backoff)
                backoff = next_backoff(backoff)

    async def refresh_delegated_hub(self, *, timeout: float = 4.0, wake_self: bool = True) -> bool:
        vm = self.delegated_hub_server()
        if vm is None or self.delegated_hub is None:
            self._delegated_hub_reachable = False
            self._delegated_remotes = []
            self._delegated_running_job_id = None
            return False
        if self.tunnel_down_on(vm.local_port) is not None:
            self._delegated_hub_reachable = False
            return False
        was_reachable = self._delegated_hub_reachable
        headers = {"X-AgentsDock-Token": vm.token}
        try:
            health_resp, list_resp = await asyncio.gather(
                self.read_http.get(f"http://127.0.0.1:{vm.local_port}/api/health", headers=headers, timeout=timeout),
                self.read_http.get(f"http://127.0.0.1:{vm.local_port}{ADMIN_PATH}", headers=headers, timeout=timeout),
            )
            if health_resp.status_code != 200 or list_resp.status_code != 200:
                self._delegated_hub_reachable = False
                return False
            health = health_resp.json()
            listing = list_resp.json()
        except (httpx.HTTPError, ValueError):
            self._delegated_hub_reachable = False
            return False

        if isinstance(health, dict):
            identity = health.get("server_identity")
            if isinstance(identity, str) and identity:
                self._delegated_hub_identity = identity
            rev = health.get("group_chats_revision")
            if isinstance(rev, int):
                self._delegated_group_chats_revision = max(self._delegated_group_chats_revision, rev)
            caps = health.get("capabilities")
            rs_cap = caps.get("remote_servers_v1") if isinstance(caps, dict) else None
            mode = (rs_cap.get("provider_auth_mode") if isinstance(rs_cap, dict) else None) or health.get("provider_auth_mode")
            if isinstance(mode, str):
                self._delegated_hub_provider_auth_mode = mode

        local_identity = self._local_server_identity() if self._local_server_identity is not None else None
        reverse_port = self.delegated_hub.reverse_port
        raw_servers = listing.get("servers") if isinstance(listing, dict) else None
        filtered: list[dict[str, Any]] = []
        self_entry: dict[str, Any] | None = None
        if isinstance(raw_servers, list):
            for entry in raw_servers:
                if not isinstance(entry, dict):
                    continue
                entry_id = entry.get("id")
                if not isinstance(entry_id, str) or entry_id == vm.id:
                    continue
                # Never re-expose this gateway machine as a remote of itself.
                if local_identity and entry.get("peer_server_identity") == local_identity:
                    self_entry = entry
                    continue
                if entry.get("transport") == "loopback" and reverse_port is not None and entry.get("local_port") == reverse_port:
                    self_entry = self_entry or entry
                    continue
                copy = dict(entry)
                copy["proxy_path"] = f"{PROXY_PREFIX}/{entry_id}"
                copy["delegated_via"] = vm.id
                filtered.append(copy)
        self._delegated_remotes = filtered
        self._delegated_running_job_id = listing.get("running_job_id") if isinstance(listing, dict) else None
        self._delegated_hub_reachable = True
        self._delegated_synced_once = True
        if wake_self and not was_reachable and self_entry is not None and reverse_port is not None:
            # Notify VM after wake/reconnect so its mail relay resets backoff and drains queued DMs immediately.
            local_token = self._local_agent_token() if self._local_agent_token is not None else ""
            local_port = self._local_server_port() if self._local_server_port is not None else 0
            if local_token and local_port and local_identity:
                with suppress(Exception):
                    await self.http.post(
                        f"http://127.0.0.1:{vm.local_port}{ADMIN_PATH}",
                        headers={"X-AgentsDock-Token": vm.token, "Content-Type": "application/json"},
                        json={
                            "name": str(self_entry.get("name") or ""),
                            "ssh_host": str(self_entry.get("ssh_host") or "reverse-gateway"),
                            "install_dir": str(self_entry.get("install_dir") or self.path.parent),
                            "remote_port": local_port,
                            "local_port": reverse_port,
                            "token": local_token,
                            "transport": "loopback",
                            "peer_server_identity": local_identity,
                        },
                        timeout=timeout,
                    )
        self.schedule_antigravity_skills_sync(vm, force_probe=not was_reachable)
        return True

    async def sync_provider_auth_to_delegated_hub(
        self,
        *,
        remote_id: str | None = None,
        promote_standalone_hub: bool = True,
    ) -> dict[str, Any]:
        target_id = remote_id or (self.delegated_hub.remote_id if self.delegated_hub is not None else None)
        if not target_id:
            raise HTTPException(status_code=400, detail="No delegated hub is configured.")
        vm = self.servers.get(target_id)
        if vm is None:
            raise HTTPException(status_code=404, detail="Unknown remote server.")
        if vm.transport == "loopback":
            raise HTTPException(status_code=400, detail="Cannot sync hub credentials to a loopback reverse-tunnel spoke.")
        if self._export_provider_auth is None:
            raise HTTPException(status_code=501, detail="Provider auth export is not enabled on this server.")
        bundle = await self._export_provider_auth()
        payload = {**bundle, "promote_standalone_hub": promote_standalone_hub}
        try:
            response = await self.http.post(
                f"http://127.0.0.1:{vm.local_port}/api/admin/provider-auth/import",
                headers={"X-AgentsDock-Token": vm.token, "Content-Type": "application/json"},
                json=payload,
                timeout=DELEGATED_HUB_REQUEST_TIMEOUT,
            )
        except httpx.HTTPError as exc:
            raise HTTPException(status_code=502, detail=f"Could not reach {vm.name} to sync provider auth: {exc}") from None
        if response.status_code != 200:
            detail = response.text[:300]
            with suppress(ValueError):
                parsed = response.json()
                if isinstance(parsed, dict) and parsed.get("detail"):
                    detail = str(parsed["detail"])
            raise HTTPException(
                status_code=502 if response.status_code >= 500 else response.status_code,
                detail=f"{vm.name} rejected provider auth sync: {detail}",
            )
        data = response.json() if response.content else {}
        await self.sync_antigravity_skills(vm, force_probe=True, timeout=30.0)
        if self.delegated_hub is not None and self.delegated_hub.remote_id == vm.id:
            await self.refresh_delegated_hub(timeout=4.0)
        return {
            "remote_id": vm.id,
            "remote_name": vm.name,
            "synced": data.get("synced", []),
            "skipped": data.get("skipped", []),
            "promoted_standalone_hub": bool(data.get("promoted_standalone_hub", False)),
        }

    async def _restart_tunnels_for(self, server: RemoteServer) -> None:
        """Stop any running tunnels for ``server`` before starting replacements so local_port is released first."""
        if server.transport == "loopback" or not self.manage_tunnels:
            self._ensure_tunnel(server)
            return
        desired_reverse = self._desired_reverse_forward(server)
        current = self.tunnels.get(server.id)
        if current is not None and current.server == server and current.reverse_forward == desired_reverse:
            return
        stale = [
            tunnel for tunnel in (
                self.tunnels.pop(server.id, None),
                self.bulk_tunnels.pop(server.id, None),
                self.stream_tunnels.pop(server.id, None),
                self.surface_tunnels.pop(server.id, None),
            )
            if tunnel is not None
        ]
        if stale:
            await asyncio.gather(*(tunnel.stop() for tunnel in stale), return_exceptions=True)
        self._ensure_tunnel(server)
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and not self._stopping:
            try:
                _reader, writer = await asyncio.wait_for(
                    asyncio.open_connection("127.0.0.1", server.local_port),
                    timeout=0.5,
                )
                writer.close()
                with suppress(Exception):
                    await writer.wait_closed()
                break
            except (OSError, asyncio.TimeoutError):
                await asyncio.sleep(0.05)

    async def configure_delegated_hub(self, request: DelegatedHubUpdateRequest) -> dict[str, Any]:
        vm = self.servers.get(request.remote_id)
        if vm is None:
            raise HTTPException(status_code=404, detail="Unknown remote server.")
        if vm.transport == "loopback":
            raise HTTPException(status_code=400, detail="Cannot delegate the hub to a loopback spoke.")

        health = await self.probe_health(vm)
        if health is None:
            raise HTTPException(status_code=502, detail=f"Remote server {vm.name} is unreachable.")
        capabilities = health.get("capabilities") if isinstance(health, dict) else None
        if isinstance(capabilities, dict) and not capabilities.get("remote_servers_v1"):
            raise HTTPException(status_code=400, detail=f"{vm.name} does not support Hub remote-server management.")

        auth_sync_result: dict[str, Any] | None = None
        if request.sync_auth:
            auth_sync_result = await self.sync_provider_auth_to_delegated_hub(
                remote_id=vm.id,
                promote_standalone_hub=True,
            )

        reverse_port = request.reverse_port if request.reverse_port is not None else (
            self.delegated_hub.reverse_port
            if self.delegated_hub is not None and self.delegated_hub.remote_id == vm.id and self.delegated_hub.reverse_port is not None
            else DEFAULT_DELEGATED_REVERSE_PORT
        )

        previous_config = self.delegated_hub
        previous_vm = self.delegated_hub_server()
        new_config = DelegatedHubConfig(
            remote_id=vm.id,
            reverse_port=reverse_port,
            proxy_remotes=request.proxy_remotes,
        )
        # Bring up the reverse tunnel before self-registration so VM's immediate relay probe reaches us at once.
        self.delegated_hub = new_config
        await self._restart_tunnels_for(vm)

        registered_self: dict[str, Any] | None = None
        if request.register_self:
            local_token = self._local_agent_token() if self._local_agent_token is not None else ""
            local_port = self._local_server_port() if self._local_server_port is not None else 0
            local_identity = self._local_server_identity() if self._local_server_identity is not None else None
            if not local_token or not local_port:
                self.delegated_hub = previous_config
                await self._restart_tunnels_for(vm)
                raise HTTPException(status_code=500, detail="Local server token or port is unavailable for self-registration.")
            host_label = re.sub(r"[^A-Za-z0-9._-]", "-", socket.gethostname() or "gateway")[:48] or "gateway"
            self_name = (request.self_name or (self._local_server_name() if self._local_server_name else "") or host_label).strip()
            body = {
                "name": self_name,
                "ssh_host": f"reverse-{host_label}",
                "install_dir": str(self.path.parent),
                "remote_port": local_port,
                "local_port": reverse_port,
                "token": local_token,
                "transport": "loopback",
                "peer_server_identity": local_identity,
            }
            try:
                reg = await self.http.post(
                    f"http://127.0.0.1:{vm.local_port}{ADMIN_PATH}",
                    headers={"X-AgentsDock-Token": vm.token, "Content-Type": "application/json"},
                    json=body,
                    timeout=DELEGATED_HUB_REQUEST_TIMEOUT,
                )
            except httpx.HTTPError as exc:
                self.delegated_hub = previous_config
                await self._restart_tunnels_for(vm)
                raise HTTPException(status_code=502, detail=f"Could not register this server on {vm.name}: {exc}") from None
            if reg.status_code not in (200, 201):
                self.delegated_hub = previous_config
                await self._restart_tunnels_for(vm)
                detail = reg.text[:300]
                with suppress(ValueError):
                    parsed = reg.json()
                    if isinstance(parsed, dict) and parsed.get("detail"):
                        detail = str(parsed["detail"])
                raise HTTPException(status_code=502, detail=f"{vm.name} rejected reverse-spoke registration: {detail}")
            with suppress(ValueError):
                registered_self = reg.json()

        save_delegated_hub(self.delegated_hub_path, self.delegated_hub)
        if previous_vm is not None and previous_vm.id != vm.id:
            await self._restart_tunnels_for(previous_vm)
        self._start_delegated_hub_tasks()
        await self.refresh_delegated_hub(timeout=4.0, wake_self=False)
        return {
            "delegated_hub": self.delegated_hub_status(),
            "registered_self": registered_self,
            "auth_sync": auth_sync_result,
        }

    async def clear_delegated_hub(self) -> dict[str, Any]:
        previous_vm = self.delegated_hub_server()
        self.delegated_hub = None
        self._delegated_remotes = []
        self._delegated_hub_identity = None
        self._delegated_hub_provider_auth_mode = None
        self._delegated_group_chats_revision = 0
        self._delegated_running_job_id = None
        self._delegated_hub_reachable = False
        self._delegated_synced_once = False
        save_delegated_hub(self.delegated_hub_path, None)
        await self._stop_delegated_hub_tasks()
        if previous_vm is not None:
            await self._restart_tunnels_for(previous_vm)
        return {"delegated_hub": self.delegated_hub_status()}

    async def forward_delegated_http(
        self,
        request: Request | None,
        path: str,
        *,
        method: str | None = None,
        query: str | None = None,
        json_body: Any = None,
        timeout: float | None = None,
    ) -> Response:
        vm = self.delegated_hub_server()
        if vm is None:
            return JSONResponse({"detail": "Delegated hub is not configured."}, status_code=503)
        req_method = (method or (request.method if request is not None else "GET")).upper()
        req_query = (request.url.query if request is not None else "") if query is None else query
        # Strip any client query token before forwarding server-to-server with vm.token.
        if req_query:
            req_query = "&".join(
                part for part in req_query.split("&") if part and part.partition("=")[0].lower() != "token"
            )
        target_url = f"http://127.0.0.1:{vm.local_port}/{path.lstrip('/')}" + (f"?{req_query}" if req_query else "")
        # Native server-to-server headers only: never pass browser Origin/Sec-Fetch/Cookie or client token.
        headers: dict[str, str] = {"X-AgentsDock-Token": vm.token}
        if request is not None:
            for passthrough in ("accept", "accept-encoding", "content-type"):
                val = request.headers.get(passthrough)
                if val:
                    headers[passthrough] = val
        http = self.read_http if req_method in ("GET", "HEAD") else self.http
        kwargs: dict[str, Any] = {"headers": headers, "timeout": timeout or DELEGATED_HUB_REQUEST_TIMEOUT}
        if json_body is not None:
            headers["content-type"] = "application/json"
            kwargs["json"] = json_body
        elif request is not None and req_method not in ("GET", "HEAD"):
            body = await request.body()
            if body:
                kwargs["content"] = body
        try:
            upstream = await http.request(req_method, target_url, **kwargs)
        except (httpx.ConnectError, httpx.ConnectTimeout):
            return JSONResponse({"detail": f"Delegated hub {vm.name} is unreachable."}, status_code=502)
        except httpx.TimeoutException:
            return JSONResponse({"detail": f"Delegated hub {vm.name} timed out."}, status_code=504)
        except httpx.HTTPError as exc:
            return JSONResponse({"detail": f"Delegated hub error: {exc}"}, status_code=502)
        response = Response(content=upstream.content, status_code=upstream.status_code)
        response.raw_headers = [
            (name.encode("latin-1"), value.encode("latin-1"))
            for name, value in downstream_headers(upstream.headers)
        ]
        return response

    async def bridge_delegated_ws(self, ws: WebSocket, path: str) -> None:
        vm = self.delegated_hub_server()
        if vm is None:
            await ws.close(code=1011, reason="delegated hub unavailable")
            return
        query = raw_query_string(ws.scope, ws.url.query)
        if query:
            query = "&".join(
                part for part in query.split("&") if part and part.partition("=")[0].lower() != "token"
            )
        protocols, echo = upstream_ws_protocols(offered_protocols(ws), vm.token)
        headers = [("x-agentsdock-token", vm.token)]
        port = self.stream_port(vm)
        if self.tunnel_down_on(port) is not None:
            await ws.close(code=1011, reason="delegated hub unreachable")
            return

        async def connect_upstream(target_port: int):
            target_url = f"ws://127.0.0.1:{target_port}/{path.lstrip('/')}" + (f"?{query}" if query else "")
            has_main_fallback = target_port != vm.local_port and self.tunnel_down_on(vm.local_port) is None
            return await websocket_connect(
                target_url,
                additional_headers=headers,
                subprotocols=protocols or None,
                max_size=None,
                open_timeout=5 if has_main_fallback else 10,
            )

        try:
            upstream = await connect_upstream(port)
        except websockets.exceptions.InvalidStatus as exc:
            await ws.close(code=1008 if exc.response.status_code in (401, 403) else 1011, reason=f"delegated hub returned {exc.response.status_code}")
            return
        except (OSError, asyncio.TimeoutError, websockets.exceptions.WebSocketException):
            if port != vm.local_port and self.tunnel_down_on(vm.local_port) is None:
                try:
                    upstream = await connect_upstream(vm.local_port)
                except Exception:
                    await ws.close(code=1011, reason="delegated hub unreachable")
                    return
            else:
                await ws.close(code=1011, reason="delegated hub unreachable")
                return
        selected = upstream.subprotocol
        try:
            await ws.accept(subprotocol=echo if (echo and selected and selected.startswith(TOKEN_SUBPROTOCOL_PREFIX)) else selected)
        except (RuntimeError, WebSocketDisconnect):
            with suppress(Exception):
                await upstream.close()
            return

        async def pump_down() -> None:
            async for message in upstream:
                if isinstance(message, bytes):
                    await ws.send_bytes(message)
                else:
                    await ws.send_text(message)

        async def pump_up() -> None:
            while True:
                frame = await ws.receive()
                if frame["type"] == "websocket.disconnect":
                    return
                if frame.get("bytes") is not None:
                    await upstream.send(frame["bytes"])
                elif frame.get("text") is not None:
                    await upstream.send(frame["text"])

        down = asyncio.create_task(pump_down())
        up = asyncio.create_task(pump_up())
        try:
            done, pending = await asyncio.wait({down, up}, return_when=asyncio.FIRST_COMPLETED)
            for task in pending:
                task.cancel()
            await asyncio.gather(*pending, return_exceptions=True)
            for task in done:
                with suppress(WebSocketDisconnect, websockets.exceptions.ConnectionClosed, RuntimeError):
                    task.result()
        finally:
            with suppress(Exception):
                await upstream.close()
            with suppress(Exception):
                await ws.close()


def capability(manager: RemoteServerManager) -> dict[str, Any]:
    listed = manager.effective_list()
    result: dict[str, Any] = {
        "available": True,
        "required": False,
        "version": 1,
        "proxy_prefix": PROXY_PREFIX,
        "admin_path": ADMIN_PATH,
        "ssh_available": shutil.which("ssh") is not None or Path("/usr/bin/ssh").exists(),
        # Registry order: a client reconciles when this changes, which a reorder elsewhere does without changing the count.
        "ids": [item["id"] for item in listed],
        # Likewise for a remote hidden or shown from another client.
        "hidden": [item["id"] for item in listed if item.get("hidden")],
        # And for a remote renamed from another client: every client shows the hub's name.
        "names": [item["name"] for item in listed],
        # POST update-all takes hub_first (see UpdateAllRequest): an app words its question by it, and the
        # desktop app, which restarts the hub itself for a hub without it, leaves the whole job to this one.
        "update_all_hub_first": True,
        "provider_auth_mode": "standalone" if manager.provider_auth_source is not None else "remote",
    }
    if manager.delegated_hub_server() is not None:
        result["delegated_hub"] = manager.delegated_hub_status()
    return result


# --- routes ---------------------------------------------------------------------


def register_remote_server_routes(
    app: FastAPI,
    *,
    manager: RemoteServerManager,
    authorize_admin: Callable[[Request], None],
    websocket_authorized: Callable[[WebSocket], bool],
    hub_running_chat_count: Callable[[], int],
    hub_update_cli: Callable[[str], Awaitable[tuple[str, bool]]],
    hub_restart: Callable[..., Awaitable[str | None]],
    hub_restart_blockers: Callable[[], Awaitable[dict[str, Any]]] | None = None,
    # agent_server imports this module, so its GzipWhenAcceptedRoute is passed in for the two reads clients
    # repeat; the default leaves them plain (tests).
    gzip_route: type[APIRoute] = APIRoute,
    proxy_authorized: Callable[[Request], bool] | None = None,
    port_tunnel_websocket_authorized: Callable[[WebSocket], bool] | None = None,
    on_server_added: Callable[[str], None] | None = None,
    on_server_removed: Callable[[str], None] | None = None,
) -> None:
    async def remote_servers_list(request: Request) -> dict[str, Any]:
        authorize_admin(request)
        if manager.delegated_hub_server() is not None and manager.delegated_hub is not None and manager.delegated_hub.proxy_remotes:
            # Never stall local Manage Servers when the delegated hub is offline.
            await manager.refresh_delegated_hub(timeout=1.5 if manager._delegated_synced_once else 2.5)
        # running_job_id: a client that opens its server list while a deploy or an update-all runs (started on
        # another device, or before the app restarted) follows it through the deploy status route.
        running = next((job.job_id for job in manager.jobs.values() if job.task is not None and not job.task.done()), None)
        if running is None and manager.delegated_hub_server() is not None:
            running = manager._delegated_running_job_id
        return {
            "servers": manager.effective_list(),
            "running_job_id": running,
            "delegated_hub": manager.delegated_hub_status(),
        }

    # 377 requests in a day on a running hub, 2.5 KB of JSON each with seven servers, 0.7 KB gzipped (2026-11-13).
    app.router.add_api_route(ADMIN_PATH, remote_servers_list, methods=["GET"], route_class_override=gzip_route)

    @app.post(ADMIN_PATH, status_code=201)
    async def remote_servers_add(request: Request, body: RemoteServerCreate) -> dict[str, Any]:
        authorize_admin(request)
        server = await manager.add(body)
        if on_server_added is not None:
            on_server_added(server.id)
        return public_view(server, manager.tunnel_status(server.id))

    @app.get(f"{ADMIN_PATH}/delegated-hub")
    async def remote_servers_delegated_hub_get(request: Request) -> dict[str, Any]:
        authorize_admin(request)
        if manager.delegated_hub_server() is not None:
            await manager.refresh_delegated_hub(timeout=3.0)
        return {"delegated_hub": manager.delegated_hub_status()}

    @app.put(f"{ADMIN_PATH}/delegated-hub")
    async def remote_servers_delegated_hub_set(request: Request, body: DelegatedHubUpdateRequest) -> dict[str, Any]:
        authorize_admin(request)
        return await manager.configure_delegated_hub(body)

    @app.delete(f"{ADMIN_PATH}/delegated-hub")
    async def remote_servers_delegated_hub_clear(request: Request) -> dict[str, Any]:
        authorize_admin(request)
        return await manager.clear_delegated_hub()

    @app.post(f"{ADMIN_PATH}/delegated-hub/sync-auth")
    async def remote_servers_delegated_hub_sync_auth(
        request: Request,
        body: DelegatedHubSyncAuthRequest | None = None,
    ) -> dict[str, Any]:
        authorize_admin(request)
        return await manager.sync_provider_auth_to_delegated_hub(
            remote_id=body.remote_id if body is not None else None,
            promote_standalone_hub=body.promote_standalone_hub if body is not None else True,
        )

    @app.put(f"{ADMIN_PATH}/order", status_code=204)
    async def remote_servers_reorder(request: Request, body: RemoteServerOrder) -> Response:
        authorize_admin(request)
        manager.reorder(body.ids)
        if manager.delegated_hub_server() is not None and manager.delegated_hub is not None and manager.delegated_hub.proxy_remotes:
            delegated_resp = await manager.forward_delegated_http(request, f"{ADMIN_PATH}/order", json_body={"ids": body.ids})
            if delegated_resp.status_code >= 400:
                return delegated_resp
            await manager.refresh_delegated_hub(timeout=3.0)
        return Response(status_code=204)

    @app.post(f"{ADMIN_PATH}/deploy", status_code=202)
    async def remote_servers_deploy(request: Request, body: RemoteDeployRequest) -> Response:
        authorize_admin(request)
        if manager.delegated_hub_server() is not None and manager.delegated_hub is not None and manager.delegated_hub.proxy_remotes:
            return await manager.forward_delegated_http(request, f"{ADMIN_PATH}/deploy", json_body=body.model_dump())
        return JSONResponse({"job_id": manager.start_deploy(body).job_id}, status_code=202)

    @app.post(f"{ADMIN_PATH}/attach")
    async def remote_servers_attach(request: Request) -> None:
        # Desktop 142 and Android 86 still offer Attach; desktop mirror mode replaced it (2026-11-11).
        # Remove this route once the Android app drops that choice.
        authorize_admin(request)
        raise HTTPException(status_code=410, detail="Attaching an existing server was removed. Deploy the server from this hub instead.")

    async def remote_servers_deploy_status(request: Request, job_id: str) -> Any:
        authorize_admin(request)
        job = manager.job(job_id)
        if job is None:
            if manager.delegated_hub_server() is not None:
                resp = await manager.forward_delegated_http(request, f"{ADMIN_PATH}/deploy/{quote(job_id, safe='')}")
                if resp.status_code == 200:
                    with suppress(ValueError):
                        payload = json.loads(resp.body)
                        if isinstance(payload, dict) and payload.get("done"):
                            await manager.refresh_delegated_hub(timeout=3.0)
                return resp
            raise HTTPException(status_code=404, detail="Unknown deployment job.")
        return job.view(manager.tunnel_status(job.server.id) if job.server else None)

    # 598 requests in a day on a running hub: a client repeats it while a deploy runs, and each answer carries the
    # whole log, 12.6 KB of JSON for a finished deploy, 1.6 KB gzipped (2026-11-13).
    app.router.add_api_route(f"{ADMIN_PATH}/deploy/{{job_id}}", remote_servers_deploy_status, methods=["GET"],
                             route_class_override=gzip_route)

    @app.post(f"{ADMIN_PATH}/deploy/{{job_id}}/cancel")
    async def remote_servers_deploy_cancel(request: Request, job_id: str) -> Any:
        authorize_admin(request)
        if manager.job(job_id) is None:
            if manager.delegated_hub_server() is not None:
                return await manager.forward_delegated_http(request, f"{ADMIN_PATH}/deploy/{quote(job_id, safe='')}/cancel")
            raise HTTPException(status_code=404, detail="Unknown deployment job.")
        return {"cancelled": manager.cancel_job(job_id)}

    @app.post(f"{ADMIN_PATH}/update-all")
    async def remote_servers_update_all(request: Request, body: UpdateAllRequest) -> Response:
        """Restart the hub, redeploy every remote, update the CLIs everywhere. Without force, the servers it would interrupt stop it."""
        authorize_admin(request)
        if manager.delegated_hub_server() is not None and manager.delegated_hub is not None and manager.delegated_hub.proxy_remotes:
            return await manager.forward_delegated_http(
                request,
                f"{ADMIN_PATH}/update-all",
                json_body=body.model_dump(),
                timeout=max(DELEGATED_HUB_REQUEST_TIMEOUT, HEALTH_REQUEST_TIMEOUT + 15.0),
            )
        if not body.force:
            hub_blockers = await hub_restart_blockers() if hub_restart_blockers is not None else None
            running = await manager.servers_with_running_chats(hub_running_chat_count(), hub_blockers=hub_blockers)
            if running:
                return JSONResponse({"running": running})
        job = manager.start_update_all(hub_update_cli=hub_update_cli, hub_restart=hub_restart, force=body.force, hub_first=body.hub_first)
        return JSONResponse({"job_id": job.job_id}, status_code=202)

    @app.post(f"{ADMIN_PATH}/hub/restart", status_code=202)
    async def remote_servers_restart_hub(request: Request) -> dict[str, Any]:
        """Restart this hub through launchd: a desktop mirroring it from another Mac cannot run launchctl here."""
        authorize_admin(request)
        # Two Macs can manage this hub: a restart would end a deploy the other one started.
        job = await manager.request_hub_restart(hub_restart)
        return {"restarting": True, **({"job_id": job.job_id} if job is not None else {})}

    @app.post(f"{ADMIN_PATH}/{{remote_id}}/redeploy", status_code=202)
    async def remote_servers_redeploy(request: Request, remote_id: str, body: RedeployRequest | None = None) -> Any:
        authorize_admin(request)
        if manager.get(remote_id) is None and manager.delegated_hub_server() is not None and manager.delegated_hub is not None and manager.delegated_hub.proxy_remotes:
            return await manager.forward_delegated_http(
                request,
                f"{ADMIN_PATH}/{quote(remote_id, safe='')}/redeploy",
                json_body=body.model_dump() if body is not None else {},
            )
        # No body: a client from before the field, which gets the wait for running chats as before.
        return {"job_id": manager.start_deploy(None, redeploy_id=remote_id, force=body is not None and body.force).job_id}

    @app.patch(f"{ADMIN_PATH}/{{remote_id}}")
    async def remote_servers_update(request: Request, remote_id: str, body: RemoteServerUpdate) -> Any:
        authorize_admin(request)
        if manager.get(remote_id) is None and manager.delegated_hub_server() is not None and manager.delegated_hub is not None and manager.delegated_hub.proxy_remotes:
            resp = await manager.forward_delegated_http(
                request,
                f"{ADMIN_PATH}/{quote(remote_id, safe='')}",
                json_body=body.model_dump(exclude_none=True),
            )
            if resp.status_code < 400:
                await manager.refresh_delegated_hub(timeout=3.0)
            return resp
        server, job = manager.update(remote_id, body)
        return {"server": public_view(server, manager.tunnel_status(remote_id)), "job_id": job.job_id if job else None}

    @app.get(f"{ADMIN_PATH}/{{remote_id}}/status")
    async def remote_servers_status(request: Request, remote_id: str) -> Any:
        authorize_admin(request)
        server = manager.get(remote_id)
        if server is None:
            if manager.delegated_hub_server() is not None and manager.delegated_hub is not None and manager.delegated_hub.proxy_remotes:
                return await manager.forward_delegated_http(
                    request,
                    f"{ADMIN_PATH}/{quote(remote_id, safe='')}/status",
                    timeout=max(DELEGATED_HUB_REQUEST_TIMEOUT, HEALTH_REQUEST_TIMEOUT + 5.0),
                )
            raise HTTPException(status_code=404, detail="Unknown remote server.")
        health = await manager.probe_health(server)
        # deploy_waits: what a client asks the user about before a Redeploy (None: the server did not answer).
        return {"server": public_view(server, manager.tunnel_status(remote_id)), "tunnel": manager.tunnel_status(remote_id), "health": health,
                "deploy_waits": deploy_waits(health) if health is not None else None}

    @app.delete(f"{ADMIN_PATH}/{{remote_id}}", status_code=204)
    async def remote_servers_remove(request: Request, remote_id: str) -> Response:
        authorize_admin(request)
        if manager.get(remote_id) is None and manager.delegated_hub_server() is not None and manager.delegated_hub is not None and manager.delegated_hub.proxy_remotes:
            resp = await manager.forward_delegated_http(request, f"{ADMIN_PATH}/{quote(remote_id, safe='')}")
            if resp.status_code < 400:
                await manager.refresh_delegated_hub(timeout=3.0)
                if on_server_removed is not None:
                    on_server_removed(remote_id)
            return resp
        await manager.remove(remote_id)
        if on_server_removed is not None:
            on_server_removed(remote_id)
        return Response(status_code=204)

    # OPTIONS is deliberately absent: the hub middleware lets OPTIONS through unauthenticated.
    @app.api_route(f"{PROXY_PREFIX}/{{remote_id}}/{{path:path}}", methods=["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"], include_in_schema=False)
    async def remote_servers_proxy_http(request: Request, remote_id: str, path: str) -> Response:
        if proxy_authorized is not None and not proxy_authorized(request):
            return JSONResponse({"detail": "unauthorized"}, status_code=401)
        resolved = manager.resolve_proxy_target(remote_id)
        if (
            resolved is None
            and manager.delegated_hub_server() is not None
            and manager.delegated_hub is not None
            and manager.delegated_hub.proxy_remotes
            and not manager._delegated_synced_once
        ):
            await manager.refresh_delegated_hub(timeout=3.0)
            resolved = manager.resolve_proxy_target(remote_id)
        if resolved is None:
            return JSONResponse({"detail": {"code": "remote_not_found", "remote_id": remote_id}}, status_code=404)
        server, upstream_prefix = resolved
        encoded_path = raw_proxy_path(request.scope, remote_id, path)
        upstream_path = f"{upstream_prefix}{encoded_path}"
        if request.method == "POST" and re.fullmatch(
            r"api/(?:sessions/[^/]+/(?:turns|send-now|rewind|side-questions|side-chat(?:/rewind)?|queue/[^/]+/run-now|canvases/[^/]+/comments(?:/[^/]+/messages)?)|jobs/[^/]+/run)",
            encoded_path,
        ):
            await manager.sync_antigravity_skills(server, timeout=10.0)
        headers = upstream_headers(request.scope.get("headers", []), server.token)
        query = swap_token_query(raw_query_string(request.scope, request.url.query), server.token)
        bulk = ((request.method == "POST" and UPLOAD_PATH_RE.fullmatch(encoded_path) is not None)
                or (request.method == "GET" and DOWNLOAD_PATH_RE.fullmatch(encoded_path) is not None))
        port = manager.bulk_port(server) if bulk else server.local_port
        has_body = request.method not in ("GET", "HEAD") and (
            request.headers.get("content-length") not in (None, "0") or "transfer-encoding" in request.headers
        )
        body_sent = asyncio.Event()
        if not has_body:
            body_sent.set()
        body_started = False

        async def client_left() -> None:
            # The body owns the receive channel until it has gone upstream.
            await body_sent.wait()
            while (await request.receive())["type"] != "http.disconnect":
                pass

        read = request.method in ("GET", "HEAD")
        http = manager.read_http if read else manager.http

        def build_upstream_request(target_port: int) -> httpx.Request:
            target_url = f"http://127.0.0.1:{target_port}/{upstream_path}" + (f"?{query}" if query else "")
            content = None
            if has_body:
                async def body() -> AsyncIterator[bytes]:
                    nonlocal body_started
                    body_started = True
                    async for chunk in request.stream():
                        yield chunk
                    body_sent.set()
                content = body()
            return http.build_request(request.method, target_url, headers=headers, content=content)

        async def send() -> httpx.Response:
            nonlocal port
            upstream_request = build_upstream_request(port)
            try:
                return await http.send(upstream_request, stream=True)
            except (httpx.ConnectError, httpx.ConnectTimeout) as exc:
                # A freshly started bulk tunnel may not have bound its local port yet, or may have
                # exited right after bulk_port() checked it. Before any body bytes are pulled from
                # the client, fall back once to main when main itself is not down.
                if port == server.local_port or body_started or manager.tunnel_down_on(server.local_port) is not None:
                    raise
                logger.info(
                    "remote %s bulk tunnel unavailable for %s /%s (%s); falling back to main",
                    remote_id, request.method, encoded_path, exc,
                )
                port = server.local_port
                return await http.send(build_upstream_request(port), stream=True)
            except (httpx.RemoteProtocolError, httpx.ReadError, httpx.WriteError) as exc:
                if not read:
                    raise  # the remote may have acted on a write
                if port != server.local_port and manager.tunnel_down_on(server.local_port) is None:
                    logger.info(
                        "remote %s bulk tunnel dropped %s /%s (%s); retrying on main",
                        remote_id, request.method, encoded_path, exc or exc.__class__.__name__,
                    )
                    port = server.local_port
                    return await http.send(build_upstream_request(port), stream=True)
                if not isinstance(exc, httpx.RemoteProtocolError):
                    raise
                # The connection closed before any response arrived. On a kept connection the remote
                # dropped it as the request went out: its server predates SERVER_KEEPALIVE_SECONDS
                # (uvicorn's default 5 s), or the previous response spent more than
                # SERVER_KEEPALIVE_SECONDS - READ_KEEPALIVE_SECONDS on the forward. A read changes
                # nothing on the remote, so it is sent again, once.
                logger.info("remote %s closed the connection under %s /%s (%s); sending the read again", remote_id, request.method, encoded_path, exc)
                return await http.send(upstream_request, stream=True)

        # The upstream request lives only as long as its client. The read timeout is
        # None, so a remote that accepts and never answers (a frozen server behind its
        # ssh forward) would otherwise pin one hub socket per abandoned request.
        sending = asyncio.ensure_future(send())
        leaving = asyncio.ensure_future(client_left())
        try:
            await asyncio.wait((sending, leaving), return_when=asyncio.FIRST_COMPLETED)
        finally:
            leaving.cancel()
            answered = sending.done()
            if not answered:
                sending.cancel()  # closes its upstream connection
        if not answered:
            return Response(status_code=499)
        try:
            upstream = sending.result()
        except ClientDisconnect:
            # The client dropped its own request body mid-way (the desktop abandons an
            # upload whose chat closed). Nobody is left to receive an answer; 499 is
            # nginx's code for a client that closed its request.
            return Response(status_code=499)
        except (httpx.ConnectError, httpx.ConnectTimeout) as exc:
            return JSONResponse(
                {"detail": {"code": "remote_unreachable", "remote_id": remote_id, "tunnel": manager.tunnel_status(server.id, bulk=port != server.local_port), "message": str(exc) or "connection failed"}},
                status_code=502,
            )
        except httpx.ReadTimeout as exc:
            return JSONResponse({"detail": {"code": "remote_timeout", "remote_id": remote_id, "message": str(exc) or "timeout"}}, status_code=504)
        except httpx.HTTPError as exc:
            return JSONResponse({"detail": {"code": "remote_proxy_error", "remote_id": remote_id, "message": str(exc) or exc.__class__.__name__}}, status_code=502)
        if upstream.status_code == 401 and has_upstream_credential(headers, query):
            # The client already passed hub auth and sent credentials swapped to server.token.
            # When /api/health also rejects server.token, return 502 so clients do not treat a
            # hub-to-remote credential mismatch as an invalid hub token; route-specific 401s
            # still pass through.
            health_route = not upstream_prefix and request.method == "GET" and encoded_path == "api/health"
            try:
                mismatch = health_route or await manager.remote_token_rejected(server, port=port)
            except BaseException:
                await upstream.aclose()
                raise
            if mismatch:
                if health_route:
                    manager.mark_auth_mismatch(server)
                await upstream.aclose()
                return JSONResponse(
                    {"detail": {"code": "remote_auth_mismatch", "remote_id": remote_id, "message": REMOTE_AUTH_MISMATCH_MESSAGE}},
                    status_code=502,
                )
        elif upstream.status_code == 200 and not upstream_prefix and request.method == "GET" and encoded_path == "api/health":
            manager.clear_auth_mismatch(server.id)
        response = StreamingResponse(upstream.aiter_raw(), status_code=upstream.status_code, background=BackgroundTask(upstream.aclose))
        response.raw_headers = [(name.encode("latin-1"), value.encode("latin-1")) for name, value in downstream_headers(upstream.headers)]
        return response

    @app.websocket(f"{PROXY_PREFIX}/{{remote_id}}/{{path:path}}")
    async def remote_servers_proxy_ws(ws: WebSocket, remote_id: str, path: str) -> None:
        encoded_path = raw_proxy_path(ws.scope, remote_id, path)
        decoded_path = unquote(encoded_path).lstrip("/")
        port_tunnel = (
            PORT_TUNNEL_PATH_RE.fullmatch(encoded_path) is not None
            or PORT_TUNNEL_PATH_RE.fullmatch(decoded_path) is not None
        )
        if port_tunnel and port_tunnel_websocket_authorized is not None:
            if not port_tunnel_websocket_authorized(ws):
                await ws.close(code=4401)
                return
        elif not websocket_authorized(ws):
            await ws.close(code=1008)
            return
        resolved = manager.resolve_proxy_target(remote_id)
        if (
            resolved is None
            and manager.delegated_hub_server() is not None
            and manager.delegated_hub is not None
            and manager.delegated_hub.proxy_remotes
            and not manager._delegated_synced_once
        ):
            await manager.refresh_delegated_hub(timeout=3.0)
            resolved = manager.resolve_proxy_target(remote_id)
        if resolved is None:
            await ws.close(code=1008, reason="unknown remote server")
            return
        server, upstream_prefix = resolved
        upstream_path = f"{upstream_prefix}{encoded_path}"
        protocols, echo = upstream_ws_protocols(offered_protocols(ws), server.token)
        headers = upstream_headers(ws.scope.get("headers", []), server.token, drop=WS_HANDSHAKE_HEADERS)
        query = swap_token_query(raw_query_string(ws.scope, ws.url.query), server.token)
        sent_credential = has_upstream_credential(headers, query) or echo is not None
        # While a hub-to-remote token mismatch is cached, reject repeat handshakes before
        # accept so clients back off instead of resetting backoff on every open/1011.
        if sent_credential and manager.is_auth_mismatched(server):
            await ws.close(code=1011, reason=REMOTE_AUTH_MISMATCH_WS_REASON)
            return
        if port_tunnel:
            # A remote that predates flow control ignores this.
            query = f"{query}&flow_control=1" if query else "flow_control=1"
        port = (manager.stream_port(server) if STREAM_PATH_RE.fullmatch(encoded_path)
                else manager.surface_port(server) if port_tunnel else server.local_port)
        # websockets connects without manager.http and its down-tunnel check.
        if manager.tunnel_down_on(port) is not None:
            await ws.close(code=1011, reason="remote server unreachable")
            return
        async def connect_upstream(target_port: int):
            target_url = f"ws://127.0.0.1:{target_port}/{upstream_path}" + (f"?{query}" if query else "")
            has_main_fallback = target_port != server.local_port and manager.tunnel_down_on(server.local_port) is None
            return await websocket_connect(
                target_url,
                additional_headers=headers,
                subprotocols=protocols or None,
                max_size=None,
                open_timeout=5 if has_main_fallback else 10,
            )

        try:
            upstream = await connect_upstream(port)
        except websockets.exceptions.InvalidStatus as exc:
            await ws.close(code=1008 if exc.response.status_code in (401, 403) else 1011, reason=f"remote returned {exc.response.status_code}")
            return
        except (OSError, asyncio.TimeoutError, websockets.exceptions.WebSocketException) as exc:
            # A flapping secondary tunnel (stream/surface) whose connect just failed can still use
            # main while main is up, avoiding client-side exponential WebSocket retry stalls.
            if port != server.local_port and manager.tunnel_down_on(server.local_port) is None:
                logger.info("remote %s websocket tunnel on %d failed for /%s (%s); falling back to main", remote_id, port, encoded_path, exc)
                try:
                    upstream = await connect_upstream(server.local_port)
                except websockets.exceptions.InvalidStatus as fallback_exc:
                    await ws.close(code=1008 if fallback_exc.response.status_code in (401, 403) else 1011, reason=f"remote returned {fallback_exc.response.status_code}")
                    return
                except (OSError, asyncio.TimeoutError, websockets.exceptions.WebSocketException):
                    await ws.close(code=1011, reason="remote server unreachable")
                    return
            else:
                await ws.close(code=1011, reason="remote server unreachable")
                return
        selected = upstream.subprotocol
        try:
            await ws.accept(subprotocol=echo if (echo and selected and selected.startswith(TOKEN_SUBPROTOCOL_PREFIX)) else selected)
        except (RuntimeError, WebSocketDisconnect):
            # The client left while the upstream handshake was in flight (uvicorn
            # then refuses websocket.accept); close the upstream instead of leaking it.
            with suppress(Exception):
                await upstream.close()
            return

        async def pump_down() -> None:
            flow_control = False
            wait_drain = (
                ws.scope.get("agentsdock.ws_wait_for_drain")
                if hasattr(ws, "scope") and isinstance(ws.scope, dict)
                else None
            )
            async for message in upstream:
                if isinstance(message, bytes):
                    await ws.send_bytes(message)
                    if callable(wait_drain):
                        await asyncio.wait_for(wait_drain(), timeout=60.0)
                    if flow_control and upstream.state is websockets.protocol.State.OPEN:
                        # After the client took the bytes: one that reads slowly then slows its own tunnel.
                        # load-bearing: a remote that has closed the tunnel takes no acknowledgement, and the
                        # frames it sent before closing are still to be passed on. Checking State.OPEN avoids
                        # waiting for close_timeout when >max_queue frames arrived before the close frame.
                        with suppress(websockets.exceptions.ConnectionClosed):
                            await upstream.send(json.dumps({"type": "ack", "bytes": len(message)}))
                elif port_tunnel and message == PORT_TUNNEL_FLOW_CONTROL:
                    flow_control = True
                else:
                    await ws.send_text(message)

        async def pump_up() -> dict[str, Any]:
            while True:
                message = await ws.receive()
                if message["type"] == "websocket.disconnect":
                    return message
                if message.get("bytes") is not None:
                    await upstream.send(message["bytes"])
                elif message.get("text") is not None:
                    if port_tunnel:
                        with suppress(RuntimeError, WebSocketDisconnect):
                            await ws.close(code=4406, reason="Port tunnels accept binary WebSocket frames only")
                        return {"type": "proxy.protocol_error", "code": 1000, "reason": ""}
                    await upstream.send(message["text"])

        down = asyncio.create_task(pump_down())
        up = asyncio.create_task(pump_up())
        try:
            done, pending = await asyncio.wait({down, up}, return_when=asyncio.FIRST_COMPLETED)
            up_error = up.exception() if up in done else None
            if up in done and up_error is None:
                for task in pending:
                    task.cancel()
                await asyncio.gather(*pending, return_exceptions=True)
                disconnect = up.result()
                with suppress(websockets.exceptions.WebSocketException, OSError):
                    await upstream.close(
                        code=valid_close_code(disconnect.get("code")),
                        reason=str(disconnect.get("reason") or "")[:120],
                    )
            elif up in done and isinstance(up_error, WebSocketDisconnect):
                for task in pending:
                    task.cancel()
                await asyncio.gather(*pending, return_exceptions=True)
                with suppress(websockets.exceptions.WebSocketException, OSError):
                    await upstream.close(
                        code=valid_close_code(up_error.code),
                        reason=str(getattr(up_error, "reason", "") or "")[:120],
                    )
            elif up in done and not isinstance(up_error, websockets.exceptions.ConnectionClosed):
                for task in pending:
                    task.cancel()
                await asyncio.gather(*pending, return_exceptions=True)
                logger.warning("remote websocket proxy %s failed: %s", remote_id, up_error)
                with suppress(RuntimeError, WebSocketDisconnect):
                    await ws.close(code=1011, reason="proxy error")
            else:
                if down not in done:
                    # Upstream closed during an upload: let pump_down drain buffered frames before closing ws.
                    await asyncio.wait({down}, timeout=5.0)
                    if not down.done():
                        down.cancel()
                        await asyncio.gather(down, return_exceptions=True)
                if up not in done:
                    up.cancel()
                    await asyncio.gather(up, return_exceptions=True)
                error = None if down.cancelled() else down.exception()
                if error is None or isinstance(error, websockets.exceptions.ConnectionClosed):
                    close_code = valid_close_code(upstream.close_code)
                    close_reason = (upstream.close_reason or "")[:120]
                    if close_code == 4401 and sent_credential and await manager.remote_token_rejected(server, port=port):
                        close_code = 1011
                        close_reason = REMOTE_AUTH_MISMATCH_WS_REASON
                    with suppress(RuntimeError, WebSocketDisconnect):
                        await ws.close(code=close_code, reason=close_reason)
                else:
                    logger.warning("remote websocket proxy %s failed: %s", remote_id, error)
                    with suppress(RuntimeError, WebSocketDisconnect):
                        await ws.close(code=1011, reason="proxy error")
        finally:
            for task in (down, up):
                if not task.done():
                    task.cancel()
            await asyncio.gather(down, up, return_exceptions=True)
            with suppress(Exception):
                await upstream.close()


if __name__ == "__main__":
    # The ProxyCommand ssh_alias_content writes for an oci@ or aws@ remote: Sky's own command, run in the
    # environment the hub's route sets for it.
    if len(sys.argv) != 4 or sys.argv[1] != "proxy-command":
        sys.exit("usage: remote_servers.py proxy-command <oci@cluster|aws@cluster> <command>")
    try:
        proxy_route = asyncio.run(ssh_route(sys.argv[2]))
    except OSError as exc:
        sys.exit(f"{sys.argv[2]}: {exc}")
    os.execve("/bin/sh", ["/bin/sh", "-c", f"exec {sys.argv[3]}"], proxy_route.env)
