"""Tests for main-worktree on-demand Rust rebuilding across hub restart, redeploy, and update-all."""

from __future__ import annotations

import asyncio
import gzip
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import httpx
from fastapi import FastAPI

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import remote_servers as rs  # noqa: E402
import rust_release_builder as rrb  # noqa: E402


def _seed_rust_repo(root: Path, *, source_body: str = "fn main() {}\n", canvas_body: str = "<html>v1</html>") -> None:
    (root / "v2" / "crates" / "agentsdock-proto" / "src").mkdir(parents=True, exist_ok=True)
    (root / "v2" / "crates" / "agentsdock-core" / "src").mkdir(parents=True, exist_ok=True)
    (root / "v2" / "crates" / "agentsdock-server-rs" / "src").mkdir(parents=True, exist_ok=True)
    (root / "server" / "canvas_runtime").mkdir(parents=True, exist_ok=True)
    (root / "v2" / "Cargo.toml").write_text("[workspace]\nmembers = []\n", encoding="utf-8")
    (root / "v2" / "Cargo.lock").write_text("# lock v1\n", encoding="utf-8")
    (root / "v2" / "crates" / "agentsdock-proto" / "src" / "lib.rs").write_text("pub const P: u8 = 1;\n", encoding="utf-8")
    (root / "v2" / "crates" / "agentsdock-core" / "src" / "lib.rs").write_text("pub const C: u8 = 1;\n", encoding="utf-8")
    (root / "v2" / "crates" / "agentsdock-server-rs" / "src" / "main.rs").write_text(source_body, encoding="utf-8")
    (root / "server" / "canvas_runtime" / "shell.html").write_text(canvas_body, encoding="utf-8")


def _install_fake_toolchain(bin_dir: Path, *, fail_marker: Path | None = None, delay_s: float = 0.0) -> Path:
    """Create executable fake cargo / rustc / cargo-zigbuild / zig shims and return the build-count log path."""
    bin_dir.mkdir(parents=True, exist_ok=True)
    invocations = bin_dir / "invocations.log"

    def _write_exe(name: str, body: str) -> None:
        path = bin_dir / name
        path.write_text(body, encoding="utf-8")
        path.chmod(0o755)

    _write_exe("rustc", "#!/bin/sh\necho 'rustc 1.98.1 (test)'\n")
    _write_exe("zig", "#!/bin/sh\necho '0.17.1'\n")
    _write_exe("cargo-zigbuild", "#!/bin/sh\nexit 0\n")
    _write_exe(
        "cargo",
        f"""#!/usr/bin/env python3
import hashlib, os, pathlib, sys, time
args = sys.argv[1:]
subcmd = args[0] if args else ""
target = None
for idx, item in enumerate(args):
    if item == "--target" and idx + 1 < len(args):
        target = args[idx + 1]
delay = float({delay_s!r})
if delay > 0:
    time.sleep(delay)
with open({str(invocations)!r}, "a", encoding="utf-8") as fh:
    fh.write(f"{{subcmd}}|{{target or 'native'}}|{{os.getcwd()}}\\n")
fail_path = {str(fail_marker) if fail_marker else ''!r}
if fail_path and pathlib.Path(fail_path).exists():
    print("error[E0425]: cannot find value `broken` in this scope", flush=True)
    sys.exit(101)
cwd = pathlib.Path(os.getcwd())
src_digest = hashlib.sha256(
    (cwd / "crates/agentsdock-server-rs/src/main.rs").read_bytes()
    + (cwd.parent / "server/canvas_runtime/shell.html").read_bytes()
).hexdigest()
if target:
    triple = target.split(".")[0]
    out = cwd / "target" / triple / "release" / "agentsdock-server-rs"
else:
    out = cwd / "target" / "release" / "agentsdock-server-rs"
out.parent.mkdir(parents=True, exist_ok=True)
out.write_bytes(f"\\x7fFAKEBIN:{{subcmd}}:{{target or 'native'}}:{{src_digest}}\\n".encode("utf-8"))
out.chmod(0o755)
print("Compiling agentsdock-server-rs v2.0.0-alpha.1", flush=True)
print("Finished `release` profile [optimized] target(s) in 0.01s", flush=True)
""",
    )
    return invocations


class RustReleaseBuilderTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory(prefix="agentsdock-rust-builder-")
        self.addCleanup(self.tmp.cleanup)
        self.tmp_path = Path(self.tmp.name)

    def test_resolve_rust_source_root_prefers_main_worktree_from_linked_feature_worktree(self) -> None:
        main_wt = self.tmp_path / "main-repo"
        feat_wt = self.tmp_path / "feature-repo"
        main_wt.mkdir()
        _seed_rust_repo(main_wt)
        git_env = {
            **os.environ,
            "GIT_AUTHOR_NAME": "Test",
            "GIT_AUTHOR_EMAIL": "test@example.com",
            "GIT_COMMITTER_NAME": "Test",
            "GIT_COMMITTER_EMAIL": "test@example.com",
        }
        subprocess.run(["git", "-C", str(main_wt), "init", "-q", "-b", "main"], check=True, env=git_env)
        subprocess.run(["git", "-C", str(main_wt), "add", "."], check=True, env=git_env)
        subprocess.run(["git", "-C", str(main_wt), "commit", "-q", "-m", "init"], check=True, env=git_env)
        subprocess.run(
            ["git", "-C", str(main_wt), "worktree", "add", "-q", "-b", "exp/other", str(feat_wt)],
            check=True,
            env=git_env,
        )

        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop(rrb.SOURCE_DIR_ENV, None)
            resolved = rrb.resolve_rust_source_root(feat_wt)
        self.assertEqual(resolved, main_wt.resolve())

    def test_fingerprint_tracks_rust_sources_and_embedded_canvas_runtime(self) -> None:
        repo = self.tmp_path / "repo"
        _seed_rust_repo(repo)
        fp0 = rrb.compute_source_fingerprint(repo, "linux-x86_64", "rustc 1.98.1|zig:0.17.1")

        # Unrelated docs or target build artifacts must not invalidate the fingerprint.
        (repo / "docs").mkdir()
        (repo / "docs" / "NOTE.md").write_text("docs only\n", encoding="utf-8")
        (repo / "v2" / "target" / "release").mkdir(parents=True)
        (repo / "v2" / "target" / "release" / "scratch").write_bytes(b"1234")
        self.assertEqual(rrb.compute_source_fingerprint(repo, "linux-x86_64", "rustc 1.98.1|zig:0.17.1"), fp0)

        # Changing server/canvas_runtime (include_bytes! in canvas_api.rs) must invalidate.
        (repo / "server" / "canvas_runtime" / "shell.html").write_text("<html>v2</html>", encoding="utf-8")
        fp_canvas = rrb.compute_source_fingerprint(repo, "linux-x86_64", "rustc 1.98.1|zig:0.17.1")
        self.assertNotEqual(fp_canvas, fp0)
        (repo / "server" / "runtime_cli_cache.py").write_text("# new updater\n", encoding="utf-8")
        fp_updater = rrb.compute_source_fingerprint(repo, "linux-x86_64", "rustc 1.98.1|zig:0.17.1")
        self.assertNotEqual(fp_updater, fp_canvas)

        # Changing Rust source must invalidate.
        (repo / "v2" / "crates" / "agentsdock-server-rs" / "src" / "main.rs").write_text("fn main() { let _ = 2; }\n", encoding="utf-8")
        fp_rs = rrb.compute_source_fingerprint(repo, "linux-x86_64", "rustc 1.98.1|zig:0.17.1")
        self.assertNotEqual(fp_rs, fp_updater)

        # Different target or toolchain must yield a distinct fingerprint.
        self.assertNotEqual(rrb.compute_source_fingerprint(repo, "linux-aarch64", "rustc 1.98.1|zig:0.17.1"), fp_rs)

    def test_ensure_rust_binary_caches_rebuilds_atomically_and_serializes_concurrent_callers(self) -> None:
        repo = self.tmp_path / "repo"
        _seed_rust_repo(repo)
        fail_marker = self.tmp_path / "fail-build"
        bin_dir = self.tmp_path / "fake-bin"
        invocations = _install_fake_toolchain(bin_dir, fail_marker=fail_marker, delay_s=0.05)
        dest = self.tmp_path / "out" / "agentsdock-server-rs-linux-x86_64"
        target = rrb.BuildTarget(
            key="linux-x86_64",
            cargo_subcommand="zigbuild",
            rust_target="x86_64-unknown-linux-gnu.2.28",
            output_rel=Path("target/x86_64-unknown-linux-gnu/release/agentsdock-server-rs"),
        )

        env_patch = {
            "PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}",
            rrb.SOURCE_DIR_ENV: str(repo),
        }
        with mock.patch.dict(os.environ, env_patch):
            # 1. Four concurrent callers trigger exactly one build.
            async def run_concurrent() -> list[rrb.BuildResult]:
                return list(
                    await asyncio.gather(
                        *[
                            rrb.ensure_rust_binary(target=target, dest=dest, fallback_repo_root=repo)
                            for _ in range(4)
                        ]
                    )
                )

            results = asyncio.run(run_concurrent())
            self.assertEqual(sum(1 for r in results if r.rebuilt), 1)
            self.assertEqual(len(invocations.read_text(encoding="utf-8").splitlines()), 1)
            self.assertTrue(dest.is_file())
            self.assertEqual(stat.S_IMODE(dest.stat().st_mode), 0o700)
            v1_bytes = dest.read_bytes()
            self.assertIn(b"zigbuild:x86_64-unknown-linux-gnu.2.28", v1_bytes)

            # 2. Repeat call with unchanged source skips compilation completely.
            cached = asyncio.run(rrb.ensure_rust_binary(target=target, dest=dest, fallback_repo_root=repo))
            self.assertFalse(cached.rebuilt)
            self.assertEqual(len(invocations.read_text(encoding="utf-8").splitlines()), 1)

            # 3. Failed build on modified source leaves existing binary intact and surfaces compiler error.
            (repo / "v2" / "crates" / "agentsdock-server-rs" / "src" / "main.rs").write_text("broken\n", encoding="utf-8")
            fail_marker.write_text("1", encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, r"E0425"):
                asyncio.run(rrb.ensure_rust_binary(target=target, dest=dest, fallback_repo_root=repo))
            self.assertEqual(dest.read_bytes(), v1_bytes)

            # 4. Fixing source rebuilds and atomically replaces the binary.
            fail_marker.unlink()
            (repo / "v2" / "crates" / "agentsdock-server-rs" / "src" / "main.rs").write_text("fn main() { let _ = 42; }\n", encoding="utf-8")
            rebuilt = asyncio.run(rrb.ensure_rust_binary(target=target, dest=dest, fallback_repo_root=repo))
            self.assertTrue(rebuilt.rebuilt)
            self.assertNotEqual(dest.read_bytes(), v1_bytes)

            # 5. Tampering with the installed binary forces a rebuild even if sources didn't change.
            dest.write_bytes(b"corrupted")
            dest.chmod(0o700)
            healed = asyncio.run(rrb.ensure_rust_binary(target=target, dest=dest, fallback_repo_root=repo))
            self.assertTrue(healed.rebuilt)
            self.assertIn(b"zigbuild:x86_64-unknown-linux-gnu.2.28", dest.read_bytes())


class RemoteServersAutoBuildIntegrationTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory(prefix="agentsdock-autobuild-int-")
        self.addCleanup(self.tmp.cleanup)
        self.tmp_path = Path(self.tmp.name)
        self.repo = self.tmp_path / "main-repo"
        _seed_rust_repo(self.repo)
        self.fail_marker = self.tmp_path / "fail-build"
        self.bin_dir = self.tmp_path / "fake-bin"
        self.invocations = _install_fake_toolchain(self.bin_dir, fail_marker=self.fail_marker)

    def test_remote_deploy_auto_builds_and_caches_linux_rust_binary(self) -> None:
        state_dir = self.tmp_path / "state"
        release_dir = self.tmp_path / "rust-releases"
        state_dir.mkdir()
        probe_payload = {
            "os": "Linux",
            "arch": "x86_64",
            "uid": 1000,
            "home": "/home/dev",
            "remote_home": "/home/dev",
            "free_port": 7851,
            "existing_port": 7851,
            "candidate": 0,
            "tmux": True,
        }
        uploaded: list[bytes] = []

        async def fake_run_ssh(_self, job, route, args, *, stdin=None, idle_timeout=180, on_line=None):
            if stdin and b"AGENTSDOCK_RUST_INSTALLER" in stdin:
                return [rs.RESULT_PREFIX + json.dumps({
                    "access_token": "a" * 48,
                    "remote_port": 7851,
                    "install_dir": "/home/dev/.agentsdock-server",
                    "server_version": "2.0.0-beta.1",
                    "server_identity": "srv-id-1",
                    "server_instance_id": "inst-1",
                })]
            return [rs.PROBE_PREFIX + json.dumps(probe_payload)]

        async def fake_upload(_self, job, route, install_dir, tarball):
            uploaded.append(tarball)

        env_patch = {
            "PATH": f"{self.bin_dir}{os.pathsep}{os.environ.get('PATH', '')}",
            rrb.AUTO_BUILD_ENV: "1",
            rrb.SOURCE_DIR_ENV: str(self.repo),
            "AGENTSDOCK_REMOTE_RUST_RELEASE_DIR": str(release_dir),
        }

        async def run() -> tuple[rs.DeployJob, rs.DeployJob]:
            manager = rs.RemoteServerManager(state_dir, source_dir=rs.SERVER_DIR, manage_tunnels=False)
            await manager.start()
            try:
                job1 = manager.start_deploy(rs.RemoteDeployRequest(ssh_host="dev@host-1"))
                assert job1.task is not None
                await job1.task
                assert job1.server is not None
                job2 = manager.start_deploy(None, redeploy_id=job1.server.id, force=True)
                assert job2.task is not None
                await job2.task
                return job1, job2
            finally:
                await manager.stop()

        with (
            mock.patch.dict(os.environ, env_patch),
            mock.patch.object(rs.RemoteServerManager, "_run_ssh", fake_run_ssh),
            mock.patch.object(rs.RemoteServerManager, "_upload", fake_upload),
            mock.patch.object(rs.RemoteServerManager, "_wait_health", mock.AsyncMock(return_value={
                "ok": True,
                "version": "2.0.0-beta.1",
                "server_version": "2.0.0-beta.1",
                "server_identity": "srv-id-1",
                "server_instance_id": "inst-1",
            })),
            mock.patch.object(rs.RemoteServerManager, "_update_clis", mock.AsyncMock()),
            mock.patch.object(rs, "ssh_binary", return_value="/usr/bin/ssh"),
        ):
            job1, job2 = asyncio.run(run())

        self.assertIsNone(job1.error)
        self.assertIsNone(job2.error)
        self.assertEqual(len(uploaded), 2)
        built_file = release_dir / "agentsdock-server-rs-linux-x86_64"
        self.assertTrue(built_file.is_file())
        self.assertEqual(gzip.decompress(uploaded[0]), built_file.read_bytes())
        self.assertEqual(gzip.decompress(uploaded[1]), built_file.read_bytes())
        # Compiled once on first deploy, skipped on second deploy.
        self.assertEqual(len(self.invocations.read_text(encoding="utf-8").splitlines()), 1)

    def test_hub_restart_endpoint_builds_before_kickstart_and_aborts_restart_on_compile_error(self) -> None:
        state_dir = self.tmp_path / "state-hub"
        hub_bin = self.tmp_path / "rust-hub" / "agentsdock-server-rs"
        state_dir.mkdir()
        kicks: list[bool] = []

        async def fake_hub_restart(*, kick: bool = True) -> str | None:
            if kick:
                kicks.append(True)
            return None

        env_patch = {
            "PATH": f"{self.bin_dir}{os.pathsep}{os.environ.get('PATH', '')}",
            rrb.AUTO_BUILD_ENV: "1",
            rrb.SOURCE_DIR_ENV: str(self.repo),
            rrb.HUB_BIN_ENV: str(hub_bin),
        }

        async def run() -> None:
            app = FastAPI()
            manager = rs.RemoteServerManager(
                state_dir,
                source_dir=rs.SERVER_DIR,
                manage_tunnels=False,
            )
            rs.register_remote_server_routes(
                app,
                manager=manager,
                authorize_admin=lambda _req: None,
                websocket_authorized=lambda _ws: True,
                hub_running_chat_count=lambda: 0,
                hub_update_cli=mock.AsyncMock(return_value=("1.0", False)),
                hub_restart=fake_hub_restart,
            )
            await manager.start()
            try:
                transport = httpx.ASGITransport(app=app)
                async with httpx.AsyncClient(transport=transport, base_url="http://test") as client:
                    # 1. Failing Rust build returns job_id, records compiler error, and never kicks launchd.
                    self.fail_marker.write_text("1", encoding="utf-8")
                    resp = await client.post("/api/admin/remote-servers/hub/restart")
                    self.assertEqual(resp.status_code, 202)
                    payload = resp.json()
                    self.assertTrue(payload["restarting"])
                    job_id = payload["job_id"]
                    job = manager.job(job_id)
                    assert job is not None and job.task is not None
                    await job.task
                    status = (await client.get(f"/api/admin/remote-servers/deploy/{job_id}")).json()
                    self.assertTrue(status["done"])
                    self.assertFalse(status["restarting"])
                    self.assertIn("E0425", status["error"] or "")
                    self.assertEqual(kicks, [])
                    self.assertFalse(hub_bin.exists())
                    self.assertFalse(manager.hub_restart_pending())

                    # 2. Fixing the build compiles hub binary and then kicks launchd.
                    self.fail_marker.unlink()
                    resp2 = await client.post("/api/admin/remote-servers/hub/restart")
                    self.assertEqual(resp2.status_code, 202)
                    job2_id = resp2.json()["job_id"]
                    job2 = manager.job(job2_id)
                    assert job2 is not None and job2.task is not None
                    await job2.task
                    status2 = (await client.get(f"/api/admin/remote-servers/deploy/{job2_id}")).json()
                    self.assertTrue(status2["done"])
                    self.assertTrue(status2["restarting"])
                    self.assertIsNone(status2["error"])
                    self.assertTrue(hub_bin.is_file())
                    self.assertEqual(len(kicks), 1)
            finally:
                await manager.stop()

        with (
            mock.patch.dict(os.environ, env_patch),
            mock.patch.object(rs, "HUB_RESTART_DELAY_SECONDS", 0.0),
        ):
            asyncio.run(run())

    def test_update_all_hub_first_builds_hub_before_restart_and_aborts_on_build_failure(self) -> None:
        state_dir = self.tmp_path / "state-update-all"
        hub_bin = self.tmp_path / "rust-hub" / "agentsdock-server-rs"
        state_dir.mkdir()
        kicks: list[bool] = []

        async def fake_hub_restart(*, kick: bool = True) -> str | None:
            if kick:
                kicks.append(True)
            return None

        env_patch = {
            "PATH": f"{self.bin_dir}{os.pathsep}{os.environ.get('PATH', '')}",
            rrb.AUTO_BUILD_ENV: "1",
            rrb.SOURCE_DIR_ENV: str(self.repo),
            rrb.HUB_BIN_ENV: str(hub_bin),
        }

        async def run() -> tuple[rs.DeployJob, rs.DeployJob]:
            manager = rs.RemoteServerManager(
                state_dir,
                source_dir=rs.SERVER_DIR,
                manage_tunnels=False,
            )
            await manager.start()
            try:
                # 1. Build failure aborts update-all without restarting hub or writing restart state.
                self.fail_marker.write_text("1", encoding="utf-8")
                failed_job = manager.start_update_all(
                    hub_update_cli=mock.AsyncMock(return_value=("1.0", False)),
                    hub_restart=fake_hub_restart,
                    force=True,
                    hub_first=True,
                )
                assert failed_job.task is not None
                await failed_job.task
                self.assertEqual(kicks, [])
                saved = json.loads(manager.update_all_path.read_text(encoding="utf-8"))["jobs"][0]
                self.assertEqual(saved["state"], "done")

                # 2. Successful build installs hub binary and proceeds to restart.
                self.fail_marker.unlink()
                ok_job = manager.start_update_all(
                    hub_update_cli=mock.AsyncMock(return_value=("1.0", False)),
                    hub_restart=fake_hub_restart,
                    force=True,
                    hub_first=True,
                )
                assert ok_job.task is not None
                await ok_job.task
                return failed_job, ok_job
            finally:
                await manager.stop()

        with (
            mock.patch.dict(os.environ, env_patch),
            mock.patch.object(rs, "HUB_RESTART_DELAY_SECONDS", 0.0),
            mock.patch.object(rs, "UPDATE_ALL_RESTART_SECONDS", 0.05),
        ):
            failed_job, ok_job = asyncio.run(run())

        self.assertIn("E0425", failed_job.error or "")
        self.assertTrue(hub_bin.is_file())
        self.assertEqual(len(kicks), 1)
        # In the simulated single-process test, the hub didn't actually die after kick, so UPDATE_ALL_RESTART_SECONDS fires.
        self.assertIn("did not restart within", ok_job.error or "")

    def test_update_all_hub_first_records_restart_timestamp_after_slow_hub_build(self) -> None:
        state_dir = self.tmp_path / "state-update-all-slow-build"
        hub_bin = self.tmp_path / "rust-hub-slow" / "agentsdock-server-rs"
        state_dir.mkdir()
        saved_records: list[dict] = []
        fake_now = [1_000.0]

        async def slow_hub_build(**_kwargs):
            # Simulate a 250s Hub compile (> UPDATE_ALL_RESTART_SECONDS=190s).
            fake_now[0] += 250.0
            return rrb.BuildResult(
                binary_path=hub_bin,
                rebuilt=True,
                source_fingerprint="fp",
                binary_sha256="a" * 64,
                repo_root=self.repo,
                git_rev="abc12345",
            )

        async def fake_hub_restart(*, kick: bool = True) -> str | None:
            return None

        env_patch = {
            rrb.AUTO_BUILD_ENV: "1",
            rrb.SOURCE_DIR_ENV: str(self.repo),
            rrb.HUB_BIN_ENV: str(hub_bin),
        }

        async def run() -> None:
            manager = rs.RemoteServerManager(
                state_dir,
                source_dir=rs.SERVER_DIR,
                manage_tunnels=False,
            )
            orig_save = manager._save_update_all

            def spy_save(job, state, force, requested_at, targets=None):
                saved_records.append({"state": state, "restart_requested_at": requested_at})
                return orig_save(job, state, force, requested_at, targets)

            manager._save_update_all = spy_save  # type: ignore[method-assign]
            await manager.start()
            try:
                job = manager.start_update_all(
                    hub_update_cli=mock.AsyncMock(return_value=("1.0", False)),
                    hub_restart=fake_hub_restart,
                    force=True,
                    hub_first=True,
                )
                assert job.task is not None
                await job.task
            finally:
                await manager.stop()

        with (
            mock.patch.dict(os.environ, env_patch),
            mock.patch.object(rs.rust_release_builder, "ensure_local_hub_binary", side_effect=slow_hub_build),
            mock.patch.object(rs.time, "time", side_effect=lambda: fake_now[0]),
            mock.patch.object(rs, "HUB_RESTART_DELAY_SECONDS", 0.0),
            mock.patch.object(rs, "UPDATE_ALL_RESTART_SECONDS", 0.02),
        ):
            asyncio.run(run())

        restart_record = next(rec for rec in saved_records if rec["state"] == "restart")
        self.assertGreaterEqual(restart_record["restart_requested_at"], 1_250.0)


if __name__ == "__main__":
    unittest.main()
