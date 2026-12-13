"""On-demand Rust server builder that tracks the main git worktree.

Resolves the `main` git worktree by default, hashes the Rust server's source
inputs on disk, skips compilation when the installed binary matches, and
rebuilds + atomically replaces the target binary (native `cargo` for the host
architecture, `cargo zigbuild` for Linux cross targets) when inputs changed.
"""

from __future__ import annotations

import asyncio
from collections import deque
from contextlib import suppress
from dataclasses import dataclass
from datetime import datetime, timezone
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import secrets
import shutil
import signal
import subprocess
import sys
from typing import Callable
import weakref

AUTO_BUILD_ENV = "AGENTSDOCK_ENABLE_RUST_AUTO_BUILD"
HUB_BIN_ENV = "AGENTSDOCK_RUST_HUB_BIN"
SOURCE_DIR_ENV = "AGENTSDOCK_RUST_SOURCE_DIR"
LINUX_GLIBC_ENV = "AGENTSDOCK_RUST_LINUX_GLIBC"
DEFAULT_LINUX_GLIBC = "2.28"
FINGERPRINT_SCHEMA = "agentsdock-rust-server-v1"
BUILD_TIMEOUT_SECONDS = 45 * 60

# load-bearing: `v2/crates/agentsdock-server-rs/src/canvas_api.rs` embeds
# `server/canvas_runtime/*` at compile time via `include_bytes!`, so changes
# there must invalidate the Rust binary fingerprint as well.
_FINGERPRINT_FILES = (
    "v2/Cargo.toml",
    "v2/Cargo.lock",
    "server/runtime_cli_cache.py",
)
_FINGERPRINT_DIRS = (
    "v2/.cargo",
    "v2/crates/agentsdock-proto",
    "v2/crates/agentsdock-core",
    "v2/crates/agentsdock-server-rs",
    "server/canvas_runtime",
)
_SKIP_DIR_NAMES = frozenset({".git", "target", "dist", "__pycache__", "node_modules"})
_SKIP_FILE_NAMES = frozenset({".DS_Store"})

_TARGET_LOCKS: weakref.WeakKeyDictionary[asyncio.AbstractEventLoop, dict[tuple[str, str], asyncio.Lock]] = (
    weakref.WeakKeyDictionary()
)


def _lock_for_target(dest: Path, target_key: str) -> asyncio.Lock:
    loop = asyncio.get_running_loop()
    per_loop = _TARGET_LOCKS.setdefault(loop, {})
    return per_loop.setdefault((str(dest), target_key), asyncio.Lock())


@dataclass(frozen=True)
class BuildTarget:
    key: str
    cargo_subcommand: str  # "build" or "zigbuild"
    rust_target: str | None  # None for native host build; e.g. "x86_64-unknown-linux-gnu.2.28"
    output_rel: Path  # relative to <repo_root>/v2


@dataclass(frozen=True)
class BuildResult:
    binary_path: Path
    rebuilt: bool
    source_fingerprint: str
    binary_sha256: str
    repo_root: Path
    git_rev: str


def auto_build_enabled() -> bool:
    raw = os.environ.get(AUTO_BUILD_ENV, "").strip().lower()
    return raw in ("1", "true", "yes", "on")


def configured_hub_binary() -> Path | None:
    raw = os.environ.get(HUB_BIN_ENV, "").strip()
    return Path(raw).expanduser() if raw else None


def _normalized_host() -> tuple[str, str]:
    system = "darwin" if sys.platform == "darwin" else "linux" if sys.platform.startswith("linux") else sys.platform
    machine = platform.machine().lower()
    if machine in ("arm64", "aarch64"):
        arch = "aarch64" if system == "linux" else "arm64"
    elif machine in ("x86_64", "amd64"):
        arch = "x86_64"
    else:
        arch = machine
    return system, arch


def local_hub_target() -> BuildTarget:
    system, arch = _normalized_host()
    if system not in ("darwin", "linux") or arch not in ("arm64", "aarch64", "x86_64"):
        raise RuntimeError(f"Automatic Rust hub build is not supported on {system}/{arch}.")
    return BuildTarget(
        key=f"{system}-{arch}",
        cargo_subcommand="build",
        rust_target=None,
        output_rel=Path("target/release/agentsdock-server-rs"),
    )


