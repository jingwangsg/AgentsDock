"""Keep vendor-managed CLI updates from downloading the same release bytes twice."""

import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tempfile


VERSION = r"[0-9]+\.[0-9]+\.[0-9]+"
CODEX_PACKAGE = re.compile(
    rf"https://(?:releases\.openai\.com/codex/releases/|github\.com/openai/codex/releases/download/rust-v)"
    rf"({VERSION})/(codex-package-[a-zA-Z0-9_-]+\.tar\.gz)"
)


def vendor_curl(real_curl, cache, args):
    # Only the versioned Codex archive is interchangeable between the vendor's two hosts.
    # Metadata, checksums, redirects and any future curl invocation keep their native behavior.
    urls = [arg for arg in args if arg.startswith("https://")]
    match = CODEX_PACKAGE.fullmatch(urls[0]) if len(urls) == 1 else None
    if not match or args.count("-o") != 1 or "-C" in args or "--continue-at" in args:
        os.execv(real_curl, [real_curl, *args])
    index = args.index("-o") + 1
    if index == len(args):
        os.execv(real_curl, [real_curl, *args])
    destination = args[index]
    cache.mkdir(mode=0o700, parents=True, exist_ok=True)
    partial = cache / ("-".join(match.groups()) + ".part")
    # Keep the lock alongside `cache` so completed downloads leave `cache` empty and waiters never race an unlinked inode.
    lock_path = cache.parent / f".{cache.name}.lock"
    args[index] = str(partial)
    # Serialize concurrent curl wrappers targeting the same versioned archive on shared $HOME.
    with lock_path.open("a+b") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        resume = partial.exists() and partial.stat().st_size > 0
        if resume:
            transfer = subprocess.run([real_curl, "-C", "-", "-w", "%{http_code}", *args], stdout=subprocess.PIPE)
            result = transfer.returncode
        else:
            result = subprocess.run([real_curl, *args]).returncode
        if resume and (result == 33 or (result == 22 and transfer.stdout.strip() == b"416")):
            # A mirror may reject the old offset. Let it serve the complete archive once.
            partial.unlink(missing_ok=True)
            result = subprocess.run([real_curl, *args]).returncode
        if result == 0:
            # The native installer verifies the archive digest before extraction.
            shutil.move(str(partial), destination)
        return result


