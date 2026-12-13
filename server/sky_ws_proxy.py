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

import asyncio
import os
import re
import runpy
import shutil
import socket
import ssl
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
# Measured 2026-12-08: healthy SkyPilot kubernetes-pod-ssh-proxy sessions deliver the SSH
# banner within 6-12 s (3-4 s WS OPEN + 3-8 s banner), while congested/stalled OCI backends
# can sit silent for 30-95+ s. Hedging (launching a second attempt after 12 s while keeping
# attempt 1 alive) recovers fast when a healthy backend is available without discarding
# attempt 1's progress during cluster-wide 30-40 s congestion.
FIRST_FRAME_HEDGE_DELAY_SECONDS = 12.0
FIRST_FRAME_ATTEMPT_TIMEOUT_SECONDS = 25.0
FIRST_FRAME_TIMEOUT_SECONDS = 60.0
MAX_HEDGE_CONCURRENCY = 2
MAX_FIRST_FRAME_ATTEMPTS = 3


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


def _stop_child(child: subprocess.Popen[bytes]) -> None:
    if child.poll() is None:
        with suppress(OSError):
            child.terminate()
        try:
            child.wait(timeout=1)
        except subprocess.TimeoutExpired:
            with suppress(OSError):
                child.kill()
                child.wait(timeout=1)


