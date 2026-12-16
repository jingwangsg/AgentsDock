import asyncio
import json
import os
import subprocess
import tempfile
import threading
from types import SimpleNamespace
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, patch

from fastapi import HTTPException

import agent_server
import codex_model_catalog


def completed(args: list[str], returncode: int = 0, stdout: str = "", stderr: str = "") -> subprocess.CompletedProcess[str]:
    return subprocess.CompletedProcess(args=args, returncode=returncode, stdout=stdout, stderr=stderr)


def setUpModule():
    # Claude runs and probes require the token (require_claude_oauth_token).
    unittest.enterModuleContext(patch.dict(os.environ, {"CLAUDE_CODE_OAUTH_TOKEN": "test-token"}))


class RuntimeDiagnosticTests(unittest.TestCase):
    def setUp(self) -> None:
        self.native_models = self.enterContext(patch.object(
            agent_server, "discover_claude_native_models", return_value=([], "unavailable"),
        ))
        # These tests drive the `codex debug models` fallback. Once another
        # module's real binary probe has set CODEX_BINARY_IDENTITY, the host's
        # durable picker copy would otherwise replace the payload under test.
        self.enterContext(patch.object(agent_server, "codex_native_models", return_value=None))
        with agent_server.RUNTIME_DIAGNOSTICS_LOCK:
            agent_server.RUNTIME_DIAGNOSTICS.clear()
            agent_server.RUNTIME_DIAGNOSTIC_GENERATIONS.clear()
        # discover_cursor_catalog records what the list said; later tests in this process must not inherit it.
        self.enterContext(patch.object(agent_server, "CURSOR_DEFAULT_MODEL_OFFERED", agent_server.CURSOR_DEFAULT_MODEL_OFFERED))

    def test_expired_opencode_probe_cannot_cache_an_empty_catalog(self):
        with patch.object(agent_server, "VALID_BACKENDS", {"opencode"}), patch.object(
            agent_server, "RUNTIME_CATALOG_BUDGET_SECONDS", 0,
        ):
            payload = agent_server.discover_runtime_catalog(force_runtime_probe=True)
        self.assertEqual(payload["backends"]["opencode"]["diagnostic"]["status"], "unknown")
        self.assertFalse(agent_server._runtime_catalog_is_cacheable(payload))

    def test_slow_opencode_probes_share_the_catalog_deadline(self):
        def run(cmd, **kwargs):
            if cmd[1:] in (["run", "--help"], ["models"]) and kwargs["timeout"] < 10:
                raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])
            return completed(cmd, stdout={
                "run --help": "opencode run " + " ".join(agent_server.OPENCODE_REQUIRED_CLI_FLAGS),
                "--version": agent_server.OPENCODE_SUPPORTED_CLI_VERSION,
                "auth list": "0 credentials",
                "models": "qa/review\nqa/write\n",
            }[" ".join(cmd[1:])])

        with patch.object(agent_server, "VALID_BACKENDS", {"opencode"}), patch.object(
            agent_server, "OPENCODE_BIN", "/bin/sh",
        ), patch.object(agent_server.subprocess, "run", side_effect=run), patch.dict(agent_server.CLI_VERIFIED_FILES):
            catalog = agent_server.discover_runtime_catalog(force_runtime_probe=True)["backends"]["opencode"]
        self.assertTrue(catalog["available"])
        self.assertEqual([m["value"] for m in catalog["models"] if m["value"]], ["qa/review", "qa/write"])

    def test_codex_login_hint_expires_cached_denial_without_claiming_authentication(self):
        agent_server.record_runtime_failure("codex", "Not logged in")
        agent_server.expire_codex_login_diagnostic()
        expired = agent_server.RUNTIME_DIAGNOSTICS["codex"]
        self.assertEqual(expired["status"], "unauthenticated")
        self.assertEqual(expired["checked_at_epoch"], 0)
        fresh = agent_server.runtime_diagnostic_payload("codex", "ready", installed=True, authenticated=True)
        with patch.object(agent_server, "probe_runtime", return_value=fresh) as probe:
            self.assertEqual(agent_server.runtime_diagnostic("codex")["status"], "ready")
        probe.assert_called_once_with("codex")

    def test_codex_login_hint_fences_an_older_probe_and_leaves_recheck_due(self):
        agent_server.record_runtime_success("codex")
        def older_probe(_backend):
            agent_server.expire_codex_login_diagnostic()
            return agent_server.runtime_diagnostic_payload("codex", "unauthenticated", installed=True, authenticated=False)
        with patch.object(agent_server, "probe_runtime", side_effect=older_probe):
            result = agent_server.runtime_diagnostic("codex", force=True)
        self.assertEqual(result["status"], "ready")
        self.assertEqual(result["checked_at_epoch"], 0)

    def test_missing_runtime_is_explicit(self) -> None:
        with patch.object(agent_server.shutil, "which", return_value=None):
            diagnostic = agent_server.probe_runtime(agent_server.BACKEND_CLAUDE)
        self.assertEqual(diagnostic["status"], "missing")
        self.assertFalse(diagnostic["available"])
        self.assertIn("Install Claude Code", diagnostic["action"])

    def test_broken_tmux_is_reported_unavailable_but_optional(self) -> None:
        with patch.object(agent_server.shutil, "which", return_value="/usr/local/bin/tmux"), patch.object(
            agent_server.subprocess,
            "run",
            return_value=completed(["/usr/local/bin/tmux", "-V"], returncode=127),
        ) as run:
            capability = agent_server.tmux_capability()

        self.assertFalse(capability["available"])
        self.assertFalse(capability["required"])
        self.assertIn("failed its version check", capability["message"])
        run.assert_called_once()

    def test_failed_tmux_probe_is_cached_for_health_polling(self) -> None:
        agent_server.TMUX_PROBE_CACHE.update({
            "path": None,
            "available": False,
            "checked_at": 0.0,
        })
        with patch.object(
            agent_server.shutil,
            "which",
            return_value="/usr/local/bin/tmux",
        ), patch.object(
            agent_server.subprocess,
            "run",
            side_effect=OSError("cannot execute tmux"),
        ) as run:
            self.assertIsNone(agent_server.working_tmux_bin(use_cache=True))
            self.assertIsNone(agent_server.working_tmux_bin(use_cache=True))

        run.assert_called_once()

    def test_missing_tmux_is_reported_unavailable_but_optional(self) -> None:
        with patch.object(agent_server.shutil, "which", return_value=None), patch.object(
            agent_server.subprocess,
            "run",
        ) as run:
            capability = agent_server.tmux_capability()

        self.assertFalse(capability["available"])
        self.assertFalse(capability["required"])
        self.assertIn("rest of AgentsServer works without it", capability["message"])
        run.assert_not_called()

    def test_working_tmux_is_reported_available(self) -> None:
        with patch.object(agent_server.shutil, "which", return_value="/usr/local/bin/tmux"), patch.object(
            agent_server.subprocess,
            "run",
            return_value=completed(["/usr/local/bin/tmux", "-V"]),
        ):
            capability = agent_server.tmux_capability()

        self.assertTrue(capability["available"])
        self.assertFalse(capability["required"])

    def test_claude_probe_does_not_read_account_identity(self) -> None:
        with patch.object(agent_server.shutil, "which", return_value="/usr/local/bin/claude"), patch.object(
            agent_server, "runtime_command",
            return_value=completed(["claude", "--version"], stdout="2.3.4 (Claude Code)\n"),
        ) as command:
            diagnostic = agent_server.probe_runtime(agent_server.BACKEND_CLAUDE)
        command.assert_called_once_with(["/usr/local/bin/claude", "--version"])
        self.assertEqual(diagnostic["status"], "unknown")
        self.assertEqual(diagnostic["version"], "2.3.4 (Claude Code)")
        self.assertIsNone(diagnostic["authenticated"])
        self.assertIsNone(diagnostic["action"])

    def test_codex_auth_failure_is_actionable(self) -> None:
        responses = [
            completed(["codex", "--version"], stdout="codex-cli 1.2.3\n"),
            completed(["codex", "login", "status"], returncode=1, stderr="Not logged in"),
        ]
        with patch.object(agent_server.shutil, "which", return_value="/usr/local/bin/codex"), patch.object(
            agent_server, "runtime_command", side_effect=responses
        ):
            diagnostic = agent_server.probe_runtime(agent_server.BACKEND_CODEX)
        self.assertEqual(diagnostic["status"], "unauthenticated")
        self.assertIn("codex login", diagnostic["action"])

    def test_cursor_prefers_first_compatible_candidate_not_first_installed(self) -> None:
        compatible_help = """
-p, --print --output-format stream-json --resume --model --trust --force
--mode plan --list-models
"""

        def which(candidate: str, **_kwargs: object) -> str | None:
            return {
                "cursor-agent": "/legacy/cursor-agent",
                "agent": "/current/agent",
            }.get(candidate)

        def command(args: list[str]) -> subprocess.CompletedProcess[str]:
            if args == ["/legacy/cursor-agent", "--help"]:
                return completed(args, stdout="-p --output-format")
            if args == ["/current/agent", "--help"]:
                return completed(args, stdout=compatible_help)
            if args == ["/current/agent", "about"]:
                return completed(args, stdout="About Cursor CLI\n")
            if args == ["/current/agent", "--version"]:
                return completed(args, stdout="2026.08.11-e8db854\n")
            if args == ["/current/agent", "status"]:
                return completed(args, stdout="Logged in as user@example.com\n")
            raise AssertionError(args)

        with patch.object(agent_server.shutil, "which", side_effect=which), patch.object(
            agent_server, "runtime_command", side_effect=command
        ):
            diagnostic = agent_server.probe_runtime(agent_server.BACKEND_CURSOR)

        self.assertEqual(diagnostic["status"], "ready")
        self.assertEqual(diagnostic["_executable"], "/current/agent")

    def test_cursor_nonzero_status_cannot_false_report_authenticated(self) -> None:
        secret = "private-account@example.com"
        compatible_help = (
            "-p --print --output-format stream-json --resume --model --trust "
            "--force --mode plan --list-models"
        )
        responses = [
            completed(["/bin/agent", "--help"], stdout=compatible_help),
            completed(["/bin/agent", "about"], stdout="About Cursor CLI\n"),
            completed(["/bin/agent", "--version"], stdout="2026.08\n"),
            completed(
                ["/bin/agent", "status"],
                returncode=2,
                stderr=f"authenticated cache for {secret} could not be read",
            ),
        ]
        with patch.object(agent_server.shutil, "which", return_value="/bin/agent"), patch.object(
            agent_server, "runtime_command", side_effect=responses
        ):
            diagnostic = agent_server.probe_runtime(agent_server.BACKEND_CURSOR)

        self.assertEqual(diagnostic["status"], "error")
        self.assertIsNone(diagnostic["authenticated"])
        self.assertNotIn(secret, json.dumps(diagnostic))
        self.assertIn("output was omitted", diagnostic["message"])

    def test_cursor_agent_name_collision_is_rejected_by_identity_probe(self) -> None:
        compatible_help = (
            "-p --print --output-format stream-json --resume --model --trust "
            "--force --mode plan --list-models"
        )
        with patch.object(
            agent_server,
            "cursor_executable_candidates",
            return_value=("agent",),
        ), patch.object(
            agent_server.shutil,
            "which",
            return_value="/bin/agent",
        ), patch.object(
            agent_server,
            "runtime_command",
            side_effect=[
                completed(["/bin/agent", "--help"], stdout=compatible_help),
                completed(["/bin/agent", "about"], stdout="About Grok CLI\n"),
            ],
        ):
            compatible, installed, missing, error = (
                agent_server.cursor_executable_resolution()
            )
        self.assertIsNone(compatible)
        self.assertEqual(installed, str(Path("/bin/agent").resolve()))
        self.assertEqual(missing, ())
        self.assertEqual(error, "identity probe did not identify Cursor CLI")
        self.assertNotIn("Grok", error)

    def test_cursor_resolution_pins_realpath_before_compatibility_probe(self) -> None:
        compatible_help = (
            "-p --print --output-format stream-json --resume --model --trust "
            "--force --mode plan --list-models"
        )
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            first = root / "agent-v1"
            second = root / "agent-v2"
            first.write_text("v1")
            second.write_text("v2")
            resolved_first = str(first.resolve())
            alias = root / "agent"
            alias.symlink_to(first)

            def command(args: list[str]) -> subprocess.CompletedProcess[str]:
                self.assertEqual(args[0], resolved_first)
                if args[1] == "--help":
                    alias.unlink()
                    alias.symlink_to(second)
                    return completed(args, stdout=compatible_help)
                return completed(args, stdout="About Cursor CLI\n")

            with patch.object(
                agent_server,
                "cursor_executable_candidates",
                return_value=("agent",),
            ), patch.object(
                agent_server.shutil,
                "which",
                return_value=str(alias),
            ), patch.object(
                agent_server,
                "runtime_command",
                side_effect=command,
            ):
                compatible, _installed, _missing, _error = (
                    agent_server.cursor_executable_resolution()
                )
        self.assertEqual(compatible, resolved_first)

    def test_cursor_auth_parser_uses_combined_stdout_and_stderr(self) -> None:
        compatible_help = (
            "-p --print --output-format stream-json --resume --model --trust "
            "--force --mode plan --list-models"
        )
        responses = [
            completed(["/bin/agent", "--help"], stdout=compatible_help),
            completed(["/bin/agent", "about"], stdout="About Cursor CLI\n"),
            completed(["/bin/agent", "--version"], stdout="2026.08\n"),
            completed(["/bin/agent", "status"], stdout="Cursor status\n", stderr="Authenticated: false\n"),
        ]
        with patch.object(agent_server.shutil, "which", return_value="/bin/agent"), patch.object(
            agent_server, "runtime_command", side_effect=responses
        ):
            diagnostic = agent_server.probe_runtime(agent_server.BACKEND_CURSOR)
        self.assertEqual(diagnostic["status"], "unauthenticated")

    def test_cursor_api_key_readiness_does_not_use_stored_login_status(self) -> None:
        with patch.object(
            agent_server,
            "cursor_executable_resolution",
            return_value=("/bin/agent", "/bin/agent", (), None),
        ), patch.object(
            agent_server,
            "runner_env",
            return_value={"CURSOR_API_KEY": "configured-secret"},
        ), patch.object(
            agent_server,
            "runtime_command",
            side_effect=[
                completed(
                    ["/bin/agent", "--version"],
                    stdout="2026.08.25-3e8eec8\n",
                ),
                completed(
                    ["/bin/agent", "--list-models"],
                    stdout="Auto\n",
                ),
            ],
        ) as command:
            diagnostic = agent_server.probe_runtime(
                agent_server.BACKEND_CURSOR
            )

        self.assertEqual(command.call_count, 2)
        command.assert_any_call(["/bin/agent", "--version"])
        command.assert_any_call(["/bin/agent", "--list-models"])
        self.assertEqual(diagnostic["status"], "ready")
        self.assertTrue(diagnostic["available"])
        self.assertTrue(diagnostic["authenticated"])

    def test_cursor_auth_confirmation_ignores_project_owned_401_text(self) -> None:
        with patch.object(
            agent_server,
            "runner_env",
            return_value={},
        ), patch.object(
            agent_server,
            "runtime_command",
            return_value=completed(
                ["/bin/agent", "status"],
                stdout="Project command failed: 401 Unauthorized\n",
            ),
        ):
            confirmed = agent_server.cursor_auth_failure_confirmed(
                "/bin/agent"
            )

        self.assertFalse(confirmed)

    def test_cursor_api_key_failure_is_ambiguous_not_confirmed_auth(self) -> None:
        with patch.object(
            agent_server,
            "runner_env",
            return_value={"CURSOR_API_KEY": "configured-secret"},
        ), patch.object(
            agent_server,
            "runtime_command",
            return_value=completed(
                ["/bin/agent", "--list-models"],
                returncode=1,
                stderr="Invalid API key",
            ),
        ) as command:
            confirmed = agent_server.cursor_auth_failure_confirmed(
                "/bin/agent"
            )

        self.assertFalse(confirmed)
        command.assert_called_once_with(["/bin/agent", "--list-models"])

    def test_force_refresh_cannot_restore_ready_for_unchanged_bad_api_key(
        self,
    ) -> None:
        agent_server.store_runtime_diagnostic(
            agent_server.runtime_diagnostic_payload(
                agent_server.BACKEND_CURSOR,
                "unauthenticated",
                installed=True,
                authenticated=False,
                executable="/bin/agent",
            )
        )
        with patch.object(
            agent_server,
            "cursor_executable_resolution",
            return_value=("/bin/agent", "/bin/agent", (), None),
        ), patch.object(
            agent_server,
            "runner_env",
            return_value={"CURSOR_API_KEY": "unchanged-bad-secret"},
        ), patch.object(
            agent_server,
            "runtime_command",
            side_effect=[
                completed(
                    ["/bin/agent", "--version"],
                    stdout="2026.08.25-3e8eec8\n",
                ),
                completed(
                    ["/bin/agent", "--list-models"],
                    returncode=1,
                    stderr="Invalid API key",
                ),
            ],
        ):
            diagnostic = agent_server.runtime_diagnostic(
                agent_server.BACKEND_CURSOR,
                force=True,
            )

        self.assertEqual(diagnostic["status"], "error")
        self.assertFalse(diagnostic["available"])
        self.assertIsNone(diagnostic["authenticated"])

    def test_stale_probe_cannot_overwrite_newer_runtime_failure(self) -> None:
        probe_started = threading.Event()
        release_probe = threading.Event()
        result: dict[str, dict] = {}

        def slow_probe(_backend: str) -> dict:
            probe_started.set()
            self.assertTrue(release_probe.wait(timeout=5))
            return agent_server.runtime_diagnostic_payload(
                agent_server.BACKEND_CURSOR,
                "ready",
                installed=True,
                authenticated=True,
                executable="/bin/agent",
            )

        def refresh() -> None:
            result["diagnostic"] = agent_server.runtime_diagnostic(
                agent_server.BACKEND_CURSOR,
                force=True,
            )

        with patch.object(agent_server, "probe_runtime", side_effect=slow_probe):
            thread = threading.Thread(target=refresh)
            thread.start()
            self.assertTrue(probe_started.wait(timeout=5))
            agent_server.record_runtime_failure(
                agent_server.BACKEND_CURSOR,
                "Cursor authentication failed.",
                executable="/bin/agent",
                auth_failure=True,
            )
            release_probe.set()
            thread.join(timeout=5)

        self.assertFalse(thread.is_alive())
        self.assertEqual(result["diagnostic"]["status"], "unauthenticated")
        self.assertEqual(
            agent_server.RUNTIME_DIAGNOSTICS[agent_server.BACKEND_CURSOR][
                "status"
            ],
            "unauthenticated",
        )

    def test_missing_cursor_action_does_not_require_server_restart(self) -> None:
        action = agent_server.runtime_action(
            agent_server.BACKEND_CURSOR,
            "missing",
            executable="cursor-agent",
        )
        self.assertIn("cursor.com/install", action)
        self.assertIn("Recheck CLIs", action)
        self.assertNotIn("restart", action.lower())

    def test_cursor_unauthenticated_action_includes_api_key_option(self) -> None:
        action = agent_server.runtime_action(
            agent_server.BACKEND_CURSOR,
            "unauthenticated",
            executable="cursor-agent",
        )
        self.assertIn("`cursor-agent login`", action)
        self.assertIn("`CURSOR_API_KEY`", action)
        self.assertIn("Recheck CLIs", action)

    def test_cursor_public_diagnostic_does_not_leak_absolute_executable(self) -> None:
        diagnostic = agent_server.runtime_diagnostic_payload(
            agent_server.BACKEND_CURSOR,
            "error",
            installed=True,
            authenticated=None,
            executable="/private/server/bin/agent",
        )
        public = agent_server.public_runtime_diagnostic(diagnostic)
        self.assertNotIn("_executable", public)
        self.assertNotIn("/private/server/bin", json.dumps(public))
        self.assertIn("`agent --version`", public["action"])

    def test_incompatible_cursor_runtime_skips_model_catalog_subprocesses(self) -> None:
        diagnostic = agent_server.runtime_diagnostic_payload(
            agent_server.BACKEND_CURSOR,
            "error",
            installed=True,
            authenticated=None,
        )
        diagnostics = {
            agent_server.BACKEND_CLAUDE: agent_server.runtime_diagnostic_payload(
                agent_server.BACKEND_CLAUDE, "missing", installed=False,
                authenticated=False,
            ),
            agent_server.BACKEND_CODEX: agent_server.runtime_diagnostic_payload(
                agent_server.BACKEND_CODEX, "missing", installed=False,
                authenticated=False,
            ),
            agent_server.BACKEND_CURSOR: diagnostic,
        }
        static = {
            "models": [], "efforts": [], "default_model": None,
            "default_effort": None,
        }
        with patch.object(
            agent_server, "runtime_diagnostic", side_effect=lambda backend, **_kwargs: diagnostics.get(
                backend, {"backend": backend, "status": "unknown"},
            )
        ), patch.object(
            agent_server, "parse_claude_help_catalog", return_value=dict(static)
        ), patch.object(
            agent_server, "discover_codex_catalog", return_value=dict(static)
        ), patch.object(agent_server, "discover_cursor_catalog") as cursor_catalog:
            catalog = agent_server.discover_runtime_catalog()

        cursor_catalog.assert_not_called()
        self.assertFalse(catalog["backends"]["cursor"]["available"])
        self.assertEqual(
            catalog["backends"]["cursor"]["permission_modes"],
            ["default", "full_access", "plan"],
        )

    def test_codex_model_effort_validation_accepts_supported_ultra(self) -> None:
        self.assertEqual(
            agent_server.normalize_runtime_effort_for_model(
                agent_server.BACKEND_CODEX,
                "gpt-5.6-sol",
                "ultra",
                strict=True,
            ),
            "ultra",
        )

    def test_codex_model_effort_validation_rejects_known_bad_pair(self) -> None:
        with self.assertRaises(HTTPException) as raised:
            agent_server.normalize_runtime_effort_for_model(
                agent_server.BACKEND_CODEX,
                "gpt-5.6-luna",
                "ultra",
                strict=True,
            )
        self.assertEqual(raised.exception.status_code, 400)
        self.assertIn("gpt-5.6-luna", str(raised.exception.detail))
        self.assertIn("does not support effort ultra", str(raised.exception.detail))

    def test_codex_model_effort_validation_leaves_custom_models_provider_owned(self) -> None:
        self.assertEqual(
            agent_server.normalize_runtime_effort_for_model(
                agent_server.BACKEND_CODEX,
                "custom-provider-model",
                "ultra",
                strict=True,
            ),
            "ultra",
        )

    def test_codex_catalog_preserves_model_scoped_efforts(self) -> None:
        payload = {
            "models": [
                {
                    "slug": "gpt-5.6-sol",
                    "display_name": "GPT-5.6-Sol",
                    "visibility": "list",
                    "supported_in_api": True,
                    "default_reasoning_level": "medium",
                    "supported_reasoning_levels": [
                        {"effort": "medium"},
                        {"effort": "ultra"},
                    ],
                },
                {
                    "slug": "gpt-5.6-luna",
                    "display_name": "GPT-5.6-Luna",
                    "visibility": "list",
                    "supported_in_api": True,
                    "default_reasoning_level": "medium",
                    "supported_reasoning_levels": [
                        {"effort": "medium"},
                        {"effort": "max"},
                    ],
                },
            ]
        }
        with patch.object(
            agent_server,
            "run_catalog_command",
            return_value=json.dumps(payload),
        ), patch.object(
            agent_server,
            "codex_user_config_defaults",
            return_value=("gpt-5.6-sol", "medium", "priority"),
        ):
            catalog = agent_server.discover_codex_catalog()

        self.assertEqual(
            [option["value"] for option in catalog["model_efforts"]["gpt-5.6-sol"]],
            ["medium", "ultra"],
        )
        self.assertEqual(
            [option["value"] for option in catalog["model_efforts"]["gpt-5.6-luna"]],
            ["medium", "max"],
        )

    def test_codex_catalog_default_matches_runtime_fallback(self) -> None:
        payload = {
            "models": [
                {
                    "slug": "gpt-5.6-sol",
                    "display_name": "GPT-5.6-Sol",
                    "visibility": "list",
                    "supported_in_api": True,
                    "default_reasoning_level": "medium",
                    "supported_reasoning_levels": [{"effort": "ultra"}],
                },
                {
                    "slug": agent_server.CODEX_DEFAULT_MODEL,
                    "display_name": "Runtime fallback",
                    "visibility": "list",
                    "supported_in_api": True,
                    "default_reasoning_level": "xhigh",
                    "supported_reasoning_levels": [{"effort": "xhigh"}],
                },
            ]
        }
        with patch.object(
            agent_server,
            "run_catalog_command",
            return_value=json.dumps(payload),
        ), patch.object(
            agent_server,
            "codex_user_config_defaults",
            return_value=("", "", ""),
        ):
            catalog = agent_server.discover_codex_catalog()

        self.assertEqual(catalog["default_model"], agent_server.CODEX_DEFAULT_MODEL)

    def test_codex_catalog_default_stays_truthful_when_runtime_fallback_is_not_discovered(self) -> None:
        payload = {
            "models": [
                {
                    "slug": "gpt-5.6-sol",
                    "display_name": "GPT-5.6-Sol",
                    "visibility": "list",
                    "supported_in_api": True,
                    "default_reasoning_level": "medium",
                    "supported_reasoning_levels": [
                        {"effort": "medium"},
                        {"effort": "ultra"},
                    ],
                },
            ]
        }
        session = {
            "id": "chat",
            "backend": agent_server.BACKEND_CODEX,
            "model": None,
            "effort": None,
        }
        with patch.object(
            agent_server,
            "run_catalog_command",
            return_value=json.dumps(payload),
        ), patch.object(
            agent_server,
            "codex_user_config_defaults",
            return_value=("", "", ""),
        ), patch.object(
            agent_server,
            "CODEX_DEFAULT_MODEL",
            "gpt-5.5",
        ), patch.object(
            agent_server,
            "CODEX_DEFAULT_EFFORT",
            "xhigh",
        ):
            catalog = agent_server.discover_codex_catalog()
            runtime_model, runtime_effort, runtime_service_tier = (
                agent_server.codex_runtime_settings(session)
            )
            command = agent_server.build_codex_cmd(
                "chat",
                session,
                "probe",
                Path("/tmp/current.json"),
            )

        self.assertEqual(catalog["default_model"], runtime_model)
        self.assertEqual(catalog["default_effort"], runtime_effort)
        self.assertEqual(catalog["default_service_tier"] or "", runtime_service_tier)
        self.assertEqual(
            catalog["models"][0]["label"],
            f"Server default ({agent_server.title_model_label(runtime_model)})",
        )
        self.assertEqual(catalog["models"][0]["value"], "")
        self.assertIn(
            "gpt-5.6-sol",
            [option["value"] for option in catalog["models"]],
        )
        self.assertEqual(
            [
                option["value"]
                for option in catalog["model_efforts"][runtime_model]
            ],
            ["low", "medium", "high", "xhigh"],
        )
        self.assertEqual(command[command.index("--model") + 1], runtime_model)
        self.assertIn(f"model_reasoning_effort={runtime_effort}", command)

    def test_transient_provider_failure_keeps_cli_ready(self) -> None:
        agent_server.store_runtime_diagnostic(agent_server.runtime_diagnostic_payload(
            agent_server.BACKEND_CLAUDE,
            "ready",
            installed=True,
            authenticated=True,
            version="2.3.4",
        ))
        agent_server.record_runtime_failure(agent_server.BACKEND_CLAUDE, "529 overloaded")
        snapshot = agent_server.runtime_diagnostics_snapshot()[agent_server.BACKEND_CLAUDE]
        self.assertEqual(snapshot["status"], "ready")
        self.assertIsNotNone(snapshot["last_error"])
        self.assertNotIn("checked_at_epoch", snapshot)

    def test_provider_thread_not_found_does_not_mark_cli_missing(self) -> None:
        agent_server.store_runtime_diagnostic(agent_server.runtime_diagnostic_payload(
            agent_server.BACKEND_CODEX,
            "ready",
            installed=True,
            authenticated=True,
            version="1.2.3",
        ))
        agent_server.record_runtime_failure(
            agent_server.BACKEND_CODEX,
            "No conversation found with session ID: external-thread",
        )
        diagnostic = agent_server.runtime_diagnostics_snapshot()[agent_server.BACKEND_CODEX]
        self.assertEqual(diagnostic["status"], "ready")
        self.assertTrue(diagnostic["installed"])

    def test_spawn_failure_marks_cli_missing(self) -> None:
        agent_server.record_runtime_failure(
            agent_server.BACKEND_CODEX,
            FileNotFoundError(2, "No such file or directory", "codex"),
            spawn_failure=True,
        )
        diagnostic = agent_server.runtime_diagnostics_snapshot()[agent_server.BACKEND_CODEX]
        self.assertEqual(diagnostic["status"], "missing")
        self.assertFalse(diagnostic["installed"])

    def test_claude_catalog_uses_native_versions_without_changing_alias_values(self) -> None:
        self.native_models.return_value = ([
            {"value": "opus[1m]", "label": "Opus 5.5 (1M context)", "description": "Best for everyday, complex tasks"},
            {"value": "sonnet", "label": "Sonnet 5"},
        ], "success")
        with patch.object(agent_server, "run_catalog_command", return_value="--effort <level> (low, high)"), patch.object(
            agent_server, "claude_supports_effort", return_value=False,
        ), patch.object(agent_server, "discover_claude_provider_models", return_value=([], "unavailable")) as api, patch.dict(
            agent_server.os.environ, {"CLAUDE_MODEL": "sonnet"},
        ):
            result = agent_server.parse_claude_help_catalog()
        self.assertEqual(result["models"], [
            {"value": "", "label": "Sonnet 5"},
            {"value": "opus[1m]", "label": "Opus 5.5 (1M context)", "description": "Best for everyday, complex tasks"},
            {"value": "sonnet", "label": "Sonnet 5"},
        ])
        self.assertEqual(result["model_source"], "Cached Claude SDK initialize")
        self.assertEqual(result["default_model"], "sonnet")
        api.assert_called_once_with(timeout_seconds=2.0)

    def test_claude_native_empty_list_does_not_reintroduce_restricted_models(self) -> None:
        self.native_models.return_value = ([], "success")
        with patch.object(agent_server, "run_catalog_command", return_value="--model <model> 'opus'"), patch.object(
            agent_server, "claude_supports_effort", return_value=False,
        ), patch.object(agent_server, "discover_claude_provider_models", return_value=([], "unavailable")) as api:
            result = agent_server.parse_claude_help_catalog()
        self.assertEqual([option["value"] for option in result["models"]], [""])
        self.assertEqual(result["model_source"], "Cached Claude SDK initialize")
        api.assert_called_once_with(timeout_seconds=2.0)

    def test_claude_api_models_do_not_expand_cached_native_permissions(self) -> None:
        self.native_models.return_value = ([
            {"value": "opus", "label": "Opus 5.5"},
            {"value": "claude-opus-5", "label": "Opus 5"},
        ], "success")
        with patch.object(agent_server, "run_catalog_command", return_value=""), patch.object(
            agent_server, "claude_supports_effort", return_value=False,
        ), patch.object(agent_server, "discover_claude_provider_models", return_value=([
            {"value": "claude-opus-5", "label": "Opus 5"},
            {"value": "claude-org-blocked", "label": "Blocked"},
        ], "success")):
            result = agent_server.parse_claude_help_catalog()
        self.native_models.assert_called_once_with()
        self.assertIn({"value": "claude-opus-5", "label": "Opus 5"}, result["models"])
        self.assertNotIn("claude-org-blocked", [row["value"] for row in result["models"]])

    def test_claude_native_labels_survive_help_failure(self) -> None:
        self.native_models.return_value = ([{"value": "opus", "label": "Opus 6.1"}], "success")
        with patch.object(agent_server, "run_catalog_command", side_effect=RuntimeError), patch.object(
            agent_server, "claude_supports_effort", return_value=False,
        ):
            result = agent_server.parse_claude_help_catalog()
        self.assertIn({"value": "opus", "label": "Opus 6.1"}, result["models"])
        self.assertNotIn("current fallback", result["model_source"])

    def test_claude_catalog_parses_wrapped_effort_levels(self) -> None:
        help_text = """\
  --effort <level>                      Effort level for the current session
                                        (low, medium, high, xhigh, max)
  --exclude-dynamic-system-prompt-sections
"""
        with patch.object(agent_server, "run_catalog_command", return_value=help_text), patch.object(
            agent_server, "claude_supports_effort", return_value=False
        ), patch.object(
            agent_server,
            "discover_claude_provider_models",
            return_value=([], "unavailable"),
        ):
            catalog = agent_server.parse_claude_help_catalog()
        self.assertEqual(
            [option["value"] for option in catalog["efforts"]],
            ["", "low", "medium", "high", "xhigh", "max"],
        )

    def test_claude_catalog_advertises_supported_ultracode_effort(self) -> None:
        help_text = """\
  --effort <level>                      Effort level for the current session
                                        (low, medium, high, xhigh, max)
"""
        with patch.object(agent_server, "run_catalog_command", return_value=help_text), patch.object(
            agent_server, "claude_supports_effort", return_value=True
        ), patch.object(
            agent_server,
            "discover_claude_provider_models",
            return_value=([], "unavailable"),
        ):
            catalog = agent_server.parse_claude_help_catalog()
        self.assertEqual(
            [option["value"] for option in catalog["efforts"]],
            ["", "low", "medium", "high", "xhigh", "max", "ultracode"],
        )

    def test_claude_help_model_parser_keeps_aliases_and_full_name_example(self) -> None:
        help_text = """\
  --model <model>                       Provide an alias for the latest model
                                        (e.g. 'fable', 'opus', or 'sonnet') or
                                        a model's full name (e.g.
                                        'claude-fable-5-1').
  -n, --name <name>                     Set a display name
"""
        self.assertEqual(
            [
                option["value"]
                for option in agent_server.parse_claude_help_model_options(help_text)
            ],
            ["fable", "opus", "sonnet", "claude-fable-5-1"],
        )

    def test_claude_catalog_fallback_includes_current_official_models(self) -> None:
        help_text = """\
  --model <model>                       Provide an alias for the latest model
                                        (e.g. 'fable', 'opus', or 'sonnet')
"""
        with patch.object(agent_server, "run_catalog_command", return_value=help_text), patch.object(
            agent_server, "claude_supports_effort", return_value=False
        ), patch.object(
            agent_server,
            "discover_claude_provider_models",
            return_value=([], "unavailable"),
        ):
            catalog = agent_server.parse_claude_help_catalog()

        by_value = {option["value"]: option for option in catalog["models"]}
        self.assertIn("fable", by_value)
        self.assertIn("opus", by_value)
        self.assertIn("sonnet", by_value)
        self.assertEqual(by_value["claude-fable-5-1"]["label"], "Fable 5.1")
        self.assertEqual(by_value["claude-mythos-5-1"]["availability"], "limited")
        self.assertIn("claude-opus-5", by_value)
        self.assertIn("claude-sonnet-5", by_value)
        self.assertIn("current fallback", catalog["model_source"])

    def test_claude_catalog_uses_account_scoped_models_without_extra_pins(self) -> None:
        provider_options = [
            agent_server.runtime_option("claude-account-model-7", "Account Model 7")
        ]
        help_text = """\
  --model <model>                       Provide an alias for the latest model
                                        (e.g. 'fable', 'opus', or 'sonnet') or
                                        a model's full name (e.g.
                                        'claude-fable-5' or
                                        'anthropic.claude-fable-5')
"""
        with patch.object(agent_server, "run_catalog_command", return_value=help_text), patch.object(
            agent_server, "claude_supports_effort", return_value=False
        ), patch.object(
            agent_server,
            "discover_claude_provider_models",
            return_value=(provider_options, "success"),
        ):
            catalog = agent_server.parse_claude_help_catalog()

        values = [option["value"] for option in catalog["models"]]
        self.assertIn("fable", values)
        self.assertIn("claude-account-model-7", values)
        self.assertNotIn("claude-fable-5-1", values)
        self.assertNotIn("claude-fable-5", values)
        self.assertNotIn("anthropic.claude-fable-5", values)
        self.assertNotIn("claude-opus-4-8[1m]", values)
        self.assertIn("Anthropic Models API", catalog["model_source"])
        self.assertNotIn("current fallback", catalog["model_source"])

    def test_claude_catalog_treats_successful_empty_provider_list_as_authoritative(self) -> None:
        help_text = """\
  --model <model>                       Provide an alias for the latest model
                                        (e.g. 'fable', 'opus', or 'sonnet') or
                                        a full name (e.g. 'claude-fable-5')
"""
        with patch.object(agent_server, "run_catalog_command", return_value=help_text), patch.object(
            agent_server, "claude_supports_effort", return_value=False
        ), patch.object(
            agent_server,
            "discover_claude_provider_models",
            return_value=([], "success"),
        ):
            catalog = agent_server.parse_claude_help_catalog()

        values = [option["value"] for option in catalog["models"]]
        self.assertIn("fable", values)
        self.assertIn("opus", values)
        self.assertIn("sonnet", values)
        self.assertNotIn("claude-fable-5", values)
        self.assertNotIn("claude-fable-5-1", values)
        self.assertNotIn("claude-opus-4-8[1m]", values)
        self.assertIn("Anthropic Models API", catalog["model_source"])
        self.assertNotIn("current fallback", catalog["model_source"])

    def test_claude_models_api_discovery_is_account_scoped_and_bounded(self) -> None:
        payload = json.dumps({
            "data": [
                {"id": "claude-fable-5-1", "display_name": "Claude Fable 5.1"},
                {"id": "not valid whitespace", "display_name": "Invalid"},
            ]
        }).encode("utf-8")
        captured: dict[str, object] = {}

        def run_curl(args, **kwargs):
            captured["args"] = args
            captured["kwargs"] = kwargs
            captured["headers"] = kwargs["input"].decode("utf-8")
            return subprocess.CompletedProcess(
                args=args,
                returncode=0,
                stdout=payload,
                stderr=b"",
            )

        with patch.dict(
            agent_server.os.environ,
            {
                "ANTHROPIC_API_KEY": "test-secret-never-log",
                "ANTHROPIC_BASE_URL": "https://api.anthropic.com",
            },
        ), patch.object(
            agent_server.shutil,
            "which",
            return_value="/usr/bin/curl",
        ), patch.object(
            agent_server.subprocess,
            "run",
            side_effect=run_curl,
        ):
            options, status = agent_server.discover_claude_provider_models()

        self.assertEqual(status, "success")
        self.assertEqual(
            options,
            [{"value": "claude-fable-5-1", "label": "Claude Fable 5.1"}],
        )
        args = captured["args"]
        kwargs = captured["kwargs"]
        self.assertEqual(args[1], "--disable")
        self.assertEqual(args[-1], "https://api.anthropic.com/v1/models?limit=1000")
        self.assertNotIn("--noproxy", args)
        self.assertIn("--max-time", args)
        self.assertIn("--max-filesize", args)
        self.assertEqual(args[args.index("--header") + 1], "@-")
        self.assertNotIn("test-secret-never-log", " ".join(args))
        self.assertIn("x-api-key: test-secret-never-log", captured["headers"])
        for secret_name in agent_server.CLAUDE_PROVIDER_SECRET_ENV_NAMES:
            self.assertNotIn(secret_name, kwargs["env"])
        self.assertLessEqual(kwargs["timeout"], 7.0)

    def test_claude_models_api_is_not_contacted_without_api_key(self) -> None:
        with patch.dict(agent_server.os.environ, {"ANTHROPIC_API_KEY": ""}), patch.object(
            agent_server.shutil,
            "which",
        ) as which:
            self.assertEqual(
                agent_server.discover_claude_provider_models(),
                ([], "unavailable"),
            )
        which.assert_not_called()

    def test_claude_models_api_rejects_non_loopback_plain_http(self) -> None:
        with patch.dict(
            agent_server.os.environ,
            {
                "ANTHROPIC_API_KEY": "test-secret-never-log",
                "ANTHROPIC_BASE_URL": "http://models.example.test",
            },
        ), patch.object(agent_server.shutil, "which") as which, patch.object(
            agent_server.subprocess,
            "run",
        ) as run:
            self.assertEqual(
                agent_server.discover_claude_provider_models(),
                ([], "failed"),
            )
        which.assert_not_called()
        run.assert_not_called()

    def test_claude_models_api_allows_loopback_plain_http(self) -> None:
        result = subprocess.CompletedProcess(
            args=["curl"],
            returncode=0,
            stdout=b'{"data": []}',
            stderr=b"",
        )
        with patch.dict(
            agent_server.os.environ,
            {
                "ANTHROPIC_API_KEY": "test-secret-never-log",
                "ANTHROPIC_BASE_URL": "http://127.0.0.1:8099/v1",
                "ALL_PROXY": "http://proxy.example.test:8080",
                "HTTP_PROXY": "http://proxy.example.test:8080",
            },
        ), patch.object(
            agent_server.shutil,
            "which",
            return_value="/usr/bin/curl",
        ), patch.object(
            agent_server.subprocess,
            "run",
            return_value=result,
        ) as run:
            self.assertEqual(
                agent_server.discover_claude_provider_models(),
                ([], "success"),
            )
        self.assertEqual(
            run.call_args.args[0][-1],
            "http://127.0.0.1:8099/v1/models?limit=1000",
        )
        args = run.call_args.args[0]
        self.assertEqual(args[1], "--disable")
        self.assertEqual(args[args.index("--noproxy") + 1], "*")

    def test_claude_models_api_trickle_has_hard_process_deadline(self) -> None:
        with patch.dict(
            agent_server.os.environ,
            {
                "ANTHROPIC_API_KEY": "test-secret-never-log",
                "ANTHROPIC_BASE_URL": "https://api.anthropic.com",
            },
        ), patch.object(
            agent_server.shutil,
            "which",
            return_value="/usr/bin/curl",
        ), patch.object(
            agent_server.subprocess,
            "run",
            side_effect=subprocess.TimeoutExpired("curl", 7),
        ) as run:
            self.assertEqual(
                agent_server.discover_claude_provider_models(),
                ([], "failed"),
            )

        args = run.call_args.args[0]
        kwargs = run.call_args.kwargs
        self.assertIn("--max-time", args)
        self.assertLessEqual(float(args[args.index("--max-time") + 1]), 6.0)
        self.assertLessEqual(kwargs["timeout"], 7.0)
        self.assertNotIn("test-secret-never-log", " ".join(args))

    def test_claude_effort_probe_rejects_unknown_values(self) -> None:
        warning = "Warning: Unknown --effort value 'ultracode' - ignoring it and using the default effort."
        with patch.object(agent_server.subprocess, "run", return_value=completed([], stderr=warning)):
            self.assertFalse(agent_server.claude_supports_effort("ultracode"))

    def test_claude_effort_probe_accepts_silent_values(self) -> None:
        with patch.object(agent_server.subprocess, "run", return_value=completed([], stdout="2.1.207 (Claude Code)\n")):
            self.assertTrue(agent_server.claude_supports_effort("ultracode"))

    def test_cursor_model_list_timeout_does_not_exclude_a_saved_model(self) -> None:
        for tier, exhaustive in [("Enterprise", False), ("Free", True)]:
            with self.subTest(tier=tier), patch.object(agent_server, "run_catalog_command", side_effect=[
                subprocess.TimeoutExpired("cursor-agent", 6), f"Model    Gemini 4 Argon 300K High\nSubscription Tier    {tier}",
            ]):
                agent_server.CURSOR_DEFAULT_MODEL_OFFERED = True
                result = agent_server.discover_cursor_catalog(executable="/fake/cursor-agent")
                self.assertEqual(agent_server.CURSOR_DEFAULT_MODEL_OFFERED, not exhaustive)
                self.assertEqual(result["model_list_complete"], exhaustive)
                self.assertEqual(result["models"][0], {"value": "", "label": "Gemini 4 Argon 300K High"})

    def test_cursor_default_uses_the_native_selection_instead_of_the_router_marker(self) -> None:
        output = "auto - Auto (default)\ngemini-4-argon-high - Gemini 4 Argon High"
        for label, model in [("Gemini 4 Argon High", "gemini-4-argon-high"), ("Gemini 4 Argon 300K High", None)]:
            with self.subTest(label=label), patch.object(agent_server, "run_catalog_command", side_effect=[
                output, f"Model    {label}\nSubscription Tier    Enterprise",
            ]):
                result = agent_server.discover_cursor_catalog(executable="/fake/cursor-agent")
                self.assertEqual(result["models"][0]["label"], label)
                self.assertEqual(result["default_model"], model)

    def test_cursor_catalog_allows_astra_6_3_among_filtered_models(self) -> None:
        output = (
            "Available models\n\n"
            "auto - Auto (default)\n"
            "claude-opus-5-thinking-high - Claude Opus 5 1M Thinking\n"
            "gpt-5.3-codex - Codex 5.3\n"
            "gpt-6.2-astra-high - GPT-6.2 Astra High\n"
            "gpt-6.3-astra - GPT-6.3 Astra\n"
            "gpt-6.3-astra-max-fast - GPT-6.3 Astra Max Fast\n"
            "gpt-6.3-astral - Other GPT model\n"
            "cursor-grok-4.6-high - Grok 4.6\n"
            "gemini-4-argon-high - Gemini 4 Argon High\n"
            "composer-2.5 - Composer 2.5\n"
        )
        with patch.object(agent_server, "run_catalog_command", side_effect=[
            output, "Model    Composer 2.5\nSubscription Tier    Pro",
        ]):
            catalog = agent_server.discover_cursor_catalog(executable="/fake/cursor-agent")

        self.assertEqual(
            [option["value"] for option in catalog["models"]],
            ["", "auto", "gpt-6.3-astra", "gpt-6.3-astra-max-fast", "gemini-4-argon-high", "composer-2.5"],
        )
        self.assertEqual(catalog["default_model"], "composer-2.5")

        # The server default entry follows the CLI's own selection, which the list filter does not change.
        with patch.object(agent_server, "run_catalog_command", side_effect=[
            output, "Model    Claude Opus 5 1M Thinking\nSubscription Tier    Pro",
        ]):
            catalog = agent_server.discover_cursor_catalog(executable="/fake/cursor-agent")
        self.assertEqual(catalog["models"][0], {"value": "", "label": "Claude Opus 5 1M Thinking"})
        self.assertIsNone(catalog["default_model"])

    def test_cursor_server_default_is_the_default_model_where_the_account_offers_it(self) -> None:
        output = (
            "auto - Auto (default)\n"
            "composer-2.5 - Composer 2.5\n"
            "gemini-4-neon-xhigh - Gemini 4 Neon  Extra High\n"
        )
        about = "Model    Composer 2.5\nSubscription Tier    {tier}"
        unread = RuntimeError("agent about exited 1")
        for listed, plan, before, label, model, offered in [
            (output, about.format(tier="Pro"), False, "Gemini 4 Neon  Extra High", "gemini-4-neon-xhigh", True),
            # A free plan lists the model and cannot run it; a list without it has nothing to default to.
            (output, about.format(tier="Free"), True, "Composer 2.5", "composer-2.5", False),
            ("auto - Auto (default)\ncomposer-2.5 - Composer 2.5\n", about.format(tier="Pro"), True, "Composer 2.5", "composer-2.5", False),
            ("auto - Auto (default)\ncomposer-2.5 - Composer 2.5\n", unread, True, "Auto", "auto", False),
            # A read that did not learn the plan keeps what the last one said about a listed model.
            (output, unread, True, "Gemini 4 Neon  Extra High", "gemini-4-neon-xhigh", True),
            (output, unread, False, "Auto", "auto", False),
        ]:
            with self.subTest(listed=listed, plan=plan, before=before), patch.object(
                agent_server, "run_catalog_command", side_effect=[listed, plan],
            ), patch.object(agent_server, "CURSOR_DEFAULT_MODEL_OFFERED", before):
                catalog = agent_server.discover_cursor_catalog(executable="/fake/cursor-agent")
                self.assertEqual(catalog["models"][0], {"value": "", "label": label})
                self.assertEqual(catalog["default_model"], model)
                self.assertEqual(agent_server.CURSOR_DEFAULT_MODEL_OFFERED, offered)

    def test_cursor_catalog_locks_named_models_on_free_plan(self) -> None:
        list_models_output = (
            "Available models\n\n"
            "auto - Auto (default)\n"
            "composer-2.5 - Composer 2.5\n"
        )
        about_output = (
            "About Cursor CLI\n\n"
            "CLI Version         2026.08.11-e8db854\n"
            "Subscription Tier   Free\n"
            "User Email          user@example.com\n"
        )
        with patch.object(
            agent_server, "run_catalog_command", side_effect=[list_models_output, about_output]
        ):
            catalog = agent_server.discover_cursor_catalog(
                executable="/fake/agent"
            )

        by_value = {option["value"]: option for option in catalog["models"]}
        self.assertNotIn("locked", by_value["auto"])
        self.assertTrue(by_value["composer-2.5"]["locked"])
        self.assertIn("free plan", by_value["composer-2.5"]["locked_reason"])
        # The synthetic "Server default" entry mirrors "auto" (the default),
        # so it must stay selectable too - only named models lock.
        self.assertNotIn("locked", by_value[""])

    def test_cursor_catalog_does_not_lock_models_on_paid_plan(self) -> None:
        list_models_output = (
            "Available models\n\n"
            "auto - Auto (default)\n"
            "composer-2.5 - Composer 2.5\n"
        )
        about_output = (
            "About Cursor CLI\n\n"
            "Subscription Tier   Pro\n"
            "User Email          user@example.com\n"
        )
        with patch.object(
            agent_server, "run_catalog_command", side_effect=[list_models_output, about_output]
        ):
            catalog = agent_server.discover_cursor_catalog(
                executable="/fake/agent"
            )

        for option in catalog["models"]:
            self.assertNotIn("locked", option)

    def test_cursor_catalog_does_not_assume_unknown_tier_is_free(self) -> None:
        list_models_output = "Available models\n\nauto - Auto (default)\ncomposer-2.5 - Composer 2.5\n"
        with patch.object(
            agent_server,
            "run_catalog_command",
            side_effect=[list_models_output, RuntimeError("agent about exited 1")],
        ):
            catalog = agent_server.discover_cursor_catalog(
                executable="/fake/agent"
            )

        by_value = {option["value"]: option for option in catalog["models"]}
        self.assertNotIn("locked", by_value["composer-2.5"])


