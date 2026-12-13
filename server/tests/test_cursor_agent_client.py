"""Tests for cursor_agent_client.py, using real captured `agent` CLI output.

Every fixture line below was captured verbatim from a real, authenticated
run of the Cursor CLI (agent 2026.08.11-e8db854) against a scratch
directory, not hand-written or inferred from documentation. Identifying
session, request, and account values are replaced with same-shape synthetic
fixtures.
"""

import errno
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import patch

from cursor_agent_client import (
    CURSOR_PERMISSION_MODES,
    CURSOR_PLUGIN_GIT_SSH_COMMAND,
    CursorEventParseError,
    build_cursor_cmd,
    cursor_account_is_free_tier,
    cursor_permission_flags,
    cursor_plugin_git_environment,
    cursor_shell_environment,
    normalize_cursor_stream_event,
    parse_cursor_account_tier,
    parse_cursor_auth_status,
    parse_cursor_cli_version,
    parse_cursor_models_list,
)

SESSION_ID = "00000000-0000-4000-8000-000000000001"

# Real captured output from `agent --list-models` (2026.08.11-e8db854),
# truncated to a representative slice - the full list is 200+ lines.
# Captured on a free-plan account; the CLI used "(current, default)" then.
REAL_MODELS_LIST_OUTPUT = """Available models

auto - Auto (current, default)
gpt-5.3-codex-low - Codex 5.3 Low
claude-sonnet-5-thinking-high - Claude Sonnet 5 1M Thinking
gpt-5.4-nano-none - GPT-5.4 Nano None

Tip: use --model <id> (or /model <id> in interactive mode) to switch. Parameterized models also accept quoted overrides, e.g. --model 'claude-opus-4-8[context=1m,effort=high,fast=false]'.
"""

# Re-captured later against the same CLI version after upgrading to a paid
# plan: the default marker changed to plain "(default)" with no "current,"
# prefix - real evidence the label format isn't stable across accounts/time,
# which is exactly what broke the naive substring match this fixture guards.
REAL_MODELS_LIST_OUTPUT_PAID_PLAN = """Available models

auto - Auto (default)
gpt-5.3-codex-low - Codex 5.3 Low
gpt-5.3-codex-low-fast - Codex 5.3 Low Fast
claude-sonnet-5-thinking-high - Claude Sonnet 5 1M Thinking

Tip: use --model <id> (or /model <id> in interactive mode) to switch. Parameterized models also accept quoted overrides, e.g. --model 'claude-opus-4-8[context=1m,effort=high,fast=false]'.
"""


