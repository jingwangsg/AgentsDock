"""Run-scoped Cursor CLI MCP transport; never edits native login or permissions.

Native print-mode sessions, login and cwd remain unchanged. A private per-run
configuration adds only the exact internal MCP tool permission, retaining
native permissions and explicit denies. A bounded loopback broker keeps
helper authority in AgentsServer and expires when the run ends.
"""
from __future__ import annotations

import asyncio
import contextlib
import hmac
import json
import os
from pathlib import Path
import secrets
import socket
import stat
import itertools
import shlex
import sys
import tempfile
import subprocess
from typing import Any

PLUGIN_NAME = "agentsdock-internal-9f3a2c71"
MCP_SERVER_KEY = "provider"
MCP_NAME = "plugin-" + PLUGIN_NAME + "-" + MCP_SERVER_KEY
MCP_ALLOW = "Mcp(" + MCP_NAME + ":run)"
MAX_MESSAGE = 2 * 1024 * 1024
MAIL_HINT_MAX_BYTES = 2048
MAIL_HOOK_TIMEOUT_SECONDS = 5
ENV_PORT = "AGENTSDOCK_CURSOR_TOOL_PORT"
ENV_SECRET = "AGENTSDOCK_CURSOR_TOOL_SECRET"


class CursorToolBroker:
    """One run's authenticated IPC endpoint, with bounded in-flight work."""

    def __init__(self, definition: dict, execute: Any, mail_hint: Any = None):
        self.definition = definition
        self.execute = execute
        self.mail_hint = mail_hint
        self.secret = secrets.token_urlsafe(48)
        self.server = None
        self.tasks: set[asyncio.Task] = set()
        self.closed = False

    async def start(self) -> dict[str, str]:
        self.server = await asyncio.start_server(
            self.handle, "127.0.0.1", 0, limit=MAX_MESSAGE + 1,
        )
        return {ENV_PORT: str(self.server.sockets[0].getsockname()[1]),
                ENV_SECRET: self.secret}

    async def close(self) -> None:
        self.closed = True
        if self.server:
            self.server.close()
        tasks = list(self.tasks)
        for task in tasks:
            task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)
        if self.server:
            await self.server.wait_closed()

    async def handle(self, reader, writer) -> None:
        task = asyncio.current_task()
        if self.closed or len(self.tasks) >= 8:
            writer.close()
            return
        self.tasks.add(task)
        response = None
        try:
            line = await asyncio.wait_for(reader.readline(), 5)
            if not line.endswith(b"\n") or len(line) > MAX_MESSAGE:
                raise ValueError("invalid provider IPC frame")
            request = json.loads(line)
            if (not isinstance(request, dict) or self.closed
                    or not isinstance(request.get("secret"), str)
                    or not hmac.compare_digest(request["secret"], self.secret)):
                raise ValueError("provider IPC is forbidden")
            if request.get("method") == "definition":
                result = self.definition
            elif request.get("method") == "call":
                key = request.get("key")
                if not isinstance(key, str) or not 1 <= len(key) <= 160:
                    raise ValueError("invalid provider call identity")
                # The callback rechecks the actual live process/run/capability.
                text, error = await self.execute(request.get("arguments"), key)
                result = {"content": [{"type": "text", "text": text}], "isError": error}
            elif request.get("method") == "mail_hint":
                hook_input = request.get("hook_input")
                if not isinstance(hook_input, dict):
                    raise ValueError("invalid provider hook payload")
                notice = await self.mail_hint(hook_input) if callable(self.mail_hint) else None
                if (isinstance(notice, str) and notice.strip()
                        and len(notice.encode("utf-8", "surrogatepass")) <= MAIL_HINT_MAX_BYTES):
                    result = {"additional_context": notice}
                else:
                    result = {}
            else:
                raise ValueError("unsupported provider IPC method")
            response = {"result": result}
        except asyncio.CancelledError:
            raise
        except Exception:
            # Never reflect bearer material or an untrusted request in errors.
            response = {"error": "Provider tool unavailable or authorization expired."}
        finally:
            if response is not None and not self.closed:
                data = (json.dumps(response) + "\n").encode()
                if len(data) <= MAX_MESSAGE:
                    with contextlib.suppress(Exception):
                        writer.write(data)
                        await asyncio.wait_for(writer.drain(), 5)
            writer.close()
            with contextlib.suppress(Exception):
                await asyncio.wait_for(writer.wait_closed(), 5)
            self.tasks.discard(task)


