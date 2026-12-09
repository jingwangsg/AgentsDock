import asyncio
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import AsyncMock, patch

import agent_server as server
import gemini_agent_client as gemini
import gemini_gateway
import hub_provider_auth as auth

MODELS = "Fetching available models...\ngemini-4-neon-xhigh\tGemini 4 Neon (XHigh)\ngemini-4-neon-high\tGemini 4 Neon (High)\n" \
         "gemini-4-neon-medium\tGemini 4 Neon (Medium)\ngemini-4-neon-low\tGemini 4 Neon (Low)\n" \
         "gemini-4-argon-high\tGemini 4 Argon (High)\ngemini-4-argon-medium\tGemini 4 Argon (Medium)\n" \
         "gemini-4-argon-low\tGemini 4 Argon (Low)\ngemini-4-unserved-high\tGemini 4 Unserved (High)\n" \
         "gemini-3.1-pro-high\tGemini 3.1 Pro (High)\ngemini-3.1-pro-low\tGemini 3.1 Pro (Low)\n"
# The Hub serves Neon, Argon and the 3.1 Pro preview, not Unserved.
HUB_MODELS = ["gcp/google/gemini-4-neon", "gcp/google/gemini-4-argon", "gcp/google/gemini-3.1-pro-preview", "gcp/google/gemini-fixture"]


def cli_output(cmd, env=None, **_):
    if cmd[1:] == ["--version"]:
        return SimpleNamespace(stdout="1.5.19", stderr="")
    if cmd[1:] == ["acp", "--help"]:
        return SimpleNamespace(stdout="", stderr="  --disable-telemetry  If true, disable telemetry")
    assert cmd[1:] == ["models"] and Path(env["HOME"], ".gemini/antigravity-cli/settings.json").is_file()
    return SimpleNamespace(stdout=MODELS, stderr="")