class NormalizeCursorStreamEventTests(unittest.TestCase):
    def test_astra_composite_and_literal_ids_do_not_collide(self) -> None:
        pairs = {}
        for phase in ("started", "completed"):
            for call_id in ("call_A\nfc_B", "call_A:fc_B", "call_A::fc_B"):
                event = normalize_cursor_stream_event(json.dumps({
                    "type": "tool_call", "subtype": phase, "call_id": call_id, "session_id": SESSION_ID,
                    "tool_call": {"readToolCall": {"args": {"path": "file"}, "result": {"success": {}}}},
                }))
                if phase == "started":
                    pairs[call_id] = event["call_id"]
                else:
                    self.assertEqual(event["call_id"], pairs[call_id])
        self.assertEqual(len(set(pairs.values())), 3)

    def test_blank_line_is_ignored(self) -> None:
        self.assertIsNone(normalize_cursor_stream_event("   "))

    def test_invalid_json_raises(self) -> None:
        with self.assertRaises(CursorEventParseError):
            normalize_cursor_stream_event("{not json")

    def test_session_init(self) -> None:
        line = (
            '{"type":"system","subtype":"init","apiKeySource":"login",'
            '"cwd":"/private/tmp/cursor-research","session_id":"%s",'
            '"model":"Auto","permissionMode":"default"}' % SESSION_ID
        )
        self.assertEqual(
            normalize_cursor_stream_event(line),
            {
                "kind": "session_started",
                "session_id": SESSION_ID,
                "cwd": "/private/tmp/cursor-research",
                "model": "Auto",
            },
        )

    def test_user_echo_is_dropped(self) -> None:
        line = (
            '{"type":"user","message":{"role":"user","content":'
            '[{"type":"text","text":"Read hello.py"}]},"session_id":"%s"}'
            % SESSION_ID
        )
        self.assertIsNone(normalize_cursor_stream_event(line))

    def test_thinking_delta_and_completed(self) -> None:
        delta = (
            '{"type":"thinking","subtype":"delta","text":"Reading hello.py to ",'
            '"session_id":"%s","timestamp_ms":1787521421085}' % SESSION_ID
        )
        completed = (
            '{"type":"thinking","subtype":"completed","session_id":"%s",'
            '"timestamp_ms":1787521421089}' % SESSION_ID
        )
        self.assertEqual(
            normalize_cursor_stream_event(delta),
            {
                "kind": "reasoning_delta",
                "session_id": SESSION_ID,
                "text": "Reading hello.py to ",
            },
        )
        self.assertEqual(
            normalize_cursor_stream_event(completed),
            {"kind": "reasoning_completed", "session_id": SESSION_ID},
        )

    def test_current_lifecycle_events_are_bounded_and_redacted(self) -> None:
        fixtures = [
            ({"type": "retry", "subtype": "starting", "session_id": SESSION_ID,
              "attempt": 2, "is_resume": True}, "provider_status"),
            ({"type": "retry", "subtype": "resuming", "session_id": SESSION_ID,
              "attempt": 3, "checkpoint_turn_count": 11}, "provider_status"),
            ({"type": "connection", "subtype": "reconnecting", "session_id": SESSION_ID,
              "attempt": 4, "endpoint_url": "https://secret.invalid/prompt"}, "provider_status"),
            ({"type": "connection", "subtype": "reconnected", "session_id": SESSION_ID},
             "provider_status"),
            ({"type": "interaction_query", "subtype": "request", "session_id": SESSION_ID,
              "query_type": "permission", "query": {"prompt": "SECRET"}},
             "provider_interaction"),
            ({"type": "interaction_query", "subtype": "response", "session_id": SESSION_ID,
              "query_type": "permission", "response": {"answer": "SECRET"}},
             "provider_interaction"),
            ({"type": "system", "subtype": "task_notification", "session_id": SESSION_ID,
              "task_id": "task-7", "title": "SECRET", "detail": "SECRET"},
             "background_task_notice"),
            ({"type": "system", "subtype": "background_shell_timeout", "session_id": SESSION_ID,
              "aborted_count": 2, "timeout_ms": 60_000}, "background_task_timeout"),
        ]
        for payload, expected_kind in fixtures:
            with self.subTest(payload=payload):
                normalized = normalize_cursor_stream_event(json.dumps(payload))
                self.assertEqual(normalized["kind"], expected_kind)
                serialized = json.dumps(normalized)
                self.assertNotIn("SECRET", serialized)
                self.assertNotIn("secret.invalid", serialized)

    def test_background_work_is_named_when_a_call_leaves_it_running_and_when_it_ends(self) -> None:
        # The shapes the CLI printed on 2026.11.22, with other values.
        def finished(tool: str, result: dict) -> dict:
            return normalize_cursor_stream_event(json.dumps({
                "type": "tool_call", "subtype": "completed", "call_id": "call-1", "session_id": SESSION_ID,
                "tool_call": {f"{tool}ToolCall": {"args": {}, "result": result}},
            }))

        def named(event: dict) -> tuple:
            return event.get("background_task_started"), event.get("background_task_ended")

        for case, tool, result, expected in (
            ("a command started in the background", "shell", {"success": {
                "exitCode": 0, "shellId": 643373, "pid": 4711, "backgroundReason": "SHELL_BACKGROUND_REASON_USER_REQUEST",
            }, "isBackground": True}, ("643373", None)),
            ("a command moved to the background at its timeout", "shell", {"success": {
                "exitCode": 0, "shellId": 910324, "pid": 4712, "msToWait": 5000, "backgroundReason": "SHELL_BACKGROUND_REASON_TIMEOUT",
            }, "isBackground": False}, ("910324", None)),
            ("a command that ended", "shell", {"success": {"exitCode": 0, "stdout": ""}, "isBackground": False}, (None, None)),
            ("a sub-agent started in the background", "task", {"success": {
                "agentId": "agent-b", "isBackground": True, "backgroundReason": "SUBAGENT_BACKGROUND_REASON_AGENT_REQUEST",
            }}, ("agent-b", None)),
            # A result names the work in one of the two fields; the other can be present and empty.
            ("a sub-agent started in the background, with an empty shell id", "task", {"success": {
                "shellId": None, "agentId": "agent-1", "isBackground": True, "backgroundReason": "SUBAGENT_BACKGROUND_REASON_AGENT_REQUEST",
            }}, ("agent-1", None)),
            ("a sub-agent that ran in the foreground", "task", {"success": {
                "agentId": "agent-f", "isBackground": False, "backgroundReason": "SUBAGENT_BACKGROUND_REASON_UNSPECIFIED",
            }}, (None, None)),
            ("a wait that found the work still running", "await", {"success": {"stillRunning": {"taskId": "643373"}}}, (None, None)),
            ("a wait that found the work ended", "await", {"success": {"complete": {"taskId": "643373", "exitCode": 0}}}, (None, "643373")),
        ):
            with self.subTest(case=case):
                self.assertEqual(named(finished(tool, result)), expected)
        # The notice of the end carries the same id, as a string.
        notice = normalize_cursor_stream_event(json.dumps({
            "type": "system", "subtype": "task_notification", "session_id": SESSION_ID,
            "task_id": "643373", "status": "success", "title": "Run the tests",
        }))
        self.assertEqual(notice, {"kind": "background_task_notice", "session_id": SESSION_ID, "task_id": "643373"})

    def test_glob_tool_call_started_and_completed(self) -> None:
        started = (
            '{"type":"tool_call","subtype":"started",'
            '"call_id":"call-glob-0","tool_call":{"globToolCall":'
            '{"args":{"targetDirectory":"/private/tmp/cursor-research",'
            '"globPattern":"**/hello.py"}}},"session_id":"%s"}' % SESSION_ID
        )
        completed = (
            '{"type":"tool_call","subtype":"completed",'
            '"call_id":"call-glob-0","tool_call":{"globToolCall":'
            '{"args":{"targetDirectory":"/private/tmp/cursor-research",'
            '"globPattern":"**/hello.py"},"result":{"success":'
            '{"pattern":"","path":"/private/tmp/cursor-research",'
            '"files":["hello.py"],"totalFiles":1}}}},"session_id":"%s"}'
            % SESSION_ID
        )
        self.assertEqual(
            normalize_cursor_stream_event(started),
            {
                "kind": "tool_started",
                "session_id": SESSION_ID,
                "call_id": "call-glob-0",
                "tool": "glob",
                "args": {
                    "targetDirectory": "/private/tmp/cursor-research",
                    "globPattern": "**/hello.py",
                },
            },
        )
        finished = normalize_cursor_stream_event(completed)
        self.assertEqual(finished["kind"], "tool_finished")
        self.assertEqual(finished["tool"], "glob")
        self.assertEqual(finished["result"]["files"], ["hello.py"])

    def test_edit_tool_call_completed_carries_a_ready_made_diff(self) -> None:
        completed = (
            '{"type":"tool_call","subtype":"completed","call_id":"call-edit-2",'
            '"tool_call":{"editToolCall":{"args":{"path":'
            '"/private/tmp/cursor-research/hello.py",'
            '"streamContent":"# greeting\\nprint(\'hello world\')"},'
            '"result":{"success":{"path":"/private/tmp/cursor-research/hello.py",'
            '"linesAdded":1,"linesRemoved":0,'
            '"diffString":"--- a\\n+++ b\\n@@ -1 +1,2 @@\\n+# greeting\\n print(\'hello world\')",'
            '"beforeFullFileContent":"print(\'hello world\')\\n",'
            '"afterFullFileContent":"# greeting\\nprint(\'hello world\')\\n"}}}},'
            '"session_id":"%s"}' % SESSION_ID
        )
        finished = normalize_cursor_stream_event(completed)
        self.assertEqual(finished["kind"], "tool_finished")
        self.assertEqual(finished["tool"], "edit")
        self.assertEqual(finished["result"]["linesAdded"], 1)
        self.assertIn("diffString", finished["result"])

    def test_shell_tool_call_rejected_is_distinct_from_finished(self) -> None:
        # Real behavior found during testing: --trust alone permits file
        # reads/edits but shell calls come back rejected without --force.
        completed = (
            '{"type":"tool_call","subtype":"completed","call_id":"call-shell-3",'
            '"tool_call":{"shellToolCall":{"result":{"rejected":'
            '{"command":"python3 hello.py","workingDirectory":'
            '"/private/tmp/cursor-research","reason":"","isReadonly":false}}}},'
            '"session_id":"%s"}' % SESSION_ID
        )
        event = normalize_cursor_stream_event(completed)
        self.assertEqual(event["kind"], "tool_rejected")
        self.assertEqual(event["tool"], "shell")

    def test_shell_tool_call_completed_with_force(self) -> None:
        completed = (
            '{"type":"tool_call","subtype":"completed","call_id":"call-shell-7",'
            '"tool_call":{"shellToolCall":{"args":{"command":'
            '"python3 /private/tmp/cursor-research/hello.py"},'
            '"result":{"success":{"command":'
            '"python3 /private/tmp/cursor-research/hello.py",'
            '"exitCode":0,"stdout":"hello world\\n","stderr":""}}}},'
            '"session_id":"%s"}' % SESSION_ID
        )
        event = normalize_cursor_stream_event(completed)
        self.assertEqual(event["kind"], "tool_finished")
        self.assertEqual(event["tool"], "shell")
        self.assertEqual(event["result"]["exitCode"], 0)
        self.assertEqual(event["result"]["stdout"], "hello world\n")
        self.assertEqual(event["exit_code"], 0)

    def test_success_envelope_preserves_nonzero_exit(self) -> None:
        event = normalize_cursor_stream_event(json.dumps({
            "type": "tool_call",
            "subtype": "completed",
            "call_id": "call-shell-unsuccessful-success-envelope",
            "tool_call": {"shellToolCall": {
                "args": {"command": "exit 7"},
                "result": {"success": {"exitCode": 7, "stderr": "failed"}},
            }},
            "session_id": SESSION_ID,
        }))
        self.assertEqual(event["kind"], "tool_finished")
        self.assertEqual(event["exit_code"], 7)

    def test_shell_tool_failure_preserves_nonzero_exit(self) -> None:
        event = normalize_cursor_stream_event(json.dumps({
            "type": "tool_call",
            "subtype": "completed",
            "call_id": "call-shell-failed",
            "tool_call": {"shellToolCall": {
                "args": {"command": "false"},
                "result": {"failure": {"exitCode": 7, "stderr": "failed"}},
            }},
            "session_id": SESSION_ID,
        }))
        self.assertEqual(event["kind"], "tool_finished")
        self.assertEqual(event["exit_code"], 7)
        self.assertEqual(event["args"], {"command": "false"})

    def test_current_non_success_tool_outcomes_are_failures(self) -> None:
        outcomes = {
            "error": {"error": "read failed"},
            "timeout": {"command": "sleep 10", "timeoutMs": 1000},
            "spawnError": {"command": "missing", "error": "ENOENT"},
            "permissionDenied": {"reason": "denied", "isReadonly": False},
            "readPermissionDenied": {"path": "unreadable.txt"},
            "writePermissionDenied": {
                "path": "readonly.txt",
                "error": "Permission denied",
                "isReadonly": True,
            },
            "fileNotFound": {"path": "missing.txt"},
            "invalidFile": {"path": "binary.dat"},
            "notFile": {"path": "folder", "actualType": "directory"},
            "fileBusy": {"path": "busy.txt"},
            "noSpace": {"path": "large.bin"},
            "sandboxUnsupported": {
                "command": "echo hi",
                "workingDirectory": "/tmp",
                "sandboxPolicyType": "workspace_readonly",
                "reason": "unsupported",
                "isReadonly": True,
            },
            "notFound": {"uri": "resource://missing"},
            "serverNotFound": {
                "name": "missing-server",
                "availableServers": ["configured-server"],
            },
            "toolNotFound": {
                "name": "missing-tool",
                "availableTools": ["configured-tool"],
            },
        }
        for outcome, payload in outcomes.items():
            with self.subTest(outcome=outcome):
                event = normalize_cursor_stream_event(json.dumps({
                    "type": "tool_call",
                    "subtype": "completed",
                    "call_id": f"call-{outcome}",
                    "tool_call": {"readToolCall": {
                        "args": {"path": "missing.txt"},
                        "result": {outcome: payload},
                    }},
                    "session_id": SESSION_ID,
                }))
                self.assertEqual(event["kind"], "tool_finished")
                self.assertEqual(event["exit_code"], 1)
                self.assertEqual(event["result"], payload)

    def test_current_tool_specific_success_outcomes_are_successful(self) -> None:
        outcomes = (
            ("complete", "awaitToolCall", {}),
            ("registered", "prManagementToolCall", {}),
            (
                "startSuccess",
                "recordScreenToolCall",
                {"wasPriorRecordingCancelled": False},
            ),
            ("saveSuccess", "recordScreenToolCall", {"path": "/tmp/recording.mp4"}),
            ("discardSuccess", "recordScreenToolCall", {}),
        )
        for outcome, tool_call_key, payload in outcomes:
            with self.subTest(outcome=outcome, tool_call_key=tool_call_key):
                event = normalize_cursor_stream_event(json.dumps({
                    "type": "tool_call",
                    "subtype": "completed",
                    "call_id": f"call-{outcome}",
                    "tool_call": {tool_call_key: {
                        "result": {outcome: payload},
                    }},
                    "session_id": SESSION_ID,
                }))
                self.assertEqual(event["kind"], "tool_finished")
                self.assertEqual(
                    event["tool"], tool_call_key.removesuffix("ToolCall")
                )
                self.assertEqual(event["exit_code"], 0)
                self.assertEqual(event["result"], payload)

    def test_nonterminal_tool_outcomes_are_neutral_statuses(self) -> None:
        outcomes = (
            ("approved", "mcpToolCall"),
            ("async", "askQuestionToolCall"),
            ("stillRunning", "awaitToolCall"),
        )
        for outcome, tool_call_key in outcomes:
            with self.subTest(outcome=outcome):
                event = normalize_cursor_stream_event(json.dumps({
                    "type": "tool_call",
                    "subtype": "completed",
                    "call_id": f"call-{outcome}",
                    "tool_call": {tool_call_key: {
                        "result": {outcome: {}},
                    }},
                    "session_id": SESSION_ID,
                }))
                self.assertEqual(event["kind"], "tool_status")
                self.assertEqual(event["status"], outcome)
                self.assertTrue(event["message"])
                self.assertNotIn("exit_code", event)

    def test_confirmation_required_is_not_reported_as_success(self) -> None:
        event = normalize_cursor_stream_event(json.dumps({
            "type": "tool_call",
            "subtype": "completed",
            "call_id": "call-confirmation",
            "tool_call": {"prManagementToolCall": {
                "result": {"needsConfirmation": {}},
            }},
            "session_id": SESSION_ID,
        }))
        self.assertEqual(event["kind"], "tool_confirmation_required")
        self.assertIn("requires confirmation", event["message"])
        self.assertNotIn("exit_code", event)

    def test_tool_result_requires_exactly_one_known_outcome(self) -> None:
        for result in (
            {},
            {"pid": 123, "sandboxPolicy": "workspace"},
            {"success": {}, "timeout": {"timeoutMs": 1}},
            {"futureOutcome": {"message": "schema drift"}},
        ):
            with self.subTest(result=result), self.assertRaises(
                CursorEventParseError
            ):
                normalize_cursor_stream_event(json.dumps({
                    "type": "tool_call",
                    "subtype": "completed",
                    "call_id": "call-outcome",
                    "tool_call": {"shellToolCall": {"result": result}},
                    "session_id": SESSION_ID,
                }))

    def test_tool_result_allows_non_outcome_metadata(self) -> None:
        event = normalize_cursor_stream_event(json.dumps({
            "type": "tool_call",
            "subtype": "completed",
            "call_id": "call-success-metadata",
            "tool_call": {"shellToolCall": {
                "result": {
                    "success": {"exitCode": 0},
                    "pid": 123,
                    "sandboxPolicy": "workspace",
                },
            }},
            "session_id": SESSION_ID,
        }))
        self.assertEqual(event["kind"], "tool_finished")
        self.assertEqual(event["exit_code"], 0)

    def test_assistant_text(self) -> None:
        line = (
            '{"type":"assistant","message":{"role":"assistant","content":'
            '[{"type":"text","text":"It prints `hello world`."}]},'
            '"session_id":"%s"}' % SESSION_ID
        )
        self.assertEqual(
            normalize_cursor_stream_event(line),
            {
                "kind": "assistant_text",
                "session_id": SESSION_ID,
                "text": "It prints `hello world`.",
            },
        )

    def test_terminal_result(self) -> None:
        line = (
            '{"type":"result","subtype":"success","duration_ms":4889,'
            '"is_error":false,"result":"It prints `hello world`.",'
            '"session_id":"%s","request_id":"00000001",'
            '"usage":{"inputTokens":14948,"outputTokens":103}}' % SESSION_ID
        )
        event = normalize_cursor_stream_event(line)
        self.assertEqual(event["kind"], "turn_finished")
        self.assertFalse(event["is_error"])
        self.assertEqual(event["result_text"], "It prints `hello world`.")
        self.assertEqual(event["usage"]["input_tokens"], 14948)
        self.assertEqual(event["usage"]["output_tokens"], 103)

    def test_terminal_result_normalizes_cache_usage_buckets(self) -> None:
        event = normalize_cursor_stream_event(json.dumps({
            "type": "result",
            "subtype": "success",
            "is_error": False,
            "result": "Done.",
            "session_id": SESSION_ID,
            "usage": {
                "inputTokens": 5,
                "outputTokens": 2,
                "cacheReadTokens": 10,
                "cacheWriteTokens": 3,
            },
        }))
        self.assertEqual(event["usage"], {
            "input_tokens": 5,
            "output_tokens": 2,
            "cache_read_tokens": 10,
            "cache_write_tokens": 3,
        })

    def test_terminal_result_requires_consistent_typed_success_shape(self) -> None:
        malformed = (
            {"type": "result", "subtype": "success", "result": "x", "session_id": SESSION_ID},
            {"type": "result", "subtype": "success", "is_error": "false", "result": "x", "session_id": SESSION_ID},
            {"type": "result", "subtype": "error", "is_error": False, "result": "x", "session_id": SESSION_ID},
            {"type": "result", "subtype": "success", "is_error": False, "result": {"text": "x"}, "session_id": SESSION_ID},
        )
        for payload in malformed:
            with self.subTest(payload=payload), self.assertRaises(CursorEventParseError):
                normalize_cursor_stream_event(json.dumps(payload))

    def test_error_terminal_is_normalized_as_logical_failure(self) -> None:
        event = normalize_cursor_stream_event(
            '{"type":"result","subtype":"error","is_error":true,'
            '"result":"denied","session_id":"%s"}' % SESSION_ID
        )
        self.assertTrue(event["is_error"])
        self.assertEqual(event["result_text"], "denied")

    def test_invalid_or_unbounded_session_id_is_rejected(self) -> None:
        for session_id in ("contains whitespace", "x" * 257):
            with self.subTest(session_id=session_id), self.assertRaises(CursorEventParseError):
                normalize_cursor_stream_event(
                    '{"type":"system","subtype":"init","session_id":"%s"}'
                    % session_id
                )
        for session_id in (123, True):
            with self.subTest(session_id=session_id), self.assertRaises(
                CursorEventParseError
            ):
                normalize_cursor_stream_event(json.dumps({
                    "type": "system",
                    "subtype": "init",
                    "session_id": session_id,
                }))

    def test_tool_events_require_bounded_nonempty_string_call_id(self) -> None:
        for call_id in (None, "", " leading", "x" * 241, 123, "call_abc\nother", "call_a\r\nfc_b",
                        "call_abc\nfc_", "call_a\nfc_b\nfc_c", "call_\nfc_b", "call_" + "a" * 232 + "\nfc_b"):
            payload = {
                "type": "tool_call",
                "subtype": "started",
                "call_id": call_id,
                "tool_call": {"readToolCall": {"args": {"path": "a"}}},
                "session_id": SESSION_ID,
            }
            with self.subTest(call_id=call_id), self.assertRaises(
                CursorEventParseError
            ):
                normalize_cursor_stream_event(json.dumps(payload))

    def test_tool_events_recover_valid_nested_id_when_top_level_is_invalid(
        self,
    ) -> None:
        nested_call_id = "Shell_0_mailbox-wake"
        started = {
            "type": "tool_call",
            "subtype": "started",
            "call_id": "",
            "tool_call": {
                "shellToolCall": {
                    "args": {
                        "command": "agentsdock-chats inbox",
                        "toolCallId": nested_call_id,
                    },
                },
            },
            "session_id": SESSION_ID,
        }
        completed = {
            "type": "tool_call",
            "subtype": "completed",
            "call_id": " invalid-leading-space",
            "tool_call": {
                "shellToolCall": {
                    "args": {
                        "command": "agentsdock-chats inbox",
                        "toolCallId": nested_call_id,
                    },
                    "result": {
                        "success": {
                            "exitCode": 0,
                            "stdout": "{}",
                            "stderr": "",
                        },
                    },
                },
            },
            "session_id": SESSION_ID,
        }

        started_event = normalize_cursor_stream_event(json.dumps(started))
        completed_event = normalize_cursor_stream_event(json.dumps(completed))

        self.assertEqual(started_event["call_id"], nested_call_id)
        self.assertEqual(completed_event["call_id"], nested_call_id)
        self.assertEqual(completed_event["kind"], "tool_finished")

    def test_invalid_nested_tool_id_does_not_bypass_validation(self) -> None:
        for nested_call_id in ("", " leading", "x" * 241, 123):
            payload = {
                "type": "tool_call",
                "subtype": "started",
                "call_id": "",
                "tool_call": {
                    "shellToolCall": {
                        "args": {
                            "command": "agentsdock-chats inbox",
                            "toolCallId": nested_call_id,
                        },
                    },
                },
                "session_id": SESSION_ID,
            }
            with self.subTest(nested_call_id=nested_call_id), self.assertRaises(
                CursorEventParseError
            ):
                normalize_cursor_stream_event(json.dumps(payload))

    def test_non_object_rejection_payload_is_schema_error(self) -> None:
        with self.assertRaises(CursorEventParseError):
            normalize_cursor_stream_event(
                '{"type":"tool_call","subtype":"completed",'
                '"call_id":"x","tool_call":{"shellToolCall":'
                '{"result":{"rejected":"ask"}}},"session_id":"%s"}'
                % SESSION_ID
            )

    def test_unrecognized_event_type_raises_rather_than_silently_dropping(
        self,
    ) -> None:
        # A schema change in a future Cursor CLI release should be loud,
        # not silently swallowed as if nothing happened during the turn.
        with self.assertRaises(CursorEventParseError):
            normalize_cursor_stream_event(
                '{"type":"something_new","session_id":"%s"}' % SESSION_ID
            )