class RuntimePreflightTests(unittest.IsolatedAsyncioTestCase):
    async def test_unavailable_runtime_fails_before_launch(self) -> None:
        diagnostic = agent_server.runtime_diagnostic_payload(
            agent_server.BACKEND_CODEX,
            "unauthenticated",
            installed=True,
            authenticated=False,
        )
        with patch.object(agent_server, "runtime_diagnostic", return_value=diagnostic):
            with self.assertRaises(HTTPException) as raised:
                await agent_server.ensure_runtime_available(agent_server.BACKEND_CODEX)
        self.assertEqual(raised.exception.status_code, 503)
        self.assertEqual(raised.exception.detail["code"], "runtime_unavailable")
        self.assertEqual(raised.exception.detail["backend"], "codex")

    async def test_cursor_ready_cache_backfills_one_compatible_executable(self) -> None:
        diagnostic = agent_server.runtime_diagnostic_payload(
            agent_server.BACKEND_CURSOR,
            "ready",
            installed=True,
            authenticated=True,
            version="2026.08.11-e8db854",
        )
        with patch.object(
            agent_server,
            "runtime_diagnostic",
            return_value=diagnostic,
        ), patch.object(
            agent_server,
            "resolve_cursor_executable",
            return_value="/compatible/agent",
        ) as resolve, patch.object(
            agent_server,
            "store_runtime_diagnostic",
        ) as store:
            result = await agent_server.ensure_runtime_available(
                agent_server.BACKEND_CURSOR
            )

        resolve.assert_called_once_with()
        store.assert_called_once()
        self.assertEqual(result["_executable"], "/compatible/agent")

    async def test_cursor_ready_cache_reuses_fenced_executable(self) -> None:
        diagnostic = agent_server.runtime_diagnostic_payload(
            agent_server.BACKEND_CURSOR,
            "ready",
            installed=True,
            authenticated=True,
            version="2026.08.11-e8db854",
            executable="/already-probed/agent",
        )
        with patch.object(
            agent_server,
            "runtime_diagnostic",
            return_value=diagnostic,
        ), patch.object(
            agent_server,
            "resolve_cursor_executable",
        ) as resolve:
            result = await agent_server.ensure_runtime_available(
                agent_server.BACKEND_CURSOR
            )

        resolve.assert_not_called()
        self.assertEqual(result["_executable"], "/already-probed/agent")

    async def test_cursor_ready_cache_without_compatible_binary_fails_closed(
        self,
    ) -> None:
        cached = agent_server.runtime_diagnostic_payload(
            agent_server.BACKEND_CURSOR,
            "ready",
            installed=True,
            authenticated=True,
            version="stale",
        )
        refreshed = agent_server.runtime_diagnostic_payload(
            agent_server.BACKEND_CURSOR,
            "error",
            installed=True,
            authenticated=None,
            version="legacy",
        )
        with patch.object(
            agent_server,
            "runtime_diagnostic",
            side_effect=[cached, refreshed],
        ), patch.object(
            agent_server,
            "resolve_cursor_executable",
            return_value=None,
        ):
            with self.assertRaises(HTTPException) as raised:
                await agent_server.ensure_runtime_available(
                    agent_server.BACKEND_CURSOR
                )

        self.assertEqual(raised.exception.status_code, 503)
        self.assertEqual(raised.exception.detail["backend"], "cursor")


