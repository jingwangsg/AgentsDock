"""Direct-first SkyPilot websocket proxy with SSH jump-host TCP egress fallback.

When direct TCP to the SkyPilot API server succeeds, this replaces itself with
Sky's native ``ws-proxy`` binary (zero steady-state overhead). When direct TCP
fails, it runs ``sky.templates.websocket_proxy`` over a ``socketpair`` backed by
``ssh -W <api_host>:<api_port> <jump_host>`` so TLS verification, Sky auth
cookies, and SSH keys stay end-to-end on the hub machine.

Usage:
    sky-python sky_ws_proxy.py <jump_host> <native_ws_proxy> <api_url> [args...]
"""

from __future__ import annotations

import os
import re
import runpy
import shutil
import socket
import subprocess
import sys
import time
from contextlib import suppress
from pathlib import Path
from urllib.parse import urlsplit

SSH_HOST_RE = re.compile(r"^[A-Za-z0-9_.@%+:\[\]-]+$")
SKY_CA_BUNDLE = Path.home() / ".sky" / "certs" / "requests-ca-bundle.pem"
DIRECT_PROBE_TIMEOUT_SECONDS = 2.0
JUMP_CONNECT_TIMEOUT_SECONDS = 8


def validate_jump_host(host: str) -> str:
    value = host.strip()
    if not value or value.startswith("-") or not SSH_HOST_RE.fullmatch(value):
        raise ValueError(f"Invalid SSH jump host: {host!r}")
    return value


def parse_api_endpoint(api_url: str) -> tuple[str, str, int]:
    parsed = urlsplit(api_url)
    if parsed.scheme not in ("http", "https") or not parsed.hostname:
        raise ValueError(f"Invalid SkyPilot API URL: {api_url!r}")
    port = parsed.port or (443 if parsed.scheme == "https" else 80)
    if not 1 <= port <= 65535:
        raise ValueError(f"Invalid SkyPilot API port: {port}")
    return parsed.scheme, parsed.hostname, port


def format_ssh_forward_target(host: str, port: int) -> str:
    return f"[{host}]:{port}" if ":" in host else f"{host}:{port}"


def direct_tcp_reachable(host: str, port: int, timeout: float = DIRECT_PROBE_TIMEOUT_SECONDS) -> bool:
    try:
        infos = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
    except OSError:
        return False
    deadline = time.monotonic() + timeout
    per_addr = timeout / max(1, len(infos))
    for family, socktype, proto, _, sockaddr in infos:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        try:
            with socket.socket(family, socktype, proto) as sock:
                sock.settimeout(min(per_addr, remaining))
                sock.connect(sockaddr)
                return True
        except OSError:
            continue
    return False


def main(argv: list[str] | None = None) -> None:
    args = sys.argv if argv is None else argv
    if len(args) < 4:
        sys.exit("usage: sky_ws_proxy.py <jump_host> <native_ws_proxy> <api_url> [args...]")
    try:
        jump_host = validate_jump_host(args[1])
        native_ws_proxy = args[2]
        api_url = args[3]
        rest = args[4:]
        scheme, expected_host, expected_port = parse_api_endpoint(api_url)
    except ValueError as exc:
        sys.exit(str(exc))

    if direct_tcp_reachable(expected_host, expected_port):
        os.execv(native_ws_proxy, [native_ws_proxy, api_url, *rest])
        return

    if SKY_CA_BUNDLE.is_file():
        os.environ.setdefault("SSL_CERT_FILE", str(SKY_CA_BUNDLE))
        os.environ.setdefault("REQUESTS_CA_BUNDLE", str(SKY_CA_BUNDLE))

    from websockets.asyncio import client as ws_client

    expected_ws_scheme = "wss" if scheme == "https" else "ws"
    ssh_bin = shutil.which("ssh") or "/usr/bin/ssh"
    target = format_ssh_forward_target(expected_host, expected_port)
    orig_connect = ws_client.connect
    children: list[subprocess.Popen[bytes]] = []

    def through_jump(uri: str, *connect_args, **connect_kwargs):
        endpoint = urlsplit(uri)
        endpoint_port = endpoint.port or (443 if endpoint.scheme == "wss" else 80)
        if (
            endpoint.scheme != expected_ws_scheme
            or endpoint.hostname != expected_host
            or endpoint_port != expected_port
        ):
            raise OSError(f"Refusing to proxy unexpected SkyPilot endpoint: {uri}")
        local, peer = socket.socketpair()
        try:
            with peer:
                child = subprocess.Popen(
                    [
                        ssh_bin,
                        "-T",
                        "-S", "none",
                        "-o", "ControlMaster=no",
                        "-o", "ControlPath=none",
                        "-o", "BatchMode=yes",
                        "-o", "ForwardAgent=no",
                        "-o", f"ConnectTimeout={JUMP_CONNECT_TIMEOUT_SECONDS}",
                        "-W", target,
                        jump_host,
                    ],
                    stdin=peer,
                    stdout=peer,
                )
        except Exception:
            local.close()
            raise
        children.append(child)
        local.setblocking(False)
        return orig_connect(uri, *connect_args, sock=local, proxy=None, **connect_kwargs)

    ws_client.connect = through_jump
    sys.argv = [native_ws_proxy, api_url, *rest]
    try:
        runpy.run_module("sky.templates.websocket_proxy", run_name="__main__")
    finally:
        ws_client.connect = orig_connect
        for child in children:
            if child.poll() is None:
                with suppress(OSError):
                    child.terminate()
                try:
                    child.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    with suppress(OSError):
                        child.kill()
                        child.wait(timeout=1)


if __name__ == "__main__":
    main()