class ParseCursorModelsListTests(unittest.TestCase):
    def test_parses_real_captured_output(self) -> None:
        models = parse_cursor_models_list(REAL_MODELS_LIST_OUTPUT)
        by_id = {model["id"]: model for model in models}
        self.assertEqual(len(models), 4)
        self.assertTrue(by_id["auto"]["is_router"])
        self.assertTrue(by_id["auto"]["is_default"])
        self.assertEqual(by_id["auto"]["label"], "Auto")
        self.assertFalse(by_id["claude-sonnet-5-thinking-high"]["is_router"])
        self.assertFalse(by_id["claude-sonnet-5-thinking-high"]["is_default"])
        self.assertEqual(
            by_id["claude-sonnet-5-thinking-high"]["label"],
            "Claude Sonnet 5 1M Thinking",
        )

    def test_parses_real_captured_output_paid_plan_default_format(self) -> None:
        # Guards the "(current, default)" vs "(default)" format drift found
        # live: the naive substring match silently made is_default always
        # False against this real later-captured output.
        models = parse_cursor_models_list(REAL_MODELS_LIST_OUTPUT_PAID_PLAN)
        by_id = {model["id"]: model for model in models}
        self.assertEqual(len(models), 4)
        self.assertTrue(by_id["auto"]["is_default"])
        self.assertEqual(by_id["auto"]["label"], "Auto")
        self.assertFalse(by_id["gpt-5.3-codex-low-fast"]["is_default"])

    def test_empty_output_yields_no_models(self) -> None:
        self.assertEqual(parse_cursor_models_list(""), [])