def remote_rust_target(system: str, arch: str) -> BuildTarget:
    norm_sys = system.strip().lower()
    norm_arch = arch.strip().lower()
    if norm_arch == "arm64":
        norm_arch = "aarch64"
    if norm_sys != "linux" or norm_arch not in ("x86_64", "aarch64"):
        raise RuntimeError(f"No Rust remote build target for {system}/{arch}.")
    host_sys, host_arch = _normalized_host()
    if host_sys == norm_sys and host_arch == norm_arch:
        return BuildTarget(
            key=f"linux-{norm_arch}",
            cargo_subcommand="build",
            rust_target=None,
            output_rel=Path("target/release/agentsdock-server-rs"),
        )
    triple = f"{norm_arch}-unknown-linux-gnu"
    glibc = os.environ.get(LINUX_GLIBC_ENV, DEFAULT_LINUX_GLIBC).strip() or DEFAULT_LINUX_GLIBC
    return BuildTarget(
        key=f"linux-{norm_arch}",
        cargo_subcommand="zigbuild",
        rust_target=f"{triple}.{glibc}",
        output_rel=Path("target") / triple / "release" / "agentsdock-server-rs",
    )


def _augmented_tool_env() -> dict[str, str]:
    env = dict(os.environ)
    home = Path.home()
    extra_bins = [
        str(home / ".cargo" / "bin"),
        str(home / ".local" / "bin"),
        "/opt/homebrew/bin",
        "/usr/local/bin",
    ]
    current = env.get("PATH", "")
    parts = [p for p in current.split(os.pathsep) if p]
    suffix = [p for p in extra_bins if p not in parts]
    env["PATH"] = os.pathsep.join([*parts, *suffix])
    return env


def _parse_worktree_porcelain(output: str) -> list[tuple[Path, str | None]]:
    entries: list[tuple[Path, str | None]] = []
    current_path: Path | None = None
    current_branch: str | None = None
    for raw_line in [*output.splitlines(), ""]:
        line = raw_line.strip()
        if not line:
            if current_path is not None:
                entries.append((current_path, current_branch))
            current_path = None
            current_branch = None
            continue
        if line.startswith("worktree "):
            current_path = Path(line[len("worktree "):].strip())
        elif line.startswith("branch "):
            current_branch = line[len("branch "):].strip()
    return entries