def broker_request(method: str, *, timeout: float = 240, **payload) -> Any:
    request = {"method": method, "secret": os.environ[ENV_SECRET], **payload}
    data = (json.dumps(request) + "\n").encode()
    if len(data) > MAX_MESSAGE:
        raise ValueError("provider request exceeds limit")
    with socket.create_connection(("127.0.0.1", int(os.environ[ENV_PORT])), timeout=min(5, timeout)) as conn:
        conn.settimeout(timeout)
        conn.sendall(data)
        with conn.makefile("rb") as stream:
            line = stream.readline(MAX_MESSAGE + 1)
        if len(line) > MAX_MESSAGE or not line.endswith(b"\n"):
            raise ValueError("invalid provider response")
        response = json.loads(line)
        if "error" in response:
            raise ValueError(response["error"])
        return response["result"]


def mail_hook_main() -> None:
    """Cursor postToolUse/postToolUseFailure hook; fails open on any error."""
    result: dict[str, Any] = {}
    with contextlib.suppress(Exception):
        raw = sys.stdin.buffer.read(MAX_MESSAGE + 1)
        if raw and len(raw) <= MAX_MESSAGE:
            payload = json.loads(raw)
            if isinstance(payload, dict):
                response = broker_request("mail_hint", timeout=2, hook_input=payload)
                if isinstance(response, dict):
                    result = response
    print(json.dumps(result), flush=True)


def mcp_main() -> None:
    """Native Cursor launches this stdio MCP, with a private per-run env."""
    connection_id = secrets.token_hex(16)
    while True:
        line = sys.stdin.buffer.readline(MAX_MESSAGE + 1)
        if not line:
            return
        if len(line) > MAX_MESSAGE or not line.endswith(b"\n"):
            raise ValueError("MCP frame exceeds limit")
        message = json.loads(line)
        if "id" not in message:
            continue
        method, params = message.get("method"), message.get("params") or {}
        error = None
        try:
            if method == "initialize":
                result = {"protocolVersion": params.get("protocolVersion", "2024-11-05"),
                          "capabilities": {"tools": {}},
                          "serverInfo": {"name": MCP_NAME, "version": "1"}}
            elif method == "ping":
                result = {}
            elif method == "tools/list":
                result = {"tools": [broker_request("definition")]}
            elif method == "tools/call" and params.get("name") == "run":
                result = broker_request("call", arguments=params.get("arguments"),
                                        key=connection_id + ":" + str(message["id"]))
            else:
                error = {"code": -32601, "message": "Method not found"}
        except Exception:
            result = {"content": [{"type": "text", "text":
                      "Provider tool unavailable or authorization expired. Do not resend an accepted message."}],
                      "isError": True}
        response = {"jsonrpc": "2.0", "id": message["id"],
                    **({"error": error} if error else {"result": result})}
        print(json.dumps(response), flush=True)