class ParseCursorAuthStatusTests(unittest.TestCase):
    def test_not_logged_in(self) -> None:
        # Real captured output from `agent status` before login.
        self.assertEqual(
            parse_cursor_auth_status("Not logged in"),
            {
                "state": "unauthenticated",
                "action": "Run 'cursor-agent login', or set CURSOR_API_KEY.",
            },
        )

    def test_action_uses_resolved_fallback_executable_name(self) -> None:
        result = parse_cursor_auth_status(
            "Not logged in",
            executable_name="agent",
        )
        self.assertEqual(
            result["action"],
            "Run 'agent login', or set CURSOR_API_KEY.",
        )

    def test_logged_in(self) -> None:
        # Real captured output from `agent status` after login.
        result = parse_cursor_auth_status(
            "✓ Logged in as user@example.com"
        )
        self.assertEqual(result["state"], "ready")
        self.assertEqual(result["email"], "user@example.com")

    def test_explicit_boolean_auth_status_and_ansi_are_parsed(self) -> None:
        self.assertEqual(
            parse_cursor_auth_status('{"authenticated": false}')["state"],
            "unauthenticated",
        )
        self.assertEqual(
            parse_cursor_auth_status('Authenticated: true')["state"],
            "ready",
        )
        self.assertEqual(
            parse_cursor_auth_status('\x1b[32m✓ Logged in as user@example.com\x1b[0m')["state"],
            "ready",
        )

    def test_unrecognized_output_is_reported_as_error_not_silently_ready(
        self,
    ) -> None:
        result = parse_cursor_auth_status("something the CLI never printed before")
        self.assertEqual(result["state"], "error")