class GeminiRuntimeTests(unittest.IsolatedAsyncioTestCase):
    async def test_model_change_clears_incompatible_effort_and_rejects_an_explicit_pair(self):
        store = server.SessionStore()
        store.sessions["chat"] = {"id": "chat", "backend": "gemini", "folder": "General"}
        families = {gemini.DEFAULT_MODEL: ("Gemini 4 Argon", [("low", "Low"), ("medium", "Medium")]),
                    "gemini-3.1-pro": ("Gemini 3.1 Pro", [("low", "Low"), ("high", "High")])}
        with (patch.object(store, "save", AsyncMock()),
              patch.object(server, "RUNTIME_DIAGNOSTICS", {"gemini": {"_gemini_families": families}})):
            selected = await store.update("chat", {"model": gemini.DEFAULT_MODEL, "effort": "medium"})
            self.assertEqual(server.public_session(selected)["effort"], "medium")
            with self.assertRaises(server.HTTPException) as raised:
                await store.update("chat", {"model": "gemini-3.1-pro", "effort": "medium"})
            self.assertEqual(raised.exception.status_code, 400)
            self.assertEqual(store.sessions["chat"]["model"], gemini.DEFAULT_MODEL)
            changed = await store.update("chat", {"model": "gemini-3.1-pro"})
            self.assertIsNone(server.public_session(changed)["effort"])

    async def test_rejected_reasoning_does_not_lock_first_turn_backend(self):
        store = server.SessionStore()
        chat = {"id": "gemini-effort", "backend": "gemini", "folder": "General", "effort": "low"}
        store.sessions[chat["id"]] = chat
        runtime = {"_gemini_families": {gemini.DEFAULT_MODEL: ("Gemini 4 Argon", [("high", "High")])}, "_executable": "/fixture/agy"}
        with (patch.object(server, "STORE", store), patch.object(store, "save", AsyncMock()),
              patch.object(server, "ensure_runtime_available", AsyncMock(return_value=runtime))):
            with self.assertRaises(server.HTTPException) as raised:
                await server.start_turn(chat["id"], server.TurnRequest(prompt="hello"), queue_if_busy=False)
            self.assertEqual(raised.exception.status_code, 409)
            self.assertIn("reasoning", raised.exception.detail)
            self.assertFalse(server.session_backend_locked(chat))

    async def test_managed_hub_grant_controls_catalog_and_cli_environment(self):
        root = Path(self.enterContext(TemporaryDirectory(dir="/tmp")))
        grant = {"accessToken": "fixture", "port": 12345}
        socket_path = root / "relay.sock"

        async def issue(reader, writer):
            await reader.readline()
            writer.write(json.dumps(grant).encode() + b"\n")
            await writer.drain()
            writer.close()
            await writer.wait_closed()

        fixture = await asyncio.start_unix_server(issue, socket_path)
        self.enterContext(patch.object(auth, "socket_path", return_value=socket_path))
        self.enterContext(patch.multiple(server, HUB_PROVIDER_INSTALL=root, RUNTIME_DIAGNOSTICS={}, RUNTIME_DIAGNOSTIC_GENERATIONS={}))
        self.enterContext(patch.object(server.shutil, "which", return_value="/fixture/agy"))
        self.enterContext(patch.object(server, "runtime_command", side_effect=cli_output))
        self.enterContext(patch.object(gemini_gateway, "models", return_value=HUB_MODELS))
        async with fixture:
            for field, supported in (({}, False), ({"supportsAntigravity": "true"}, False), ({"supportsAntigravity": True}, True)):
                grant.update(field)
                with self.subTest(grant=field):
                    catalog = await asyncio.to_thread(server.discover_runtime_backend_catalog, "gemini", force_runtime_probe=True)
                    self.assertEqual(catalog["available"], supported)
                    if not supported:
                        self.assertIn("Update the hub", catalog["diagnostic"]["message"])
                        continue
                    self.assertEqual(catalog["default_permission_mode"], "full_access")
                    self.assertEqual(catalog["default_model"], gemini.DEFAULT_MODEL)
                    self.assertEqual(catalog["default_effort"], gemini.DEFAULT_EFFORT)
                    self.assertEqual([row["value"] for row in catalog["models"] if row["value"]], [gemini.DEFAULT_MODEL, "gemini-4-argon", "gemini-3.1-pro"])
                    choices = {model: [row["value"] for row in rows] for model, rows in catalog["model_efforts"].items()}
                    self.assertEqual(choices, {
                        gemini.DEFAULT_MODEL: ["low", "medium", "high", "xhigh"],
                        "gemini-4-argon": ["low", "medium", "high"],
                        "gemini-3.1-pro": ["low", "high"],
                    })
                    access = await asyncio.to_thread(auth.request, root, "gemini")
                    child = gemini.environment({"HOME": str(root)}, access)
                    self.assertEqual((child["GEMINI_API_KEY"], child["GOOGLE_GEMINI_BASE_URL"]), ("fixture", "http://127.0.0.1:12345"))

    async def test_permission_patch_reaches_the_persisted_chat(self):
        for model in (server.CreateSessionRequest, server.UpdateSessionRequest):
            self.assertEqual(model(gemini_permission_mode="accept_edits").gemini_permission_mode, "accept_edits")
        store = server.SessionStore()
        store.sessions["chat"] = {"id": "chat", "backend": "gemini", "folder": "General"}
        with patch.object(store, "save", AsyncMock()):
            for selected, expected in (("plan", "plan"), ("accept_edits", "accept_edits"), ("default", "default"), (None, "full_access")):
                chat = await store.update("chat", {"gemini_permission_mode": selected})
                self.assertEqual(server.public_session(chat)["gemini_permission_mode"], expected)
                self.assertEqual(store.sessions["chat"]["gemini_permission_mode"], expected)

    def test_catalog_exhaustion_reports_the_hub_reason(self):
        with (patch.object(server, "HUB_PROVIDER_INSTALL", None),
              patch.object(server.shutil, "which", return_value="/fixture/agy"),
              patch.object(server, "runtime_command", side_effect=cli_output),
              patch.object(gemini_gateway, "credential", return_value="fixture"),
              patch.object(gemini_gateway, "models", side_effect=gemini_gateway.GatewayError(422, budget=True))):
            diagnostic = server.probe_runtime("gemini")
        self.assertEqual(diagnostic["status"], "error")
        self.assertIn("budget", diagnostic["message"])
        self.assertNotIn("fixture", diagnostic["message"])

    def test_an_old_cli_without_acp_telemetry_switch_is_incompatible(self):
        old = lambda cmd, env=None, **_: SimpleNamespace(stdout="1.2.0", stderr="") if cmd[1:] == ["--version"] else SimpleNamespace(stdout="", stderr="Usage: agy acp")
        with (patch.object(server, "HUB_PROVIDER_INSTALL", None),
              patch.object(server.shutil, "which", return_value="/fixture/agy"),
              patch.object(server, "runtime_command", side_effect=old)):
            diagnostic = server.probe_runtime("gemini")
        self.assertEqual((diagnostic["status"], diagnostic["installed"]), ("error", True))
        self.assertIn("incompatible", diagnostic["message"])

    def test_default_falls_back_to_argon_without_xhigh_when_neon_not_offered(self):
        families = {
            "gemini-4-argon": ("Gemini 4 Argon", [("high", "High"), ("low", "Low")]),
            "gemini-3.1-pro": ("Gemini 3.1 Pro", [("high", "High")]),
        }
        default_model = server.gemini_default_family(families)
        self.assertEqual(default_model, "gemini-4-argon")
        self.assertIsNone(server.gemini_default_effort(families, default_model))

        neon_families = {
            "gemini-4-neon": ("Gemini 4 Neon", [("xhigh", "XHigh"), ("high", "High")]),
            **families,
        }
        self.assertEqual(server.gemini_default_family(neon_families), "gemini-4-neon")
        self.assertEqual(server.gemini_default_effort(neon_families, "gemini-4-neon"), "xhigh")
        self.assertIsNone(server.gemini_default_effort(neon_families, "gemini-4-argon"))

    def test_a_cli_that_lists_no_models_is_reported_as_the_clis_failure_not_the_hubs(self):
        empty = lambda cmd, env=None, **kwargs: SimpleNamespace(stdout="", stderr="") if cmd[1:] == ["models"] else cli_output(cmd, env, **kwargs)
        with (patch.object(server, "HUB_PROVIDER_INSTALL", None),
              patch.object(server.shutil, "which", return_value="/fixture/agy"),
              patch.object(server, "runtime_command", side_effect=empty),
              patch.object(gemini_gateway, "credential", return_value="fixture"),
              patch.object(gemini_gateway, "models", return_value=HUB_MODELS)):
            diagnostic = server.probe_runtime("gemini")
        self.assertEqual(diagnostic["status"], "error")
        self.assertIn("incompatible", diagnostic["message"])
        self.assertNotIn("403", diagnostic["message"])

    def test_antigravity_elicitation_parse_and_reply(self):
        params = {
            "mode": "form",
            "message": "Answer questions",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "q1": {
                        "type": "string",
                        "title": "Pick fruit",
                        "oneOf": [{"const": "1", "title": "Apple"}, {"const": "2", "title": "Banana"}],
                    },
                    "q1_other": {"type": "string", "title": "Other"},
                    "q2": {
                        "type": "array",
                        "title": "Pick colors",
                        "items": {"anyOf": [{"const": "1", "title": "Red"}, {"const": "2", "title": "Blue"}]},
                    },
                    "q2_other": {"type": "string", "title": "Other"},
                },
            },
        }
        plan = gemini.parse_antigravity_elicitation(params)
        self.assertEqual(plan["kind"], "questions")
        self.assertEqual([q["id"] for q in plan["params"]["questions"]], ["q1", "q2"])
        self.assertEqual(plan["params"]["questions"][0]["multiSelect"], False)
        self.assertEqual(plan["params"]["questions"][1]["multiSelect"], True)

        reply = gemini.build_antigravity_elicitation_reply(plan, {
            "answers": {
                "q1": {"answers": ["Banana"]},
                "q2": {"answers": ["Red", "Teal"]},
            }
        })
        self.assertEqual(reply, {
            "result": {
                "action": "accept",
                "content": {"q1": "2", "q2": ["1"], "q2_other": "Teal"},
            }
        })
        self.assertEqual(gemini.build_antigravity_elicitation_reply(plan, {"answers": {}}), {"result": {"action": "decline"}})
        self.assertEqual(gemini.build_antigravity_elicitation_reply(plan, {"decision": "cancel"}), {"result": {"action": "cancel"}})