def resolve_rust_source_root(fallback_root: Path) -> Path:
    """Resolve the repo root holding `v2/Cargo.toml`, preferring the `main` git worktree."""
    override = os.environ.get(SOURCE_DIR_ENV, "").strip()
    if override:
        candidate = Path(override).expanduser().resolve()
        if not (candidate / "v2" / "Cargo.toml").is_file():
            raise RuntimeError(f"{SOURCE_DIR_ENV} does not contain v2/Cargo.toml: {candidate}")
        return candidate

    fallback = fallback_root.resolve()
    try:
        proc = subprocess.run(
            ["git", "-C", str(fallback), "worktree", "list", "--porcelain"],
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
    except OSError:
        proc = None

    if proc is not None and proc.returncode == 0:
        worktrees = _parse_worktree_porcelain(proc.stdout)
        for path, branch in worktrees:
            if branch == "refs/heads/main" and (path / "v2" / "Cargo.toml").is_file():
                return path.resolve()
        if worktrees and (worktrees[0][0] / "v2" / "Cargo.toml").is_file():
            return worktrees[0][0].resolve()

    if (fallback / "v2" / "Cargo.toml").is_file():
        return fallback
    raise RuntimeError(f"Could not find a Rust workspace (v2/Cargo.toml) from {fallback}.")


def _git_short_rev(repo_root: Path) -> str:
    try:
        head = subprocess.run(
            ["git", "-C", str(repo_root), "rev-parse", "--short", "HEAD"],
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
        if head.returncode != 0:
            return "unknown"
        rev = head.stdout.strip() or "unknown"
        dirty = subprocess.run(
            ["git", "-C", str(repo_root), "status", "--porcelain", "--untracked-files=no", "--", "v2", "server/canvas_runtime"],
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
        if dirty.returncode == 0 and dirty.stdout.strip():
            return f"{rev}-dirty"
        return rev
    except OSError:
        return "unknown"


def _probe_toolchain_id(target: BuildTarget, env: dict[str, str]) -> str:
    cargo_bin = shutil.which("cargo", path=env.get("PATH"))
    if not cargo_bin:
        raise RuntimeError("Cannot rebuild Rust server: `cargo` was not found on PATH.")
    rustc_bin = shutil.which("rustc", path=env.get("PATH"))
    if not rustc_bin:
        raise RuntimeError("Cannot rebuild Rust server: `rustc` was not found on PATH.")
    parts: list[str] = []
    rustc_ver = subprocess.run([rustc_bin, "--version"], capture_output=True, text=True, env=env, timeout=10, check=False)
    parts.append(rustc_ver.stdout.strip() if rustc_ver.returncode == 0 else "rustc-unknown")
    if target.cargo_subcommand == "zigbuild":
        if not shutil.which("cargo-zigbuild", path=env.get("PATH")):
            raise RuntimeError(
                f"Cannot cross-compile Rust server for {target.key}: `cargo-zigbuild` was not found on PATH."
            )
        zig_bin = shutil.which("zig", path=env.get("PATH"))
        if not zig_bin:
            raise RuntimeError(
                f"Cannot cross-compile Rust server for {target.key}: `zig` was not found on PATH."
            )
        zig_ver = subprocess.run([zig_bin, "version"], capture_output=True, text=True, env=env, timeout=10, check=False)
        parts.append(f"zig:{zig_ver.stdout.strip()}" if zig_ver.returncode == 0 else "zig:unknown")
    if target.rust_target:
        parts.append(f"target:{target.rust_target}")
    return "|".join(parts)


def compute_source_fingerprint(repo_root: Path, target_key: str, toolchain_id: str) -> str:
    """Hash all on-disk source files that feed into `agentsdock-server-rs`."""
    hasher = hashlib.sha256()
    hasher.update(f"{FINGERPRINT_SCHEMA}\0{target_key}\0{toolchain_id}\0".encode("utf-8"))

    files: list[Path] = []
    for rel in _FINGERPRINT_FILES:
        path = repo_root / rel
        if path.is_file():
            files.append(path)
    for rel_dir in _FINGERPRINT_DIRS:
        root_dir = repo_root / rel_dir
        if not root_dir.is_dir():
            continue
        for dirpath, dirnames, filenames in os.walk(root_dir):
            dirnames[:] = sorted(d for d in dirnames if d not in _SKIP_DIR_NAMES)
            for name in sorted(filenames):
                if name in _SKIP_FILE_NAMES or name.endswith((".swp", "~")):
                    continue
                full = Path(dirpath) / name
                if full.is_file():
                    files.append(full)

    seen: set[str] = set()
    for path in sorted(files, key=lambda p: p.relative_to(repo_root).as_posix()):
        rel_posix = path.relative_to(repo_root).as_posix()
        if rel_posix in seen:
            continue
        seen.add(rel_posix)
        data = path.read_bytes()
        hasher.update(rel_posix.encode("utf-8"))
        hasher.update(b"\0")
        hasher.update(str(len(data)).encode("ascii"))
        hasher.update(b"\0")
        hasher.update(data)
        hasher.update(b"\0")
    return hasher.hexdigest()


def _sha256_file(path: Path) -> str:
    hasher = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            hasher.update(chunk)
    return hasher.hexdigest()


def _meta_path(dest: Path) -> Path:
    return dest.with_name(f"{dest.name}.build-meta.json")


def _binary_matches_meta(dest: Path, fingerprint: str, target_key: str) -> str | None:
    """Return binary SHA-256 when `dest` and its sidecar match `fingerprint`; else None."""
    if not dest.is_file() or not os.access(dest, os.X_OK):
        return None
    meta_file = _meta_path(dest)
    if not meta_file.is_file():
        return None
    try:
        meta = json.loads(meta_file.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(meta, dict):
        return None
    if meta.get("source_fingerprint") != fingerprint or meta.get("target") != target_key:
        return None
    expected_sha = meta.get("binary_sha256")
    if not isinstance(expected_sha, str) or len(expected_sha) != 64:
        return None
    try:
        actual_sha = _sha256_file(dest)
    except OSError:
        return None
    return actual_sha if actual_sha == expected_sha else None


def _atomic_install_binary(built_binary: Path, dest: Path, meta: dict[str, object]) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp_bin = dest.parent / f".{dest.name}.tmp.{os.getpid()}.{secrets.token_hex(4)}"
    tmp_meta = dest.parent / f".{dest.name}.meta.{os.getpid()}.{secrets.token_hex(4)}"
    try:
        shutil.copyfile(built_binary, tmp_bin)
        os.chmod(tmp_bin, 0o700)
        os.replace(tmp_bin, dest)

        meta_bytes = (json.dumps(meta, indent=2, sort_keys=True) + "\n").encode("utf-8")
        fd = os.open(tmp_meta, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        try:
            os.write(fd, meta_bytes)
        finally:
            os.close(fd)
        os.replace(tmp_meta, _meta_path(dest))
    finally:
        with suppress(OSError):
            tmp_bin.unlink()
        with suppress(OSError):
            tmp_meta.unlink()


def _remap_rustflags(repo_root: Path, env: dict[str, str]) -> str:
    home = Path.home()
    cargo_home = Path(env.get("CARGO_HOME", str(home / ".cargo")))
    rustup_home = Path(env.get("RUSTUP_HOME", str(home / ".rustup")))
    remap = [
        f"--remap-path-prefix={repo_root}=/workspace",
        f"--remap-path-prefix={cargo_home}=/cargo",
        f"--remap-path-prefix={rustup_home}=/rustup",
        f"--remap-path-prefix={home}=/src",
    ]
    existing = env.get("RUSTFLAGS", "").strip()
    return f"{existing} {' '.join(remap)}".strip() if existing else " ".join(remap)


async def _run_cargo_build(
    repo_root: Path,
    target: BuildTarget,
    env: dict[str, str],
    on_progress: Callable[[str], None] | None,
) -> Path:
    v2_dir = repo_root / "v2"
    cmd = ["cargo", target.cargo_subcommand, "--release", "-p", "agentsdock-server-rs"]
    if target.rust_target:
        cmd.extend(["--target", target.rust_target])
    build_env = {**env, "RUSTFLAGS": _remap_rustflags(repo_root, env)}
    proc = await asyncio.create_subprocess_exec(
        *cmd,
        cwd=str(v2_dir),
        env=build_env,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.STDOUT,
        start_new_session=True,
    )
    tail: deque[str] = deque(maxlen=40)
    last_reported = ""

    async def _drain() -> int:
        nonlocal last_reported
        assert proc.stdout is not None
        async for raw in proc.stdout:
            line = raw.decode("utf-8", errors="replace").strip()
            if not line:
                continue
            tail.append(line)
            if on_progress is not None and (
                line.startswith("Compiling agentsdock-")
                or line.startswith("Finished ")
                or line.startswith("Blocking waiting for file lock")
            ):
                if line != last_reported:
                    last_reported = line
                    on_progress(f"Rust ({target.key}): {line}")
        return await proc.wait()

    try:
        rc = await asyncio.wait_for(_drain(), timeout=BUILD_TIMEOUT_SECONDS)
    except (asyncio.CancelledError, asyncio.TimeoutError):
        with suppress(ProcessLookupError, OSError):
            os.killpg(proc.pid, signal.SIGTERM)
        with suppress(asyncio.TimeoutError, ProcessLookupError, OSError):
            await asyncio.wait_for(proc.wait(), timeout=5.0)
        if proc.returncode is None:
            with suppress(ProcessLookupError, OSError):
                os.killpg(proc.pid, signal.SIGKILL)
            with suppress(OSError):
                await proc.wait()
        raise

    if rc != 0:
        err_lines = [line for line in tail if line.startswith("error") or "error[" in line or "failed" in line.lower()]
        summary = " | ".join((err_lines or list(tail))[-6:])
        raise RuntimeError(f"Rust build failed for {target.key} (exit {rc}): {summary}")

    built_path = v2_dir / target.output_rel
    if not built_path.is_file():
        raise RuntimeError(f"Rust build for {target.key} finished without producing {built_path}.")
    return built_path


async def ensure_rust_binary(
    *,
    target: BuildTarget,
    dest: Path,
    fallback_repo_root: Path,
    on_progress: Callable[[str], None] | None = None,
) -> BuildResult:
    """Ensure `dest` matches the `main` worktree Rust source for `target`, rebuilding if needed."""
    dest_resolved = dest.expanduser().resolve()
    async_lock = _lock_for_target(dest_resolved, target.key)

    async with async_lock:
        env = _augmented_tool_env()
        repo_root = await asyncio.to_thread(resolve_rust_source_root, fallback_repo_root)
        toolchain_id = await asyncio.to_thread(_probe_toolchain_id, target, env)
        fingerprint = await asyncio.to_thread(compute_source_fingerprint, repo_root, target.key, toolchain_id)
        git_rev = await asyncio.to_thread(_git_short_rev, repo_root)

        matched_sha = await asyncio.to_thread(_binary_matches_meta, dest_resolved, fingerprint, target.key)
        if matched_sha is not None:
            if on_progress is not None:
                on_progress(f"Rust {target.key} binary is up to date with {repo_root.name} ({git_rev}); skipping rebuild.")
            return BuildResult(
                binary_path=dest_resolved,
                rebuilt=False,
                source_fingerprint=fingerprint,
                binary_sha256=matched_sha,
                repo_root=repo_root,
                git_rev=git_rev,
            )

        dest_resolved.parent.mkdir(parents=True, exist_ok=True)
        flock_path = dest_resolved.with_name(f".{dest_resolved.name}.build.lock")
        flock_fd = os.open(flock_path, os.O_CREAT | os.O_RDWR, 0o600)
        try:
            await asyncio.to_thread(fcntl.flock, flock_fd, fcntl.LOCK_EX)
            # Re-check after acquiring the cross-process lock in case another worker just built it.
            matched_sha = await asyncio.to_thread(_binary_matches_meta, dest_resolved, fingerprint, target.key)
            if matched_sha is not None:
                if on_progress is not None:
                    on_progress(f"Rust {target.key} binary is up to date with {repo_root.name} ({git_rev}); skipping rebuild.")
                return BuildResult(
                    binary_path=dest_resolved,
                    rebuilt=False,
                    source_fingerprint=fingerprint,
                    binary_sha256=matched_sha,
                    repo_root=repo_root,
                    git_rev=git_rev,
                )

            if on_progress is not None:
                on_progress(f"Building Rust {target.key} from {repo_root.name} ({git_rev})…")
            built_path = await _run_cargo_build(repo_root, target, env, on_progress)
            binary_sha = await asyncio.to_thread(_sha256_file, built_path)
            meta = {
                "schema": FINGERPRINT_SCHEMA,
                "target": target.key,
                "rust_target": target.rust_target,
                "toolchain_id": toolchain_id,
                "source_fingerprint": fingerprint,
                "binary_sha256": binary_sha,
                "repo_root": str(repo_root),
                "git_rev": git_rev,
                "built_at": datetime.now(timezone.utc).isoformat(),
            }
            await asyncio.to_thread(_atomic_install_binary, built_path, dest_resolved, meta)
            if on_progress is not None:
                on_progress(f"Built Rust {target.key} ({git_rev}, {binary_sha[:12]}).")
            return BuildResult(
                binary_path=dest_resolved,
                rebuilt=True,
                source_fingerprint=fingerprint,
                binary_sha256=binary_sha,
                repo_root=repo_root,
                git_rev=git_rev,
            )
        finally:
            with suppress(OSError):
                fcntl.flock(flock_fd, fcntl.LOCK_UN)
            with suppress(OSError):
                os.close(flock_fd)


async def ensure_local_hub_binary(
    *,
    fallback_repo_root: Path,
    dest: Path | None = None,
    on_progress: Callable[[str], None] | None = None,
) -> BuildResult | None:
    """Rebuild the local Rust hub binary from the main worktree when auto-build and hub path are configured."""
    if not auto_build_enabled():
        return None
    target_dest = dest if dest is not None else configured_hub_binary()
    if target_dest is None:
        return None
    return await ensure_rust_binary(
        target=local_hub_target(),
        dest=target_dest,
        fallback_repo_root=fallback_repo_root,
        on_progress=on_progress,
    )


async def ensure_remote_rust_binary(
    *,
    system: str,
    arch: str,
    dest: Path,
    fallback_repo_root: Path,
    on_progress: Callable[[str], None] | None = None,
) -> BuildResult | None:
    """Rebuild the Linux remote Rust binary from the main worktree when auto-build is enabled."""
    if not auto_build_enabled():
        return None
    return await ensure_rust_binary(
        target=remote_rust_target(system, arch),
        dest=dest,
        fallback_repo_root=fallback_repo_root,
        on_progress=on_progress,
    )