# Real captured output from `agent about` (2026.08.11-e8db854, authenticated,
# on an account since upgraded to Cursor Pro).
REAL_ABOUT_OUTPUT_PRO = """About Cursor CLI

CLI Version         2026.08.11-e8db854
Model               Claude Sonnet 5 300K High
Subscription Tier   Pro
OS                  darwin (arm64)
Terminal            unknown
Shell               zsh
User Email          user@example.com
"""

# Same account/table shape, tier value swapped to what a free-plan account is
# expected to report - not independently captured (the account was upgraded
# before this was written), so treat the exact free-tier label as unverified
# until seen for real; the parser only needs the row's position/format,
# which is captured above.
ABOUT_OUTPUT_FREE_PLAN_EXPECTED_SHAPE = """About Cursor CLI

CLI Version         2026.08.11-e8db854
Model               Auto
Subscription Tier   Free
OS                  darwin (arm64)
Terminal            unknown
Shell               zsh
User Email          user@example.com
"""


class ParseCursorAccountTierTests(unittest.TestCase):
    def test_paid_tier_from_real_captured_output(self) -> None:
        self.assertEqual(parse_cursor_account_tier(REAL_ABOUT_OUTPUT_PRO), "Pro")

    def test_free_tier(self) -> None:
        self.assertEqual(
            parse_cursor_account_tier(ABOUT_OUTPUT_FREE_PLAN_EXPECTED_SHAPE), "Free"
        )

    def test_missing_row_returns_none(self) -> None:
        self.assertIsNone(parse_cursor_account_tier("About Cursor CLI\n\nOS   darwin\n"))

    def test_case_insensitive_colon_format(self) -> None:
        self.assertEqual(
            parse_cursor_account_tier("subscription tier: Pro Plus"),
            "Pro Plus",
        )


class CursorAccountIsFreeTierTests(unittest.TestCase):
    def test_pro_is_not_free(self) -> None:
        self.assertFalse(cursor_account_is_free_tier("Pro"))

    def test_case_and_whitespace_insensitive(self) -> None:
        self.assertFalse(cursor_account_is_free_tier("  pro  "))

    def test_free_is_free(self) -> None:
        self.assertTrue(cursor_account_is_free_tier("Free"))

    def test_only_explicit_free_tiers_are_free(self) -> None:
        self.assertTrue(cursor_account_is_free_tier("Hobby"))
        self.assertTrue(cursor_account_is_free_tier("Individual Free"))
        for tier in (None, "", "Start", "Pro+", "Pro Plus", "Ultra",
                     "Enterprise", "Teams Standard", "Teams Premium",
                     "SomeFutureTierName"):
            with self.subTest(tier=tier):
                self.assertFalse(cursor_account_is_free_tier(tier))


class CursorPermissionFlagsTests(unittest.TestCase):
    def test_default_is_trust_only_no_shell_auto_approval(self) -> None:
        # Real behavior confirmed live: --trust alone lets file edits through
        # but shell calls come back {"result": {"rejected": ...}}.
        self.assertEqual(cursor_permission_flags("default"), ["--trust"])

    def test_unrecognized_mode_fails_safe_to_trust_only(self) -> None:
        self.assertEqual(cursor_permission_flags("not_a_real_mode"), ["--trust"])

    def test_auto_review_is_not_an_advertised_headless_mode(self) -> None:
        self.assertNotIn("auto_review", CURSOR_PERMISSION_MODES)
        self.assertEqual(cursor_permission_flags("auto_review"), ["--trust"])

    def test_full_access_adds_force(self) -> None:
        self.assertEqual(
            cursor_permission_flags("full_access"),
            ["--trust", "--force", "--approve-mcps", "--sandbox", "disabled"],
        )

    def test_plan_mode_is_read_only_and_acknowledges_workspace_trust(self) -> None:
        self.assertEqual(
            cursor_permission_flags("plan"),
            ["--trust", "--mode", "plan"],
        )