class SessionRuntimeValidationTests(unittest.IsolatedAsyncioTestCase):
    async def test_load_normalizes_legacy_cursor_mode_and_rejects_bad_resume_id(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            sessions_file = Path(temporary) / "sessions.json"
            sessions_file.write_text(json.dumps({
                "cursor-chat": {
                    "id": "cursor-chat",
                    "backend": agent_server.BACKEND_CURSOR,
                    "session_id": "invalid cursor id with spaces",
                    "cursor_session_id": "invalid cursor id with spaces",
                    "cursor_permission_mode": "auto_review",
                    "cursor_instruction_hash": "legacy-hash",
                    "cursor_instruction_version": "legacy-version",
                    "cursor_interrupted_subagents": [{"agent_id": "agent-a", "description": "Scan the server", "kind": "generalPurpose"}],
                    "cursor_interrupted_subagents_run_id": "run-corrupt",
                    "cursor_interrupted_subagents_noted_run_id": "run-noted",
                }
            }))
            store = agent_server.SessionStore()
            save = AsyncMock()
            with patch.object(
                agent_server,
                "SESSIONS_FILE",
                sessions_file,
            ), patch.object(
                agent_server,
                "ensure_dirs",
            ), patch.object(
                store,
                "save",
                save,
            ):
                await store.load()

        session = store.sessions["cursor-chat"]
        self.assertEqual(
            session["cursor_permission_mode"],
            agent_server.CURSOR_DEFAULT_PERMISSION_MODE,
        )
        self.assertIsNone(session["session_id"])
        self.assertIsNone(session["cursor_session_id"])
        self.assertNotIn("cursor_instruction_hash", session)
        self.assertNotIn("cursor_instruction_version", session)
        # The sub-agents of the conversation the chat no longer resumes.
        self.assertNotIn("cursor_interrupted_subagents", session)
        self.assertNotIn("cursor_interrupted_subagents_run_id", session)
        self.assertNotIn("cursor_interrupted_subagents_noted_run_id", session)
        save.assert_awaited()

    async def test_update_rejects_incompatible_effort_without_mutating_session(self) -> None:
        store = agent_server.SessionStore()
        store.sessions = {
            "chat": {
                "id": "chat",
                "backend": agent_server.BACKEND_CODEX,
                "model": "gpt-5.6-luna",
                "effort": "medium",
                "folder": "General",
            }
        }
        with patch.object(store, "save", AsyncMock()):
            with self.assertRaises(HTTPException):
                await store.update("chat", {"effort": "ultra"})

        self.assertEqual(store.sessions["chat"]["effort"], "medium")

    async def test_model_only_change_clears_existing_incompatible_effort(self) -> None:
        store = agent_server.SessionStore()
        store.sessions = {
            "chat": {
                "id": "chat",
                "backend": agent_server.BACKEND_CODEX,
                "model": "gpt-5.6-sol",
                "effort": "ultra",
                "folder": "General",
            }
        }
        with patch.object(store, "save", AsyncMock()):
            updated = await store.update("chat", {"model": "gpt-5.6-luna"})

        self.assertEqual(updated["model"], "gpt-5.6-luna")
        self.assertIsNone(updated["effort"])

    async def test_explicit_incompatible_model_effort_pair_is_rejected(self) -> None:
        store = agent_server.SessionStore()
        store.sessions = {
            "chat": {
                "id": "chat",
                "backend": agent_server.BACKEND_CODEX,
                "model": "gpt-5.6-sol",
                "effort": "ultra",
                "folder": "General",
            }
        }
        with patch.object(store, "save", AsyncMock()):
            with self.assertRaises(HTTPException):
                await store.update(
                    "chat",
                    {"model": "gpt-5.6-luna", "effort": "ultra"},
                )

        self.assertEqual(store.sessions["chat"]["model"], "gpt-5.6-sol")
        self.assertEqual(store.sessions["chat"]["effort"], "ultra")

    async def test_supported_ultra_pair_is_persisted(self) -> None:
        store = agent_server.SessionStore()
        store.sessions = {
            "chat": {
                "id": "chat",
                "backend": agent_server.BACKEND_CODEX,
                "model": "gpt-5.6-sol",
                "effort": "medium",
                "folder": "General",
            }
        }
        save = AsyncMock()
        with patch.object(store, "save", save):
            updated = await store.update("chat", {"effort": "ultra"})

        self.assertEqual(updated["effort"], "ultra")
        save.assert_awaited_once()


class NativeModelDiscoveryIntegrationTests(unittest.TestCase):
    def test_native_cache_uses_runtime_environment_without_a_process(self):
        with patch.object(agent_server, "runner_env", return_value={"SAFE": "1"}), patch.object(
            agent_server, "RUNTIME_CATALOG_TIMEOUT_SECONDS", 2.0,
        ), patch(
            "claude_model_catalog.cached_native_models",
            return_value=[{"value": "opus", "label": "Opus 5.5"}],
        ) as probe:
            models, status = agent_server.discover_claude_native_models()
        self.assertEqual(status, "success")
        self.assertEqual(models[0]["label"], "Opus 5.5")
        probe.assert_called_once_with(agent_server.CLAUDE_BIN, env={"SAFE": "1"})

    def test_native_probe_failure_does_not_leak_or_poison_readiness(self):
        ready = {"status": "ready"}
        with patch.dict(agent_server.RUNTIME_DIAGNOSTICS, {"claude": ready}, clear=True), patch(
            "claude_model_catalog.cached_native_models", side_effect=RuntimeError("private@example.com secret"),
        ), self.assertLogs(agent_server.logger, level="DEBUG") as logs:
            self.assertEqual(agent_server.discover_claude_native_models(), ([], "unavailable"))
            self.assertEqual(agent_server.RUNTIME_DIAGNOSTICS["claude"], ready)
        self.assertNotIn("private", str(logs.output))
        self.assertNotIn("secret", str(logs.output))



class CodexNativeModelCatalogTests(unittest.TestCase):
    """The default Codex picker mirrors the CLI's ``model/list``."""

    ROWS = [
        {"value": "gpt-6-sol", "label": "GPT-6-Sol",
         "description": "Workhorse model for coding and everyday work.",
         "efforts": [{"value": "low", "description": "Fast responses with lighter reasoning"},
                     {"value": "medium", "description": "Balances speed and reasoning depth"},
                     {"value": "ultra", "description": "Maximum reasoning with automatic task delegation"}],
         "default_effort": "medium", "is_default": True},
        {"value": "gpt-6-astra", "label": "GPT-6-Astra", "description": "Frontier reasoning.",
         "efforts": [{"value": "low", "description": "Fast"}, {"value": "medium", "description": "Balanced"}],
         "default_effort": "low"},
        {"value": "gpt-5.6-sol", "label": "GPT-5.6-Sol", "description": "Previous generation.",
         "efforts": [{"value": "high", "description": "Deep"}], "default_effort": "high",
         "service_tier": "fast"},
    ]

    def setUp(self) -> None:
        self.enterContext(patch.object(agent_server, "CODEX_MODEL_SETTING", ""))
        self.enterContext(patch.object(agent_server, "CODEX_DEFAULT_MODEL", "gpt-5.5"))
        self.enterContext(patch.object(agent_server, "CODEX_DEFAULT_EFFORT", "xhigh"))
        self.enterContext(patch.object(
            agent_server, "codex_user_config_defaults", return_value=("", "", ""),
        ))
        # A served mirror must never fall through to a ``codex debug models`` process.
        self.enterContext(patch.object(
            agent_server, "run_catalog_command",
            side_effect=AssertionError("catalog read must not start a process"),
        ))

    def test_catalog_mirrors_model_list_rows_efforts_and_default(self) -> None:
        with patch.object(agent_server, "codex_native_models", return_value=list(self.ROWS)):
            catalog = agent_server.discover_codex_catalog()

        self.assertEqual(catalog["model_source"], "codex app-server model/list")
        self.assertEqual(
            [option["value"] for option in catalog["models"]],
            ["", "gpt-6-sol", "gpt-6-astra", "gpt-5.6-sol"],
        )
        self.assertEqual(catalog["models"][0]["label"], "Server default (GPT-6-Sol)")
        sol = catalog["models"][1]
        self.assertEqual(sol["label"], "GPT-6-Sol")
        self.assertEqual(sol["description"], "Workhorse model for coding and everyday work.")
        self.assertEqual(sol["default_effort"], "medium")
        self.assertIsNone(sol["service_tier"])
        self.assertEqual(sol["efforts"], [
            {"value": "low", "label": "Low", "description": "Fast responses with lighter reasoning"},
            {"value": "medium", "label": "Medium", "description": "Balances speed and reasoning depth"},
            {"value": "ultra", "label": "Ultra", "description": "Maximum reasoning with automatic task delegation"},
        ])
        self.assertEqual(catalog["model_efforts"]["gpt-6-sol"], sol["efforts"])
        self.assertEqual(catalog["models"][3]["service_tier"], "fast")
        # No CODEX_MODEL setting: the CLI's isDefault row is the server default,
        # and the server default effort is clamped to what that row supports.
        self.assertEqual(catalog["default_model"], "gpt-6-sol")
        self.assertEqual(catalog["default_effort"], "medium")
        self.assertEqual(
            [option["value"] for option in catalog["efforts"]],
            ["", "low", "medium", "ultra", "high"],
        )

    def test_codex_model_setting_overrides_the_cli_default_row(self) -> None:
        with patch.object(agent_server, "codex_native_models", return_value=list(self.ROWS)), \
                patch.object(agent_server, "CODEX_MODEL_SETTING", "gpt-6-astra"), \
                patch.object(agent_server, "CODEX_DEFAULT_MODEL", "gpt-6-astra"):
            catalog = agent_server.discover_codex_catalog()
            runtime_model, runtime_effort, _tier = agent_server.codex_runtime_settings(
                {"id": "chat", "backend": agent_server.BACKEND_CODEX},
            )

        self.assertEqual(catalog["default_model"], "gpt-6-astra")
        self.assertEqual(catalog["models"][0]["label"], "Server default (GPT-6-Astra)")
        self.assertEqual((runtime_model, runtime_effort), ("gpt-6-astra", "medium"))

    def test_effort_rules_follow_mirrored_rows_for_models_outside_the_static_table(self) -> None:
        with patch.object(agent_server, "codex_native_models", return_value=list(self.ROWS)):
            self.assertEqual(agent_server.clamp_codex_runtime_effort("gpt-6-astra", "ultra"), "medium")
            self.assertEqual(agent_server.clamp_codex_runtime_effort("gpt-6-sol", "ultra"), "ultra")
            # The CLI row wins over the static table for a model in both.
            self.assertEqual(agent_server.clamp_codex_runtime_effort("gpt-5.6-sol", "ultra"), "high")
            # A model in neither stays provider-owned, exactly as before.
            self.assertEqual(agent_server.clamp_codex_runtime_effort("custom-model", "ultra"), "ultra")
            with self.assertRaises(HTTPException) as raised:
                agent_server.normalize_runtime_effort_for_model(
                    agent_server.BACKEND_CODEX, "gpt-6-astra", "ultra", strict=True,
                )
            self.assertIn("gpt-6-astra", str(raised.exception.detail))
            self.assertEqual(
                agent_server.normalize_runtime_effort_for_model(
                    agent_server.BACKEND_CODEX, "gpt-6-astra", "low", strict=True,
                ),
                "low",
            )
            self.assertEqual(agent_server.codex_default_service_tier("gpt-5.6-sol"), "fast")
            self.assertEqual(agent_server.codex_default_service_tier("gpt-6-sol"), "")
        # Without a mirror the static table still applies its priority tier.
        with patch.object(agent_server, "codex_native_models", return_value=None):
            self.assertEqual(agent_server.codex_default_service_tier("gpt-5.6-sol"), "priority")
            self.assertEqual(agent_server.clamp_codex_runtime_effort("gpt-6-astra", "ultra"), "ultra")

    def test_static_list_serves_when_no_mirror_and_debug_models_fail(self) -> None:
        with patch.object(agent_server, "codex_native_models", return_value=None), \
                patch.object(agent_server, "run_catalog_command", side_effect=RuntimeError("codex exited 1")):
            catalog = agent_server.discover_codex_catalog()

        self.assertIn("failed", catalog["model_source"])
        self.assertEqual(
            [option["value"] for option in catalog["models"]][1:],
            [slug for slug, _label in agent_server.CODEX_FALLBACK_MODELS],
        )
        self.assertEqual(catalog["default_model"], "gpt-5.5")
        self.assertEqual(catalog["default_effort"], "xhigh")
        self.assertEqual(
            [option["value"] for option in catalog["model_efforts"]["gpt-5.6-luna"]],
            list(agent_server.CODEX_FALLBACK_MODEL_EFFORTS["gpt-5.6-luna"]),
        )

    def test_mirror_is_not_consulted_before_the_binary_identity_is_known(self) -> None:
        with patch.object(agent_server, "CODEX_BINARY_IDENTITY", None), \
                patch.object(codex_model_catalog, "cached_native_models",
                             side_effect=AssertionError("no store read without an identity")), \
                patch.object(agent_server.codex_auth, "native_account_identity",
                             side_effect=AssertionError("no credential read without an identity")):
            self.assertIsNone(agent_server.codex_native_catalog_key())
            self.assertIsNone(agent_server.codex_native_models())
            self.assertEqual(agent_server.codex_server_default_model(), "gpt-5.5")


class CodexNativeModelRefreshTests(unittest.IsolatedAsyncioTestCase):
    PAYLOAD = {"data": [
        {"id": "gpt-6-sol", "model": "gpt-6-sol", "displayName": "GPT-6-Sol",
         "description": "Workhorse model for coding and everyday work.", "hidden": False,
         "supportedReasoningEfforts": [{"reasoningEffort": "medium", "description": "Balanced"}],
         "defaultReasoningEffort": "medium", "isDefault": True},
        {"id": "gpt-reserve", "model": "gpt-reserve", "displayName": "GPT-Reserve",
         "description": "Reserved.", "hidden": True,
         "supportedReasoningEfforts": [], "defaultReasoningEffort": "medium", "isDefault": False},
    ], "nextCursor": None}
    KEY = "f" * 64

    async def asyncSetUp(self) -> None:
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        previous = codex_model_catalog._STORE.path
        codex_model_catalog.configure_native_models_store(root / "codex-native-models.json")
        self.addCleanup(codex_model_catalog.configure_native_models_store, previous)
        codex_model_catalog.clear_native_models()
        self.addCleanup(codex_model_catalog.clear_native_models)
        self.enterContext(patch.object(agent_server, "CODEX_NATIVE_MODELS_FETCHED", None))
        self.enterContext(patch.object(agent_server, "codex_native_catalog_key", return_value=self.KEY))
        self.manager = SimpleNamespace(
            ready=True, generation=1, request=AsyncMock(return_value=dict(self.PAYLOAD)),
        )

    async def test_without_a_ready_shared_manager_nothing_is_requested(self) -> None:
        with patch.object(agent_server, "CODEX_APP_SERVER_MANAGER", None):
            await agent_server.refresh_codex_native_models(force=True)
        self.manager.ready = False
        with patch.object(agent_server, "CODEX_APP_SERVER_MANAGER", self.manager):
            await agent_server.refresh_codex_native_models(force=True)
        self.manager.request.assert_not_awaited()
        self.assertIsNone(agent_server.codex_native_models())

    async def test_ready_manager_is_mirrored_once_per_generation_and_on_every_refresh(self) -> None:
        with patch.object(agent_server, "CODEX_APP_SERVER_MANAGER", self.manager):
            await agent_server.refresh_codex_native_models()
            await agent_server.refresh_codex_native_models()
            self.assertEqual(self.manager.request.await_count, 1)
            self.manager.request.assert_awaited_with(
                "model/list", {}, timeout=agent_server.RUNTIME_CATALOG_TIMEOUT_SECONDS,
            )
            await agent_server.refresh_codex_native_models(force=True)
            self.assertEqual(self.manager.request.await_count, 2)
            self.manager.generation = 2
            await agent_server.refresh_codex_native_models()
            self.assertEqual(self.manager.request.await_count, 3)

        rows = agent_server.codex_native_models()
        self.assertEqual([row["value"] for row in rows], ["gpt-6-sol"])
        self.assertTrue(rows[0]["is_default"])
        self.assertEqual(rows[0]["efforts"], [{"value": "medium", "description": "Balanced"}])
        # The durable copy is what a restarted hub reads.
        codex_model_catalog._STORE.cache.clear()
        self.assertEqual(agent_server.codex_native_models(), rows)

    async def test_failed_request_keeps_the_previous_copy(self) -> None:
        with patch.object(agent_server, "CODEX_APP_SERVER_MANAGER", self.manager):
            await agent_server.refresh_codex_native_models(force=True)
            self.manager.request = AsyncMock(side_effect=RuntimeError("timeout"))
            await agent_server.refresh_codex_native_models(force=True)
            self.manager.request = AsyncMock(return_value={"data": "not a list"})
            await agent_server.refresh_codex_native_models(force=True)
        self.assertEqual([row["value"] for row in agent_server.codex_native_models()], ["gpt-6-sol"])

    async def test_catalog_route_mirrors_before_discovery_and_forwards_refresh(self) -> None:
        calls: list[tuple[str, dict]] = []

        async def mirror(**kwargs):
            calls.append(("mirror", kwargs))

        def discover(**kwargs):
            calls.append(("discover", kwargs))
            return {"backends": {}}

        with patch.object(agent_server, "refresh_codex_app_server_binary", AsyncMock()), \
                patch.object(agent_server, "refresh_codex_app_server_login", AsyncMock()), \
                patch.object(agent_server, "refresh_codex_native_models", side_effect=mirror), \
                patch.object(agent_server, "discover_runtime_catalog", side_effect=discover):
            await agent_server.runtime_catalog()
            await agent_server.runtime_catalog(refresh=True)

        self.assertEqual(calls, [
            ("mirror", {"force": False}), ("discover", {"force_runtime_probe": False}),
            ("mirror", {"force": True}), ("discover", {"force_runtime_probe": True}),
        ])

    async def test_catalog_route_caches_and_coalesces_non_refresh_reads(self) -> None:
        agent_server.RUNTIME_CATALOG_CACHE.clear()
        calls: list[dict] = []
        started = threading.Event()
        release = threading.Event()

        def discover(**kwargs):
            calls.append(kwargs)
            started.set()
            release.wait(timeout=5)
            return {
                "generated_at": "2026-12-04T00:00:00Z",
                "backends": {
                    "cursor": {
                        "models": [{"value": "auto", "label": "Auto"}],
                        "model_source": "agent --list-models",
                        "available": True,
                    },
                },
            }

        with patch.object(agent_server, "refresh_codex_app_server_binary", AsyncMock()), \
                patch.object(agent_server, "refresh_codex_app_server_login", AsyncMock()), \
                patch.object(agent_server, "refresh_codex_native_models", AsyncMock()), \
                patch.object(agent_server, "refresh_claude_native_models", AsyncMock()), \
                patch.object(agent_server, "discover_runtime_catalog", side_effect=discover):
            first = asyncio.create_task(agent_server.runtime_catalog())
            await asyncio.to_thread(started.wait, 5)
            second = asyncio.create_task(agent_server.runtime_catalog())
            await asyncio.sleep(0.02)
            release.set()
            r1, r2 = await asyncio.gather(first, second)
            r3 = await agent_server.runtime_catalog()
            self.assertEqual(len(calls), 1, "concurrent and cached non-refresh catalog reads must share one probe")
            self.assertEqual(r1, r2)
            self.assertEqual(r1, r3)

            # A diagnostic mutation bumps the generation and invalidates the cached catalog.
            agent_server.record_runtime_success("cursor")
            await agent_server.runtime_catalog()
            self.assertEqual(len(calls), 2)

            # Explicit refresh always bypasses cache.
            await agent_server.runtime_catalog(refresh=True)
            self.assertEqual(len(calls), 3)
            self.assertEqual(calls[-1], {"force_runtime_probe": True})
        agent_server.RUNTIME_CATALOG_CACHE.clear()

if __name__ == "__main__":
    unittest.main()