def read_config(path: Path) -> dict:
    # A repository-controlled FIFO/device must not hang configuration startup.
    try:
        fd = os.open(path, os.O_RDONLY | getattr(os, "O_NONBLOCK", 0))
    except FileNotFoundError:
        return {}
    with os.fdopen(fd, "rb") as source:
        info = os.fstat(source.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_size > MAX_MESSAGE:
            raise ValueError("Cursor configuration must be a bounded regular file")
        data = source.read(MAX_MESSAGE + 1)
    if len(data) > MAX_MESSAGE:
        raise ValueError("Cursor configuration exceeds limit")
    value = json.loads(data)
    if not isinstance(value, dict):
        raise ValueError("Cursor configuration must be an object")
    return value


def config_root(env: dict[str, str]) -> Path:
    home = Path(env.get("HOME") or Path.home())
    explicit = env.get("CURSOR_CONFIG_DIR", "").strip()
    if explicit:
        return Path(explicit).expanduser().resolve()
    xdg = env.get("XDG_CONFIG_HOME", "").strip()
    return (Path(xdg) / "cursor" if xdg else home / ".cursor").resolve()


def permission_snapshot(base: dict, projects: list[dict]) -> dict:
    """Match native replacement of allow lists; retain every explicit deny.

    Project permission lists override the global lists in Cursor. Keeping
    the union of explicit denies is deliberately conservative: a later empty
    deny list must not remove an earlier user prohibition to admit our tool.
    """
    result = dict(base)
    permissions = {"allow": ["Shell(ls)"], "deny": []}
    denies = []
    for config in [base, *projects]:
        supplied = config.get("permissions", {})
        if not isinstance(supplied, dict) or set(supplied) - {"allow", "deny"}:
            raise ValueError("Unsupported Cursor permission configuration")
        for key in ("allow", "deny"):
            if key not in supplied:
                continue
            values = supplied[key]
            if not isinstance(values, list) or any(not isinstance(v, str) for v in values):
                raise ValueError("Invalid Cursor permission list")
            permissions[key] = list(values)
        denies.extend(permissions["deny"])
    permissions["deny"] = list(dict.fromkeys(denies))
    permissions["allow"] = list(dict.fromkeys([*permissions["allow"], MCP_ALLOW]))
    result["permissions"] = permissions
    result.setdefault("version", 1)
    result.setdefault("editor", {"vimMode": False})
    return result


class CursorRuntimeProfile:
    """Ephemeral config/plugin; never writes native config, auth or history."""

    def __init__(self, env: dict[str, str], cwd: str, *, mail_hook: bool = False):
        self.temp = None
        self.path = None
        self.env = env
        self.cwd = Path(cwd).resolve()
        self.mail_hook = mail_hook

    def prepare(self) -> tuple[dict[str, str], list[str]]:
        original = config_root(self.env)
        base = read_config(original / "cli-config.json")
        try:
            git = subprocess.run(["git", "-C", str(self.cwd), "rev-parse", "--show-toplevel"],
                                 capture_output=True, text=True, timeout=5, env=self.env)
        except FileNotFoundError:
            git = None
        project_root = Path(git.stdout.strip()).resolve() if git and git.returncode == 0 else self.cwd
        try:
            relative = self.cwd.relative_to(project_root)
        except ValueError:
            raise ValueError("Cursor workspace root does not contain cwd") from None
        roots = [project_root]
        for part in relative.parts:
            roots.append(roots[-1] / part)
        projects = []
        for root in roots:
            config = read_config(root / ".cursor" / "cli.json")
            if set(config) - {"permissions"}:
                raise ValueError("Unsupported Cursor project configuration; internal tools were not enabled")
            projects.append(config)
        merged = permission_snapshot(base, projects)
        self.temp = tempfile.TemporaryDirectory(prefix="agentsdock-cursor-")
        self.path = Path(self.temp.name)
        self.path.chmod(0o700)
        config_dir = self.path / "config"
        config_dir.mkdir(mode=0o700)
        # On first use Cursor would create its history inside the disposable profile.
        (original / "chats").mkdir(mode=0o700, parents=True, exist_ok=True)
        children = list(itertools.islice(original.iterdir(), 1025))
        if len(children) > 1024:
            raise ValueError("Cursor configuration directory exceeds limit")
        for child in children:
            if child.name != "cli-config.json":
                (config_dir / child.name).symlink_to(child, target_is_directory=child.is_dir())
        config_file = config_dir / "cli-config.json"
        config_file.write_text(json.dumps(merged), encoding="utf-8")
        config_file.chmod(0o600)
        plugin = self.path / PLUGIN_NAME
        (plugin / ".cursor-plugin").mkdir(parents=True, mode=0o700)
        (plugin / ".cursor-plugin" / "plugin.json").write_text(json.dumps({"name": PLUGIN_NAME, "version": "1.0.0"}))
        (plugin / "mcp.json").write_text(json.dumps({"mcpServers": {MCP_SERVER_KEY: {
            "command": sys.executable, "args": [str(Path(__file__).resolve()), "--mcp"],
            "env": {key: self.env[key] for key in (ENV_PORT, ENV_SECRET)}}}}))
        (plugin / "mcp.json").chmod(0o600)
        if self.mail_hook:
            hook_command = (
                f"{shlex.quote(sys.executable)} "
                f"{shlex.quote(str(Path(__file__).resolve()))} --mail-hook"
            )
            hook_entry = [{"command": hook_command, "timeout": MAIL_HOOK_TIMEOUT_SECONDS}]
            hooks_dir = plugin / "hooks"
            hooks_dir.mkdir(parents=True, mode=0o700)
            hooks_file = hooks_dir / "hooks.json"
            hooks_file.write_text(json.dumps({
                "version": 1,
                "hooks": {
                    "postToolUse": hook_entry,
                    "postToolUseFailure": hook_entry,
                },
            }), encoding="utf-8")
            hooks_file.chmod(0o600)
        return {"CURSOR_CONFIG_DIR": str(config_dir)}, ["--disable-project-configs", "--plugin-dir", str(plugin)]

    def close(self) -> None:
        if self.temp:
            self.temp.cleanup()


if __name__ == "__main__":
    if sys.argv[1:] == ["--mcp"]:
        mcp_main()
    elif sys.argv[1:] == ["--mail-hook"]:
        mail_hook_main()
    else:
        raise SystemExit("Only the run-bound MCP transport or mail hook may invoke this module")