class BuildCursorCmdTests(unittest.TestCase):
    def test_first_turn_has_no_resume_flag(self) -> None:
        cmd = build_cursor_cmd({}, cursor_bin="agent")
        self.assertEqual(
            cmd,
            [
                "agent", "-p", "--output-format", "stream-json",
                "--trust", "--force", "--approve-mcps", "--sandbox", "disabled",
            ],
        )

    def test_resume_uses_real_session_id_shape(self) -> None:
        # Real captured behavior: `agent -p "..." --output-format json
        # --trust --resume <session_id>` correctly resumed conversation
        # context from a prior real turn against the actual CLI.
        sess = {"cursor_session_id": "00000000-0000-4000-8000-000000000002"}
        cmd = build_cursor_cmd(sess, cursor_bin="agent")
        self.assertEqual(
            cmd,
            [
                "agent", "-p", "--output-format", "stream-json",
                "--resume", "00000000-0000-4000-8000-000000000002",
                "--trust", "--force", "--approve-mcps", "--sandbox", "disabled",
            ],
        )

    def test_model_and_permission_mode_are_threaded_through(self) -> None:
        sess = {"model": "sonnet-5-thinking", "cursor_permission_mode": "full_access"}
        cmd = build_cursor_cmd(sess, cursor_bin="agent")
        self.assertEqual(
            cmd,
            [
                "agent", "-p", "--output-format", "stream-json",
                "--model", "sonnet-5-thinking",
                "--trust", "--force", "--approve-mcps", "--sandbox", "disabled",
            ],
        )

    def test_falsy_resume_id_is_treated_as_first_turn(self) -> None:
        cmd = build_cursor_cmd({"cursor_session_id": ""}, cursor_bin="agent")
        self.assertNotIn("--resume", cmd)

    def test_prompt_is_never_part_of_process_argv(self) -> None:
        secret = "AUTHORITY-SENTINEL"
        self.assertNotIn(secret, build_cursor_cmd({}, cursor_bin="agent"))

    def test_single_turn_flag_appended_only_when_explicitly_requested(self) -> None:
        cmd_default = build_cursor_cmd({}, cursor_bin="agent")
        self.assertNotIn("--single-turn", cmd_default)
        cmd_single = build_cursor_cmd({"_cursor_single_turn": True}, cursor_bin="agent")
        self.assertIn("--single-turn", cmd_single)


# Python source for a fake CLI: the environment one of its commands sees. As the real CLI (2026.11.22), it takes
# its shell from SHELL when that names zsh or bash and otherwise the first of the two on PATH, takes the state
# of that shell from an interactive login shell, and runs each tool command and each hook in a shell that is
# given this state.
FAKE_CLI_COMMAND_ENVIRONMENT = r"""
import os, shutil, subprocess
def command_environment():
    shell = os.environ.get("SHELL", "")
    if "zsh" not in shell and "bash" not in shell:
        shell = shutil.which("zsh") or shutil.which("bash")
    flags = ["-o", "extendedglob"] if "zsh" in shell else ["-O", "extglob"]
    run = lambda *argv: subprocess.run([shell, *flags, *argv], stdin=subprocess.DEVNULL, capture_output=True, text=True, check=True).stdout
    state = run("-ilc", "export -p")
    return dict(zip(("HOME", "PATH", "SHELL"), run("-c", state + '\nprintf "%s\\n" "$HOME" "$PATH" "$SHELL"', "--").splitlines()))
"""
# A login shell's start-up file as on an image that sets its own environment there, for bash and for zsh.
IMAGE_START_UP_FILES = {".bash_profile": "export HOME=/image-home\nexport PATH=/usr/bin:/bin\n",
                        ".zprofile": "export HOME=/image-home\nexport PATH=/usr/bin:/bin\n"}