class _BufferedFirstFrameWS:
    """Delivers an already-received first frame once, then delegates directly to the websocket."""

    def __init__(self, ws, first_msg) -> None:
        self._ws = ws
        self._first = first_msg
        self._has_first = True

    async def recv(self, *args, **kwargs):
        if self._has_first:
            self._has_first = False
            msg = self._first
            self._first = None
            return msg
        return await self._ws.recv(*args, **kwargs)

    def __getattr__(self, name: str):
        return getattr(self._ws, name)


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

    ws_exceptions = sys.modules.get("websockets.exceptions") or getattr(sys.modules.get("websockets"), "exceptions", None)
    if ws_exceptions is None:
        with suppress(ImportError):
            from websockets import exceptions as ws_exceptions
    retryable_errors: tuple[type[BaseException], ...] = (asyncio.TimeoutError, OSError)
    if ws_exceptions is not None and hasattr(ws_exceptions, "ConnectionClosed"):
        retryable_errors = (*retryable_errors, ws_exceptions.ConnectionClosed)

    expected_ws_scheme = "wss" if scheme == "https" else "ws"
    ssh_bin = shutil.which("ssh") or "/usr/bin/ssh"
    target = format_ssh_forward_target(expected_host, expected_port)
    orig_connect = ws_client.connect
    children: list[subprocess.Popen[bytes]] = []

    def _open_jump_socket() -> tuple[socket.socket, subprocess.Popen[bytes]]:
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
        return local, child

    def _release_child(child: subprocess.Popen[bytes]) -> None:
        _stop_child(child)
        with suppress(ValueError):
            children.remove(child)

    def through_jump(uri: str, *connect_args, **connect_kwargs):
        endpoint = urlsplit(uri)
        endpoint_port = endpoint.port or (443 if endpoint.scheme == "wss" else 80)
        if (
            endpoint.scheme != expected_ws_scheme
            or endpoint.hostname != expected_host
            or endpoint_port != expected_port
        ):
            raise OSError(f"Refusing to proxy unexpected SkyPilot endpoint: {uri}")

        class _HedgedJumpConnect:
            def __init__(self) -> None:
                self._cm = None
                self._child: subprocess.Popen[bytes] | None = None

            async def __aenter__(self):
                max_attempts = max(1, MAX_FIRST_FRAME_ATTEMPTS)
                max_concurrency = max(1, min(MAX_HEDGE_CONCURRENCY, max_attempts))
                loop = asyncio.get_running_loop()
                first_frame_deadline = loop.time() + FIRST_FRAME_TIMEOUT_SECONDS
                pending: set[asyncio.Task] = set()
                started = 0
                last_exc: BaseException | None = None
                next_hedge_at: float | None = None

                async def _attempt(deadline: float):
                    local, child = _open_jump_socket()
                    cm = orig_connect(uri, *connect_args, sock=local, proxy=None, **connect_kwargs)
                    ws = None
                    try:
                        ws = await asyncio.wait_for(cm.__aenter__(), timeout=max(0.0, deadline - loop.time()))
                        first_msg = await asyncio.wait_for(ws.recv(), timeout=max(0.0, deadline - loop.time()))
                        return cm, _BufferedFirstFrameWS(ws, first_msg), child
                    except BaseException:
                        # Terminate ssh -W first so cm.__aexit__ sees EOF immediately instead
                        # of waiting up to websockets' close_timeout (10 s) on a stalled backend.
                        _release_child(child)
                        if ws is not None:
                            with suppress(Exception):
                                await asyncio.wait_for(cm.__aexit__(None, None, None), timeout=1.0)
                        else:
                            with suppress(OSError):
                                local.close()
                        raise

                def _launch() -> None:
                    nonlocal started, next_hedge_at
                    started += 1
                    # Rotate only a spare slot. A primary and the last attempt may use the remaining SSH budget.
                    deadline = first_frame_deadline
                    if pending and started < max_attempts:
                        deadline = min(deadline, loop.time() + FIRST_FRAME_ATTEMPT_TIMEOUT_SECONDS)
                    pending.add(asyncio.create_task(_attempt(deadline)))
                    if (
                        started < max_attempts
                        and len(pending) < max_concurrency
                        and FIRST_FRAME_HEDGE_DELAY_SECONDS > 0
                    ):
                        next_hedge_at = loop.time() + FIRST_FRAME_HEDGE_DELAY_SECONDS
                    else:
                        next_hedge_at = None

                try:
                    _launch()
                    while pending:
                        wait_timeout = (
                            None if next_hedge_at is None else max(0.0, next_hedge_at - loop.time())
                        )
                        done, pending = await asyncio.wait(
                            pending, timeout=wait_timeout, return_when=asyncio.FIRST_COMPLETED
                        )
                        if not done:
                            if started < max_attempts and len(pending) < max_concurrency:
                                _launch()
                            else:
                                next_hedge_at = None
                            continue

                        winner = None
                        fatal_exc: BaseException | None = None
                        for task in done:
                            if task.cancelled():
                                continue
                            exc = task.exception()
                            if exc is None:
                                res = task.result()
                                if winner is None:
                                    winner = res
                                else:
                                    extra_cm, _, extra_child = res
                                    _release_child(extra_child)
                                    with suppress(Exception):
                                        await asyncio.wait_for(extra_cm.__aexit__(None, None, None), timeout=1.0)
                                continue
                            is_retryable = isinstance(exc, retryable_errors) and not isinstance(exc, ssl.SSLError)
                            if not is_retryable:
                                fatal_exc = fatal_exc or exc
                            else:
                                last_exc = exc

                        if winner is not None:
                            for task in pending:
                                task.cancel()
                            if pending:
                                await asyncio.gather(*pending, return_exceptions=True)
                                pending.clear()
                            self._cm, ws, self._child = winner
                            return ws

                        if fatal_exc is not None:
                            raise fatal_exc

                        if started < max_attempts and (not pending or len(pending) < max_concurrency):
                            _launch()
                        elif not pending:
                            assert last_exc is not None
                            raise last_exc
                    raise RuntimeError("unreachable")
                except BaseException:
                    for task in pending:
                        task.cancel()
                    if pending:
                        await asyncio.gather(*pending, return_exceptions=True)
                    raise

            async def __aexit__(self, exc_type, exc, tb):
                try:
                    if self._cm is not None:
                        return await self._cm.__aexit__(exc_type, exc, tb)
                    return False
                finally:
                    if self._child is not None:
                        _release_child(self._child)
                        self._child = None
                    self._cm = None

        return _HedgedJumpConnect()

    ws_client.connect = through_jump
    sys.argv = [native_ws_proxy, api_url, *rest]
    try:
        runpy.run_module("sky.templates.websocket_proxy", run_name="__main__")
    finally:
        ws_client.connect = orig_connect
        for child in list(children):
            _release_child(child)


if __name__ == "__main__":
    main()
