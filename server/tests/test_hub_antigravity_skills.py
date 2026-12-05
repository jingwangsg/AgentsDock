"""Tests for Hub Antigravity skills collection, atomic install, HTTP sync, and delegated relay."""

from __future__ import annotations

import asyncio
import io
import json
import os
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch

from fastapi import FastAPI, HTTPException, Request
from fastapi.responses import JSONResponse
import httpx

import agent_server as server
import hub_antigravity_skills as skills_mod
import remote_servers as rs


def _write_skill(root: Path, name: str, body: str = "instructions", extra_files: dict[str, str] | None = None) -> Path:
    skill_dir = root / name
    skill_dir.mkdir(parents=True, exist_ok=True)
    (skill_dir / "SKILL.md").write_text(f"---\nname: {name}\ndescription: {name} desc\n---\n{body}\n", encoding="utf-8")
    for rel, content in (extra_files or {}).items():
        dest = skill_dir / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_text(content, encoding="utf-8")
    return skill_dir


class HubAntigravitySkillsUnitTests(unittest.TestCase):
    def test_collects_all_hub_sources_honors_skills_json_and_installs_atomically(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "hub-home"
            hub_state = root / "hub-state"
            remote_state = root / "remote-state"
            external = root / "external-skills"

            # Native Antigravity skills + nested skills.json + inherits + include_only/exclude + symlinked skill
            _write_skill(
                home / ".gemini" / "skills",
                "gem-direct",
                "from gemini",
                {"scripts/run.sh": "#!/bin/sh\necho hi\n", "a_sub/doc.md": "sub", "z_top.md": "top"},
            )
            os.chmod(home / ".gemini" / "skills" / "gem-direct" / "scripts" / "run.sh", 0o755)
            _write_skill(home / ".agents" / "skills", "agents-skill", "from agents")
            _write_skill(external / "nested" / "deep", "deep-tool", "from nested skills.json")
            _write_skill(external / "pack", "kept-skill", "kept")
            _write_skill(external / "pack", "dropped-skill", "dropped")
            _write_skill(external / "inherited", "parent-skill", "from inherits")
            _write_skill(external / "inherited-obj", "object-inherited-skill", "from object inherits")
            # Peer agent skills (Claude, Codex, Cursor, OpenCode)
            _write_skill(home / ".claude" / "skills", "claude-only", "from claude")
            _write_skill(home / ".codex" / "skills", "codex-only", "from codex")
            _write_skill(home / ".cursor" / "skills", "cursor-only", "from cursor")
            _write_skill(home / ".config" / "opencode" / "skills", "opencode-only", "from opencode")
            # Symlinked skill and cyclic symlink inside skill (must not infinite-loop)
            symlink_target = _write_skill(external, "linked-skill", "from symlink")
            (symlink_target / "loop").symlink_to(symlink_target)
            (home / ".gemini" / "skills" / "linked-skill").symlink_to(symlink_target)
            # Junk inside skill must be skipped
            (home / ".gemini" / "skills" / "gem-direct" / "__pycache__").mkdir()
            (home / ".gemini" / "skills" / "gem-direct" / "__pycache__" / "x.pyc").write_bytes(b"pyc")
            (home / ".gemini" / "skills" / "gem-direct" / ".DS_Store").write_bytes(b"junk")

            cfg_dir = home / ".gemini" / "config"
            cfg_dir.mkdir(parents=True, exist_ok=True)
            (cfg_dir / "base-skills.json").write_text(json.dumps({
                "entries": [{"path": str(external / "inherited" / "parent-skill")}],
            }), encoding="utf-8")
            (cfg_dir / "obj-skills.json").write_text(json.dumps({
                "entries": [{"path": str(external / "inherited-obj" / "object-inherited-skill")}],
            }), encoding="utf-8")
            (cfg_dir / "skills.json").write_text(json.dumps({
                "inherits": ["base-skills.json", {"path": str(cfg_dir / "obj-skills.json")}],
                "entries": [
                    {"path": str(external / "nested" / "deep" / "deep-tool")},
                    {"path": str(external / "pack"), "include_only": ["kept-skill"], "exclude": ["dropped-skill"]},
                ],
            }), encoding="utf-8")

            bundle = skills_mod.build_skills_bundle(home, hub_state, env={})
            expected_skills = (
                "agents-skill",
                "claude-only",
                "codex-only",
                "cursor-only",
                "deep-tool",
                "gem-direct",
                "kept-skill",
                "linked-skill",
                "object-inherited-skill",
                "opencode-only",
                "parent-skill",
            )
            self.assertEqual(bundle.skill_names, expected_skills)
            # Cache hit returns identical object when nothing changed.
            self.assertIs(skills_mod.build_skills_bundle(home, hub_state, env={}), bundle)

            # Install onto isolated remote server state_dir.
            manifest = skills_mod.install_skills_bundle(remote_state, bundle.tarball, expected_digest=bundle.digest)
            self.assertEqual(manifest["digest"], bundle.digest)
            self.assertEqual(manifest["count"], len(expected_skills))
            self.assertEqual(tuple(manifest["skills"]), expected_skills)

            installed_root = remote_state / skills_mod.SYNCED_DIR_NAME
            self.assertTrue((installed_root / ".agents" / "skills" / "deep-tool" / "SKILL.md").is_file())
            self.assertTrue((installed_root / ".agents" / "skills" / "linked-skill" / "SKILL.md").is_file())
            self.assertFalse((installed_root / ".agents" / "skills" / "linked-skill" / "loop").exists())
            self.assertFalse((installed_root / ".agents" / "skills" / "gem-direct" / "__pycache__").exists())
            self.assertFalse((installed_root / ".agents" / "skills" / "gem-direct" / ".DS_Store").exists())
            run_sh = installed_root / ".agents" / "skills" / "gem-direct" / "scripts" / "run.sh"
            self.assertTrue(os.access(run_sh, os.X_OK))

            # Remote runtime_skill_directories points only at synced dir.
            remote_home = root / "remote-empty-home"
            remote_home.mkdir()
            remote_dirs = skills_mod.runtime_skill_directories(remote_home, remote_state, is_remote=True, env={})
            self.assertEqual(remote_dirs, [str(installed_root.resolve())])

            # Root Hub runtime_skill_directories materializes only non-native peer skills (claude/codex/cursor/opencode).
            hub_dirs = skills_mod.runtime_skill_directories(home, hub_state, is_remote=False, env={})
            self.assertEqual(len(hub_dirs), 1)
            extra_names = sorted(p.name for p in (Path(hub_dirs[0]) / ".agents" / "skills").iterdir())
            self.assertEqual(extra_names, ["claude-only", "codex-only", "cursor-only", "opencode-only"])

            # Delegated standalone hub with empty local home relays upstream synced skills onward.
            delegated_bundle = skills_mod.build_skills_bundle(remote_home, remote_state, env={})
            self.assertEqual(delegated_bundle.skill_names, expected_skills)
            self.assertEqual(delegated_bundle.digest, bundle.digest)

    def test_install_rejects_path_traversal_symlinks_and_digest_mismatch(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            state_dir = Path(tmp) / "state"

            def make_tar(entries):
                buf = io.BytesIO()
                with tarfile.open(fileobj=buf, mode="w:gz") as tar:
                    for info, data in entries:
                        tar.addfile(info, io.BytesIO(data) if data is not None else None)
                return buf.getvalue()

            # Path traversal
            bad_path = tarfile.TarInfo(".agents/skills/../../evil/SKILL.md")
            bad_path.size = 2
            with self.assertRaisesRegex(ValueError, "Unsafe"):
                skills_mod.install_skills_bundle(state_dir, make_tar([(bad_path, b"hi")]))

            # Symlink member
            bad_link = tarfile.TarInfo(".agents/skills/demo/link")
            bad_link.type = tarfile.SYMTYPE
            bad_link.linkname = "/etc/passwd"
            with self.assertRaisesRegex(ValueError, "non-regular"):
                skills_mod.install_skills_bundle(state_dir, make_tar([(bad_link, None)]))

            # Digest mismatch
            good = tarfile.TarInfo(".agents/skills/demo/SKILL.md")
            good.size = 4
            with self.assertRaisesRegex(ValueError, "digest mismatch"):
                skills_mod.install_skills_bundle(
                    state_dir,
                    make_tar([(good, b"test")]),
                    expected_digest="0" * 64,
                )


class HubAntigravitySkillsSyncTests(unittest.IsolatedAsyncioTestCase):
    async def test_remote_manager_syncs_deduplicates_and_updates_on_edit(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            hub_home = root / "hub-home"
            hub_state = root / "hub-state"
            remote_state = root / "remote-state"
            hub_state.mkdir()
            remote_state.mkdir()
            _write_skill(hub_home / ".gemini" / "skills", "alpha", "v1")

            remote_app = FastAPI()
            put_count = 0
            token = "a" * 48

            def check_auth(request: Request) -> None:
                if request.headers.get("x-agentsdock-token") != token:
                    raise HTTPException(401, "unauthorized")

            @remote_app.get("/api/admin/antigravity-skills/status")
            async def status(request: Request) -> JSONResponse:
                check_auth(request)
                return JSONResponse(skills_mod.synced_skills_status(remote_state))

            @remote_app.put("/api/admin/antigravity-skills")
            async def put_skills(request: Request) -> JSONResponse:
                nonlocal put_count
                check_auth(request)
                put_count += 1
                body = await request.body()
                digest = request.headers.get("x-agentsdock-skills-digest") or None
                return JSONResponse(skills_mod.install_skills_bundle(remote_state, body, expected_digest=digest))

            transport = httpx.ASGITransport(app=remote_app)
            manager = rs.RemoteServerManager(hub_state, source_dir=rs.SERVER_DIR, manage_tunnels=False)
            await manager.http.aclose()
            await manager.read_http.aclose()
            manager.http = httpx.AsyncClient(transport=transport)
            manager.read_http = httpx.AsyncClient(transport=transport)
            try:
                remote = rs.RemoteServer(
                    id="rem123456789",
                    name="gpu-box",
                    ssh_host="gpu-box",
                    install_dir=".agentsdock-server",
                    remote_port=7850,
                    local_port=17850,
                    token=token,
                    created_at="2026-12-04T00:00:00Z",
                )
                manager.servers[remote.id] = remote

                with patch.object(Path, "home", return_value=hub_home):
                    # First sync uploads v1.
                    self.assertTrue(await manager.sync_antigravity_skills(remote))
                    self.assertEqual(put_count, 1)
                    self.assertEqual(skills_mod.synced_skills_status(remote_state)["skills"], ["alpha"])

                    # Repeat sync with unchanged skills transfers 0 bytes.
                    self.assertTrue(await manager.sync_antigravity_skills(remote))
                    self.assertEqual(put_count, 1)

                    # Even after clearing RAM cache (simulated hub restart), status digest match avoids re-upload.
                    manager._antigravity_skills_digests.clear()
                    self.assertTrue(await manager.sync_antigravity_skills(remote))
                    self.assertEqual(put_count, 1)

                    # Adding a new Hub skill triggers a single upload.
                    _write_skill(hub_home / ".claude" / "skills", "beta", "v2")
                    self.assertTrue(await manager.sync_antigravity_skills(remote))
                    self.assertEqual(put_count, 2)
                    self.assertEqual(skills_mod.synced_skills_status(remote_state)["skills"], ["alpha", "beta"])
            finally:
                await manager.stop()

    async def test_semantic_timeline_merges_streamed_gemini_text_and_keeps_trace(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sid = "sess_gemini_semantic"
            sess_dir = root / "sessions" / sid
            sess_dir.mkdir(parents=True)
            events = [
                {"id": "e1", "session_id": sid, "seq": 1, "ts": "2026-12-04T00:00:01Z", "type": "turn_started", "backend": "gemini", "run_id": "r1", "prompt": "Explain"},
                {"id": "e2", "session_id": sid, "seq": 2, "ts": "2026-12-04T00:00:02Z", "type": "tool_started", "backend": "gemini", "run_id": "r1", "tool_id": "t1", "tool": {"id": "t1", "name": "run_command", "input": {"CommandLine": "ls"}}},
                {"id": "e3", "session_id": sid, "seq": 3, "ts": "2026-12-04T00:00:03Z", "type": "tool_finished", "backend": "gemini", "run_id": "r1", "tool_id": "t1", "tool": {"id": "t1", "name": "run_command", "input": {"CommandLine": "ls"}}, "output": "ok", "exit_code": 0},
            ]
            # 120 streamed delta chunks totaling 1,200 chars, stopped mid-stream with empty result_text.
            for idx in range(120):
                seq = 4 + idx
                events.append({
                    "id": f"e{seq}", "session_id": sid, "seq": seq, "ts": "2026-12-04T00:00:04Z",
                    "type": "assistant_text", "backend": "gemini", "run_id": "r1",
                    "delta": True, "item_id": "gemini-text-1", "text": f"chunk-{idx:03d} ",
                })
            events.append({
                "id": "e124", "session_id": sid, "seq": 124, "ts": "2026-12-04T00:00:05Z",
                "type": "turn_finished", "backend": "gemini", "run_id": "r1",
                "stopped": True, "result_text": "",
            })
            (sess_dir / "events.jsonl").write_text("".join(json.dumps(e) + "\n" for e in events), encoding="utf-8")

            with patch.object(server, "STATE_DIR", root):
                server.TIMELINE_INDEX_CACHE.pop(sid, None)
                page = server.read_semantic_timeline_page(sid, limit=20)
            assistant_events = [e for e in page["events"] if e.get("type") == "assistant_text"]
            self.assertEqual(len(assistant_events), 1)
            self.assertEqual(assistant_events[0]["seq"], 4)
            self.assertEqual(assistant_events[0]["merged_through_seq"], 123)
            self.assertEqual(assistant_events[0]["text"], "".join(f"chunk-{idx:03d} " for idx in range(120)))
            self.assertTrue(any(e.get("type") in ("tool_started", "tool_finished") for e in page["events"]))

    async def test_proxy_syncs_antigravity_skills_before_all_turn_and_side_chat_routes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            hub_home = root / "hub-home"
            hub_state = root / "hub-state"
            remote_state = root / "remote-state"
            hub_state.mkdir()
            remote_state.mkdir()
            _write_skill(hub_home / ".gemini" / "skills", "hub-skill", "v1")

            token = "b" * 48
            remote_app = FastAPI()
            synced_before_route: list[tuple[str, list[str]]] = []

            @remote_app.get("/api/admin/antigravity-skills/status")
            async def status() -> JSONResponse:
                return JSONResponse(skills_mod.synced_skills_status(remote_state))

            @remote_app.put("/api/admin/antigravity-skills")
            async def put_skills(request: Request) -> JSONResponse:
                body = await request.body()
                digest = request.headers.get("x-agentsdock-skills-digest") or None
                return JSONResponse(skills_mod.install_skills_bundle(remote_state, body, expected_digest=digest))

            @remote_app.post("/{full_path:path}")
            async def catch_post(full_path: str) -> JSONResponse:
                synced_before_route.append((full_path, skills_mod.synced_skills_status(remote_state)["skills"]))
                return JSONResponse({"ok": True})

            remote_transport = httpx.ASGITransport(app=remote_app)
            manager = rs.RemoteServerManager(hub_state, source_dir=rs.SERVER_DIR, manage_tunnels=False)
            await manager.http.aclose()
            await manager.read_http.aclose()
            manager.http = httpx.AsyncClient(transport=remote_transport)
            manager.read_http = httpx.AsyncClient(transport=remote_transport)

            hub_app = FastAPI()

            async def _noop_cli(_backend: str) -> tuple[str, bool]:
                return ("ok", True)

            async def _noop_restart(**_kwargs: object) -> str | None:
                return None

            rs.register_remote_server_routes(
                hub_app,
                manager=manager,
                authorize_admin=lambda _req: None,
                websocket_authorized=lambda _ws: True,
                hub_running_chat_count=lambda: 0,
                hub_update_cli=_noop_cli,
                hub_restart=_noop_restart,
            )
            remote = rs.RemoteServer(
                id="rem999888777",
                name="gpu-spoke",
                ssh_host="gpu-spoke",
                install_dir=".agentsdock-server",
                remote_port=7850,
                local_port=17851,
                token=token,
                created_at="2026-12-04T00:00:00Z",
            )
            manager.servers[remote.id] = remote

            routes = [
                "api/sessions/s1/turns",
                "api/sessions/s1/send-now",
                "api/sessions/s1/queue/q1/run-now",
                "api/sessions/s1/rewind",
                "api/sessions/s1/side-questions",
                "api/sessions/s1/side-chat",
                "api/sessions/s1/side-chat/rewind",
                "api/sessions/s1/canvases/report/comments",
                "api/sessions/s1/canvases/report/comments/th1/messages",
                "api/jobs/job1/run",
            ]
            try:
                async with httpx.AsyncClient(transport=httpx.ASGITransport(app=hub_app), base_url="http://hub") as client:
                    with patch.object(Path, "home", return_value=hub_home):
                        for idx, route in enumerate(routes):
                            _write_skill(hub_home / ".gemini" / "skills", f"skill-{idx}", f"v{idx}")
                            resp = await client.post(f"{rs.PROXY_PREFIX}/{remote.id}/{route}", json={})
                            self.assertEqual(resp.status_code, 200, route)
                            self.assertIn(f"skill-{idx}", synced_before_route[-1][1], route)
            finally:
                await manager.stop()


if __name__ == "__main__":
    unittest.main()