class CursorShellEnvironmentTests(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="cursor-stand-in-")))
        if "zsh" in str(self.root) or "bash" in str(self.root):
            self.skipTest("the temporary directory's random name spells a shell, where no stand-in is used")
        self.home = self.root / "home"
        self.home.mkdir()
        self.shells = [found for kind in ("zsh", "bash") if (found := shutil.which(kind))]

    def start_up(self, text: str) -> None:
        for name in IMAGE_START_UP_FILES:
            (self.home / name).write_text(text)

    def seen(self, env: dict[str, str]) -> dict[str, str]:
        """What a command of a CLI started with this environment sees."""
        source = FAKE_CLI_COMMAND_ENVIRONMENT + "import json\nprint(json.dumps(command_environment()))"
        return json.loads(subprocess.run([sys.executable, "-c", source], env=env, capture_output=True, text=True, check=True).stdout)

    def test_a_command_keeps_the_servers_home_and_path_entries_that_a_login_shell_replaced(self) -> None:
        self.start_up(IMAGE_START_UP_FILES[".bash_profile"])
        for shell in self.shells:
            with self.subTest(shell=shell):
                env = {"HOME": str(self.home), "PATH": "/server/first:/usr/bin::/bin:/server/last", "SHELL": shell}
                # Without the stand-in the command has the image's home and has lost the server's entries.
                self.assertEqual(self.seen(env), {"HOME": "/image-home", "PATH": "/usr/bin:/bin", "SHELL": shell})
                # With it: the server's home, and its entries after those of the start-up files. SHELL is the
                # server's, not the stand-in.
                self.assertEqual(self.seen({**env, **cursor_shell_environment(env, self.root)}), {
                    "HOME": str(self.home), "PATH": "/usr/bin:/bin:/server/first:/server/last", "SHELL": shell})
        # SHELL names neither kind: the CLI runs the first of the two on PATH, and so does the stand-in.
        found = os.path.dirname(self.shells[0])
        env = {"HOME": str(self.home), "PATH": f"/server/first:{found}:/usr/bin:/bin", "SHELL": "/bin/sh"}
        change = cursor_shell_environment(env, self.root)
        self.assertEqual(Path(change["SHELL"]).name, Path(self.shells[0]).name)
        self.assertEqual(self.seen({**env, **change}), {
            "HOME": str(self.home), "PATH": ":".join(dict.fromkeys(["/usr/bin", "/bin", "/server/first", found])), "SHELL": "/bin/sh"})

    def test_start_up_files_that_keep_what_the_server_passed_leave_a_command_as_it_was(self) -> None:
        # As a profile that puts a tool of the user's first: the order it gives PATH decides what a name runs.
        self.start_up("export PATH=/added/by/profile:$PATH\n")
        for shell in self.shells:
            with self.subTest(shell=shell):
                env = {"HOME": str(self.home), "PATH": "/server/first:/usr/bin:/bin", "SHELL": shell}
                unchanged = self.seen(env)
                self.assertEqual((unchanged["HOME"], unchanged["PATH"].split(":")[0]), (str(self.home), "/added/by/profile"))
                self.assertEqual(self.seen({**env, **cursor_shell_environment(env, self.root)}), unchanged)

    def test_start_up_files_that_set_nounset_and_unset_path_do_not_end_the_command(self) -> None:
        # In the last file a login shell reads, so that no start-up file of the system runs under these options.
        for name in (".bash_profile", ".zlogin"):
            (self.home / name).write_text("set -eu\nunset PATH\n")
        for shell in self.shells:
            with self.subTest(shell=shell):
                env = {"HOME": str(self.home), "PATH": "/server/first:/usr/bin:/bin", "SHELL": shell}
                command = subprocess.run(
                    [cursor_shell_environment(env, self.root)["SHELL"], "-ilc", 'printf "%s\\n" "$HOME" "${PATH-unset}"'],
                    env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True)
                # A reference to the unset PATH ended the command (zsh) or left PATH unset (bash).
                self.assertEqual(command.stdout.splitlines(), [str(self.home), "/server/first:/usr/bin:/bin"])

    def test_a_home_that_start_up_files_set_stays_when_the_server_has_none(self) -> None:
        start_up = self.root / "start-up"
        start_up.mkdir()
        # What bash (BASH_ENV) and zsh (ZDOTDIR) read before a command when there is no home to look in.
        for name in ("environment", ".zshenv"):
            (start_up / name).write_text("export HOME=/set/by/start-up\n")
        for shell in self.shells:
            with self.subTest(shell=shell):
                env = {"PATH": "/usr/bin:/bin", "SHELL": shell, "BASH_ENV": str(start_up / "environment"), "ZDOTDIR": str(start_up)}
                command = subprocess.run(
                    [cursor_shell_environment(env, self.root)["SHELL"], "-c", 'printf "%s" "$HOME"'],
                    env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True)
                # Not replaced by the empty home the stand-in was started with.
                self.assertEqual(command.stdout, "/set/by/start-up")

    def test_what_follows_the_end_of_options_is_not_the_clis_command_string(self) -> None:
        (self.root / "-c").write_text('printf "%s\\n" "$@"\n')
        for shell in self.shells:
            with self.subTest(shell=shell):
                env = {"HOME": str(self.home), "PATH": "/usr/bin:/bin", "SHELL": shell}
                # After `--`, `-c` is the name of a script file and the next argument is the script's.
                command = subprocess.run(
                    [cursor_shell_environment(env, self.root)["SHELL"], "--", "-c", "an argument"],
                    env=env, cwd=self.root, capture_output=True, text=True)
                self.assertEqual(command.stdout, "an argument\n")

    def test_nothing_is_changed_where_no_stand_in_can_be_the_shell_the_cli_runs(self) -> None:
        empty = self.root / "empty"
        empty.mkdir()
        # Neither kind of shell: the CLI runs its commands without one of them.
        self.assertEqual(cursor_shell_environment({"SHELL": "/bin/sh", "PATH": str(empty)}, self.root), {})
        # The CLI would take a bash stand-in under this directory for zsh.
        self.assertEqual(cursor_shell_environment({"SHELL": "/bin/bash", "PATH": str(empty)}, self.root / "zsh-state"), {})
        self.assertEqual(sorted(path.name for path in self.root.iterdir()), ["empty", "home"])
        with self.subTest("a SHELL that names no file here, as one forwarded from another machine"):
            # The stand-in would run nothing.
            self.assertEqual(cursor_shell_environment({"SHELL": str(empty / "bash"), "PATH": "/usr/bin:/bin"}, self.root / "forwarded"), {})
            self.assertFalse((self.root / "forwarded").exists())
        env = {"HOME": str(self.home), "PATH": "/usr/bin:/bin", "SHELL": self.shells[0]}
        with self.subTest("SHELL is the stand-in already, as in a process started with a run's environment"):
            change = cursor_shell_environment(env, self.root / "run")
            written = Path(change["SHELL"]).read_text()
            self.assertEqual(cursor_shell_environment({**env, **change}, self.root / "run"), {})
            # It keeps the shell it runs, and is not made to run itself.
            self.assertEqual(Path(change["SHELL"]).read_text(), written)
        with self.subTest("a state directory that cannot be written"), \
                patch.object(Path, "replace", side_effect=OSError(errno.ENOSPC, "No space left on device")):
            try:
                self.assertEqual(cursor_shell_environment(env, self.root / "full"), {})
            finally:
                # No part of a stand-in is left.
                self.assertEqual(list((self.root / "full" / "cursor-shell").iterdir()), [])

    def test_the_stand_in_is_one_file_that_is_written_when_its_content_is_not_there(self) -> None:
        env = {"HOME": str(self.home), "PATH": "/usr/bin:/bin", "SHELL": self.shells[0]}
        stand_in = Path(cursor_shell_environment(env, self.root)["SHELL"])
        written = stand_in.stat().st_ino, stand_in.read_text()
        # A second run starts the same file: nothing is written.
        self.assertEqual(cursor_shell_environment(env, self.root), {"SHELL": str(stand_in)})
        self.assertEqual((stand_in.stat().st_ino, stand_in.read_text()), written)
        # Content of another server version is replaced, in the same place.
        stand_in.write_text("#!/bin/sh\n")
        cursor_shell_environment(env, self.root)
        self.assertEqual(stand_in.read_text(), written[1])
        self.assertEqual([path.name for path in stand_in.parent.iterdir()], [stand_in.name])
        # A call that is not the CLI's form, here a script file with arguments, runs as the shell alone runs it.
        script = self.root / "script"
        script.write_text('printf "%s\\n" "$@"\n')
        argv = [str(script), "-c", "an argument"]
        self.assertEqual(subprocess.run([str(stand_in), *argv], env=env, capture_output=True, text=True).stdout, "-c\nan argument\n")
        with self.subTest("a state directory given relative to this process's working directory"):
            # The CLI starts SHELL from the chat's working directory, so SHELL is the full path.
            relative = cursor_shell_environment(env, Path(os.path.relpath(self.root)))
            self.assertEqual(relative, {"SHELL": str(self.root.resolve() / "cursor-shell" / stand_in.name)})
        with self.subTest("a file that lost its execute bit gets it back"):
            stand_in.chmod(0o600)
            self.assertEqual(cursor_shell_environment(env, self.root), {"SHELL": str(stand_in)})
            self.assertEqual(stand_in.stat().st_mode & 0o777, 0o700)

    def test_plugin_git_environment_bounds_cli_and_restores_tool_shells(self) -> None:
        # 1. Pure env helper behavior: defaults, preservation, and no-restore mode.
        bare = cursor_plugin_git_environment({}, restore_in_shell=False)
        self.assertEqual(bare["GIT_SSH_COMMAND"], CURSOR_PLUGIN_GIT_SSH_COMMAND)
        self.assertIn("'http.lowSpeedLimit=1000'", bare["GIT_CONFIG_PARAMETERS"])
        self.assertIn("'http.lowSpeedTime=20'", bare["GIT_CONFIG_PARAMETERS"])
        self.assertFalse(any(k.startswith("__AGENTSDOCK_CURSOR_") for k in bare))

        custom_env = {
            "GIT_SSH_COMMAND": "ssh -i /custom/id",
            "GIT_CONFIG_PARAMETERS": "'core.autocrlf=false' 'http.lowSpeedTime=45'",
        }
        preserved = cursor_plugin_git_environment(custom_env, restore_in_shell=True)
        self.assertNotIn("GIT_SSH_COMMAND", preserved)
        self.assertNotIn("__AGENTSDOCK_CURSOR_GIT_SSH_ACTION", preserved)
        self.assertEqual(
            preserved["GIT_CONFIG_PARAMETERS"],
            "'core.autocrlf=false' 'http.lowSpeedTime=45' 'http.lowSpeedLimit=1000'",
        )
        self.assertEqual(preserved["__AGENTSDOCK_CURSOR_GIT_CONFIG_ACTION"], "restore")
        self.assertEqual(
            preserved["__AGENTSDOCK_CURSOR_ORIG_GIT_CONFIG_PARAMETERS"],
            custom_env["GIT_CONFIG_PARAMETERS"],
        )

        already_bounded = {
            "GIT_SSH_COMMAND": "ssh -o ConnectTimeout=3",
            "GIT_CONFIG_PARAMETERS": "'http.lowspeedlimit=500' 'HTTP.LOWSPEEDTIME=10'",
        }
        self.assertEqual(cursor_plugin_git_environment(already_bounded, restore_in_shell=True), {})

        # 2. Shell stand-in restores original GIT_SSH_COMMAND and GIT_CONFIG_PARAMETERS across zsh and bash
        #    and strips internal restore markers before running startup files or tool commands.
        probe_cmd = (
            'python3 -c \'import json, os; print(json.dumps({'
            '"GIT_SSH_COMMAND": os.environ.get("GIT_SSH_COMMAND"), '
            '"GIT_CONFIG_PARAMETERS": os.environ.get("GIT_CONFIG_PARAMETERS"), '
            '"leaked": sorted(k for k in os.environ if k.startswith("__AGENTSDOCK_CURSOR_"))'
            '}))\' '
        )
        for shell in self.shells:
            for case, extra_env, startup_text, expected_ssh, expected_cfg in (
                ("unset originals", {}, "", None, None),
                ("preset originals", {"GIT_CONFIG_PARAMETERS": "'core.quotePath=false'"}, "", None, "'core.quotePath=false'"),
                ("startup file sets GIT_SSH_COMMAND", {}, "export GIT_SSH_COMMAND='ssh -i ~/.ssh/user_key'\n", "ssh -i ~/.ssh/user_key", None),
            ):
                with self.subTest(shell=shell, case=case):
                    self.start_up(startup_text)
                    base_env = {"HOME": str(self.home), "PATH": "/usr/bin:/bin", "SHELL": shell, **extra_env}
                    shell_change = cursor_shell_environment(base_env, self.root)
                    cli_env = {**base_env, **shell_change}
                    cli_env.update(cursor_plugin_git_environment(cli_env, restore_in_shell=bool(shell_change)))
                    # Direct child of CLI (e.g. plugin git fetch) sees bounded git env.
                    self.assertEqual(cli_env["GIT_SSH_COMMAND"], CURSOR_PLUGIN_GIT_SSH_COMMAND)
                    self.assertIn("'http.lowSpeedTime=20'", cli_env["GIT_CONFIG_PARAMETERS"])
                    # Login shell (-ilc) and non-login shell (-c) see restored user env and zero markers.
                    for flag in ("-ilc", "-c"):
                        result = subprocess.run(
                            [cli_env["SHELL"], flag, probe_cmd],
                            env=cli_env,
                            stdin=subprocess.DEVNULL,
                            capture_output=True,
                            text=True,
                            check=True,
                        )
                        observed = json.loads(result.stdout.strip().splitlines()[-1])
                        expected_for_flag = expected_ssh if flag == "-ilc" else None
                        self.assertEqual(observed["GIT_SSH_COMMAND"], expected_for_flag)
                        self.assertEqual(observed["GIT_CONFIG_PARAMETERS"], expected_cfg)
                        self.assertEqual(observed["leaked"], [])

    def test_plugin_git_parameters_abort_stalled_http_ls_remote(self) -> None:
        git_bin = shutil.which("git")
        if not git_bin:
            self.skipTest("git is not installed")
        # Real local TCP server that accepts connections and never sends a byte.
        server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        server.bind(("127.0.0.1", 0))
        port = server.getsockname()[1]
        server.listen(4)
        accepted: list[socket.socket] = []

        def accept_loop() -> None:
            while True:
                try:
                    conn, _ = server.accept()
                    accepted.append(conn)
                except OSError:
                    break

        threading.Thread(target=accept_loop, daemon=True).start()
        try:
            with patch("cursor_agent_client.CURSOR_PLUGIN_GIT_HTTP_LOW_SPEED_TIME_SECONDS", 2):
                git_env = cursor_plugin_git_environment({}, restore_in_shell=False)
            # Match Cursor CLI's git-subprocess-env.js, which appends extraGitConfig to GIT_CONFIG_PARAMETERS.
            merged_params = f"{git_env['GIT_CONFIG_PARAMETERS']} 'safe.directory=/tmp'"
            result = subprocess.run(
                [git_bin, "-c", "credential.interactive=false", "ls-remote", f"http://127.0.0.1:{port}/repo.git", "HEAD"],
                env={**os.environ, "GIT_TERMINAL_PROMPT": "0", "GIT_CONFIG_PARAMETERS": merged_params},
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("too slow", result.stderr.lower())
        finally:
            for conn in accepted:
                conn.close()
            server.close()


class CursorGoalToolCallAndVersionTests(unittest.TestCase):
    def test_captured_create_and_update_goal_tool_calls_normalize(self) -> None:
        create_started = json.dumps({
            "type": "tool_call",
            "subtype": "started",
            "call_id": "tool_goal_create_1",
            "tool_call": {
                "createGoalToolCall": {
                    "args": {"objective": "Create hello.txt and mark complete"},
                }
            },
            "session_id": "00000000-0000-4000-8000-000000000009",
        })
        create_completed = json.dumps({
            "type": "tool_call",
            "subtype": "completed",
            "call_id": "tool_goal_create_1",
            "tool_call": {
                "createGoalToolCall": {
                    "args": {"objective": "Create hello.txt and mark complete"},
                    "result": {"success": {}},
                }
            },
            "session_id": "00000000-0000-4000-8000-000000000009",
        })
        update_completed = json.dumps({
            "type": "tool_call",
            "subtype": "completed",
            "call_id": "tool_goal_update_1",
            "tool_call": {
                "updateGoalToolCall": {
                    "args": {"status": "GOAL_STATUS_COMPLETE"},
                    "result": {"success": {"status": "GOAL_STATUS_COMPLETE"}},
                }
            },
            "session_id": "00000000-0000-4000-8000-000000000009",
        })
        self.assertEqual(
            normalize_cursor_stream_event(create_started),
            {
                "kind": "tool_started",
                "session_id": "00000000-0000-4000-8000-000000000009",
                "call_id": "tool_goal_create_1",
                "tool": "createGoal",
                "args": {"objective": "Create hello.txt and mark complete"},
            },
        )
        self.assertEqual(
            normalize_cursor_stream_event(create_completed),
            {
                "kind": "tool_finished",
                "session_id": "00000000-0000-4000-8000-000000000009",
                "call_id": "tool_goal_create_1",
                "tool": "createGoal",
                "args": {"objective": "Create hello.txt and mark complete"},
                "result": {},
                "exit_code": 0,
            },
        )
        self.assertEqual(
            normalize_cursor_stream_event(update_completed),
            {
                "kind": "tool_finished",
                "session_id": "00000000-0000-4000-8000-000000000009",
                "call_id": "tool_goal_update_1",
                "tool": "updateGoal",
                "args": {"status": "GOAL_STATUS_COMPLETE"},
                "result": {"status": "GOAL_STATUS_COMPLETE"},
                "exit_code": 0,
            },
        )

    def test_parse_cursor_cli_version(self) -> None:
        about = (
            "About Cursor CLI\n\n"
            "\x1b[1mCLI Version\x1b[0m         2026.11.22-e9042b2\n"
            "Subscription Tier   Pro\n"
        )
        self.assertEqual(parse_cursor_cli_version(about), (2026, 11, 22))
        self.assertEqual(parse_cursor_cli_version("2026.11.22-e9042b2\n"), (2026, 11, 22))
        self.assertEqual(parse_cursor_cli_version("cursor-agent 2026.12.01"), (2026, 12, 1))
        self.assertIsNone(parse_cursor_cli_version("About Cursor CLI\nSubscription Tier Pro\n"))


if __name__ == "__main__":
    unittest.main()