def signed_by(path, team, identifier):
    requirement = f'=anchor apple generic and identifier "{identifier}" and certificate leaf[subject.OU] = "{team}"'
    subprocess.run(["/usr/bin/codesign", "--verify", "--strict", "-R", requirement, path],
                   check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def sha256_file(path):
    checksum = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            checksum.update(block)
    return checksum.hexdigest()


def resume_file(curl, url, path, size):
    if path.exists() and path.stat().st_size == size:
        return
    result = subprocess.run([*curl, "--speed-limit", "512", "--speed-time", "45", "-C", "-", "-o", path, url])
    if result.returncode == 33:
        subprocess.run([*curl, "--speed-limit", "512", "--speed-time", "45", "-o", path, url], check=True)
    else:
        result.check_returncode()


def reuse_codex_release(standalone, executable):
    daemon_releases = standalone.parent / "app-server-daemon" / "releases"
    current = daemon_releases.parent / "current"
    if not current.is_symlink():
        return
    source = current.resolve(strict=True)
    target = {"arm64": "aarch64", "x86_64": "x86_64"}.get(platform.machine())
    suffix = f"-{target}-apple-darwin"
    version = source.name.removesuffix(suffix)
    installed = executable.resolve().parent.parent.name.removesuffix(suffix)
    if (source.parent != daemon_releases.resolve() or source.name != version + suffix
            or not re.fullmatch(VERSION, version) or not re.fullmatch(VERSION, installed)
            or tuple(map(int, version.split("."))) <= tuple(map(int, installed.split(".")))):
        return
    destination = standalone / "releases" / source.name
    if destination.exists():
        return
    manifest = json.loads((source / "codex-package.json").read_text())
    if (manifest.get("version"), manifest.get("target"), manifest.get("layoutVersion")) != (version, suffix[1:], 1):
        return
    # Share the installer's lock and publish a complete copy. The daemon prunes its own tree.
    with (standalone / "install.lock").open("a+b") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if destination.exists():
            return
        with tempfile.TemporaryDirectory(dir=destination.parent) as temp:
            stage = Path(temp) / "package"
            shutil.copytree(source, stage, symlinks=True)
            for rel, identifier in [("bin/codex", "codex"), ("bin/codex-code-mode-host", "codex-code-mode-host"),
                                    ("bin/codex-exec-server", "codex-exec-server"), ("codex-path/rg", "com.openai.codex.rg")]:
                binary = stage / rel
                if binary.resolve().parent.parent != stage.resolve():
                    raise ValueError("unexpected Codex binary location")
                signed_by(binary, "2DC432GLL2", identifier)
            stage.rename(destination)
    print(f"Reused the installed Codex daemon package {version}.", flush=True)


def use_smaller_claude_download(curl, url, base, version, arch, partial, size, digest):
    manifest = json.loads(subprocess.check_output([*curl, "--max-time", "12", base + "/manifest.zst.json"]))
    artifact = manifest["platforms"]["darwin-" + arch]
    zsize, zhash = artifact["size"], artifact["checksum"]
    if manifest.get("version") != version or not re.fullmatch("[a-f0-9]{64}", zhash):
        return
    archive = partial.parent / (zhash + ".zst.part")
    offset = archive.stat().st_size if archive.exists() else 0
    if not 0 <= zsize - offset < size - partial.stat().st_size:
        return
    resume_file(curl, url + ".zst", archive, zsize)
    if archive.stat().st_size == zsize and sha256_file(archive) == zhash:
        with tempfile.TemporaryDirectory(dir=partial.parent) as temp:
            decoded = Path(temp) / "claude"
            with decoded.open("wb") as output:
                subprocess.run(["zstd", "-dq", "-c", archive], stdout=output, check=True)
            if decoded.stat().st_size == size and sha256_file(decoded) == digest:
                decoded.replace(partial)
    archive.unlink(missing_ok=True)


def resume_claude_release(executable):
    versions = executable.resolve().parent
    installed = executable.resolve().name
    if not re.fullmatch(VERSION, installed):
        return
    cache = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "claude"
    candidates = []
    for source in (cache / "staging").glob("*/claude"):
        match = re.fullmatch(rf"({VERSION})\.([0-9]+)\.[^/]+", source.parent.name)
        if not match or not source.is_file() or source.is_symlink() or source.parent.is_symlink():
            continue
        version, pid = match.groups()
        if tuple(map(int, version.split("."))) <= tuple(map(int, installed.split("."))):
            continue
        target = versions / version
        if target.is_symlink() or not target.is_file() or target.stat().st_size != 0:
            continue
        try:
            os.kill(int(pid), 0)
        except ProcessLookupError:
            candidates.append((source.stat().st_mtime, source, target))
    if not candidates:
        return
    _, source, target = max(candidates)
    arch = {"arm64": "arm64", "x86_64": "x64"}.get(platform.machine())
    if not arch:
        return
    base = f"https://downloads.claude.ai/claude-code-releases/{target.name}"
    curl = ["curl", "-fsSL", "--connect-timeout", "10"]
    manifest = json.loads(subprocess.check_output([*curl, "--max-time", "12", base + "/manifest.json"]))
    asset = manifest["platforms"]["darwin-" + arch]
    size, digest = asset["size"], asset["checksum"]
    if manifest.get("version") != target.name or not re.fullmatch("[a-f0-9]{64}", digest) or not 0 <= source.stat().st_size <= size:
        return
    cache = cache / "agentsdock-update"
    cache.mkdir(mode=0o700, exist_ok=True)
    with (cache / "resume.lock").open("a+b") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if target.stat().st_size != 0:
            return
        partial = cache / (digest + ".part")
        if not partial.exists() or partial.stat().st_size < source.stat().st_size:
            shutil.copyfile(source, partial)
        url = f"{base}/darwin-{arch}/claude"
        if partial.stat().st_size < size and shutil.which("zstd"):
            try:
                use_smaller_claude_download(curl, url, base, target.name, arch, partial, size, digest)
            except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
                # The uncompressed artifact is also present on releases without a usable zstd manifest.
                print("Continuing the uncompressed Claude download.", flush=True)
        resume_file(curl, url, partial, size)
        if partial.stat().st_size != size or sha256_file(partial) != digest:
            partial.unlink()
            raise ValueError("incomplete or mismatched Claude release")
        signed_by(partial, "Q6L2SF6YDW", "com.anthropic.claude-code")
        # Only fill the vendor's empty version entry. Its updater selects the configured channel and launcher.
        with tempfile.TemporaryDirectory(dir=versions) as temp:
            stage = Path(temp) / "claude"
            shutil.copyfile(partial, stage)
            stage.chmod(0o755)
            if not target.is_symlink() and target.stat().st_size == 0:
                stage.replace(target)
        partial.unlink()
    print(f"Resumed and verified Claude Code {target.name}.", flush=True)


def update_npm_codex(executable, package):
    # The caller holds the shared HOME lock. Reinstalling the same release on each host
    # can leave NFS holding npm's retirement directory open under a running Codex process.
    try:
        latest = subprocess.check_output(
            ["npm", "view", "@openai/codex@latest", "version", "--prefer-online", "--fetch-retries=0"],
            text=True, stderr=subprocess.DEVNULL, timeout=12,
        ).strip()
        if re.fullmatch(VERSION, latest):
            version = subprocess.check_output([executable, "--version"], text=True, timeout=10).strip()
            if version in (latest, f"codex-cli {latest}"):
                print(f"Codex {latest} is up to date.")
                return 0
    except (OSError, subprocess.SubprocessError):
        # Only a confirmed match can skip the vendor updater.
        pass

    result = subprocess.run([executable, "update"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    output = result.stdout.decode("utf-8", "replace")
    match = re.search(r"ENOTEMPTY: directory not empty, rename '([^'\n]+)' -> '([^'\n]+)'", output)
    if result.returncode and match:
        source, retired = map(Path, match.groups())
        # Never delete a tree or trust an arbitrary path printed by a CLI. Preserve even
        # open .nfs files by moving just the conflicting sibling on the same filesystem.
        if (source.name == "codex" and source.parent == retired.parent
                and source.parent.resolve() == package.parent and not source.is_symlink()
                and re.fullmatch(r"\.codex-[A-Za-z0-9]{8}", retired.name)
                and retired.is_dir() and not retired.is_symlink()):
            backup = Path(tempfile.mkdtemp(prefix=".agentsdock-retired-", dir=package.parent))
            retired.rename(backup / retired.name)
            print("Preserved npm's previous Codex directory. Retrying the update once.", flush=True)
            return subprocess.run([executable, "update"]).returncode
    print(output, end="")
    return result.returncode


def update(backend, executable):
    executable = Path(executable)
    if backend == "codex" and executable.resolve().parts[-6:] == ("lib", "node_modules", "@openai", "codex", "bin", "codex.js"):
        return update_npm_codex(executable, executable.resolve().parent.parent)
    codex_home = Path(os.environ.get("CODEX_HOME") or Path.home() / ".codex")
    standalone = codex_home / "packages" / "standalone"
    try:
        if sys.platform == "darwin":
            if backend == "claude":
                resume_claude_release(executable)
            else:
                reuse_codex_release(standalone, executable)
    except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError) as exc:
        print(f"Could not reuse the {backend} download ({type(exc).__name__}); continuing with its updater.", flush=True)
    real_curl = shutil.which("curl")
    if backend != "codex" or not real_curl:
        os.execv(executable, [str(executable), "update"])
    with tempfile.TemporaryDirectory(prefix="agentsdock-update-") as directory:
        launcher = Path(directory) / "curl"
        command = [sys.executable, str(Path(__file__).resolve()), "--curl", real_curl, str(standalone / "download-cache")]
        launcher.write_text("#!/bin/sh\nexec " + " ".join(map(shlex.quote, command)) + ' "$@"\n')
        launcher.chmod(0o700)
        env = {**os.environ, "PATH": directory + os.pathsep + os.environ.get("PATH", os.defpath)}
        return subprocess.run([executable, "update"], env=env).returncode


if __name__ == "__main__":
    if sys.argv[1] == "--curl":
        sys.exit(vendor_curl(sys.argv[2], Path(sys.argv[3]), sys.argv[4:]))
    sys.exit(update(sys.argv[1], sys.argv[2]))
