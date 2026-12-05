"""Collect, package, and install Hub skills so Antigravity on any server sees every Hub skill.

The Hub scans its own Antigravity and peer agent skill directories (~/.gemini/skills,
~/.gemini/config/skills.json, ~/.agents/skills, ~/.claude/skills, ~/.codex/skills,
~/.cursor/skills, ~/.config/opencode/skills, plus any upstream-synced bundle when acting
as a delegated hub) into a bounded, deterministic gzip tarball rooted at `.agents/skills/`.

Receivers extract the tarball atomically into `$STATE_DIR/hub-antigravity-skills` and pass
that directory to `agy acp` via `additionalDirectories`. This leaves each remote host's own
`$HOME/.gemini` untouched, avoids shared-HOME races on clusters, and preserves workspace
`.agents/skills` precedence.
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import tarfile
import tempfile
import threading
from typing import Any, Mapping

SYNCED_DIR_NAME = "hub-antigravity-skills"
LOCAL_EXTRA_DIR_NAME = "hub-antigravity-skills-local"
MANIFEST_FILENAME = "manifest.json"
SKILLS_REL_PARTS = (".agents", "skills")

MAX_COMPRESSED_BYTES = 32 * 1024 * 1024
MAX_UNCOMPRESSED_BYTES = 64 * 1024 * 1024
MAX_SKILLS = 512
MAX_FILES = 8192
MAX_FILE_BYTES = 8 * 1024 * 1024
MAX_SKILLS_JSON_DEPTH = 8

SKIP_DIR_NAMES = frozenset({
    ".git",
    ".venv",
    "__pycache__",
    "node_modules",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
})
SKIP_FILE_NAMES = frozenset({".DS_Store"})
SKIP_FILE_SUFFIXES = (".pyc", ".pyo")
SAFE_SKILL_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")
DIGEST_RE = re.compile(r"^[a-f0-9]{64}$")

_CACHE_LOCK = threading.Lock()
_BUNDLE_CACHE: dict[tuple[str, str], tuple[str, "SkillsBundle"]] = {}
_INSTALL_LOCKS: dict[str, threading.Lock] = {}


@dataclass(frozen=True)
class SkillsBundle:
    digest: str
    tarball: bytes
    skill_names: tuple[str, ...]
    file_count: int


def _install_lock(target: Path) -> threading.Lock:
    key = str(target.resolve())
    with _CACHE_LOCK:
        lock = _INSTALL_LOCKS.get(key)
        if lock is None:
            lock = threading.Lock()
            _INSTALL_LOCKS[key] = lock
        return lock


def _now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _safe_skill_name(name: str) -> bool:
    return bool(name) and name not in (".", "..") and SAFE_SKILL_NAME_RE.fullmatch(name) is not None


def _resolve_path(raw: str, *, base: Path, home: Path) -> Path | None:
    text = raw.strip()
    if not text:
        return None
    if text == "~":
        candidate = home
    elif text.startswith(("~/", "~\\")):
        candidate = home / text[2:]
    else:
        p = Path(text)
        candidate = p if p.is_absolute() else (base / p)
    try:
        return candidate.resolve(strict=True)
    except OSError:
        return None


def _register_dir_skills(
    directory: Path,
    skills: dict[str, Path],
    native_names: set[str] | None,
    *,
    include_only: set[str] | None = None,
    exclude: set[str] = frozenset(),
) -> None:
    try:
        resolved = directory.resolve(strict=True)
    except OSError:
        return
    if not resolved.is_dir():
        return
    if (resolved / "SKILL.md").is_file():
        name = directory.name if _safe_skill_name(directory.name) else resolved.name
        if (
            _safe_skill_name(name)
            and (include_only is None or name in include_only)
            and name not in exclude
            and len(skills) < MAX_SKILLS
        ):
            skills.setdefault(name, resolved)
            if native_names is not None:
                native_names.add(name)
        return
    try:
        children = sorted(resolved.iterdir(), key=lambda p: p.name)
    except OSError:
        return
    for child in children:
        name = child.name
        if not _safe_skill_name(name):
            continue
        if (include_only is not None and name not in include_only) or name in exclude:
            continue
        try:
            target = child.resolve(strict=True)
        except OSError:
            continue
        if not target.is_dir() or not (target / "SKILL.md").is_file():
            continue
        if len(skills) >= MAX_SKILLS:
            break
        skills.setdefault(name, target)
        if native_names is not None:
            native_names.add(name)


def _load_skills_json(
    config_path: Path,
    home: Path,
    skills: dict[str, Path],
    native_names: set[str],
    *,
    visited: set[Path],
    depth: int = 0,
) -> None:
    if depth >= MAX_SKILLS_JSON_DEPTH:
        return
    try:
        resolved = config_path.resolve(strict=True)
    except OSError:
        return
    if resolved in visited or not resolved.is_file():
        return
    visited.add(resolved)
    try:
        data = json.loads(resolved.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return
    if not isinstance(data, dict):
        return
    base = resolved.parent
    inherits = data.get("inherits")
    if isinstance(inherits, list):
        for raw_parent in inherits:
            if isinstance(raw_parent, str):
                parent_raw_path = raw_parent
            elif isinstance(raw_parent, dict) and isinstance(raw_parent.get("path"), str):
                parent_raw_path = raw_parent["path"]
            else:
                continue
            parent_path = _resolve_path(parent_raw_path, base=base, home=home)
            if parent_path is not None:
                _load_skills_json(parent_path, home, skills, native_names, visited=visited, depth=depth + 1)
    entries = data.get("entries")
    if not isinstance(entries, list):
        return
    for entry in entries:
        if not isinstance(entry, dict):
            continue
        raw_path = entry.get("path")
        if not isinstance(raw_path, str):
            continue
        target = _resolve_path(raw_path, base=base, home=home)
        if target is None:
            continue
        inc_raw = entry.get("include_only")
        inc = {str(x) for x in inc_raw if isinstance(x, str)} if isinstance(inc_raw, list) else None
        exc_raw = entry.get("exclude")
        exc = {str(x) for x in exc_raw if isinstance(x, str)} if isinstance(exc_raw, list) else frozenset()
        _register_dir_skills(target, skills, native_names, include_only=inc, exclude=exc)


def discover_hub_skills(
    home: Path,
    state_dir: Path,
    *,
    env: Mapping[str, str] | None = None,
) -> tuple[dict[str, Path], set[str]]:
    """Return ``(skill_name -> resolved_dir, native_antigravity_skill_names)`` for this server."""
    environ = env if env is not None else os.environ
    skills: dict[str, Path] = {}
    native_names: set[str] = set()

    # 1. Native Antigravity sources (same sources `agy` discovers locally).
    _register_dir_skills(home / ".gemini" / "skills", skills, native_names)
    _load_skills_json(home / ".gemini" / "config" / "skills.json", home, skills, native_names, visited=set())
    _register_dir_skills(home / ".agents" / "skills", skills, native_names)

    # 2. Peer agent skill directories on the Hub (Claude, Codex, Cursor, OpenCode).
    claude_dir = Path(environ["CLAUDE_CONFIG_DIR"]).expanduser() if environ.get("CLAUDE_CONFIG_DIR") else (home / ".claude")
    codex_dir = Path(environ["CODEX_HOME"]).expanduser() if environ.get("CODEX_HOME") else (home / ".codex")
    xdg_config = Path(environ["XDG_CONFIG_HOME"]).expanduser() if environ.get("XDG_CONFIG_HOME") else (home / ".config")
    for root in (
        claude_dir / "skills",
        codex_dir / "skills",
        home / ".cursor" / "skills",
        xdg_config / "opencode" / "skills",
    ):
        _register_dir_skills(root, skills, None)

    # 3. Upstream-synced Hub skills (so a delegated standalone hub relays all Mac Hub skills onward).
    _register_dir_skills(state_dir / SYNCED_DIR_NAME / Path(*SKILLS_REL_PARTS), skills, None)
    return skills, native_names


def _iter_skill_files(skill_name: str, src_root: Path):
    """Yield ``(arcname, path, stat_result)`` for regular files in ``src_root`` with cycle protection."""
    try:
        root_stat = os.stat(src_root)
    except OSError:
        return
    if not stat.S_ISDIR(root_stat.st_mode):
        return

    stack: list[tuple[Path, PurePosixPath, frozenset[tuple[int, int]]]] = [
        (src_root, PurePosixPath(*SKILLS_REL_PARTS, skill_name), frozenset({(root_stat.st_dev, root_stat.st_ino)}))
    ]
    while stack:
        current_dir, rel_prefix, ancestors = stack.pop()
        try:
            entries = sorted(os.scandir(current_dir), key=lambda e: e.name)
        except OSError:
            continue
        subdirs: list[tuple[Path, PurePosixPath, frozenset[tuple[int, int]]]] = []
        for entry in entries:
            name = entry.name
            if not name or name in (".", "..") or "/" in name or "\\" in name or "\x00" in name:
                continue
            try:
                st = os.stat(entry.path, follow_symlinks=True)
            except OSError:
                continue
            if stat.S_ISDIR(st.st_mode):
                if name in SKIP_DIR_NAMES:
                    continue
                node = (st.st_dev, st.st_ino)
                if node in ancestors:
                    continue
                subdirs.append((Path(entry.path), rel_prefix / name, ancestors | {node}))
            elif stat.S_ISREG(st.st_mode):
                if name in SKIP_FILE_NAMES or name.endswith(SKIP_FILE_SUFFIXES):
                    continue
                yield (rel_prefix / name).as_posix(), Path(entry.path), st
        # Push in reverse sorted order so LIFO pops in sorted order.
        for item in reversed(subdirs):
            stack.append(item)


def _signature_for_skills(skills: Mapping[str, Path]) -> tuple[str, list[tuple[str, Path, int, int]], tuple[str, ...]]:
    sig_hash = hashlib.sha256()
    collected: list[tuple[str, Path, int, int]] = []
    skill_names = tuple(sorted(skills))
    total_bytes = 0
    for skill_name in skill_names:
        src_root = skills[skill_name]
        sig_hash.update(f"S:{skill_name}:{src_root}\n".encode("utf-8", "surrogateescape"))
        for arcname, path, st in _iter_skill_files(skill_name, src_root):
            if len(collected) >= MAX_FILES:
                break
            if st.st_size > MAX_FILE_BYTES:
                continue
            if total_bytes + st.st_size > MAX_UNCOMPRESSED_BYTES:
                break
            mode = 0o755 if (st.st_mode & 0o111) else 0o644
            total_bytes += st.st_size
            collected.append((arcname, path, mode, st.st_size))
            sig_hash.update(f"F:{arcname}:{st.st_size}:{st.st_mtime_ns}:{mode}\n".encode("utf-8", "surrogateescape"))
    return sig_hash.hexdigest(), collected, skill_names


def _build_bundle_from_collected(
    skill_names: tuple[str, ...],
    collected: list[tuple[str, Path, int, int]],
) -> SkillsBundle:
    content_hash = hashlib.sha256()
    buf = io.BytesIO()
    written_files = 0
    included_skills: set[str] = set()
    with tarfile.open(fileobj=buf, mode="w:gz", compresslevel=6) as tar:
        for arcname, path, mode, _expected_size in sorted(collected, key=lambda item: item[0]):
            try:
                data = path.read_bytes()
            except OSError:
                continue
            if len(data) > MAX_FILE_BYTES:
                continue
            parts = PurePosixPath(arcname).parts
            if len(parts) >= 4 and parts[3] == "SKILL.md":
                included_skills.add(parts[2])
            file_sha = hashlib.sha256(data).hexdigest()
            content_hash.update(f"{arcname}\0{mode:o}\0{file_sha}\n".encode("utf-8"))
            info = tarfile.TarInfo(arcname)
            info.size = len(data)
            info.mode = mode
            info.mtime = 0
            info.uid = 0
            info.gid = 0
            info.uname = ""
            info.gname = ""
            tar.addfile(info, io.BytesIO(data))
            written_files += 1
    tarball = buf.getvalue()
    if len(tarball) > MAX_COMPRESSED_BYTES:
        raise ValueError(f"Antigravity skills bundle exceeds {MAX_COMPRESSED_BYTES} bytes.")
    return SkillsBundle(
        digest=content_hash.hexdigest(),
        tarball=tarball,
        skill_names=tuple(name for name in skill_names if name in included_skills),
        file_count=written_files,
    )


def build_skills_bundle(
    home: Path,
    state_dir: Path,
    *,
    env: Mapping[str, str] | None = None,
) -> SkillsBundle:
    """Collect and package all Hub skills into a deterministic gzipped tarball (cached by stat signature)."""
    skills, _native = discover_hub_skills(home, state_dir, env=env)
    signature, collected, skill_names = _signature_for_skills(skills)
    cache_key = (str(home.resolve()), str(state_dir.resolve()))
    with _CACHE_LOCK:
        cached = _BUNDLE_CACHE.get(cache_key)
        if cached is not None and cached[0] == signature:
            return cached[1]
    bundle = _build_bundle_from_collected(skill_names, collected)
    with _CACHE_LOCK:
        _BUNDLE_CACHE[cache_key] = (signature, bundle)
    return bundle


def _invalidate_cache_for_state_dir(state_dir: Path) -> None:
    target = str(state_dir.resolve())
    with _CACHE_LOCK:
        for key in [k for k in _BUNDLE_CACHE if k[1] == target]:
            _BUNDLE_CACHE.pop(key, None)


def _validate_archive_member_path(raw_name: str) -> PurePosixPath:
    if not raw_name or "\x00" in raw_name or "\\" in raw_name or raw_name.startswith("/"):
        raise ValueError(f"Unsafe Antigravity skill archive path: {raw_name!r}")
    normalized = raw_name.lstrip("./") if raw_name.startswith("./") else raw_name
    path = PurePosixPath(normalized)
    parts = path.parts
    if any(part in ("", ".", "..") for part in parts):
        raise ValueError(f"Unsafe Antigravity skill archive path: {raw_name!r}")
    if len(parts) < 3 or parts[:2] != SKILLS_REL_PARTS or not _safe_skill_name(parts[2]):
        raise ValueError(f"Archive path outside .agents/skills/<name>: {raw_name!r}")
    return path


def _atomic_swap_directory(staging: Path, target: Path) -> None:
    backup = target.parent / f".{target.name}.old-{os.getpid()}-{threading.get_ident()}"
    if backup.exists():
        shutil.rmtree(backup, ignore_errors=True)
    moved_old = False
    try:
        if target.exists():
            os.replace(target, backup)
            moved_old = True
        os.replace(staging, target)
    except Exception:
        if moved_old and not target.exists() and backup.exists():
            try:
                os.replace(backup, target)
            except OSError:
                pass
        raise
    finally:
        if backup.exists():
            shutil.rmtree(backup, ignore_errors=True)


def install_skills_bundle(
    state_dir: Path,
    payload: bytes,
    *,
    expected_digest: str | None = None,
) -> dict[str, Any]:
    """Validate and atomically install a Hub skills tarball into ``state_dir/hub-antigravity-skills``."""
    if not isinstance(payload, (bytes, bytearray)):
        raise ValueError("Antigravity skills payload must be bytes.")
    if len(payload) > MAX_COMPRESSED_BYTES:
        raise ValueError(f"Antigravity skills payload exceeds {MAX_COMPRESSED_BYTES} bytes.")
    if expected_digest is not None and not DIGEST_RE.fullmatch(expected_digest):
        raise ValueError("Invalid Antigravity skills digest header.")

    entries: list[tuple[PurePosixPath, int, bytes]] = []
    skill_dirs_with_md: set[str] = set()
    all_skill_dirs: set[str] = set()
    total_bytes = 0
    seen_paths: set[str] = set()

    try:
        with tarfile.open(fileobj=io.BytesIO(payload), mode="r:gz") as tar:
            for member in tar.getmembers():
                if member.isdir():
                    continue
                if not member.isfile():
                    raise ValueError(f"Unsupported non-regular entry in Antigravity skills archive: {member.name!r}")
                rel_path = _validate_archive_member_path(member.name)
                if len(rel_path.parts) < 4:
                    raise ValueError(f"Archive file must sit inside a skill directory: {member.name!r}")
                key = rel_path.as_posix()
                if key in seen_paths:
                    raise ValueError(f"Duplicate entry in Antigravity skills archive: {key!r}")
                seen_paths.add(key)
                if member.size < 0 or member.size > MAX_FILE_BYTES:
                    raise ValueError(f"Skill file exceeds size limit: {key!r}")
                if len(entries) >= MAX_FILES:
                    raise ValueError("Antigravity skills archive exceeds file count limit.")
                total_bytes += member.size
                if total_bytes > MAX_UNCOMPRESSED_BYTES:
                    raise ValueError("Antigravity skills archive exceeds uncompressed size limit.")
                stream = tar.extractfile(member)
                if stream is None:
                    raise ValueError(f"Could not read archive entry: {key!r}")
                data = stream.read(MAX_FILE_BYTES + 1)
                if len(data) != member.size or len(data) > MAX_FILE_BYTES:
                    raise ValueError(f"Archive entry size mismatch: {key!r}")
                mode = 0o755 if (member.mode & 0o111) else 0o644
                skill_name = rel_path.parts[2]
                all_skill_dirs.add(skill_name)
                if len(all_skill_dirs) > MAX_SKILLS:
                    raise ValueError("Antigravity skills archive exceeds skill count limit.")
                if len(rel_path.parts) == 4 and rel_path.parts[3] == "SKILL.md":
                    skill_dirs_with_md.add(skill_name)
                entries.append((rel_path, mode, data))
    except tarfile.TarError as exc:
        raise ValueError(f"Invalid Antigravity skills archive: {exc}") from None

    # Compute canonical digest in deterministic path order (same formula as _build_bundle_from_collected).
    entries.sort(key=lambda item: item[0].as_posix())
    content_hash = hashlib.sha256()
    for rel_path, mode, data in entries:
        file_sha = hashlib.sha256(data).hexdigest()
        content_hash.update(f"{rel_path.as_posix()}\0{mode:o}\0{file_sha}\n".encode("utf-8"))
    digest = content_hash.hexdigest()
    if expected_digest is not None and digest != expected_digest:
        raise ValueError("Antigravity skills digest mismatch.")

    skill_names = sorted(skill_dirs_with_md)
    synced_at = _now_iso()
    manifest = {
        "digest": digest,
        "count": len(skill_names),
        "skills": skill_names,
        "file_count": len(entries),
        "synced_at": synced_at,
    }

    state_dir.mkdir(parents=True, exist_ok=True)
    target = state_dir / SYNCED_DIR_NAME
    with _install_lock(target):
        staging = Path(tempfile.mkdtemp(prefix=f".{SYNCED_DIR_NAME}-stage-", dir=state_dir))
        try:
            (staging / Path(*SKILLS_REL_PARTS)).mkdir(parents=True, exist_ok=True)
            for rel_path, mode, data in entries:
                dest = staging.joinpath(*rel_path.parts)
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_bytes(data)
                os.chmod(dest, mode)
            (staging / MANIFEST_FILENAME).write_text(
                json.dumps(manifest, indent=2, sort_keys=True) + "\n",
                encoding="utf-8",
            )
            _atomic_swap_directory(staging, target)
        except Exception:
            shutil.rmtree(staging, ignore_errors=True)
            raise
    _invalidate_cache_for_state_dir(state_dir)
    return manifest


def synced_skills_status(state_dir: Path) -> dict[str, Any]:
    """Return status metadata for the currently installed synced Hub skills directory."""
    target = state_dir / SYNCED_DIR_NAME
    manifest_path = target / MANIFEST_FILENAME
    skills_root = target / Path(*SKILLS_REL_PARTS)
    if not skills_root.is_dir() or not manifest_path.is_file():
        return {"digest": None, "count": 0, "skills": [], "file_count": 0, "synced_at": None}
    try:
        data = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {"digest": None, "count": 0, "skills": [], "file_count": 0, "synced_at": None}
    if not isinstance(data, dict):
        return {"digest": None, "count": 0, "skills": [], "file_count": 0, "synced_at": None}
    digest = data.get("digest") if isinstance(data.get("digest"), str) and DIGEST_RE.fullmatch(data["digest"]) else None
    skills = [str(x) for x in data.get("skills") or [] if isinstance(x, str)]
    return {
        "digest": digest,
        "count": len(skills),
        "skills": skills,
        "file_count": int(data.get("file_count") or 0),
        "synced_at": data.get("synced_at") if isinstance(data.get("synced_at"), str) else None,
    }


def _materialize_extra_skills(state_dir: Path, extra_skills: Mapping[str, Path]) -> Path | None:
    target = state_dir / LOCAL_EXTRA_DIR_NAME
    if not extra_skills:
        if target.exists():
            with _install_lock(target):
                shutil.rmtree(target, ignore_errors=True)
        return None
    _sig, collected, skill_names = _signature_for_skills(extra_skills)
    bundle = _build_bundle_from_collected(skill_names, collected)
    if not bundle.skill_names:
        return None
    manifest_path = target / MANIFEST_FILENAME
    with _install_lock(target):
        if (target / Path(*SKILLS_REL_PARTS)).is_dir() and manifest_path.is_file():
            try:
                existing = json.loads(manifest_path.read_text(encoding="utf-8"))
                if isinstance(existing, dict) and existing.get("digest") == bundle.digest:
                    return target.resolve()
            except (OSError, ValueError):
                pass
        state_dir.mkdir(parents=True, exist_ok=True)
        staging = Path(tempfile.mkdtemp(prefix=f".{LOCAL_EXTRA_DIR_NAME}-stage-", dir=state_dir))
        try:
            with tarfile.open(fileobj=io.BytesIO(bundle.tarball), mode="r:gz") as tar:
                for member in tar.getmembers():
                    if not member.isfile():
                        continue
                    rel_path = _validate_archive_member_path(member.name)
                    stream = tar.extractfile(member)
                    if stream is None:
                        continue
                    dest = staging.joinpath(*rel_path.parts)
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    dest.write_bytes(stream.read())
                    os.chmod(dest, 0o755 if (member.mode & 0o111) else 0o644)
            (staging / MANIFEST_FILENAME).write_text(
                json.dumps({"digest": bundle.digest, "skills": list(bundle.skill_names)}, indent=2) + "\n",
                encoding="utf-8",
            )
            _atomic_swap_directory(staging, target)
        except Exception:
            shutil.rmtree(staging, ignore_errors=True)
            raise
    return target.resolve()


def runtime_skill_directories(
    home: Path,
    state_dir: Path,
    *,
    is_remote: bool,
    env: Mapping[str, str] | None = None,
) -> list[str]:
    """Return ``additionalDirectories`` roots giving ``agy acp`` access to every Hub skill."""
    directories: list[str] = []
    synced_target = state_dir / SYNCED_DIR_NAME
    synced_status = synced_skills_status(state_dir)
    if synced_status["count"] > 0 and (synced_target / Path(*SKILLS_REL_PARTS)).is_dir():
        directories.append(str(synced_target.resolve()))

    if not is_remote:
        all_skills, native_names = discover_hub_skills(home, state_dir, env=env)
        synced_names = set(synced_status["skills"])
        extra = {
            name: path
            for name, path in all_skills.items()
            if name not in native_names and name not in synced_names
        }
        extra_dir = _materialize_extra_skills(state_dir, extra)
        if extra_dir is not None:
            directories.append(str(extra_dir))

    return directories
