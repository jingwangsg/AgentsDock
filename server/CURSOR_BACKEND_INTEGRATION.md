# Cursor backend contract

This document describes the production Cursor backend contract introduced in
the AgentsServer `0.1.26-beta.12` release line. Cursor is an optional third
backend alongside Claude and Codex. The server contract is versioned as
`capabilities.cursor_backend.version = 2`.

## Availability and executable discovery

Clients must require both signals before showing Cursor as selectable:

- `GET /api/health`: `capabilities.cursor_backend.available == true` and
  `version == 2` mean this server understands the hardened Cursor contract.
- `GET /api/runtime/catalog`: `backends.cursor.available == true` means a
  compatible, authenticated CLI is ready on this host.

The server prefers `CURSOR_BIN` when explicitly configured. Otherwise it
checks `cursor-agent` and then `agent`, choosing the first *compatible*
candidate rather than the first installed file. Compatibility requires print
mode, `stream-json`, resume, model selection, `--trust`, `--force`, plan mode,
and model listing. A legacy installed binary is reported as incompatible and
cannot shadow a later compatible candidate. The compatibility-probed absolute
path is fenced into the admitted turn and reused for catalog/spawn.

A probe command that times out or cannot be started is not a compatibility
result. A ready result stays while the probed file is unchanged (inode, size,
modification time). Otherwise the runtime is reported as not checked
(`status = "unknown"`), turns are refused, and the next attempt probes again.

No CLI is installed or upgraded automatically. Runtime diagnostics name the
resolved executable in login/update actions while keeping the internal path
out of public payloads.

## Session and permission contract

The existing create, update, list, detail, turn, queue, stop, and fork APIs
accept `backend = "cursor"`. Session detail responses include
`cursor_session_id` and the generic active `session_id`; list summaries omit
provider IDs and include `backend_locked`.

`cursor_permission_mode` has exactly three accepted values:

| Value | CLI flags | User-visible meaning |
| --- | --- | --- |
| `default` | `--trust` | Workspace reads/edits; shell commands are rejected |
| `full_access` | `--trust --force` | Full command access |
| `plan` | `--mode plan` | Plan only |

`auto_review` is intentionally neither advertised nor accepted: Cursor can
request interactive approval in that mode, while this headless runner has no
approval bridge. Persisted legacy/unknown values are normalized and saved as
`default` during store load; runtime evaluation also fails safe to `default`.
Permission labels describe behavior captured against Cursor CLI
`2026.08.11-e8db854`; they are not an AgentsServer sandbox or security
boundary. Help-text compatibility proves flag availability, while Cursor
continues to own the enforcement semantics.

## Runtime behavior

Each turn launches the exact admitted executable in print mode with
`--output-format stream-json`. The runner:

- drains stderr concurrently with a bounded retained tail;
- enforces startup, idle, optional absolute wall-clock, and post-terminal-exit
  limits. `AGENTSDOCK_CURSOR_TURN_TIMEOUT_SECONDS` defaults to `0` (disabled /
  unlimited, matching `CLAUDE_SDK_TURN_TIMEOUT_SECONDS`); setting a positive
  value enforces a hard wall-clock ceiling across starts and retry waits.
  The idle limit (`AGENTSDOCK_CURSOR_IDLE_TIMEOUT_SECONDS`, 900 s without a
  stream line) does not run while a tool call the CLI started is open: the CLI
  prints nothing between a call's start line and its end line, for a sub-agent
  (`task`), a shell command or an `await`. Stop (and any configured positive
  `AGENTSDOCK_CURSOR_TURN_TIMEOUT_SECONDS`) bounds
  such a call. The same holds while work that a call left in the background
  still runs (a command started there or moved there at its timeout, a
  sub-agent started there): the CLI stays alive and silent until that work
  ends, also after the model has stopped calling tools. The call's result
  names the work (`shellId` or `agentId`, with a `backgroundReason`), and the
  CLI reports its end under the same id in a `task_notification` line or in
  the result of an `await` call. A turn whose background command never ends
  therefore stays open until Stop (or a configured positive turn timeout).
  A start that the startup limit (`AGENTSDOCK_CURSOR_STARTUP_TIMEOUT_SECONDS`,
  120 s before session init), the idle limit, or a per-start stream ceiling ends
  is retried/continued in the same turn (for a stream ceiling, only after session
  init and when the conversation root advanced on disk). Per-start stream ceilings are `CURSOR_MAX_STREAM_EVENTS`
  (default 100,000, floor 20,000; counting non-delta lines), `CURSOR_MAX_STREAM_BYTES`
  (default 512 MiB, floor 32 MiB; counting all raw stdout bytes including
  `thinking/delta`), `CURSOR_MAX_TOOL_CALLS` (default 4,096 tool calls), and the
  `PROCESS_STREAM_LIMIT` (`16 MiB`) single-line limit. A crossing line is decoded and
  processed before ending the start (so a crossing `result` completes cleanly and a
  crossing `tool_call/completed` persists its real output). Oversized single stdout
  lines (`> PROCESS_STREAM_LIMIT`) are drained in 64 KiB chunks by
  `BoundedStreamLineReader`: safe `tool_call/completed` lines (excluding `task`,
  `await`, goal tools, and backgrounded calls) emit an omitted `tool_finished`
  placeholder and keep the live CLI running; other oversized lines end the start and
  auto-continue with single-line guidance naming the file when known. A separate
  non-continuable per-start cap `CURSOR_MAX_ASSISTANT_TEXT_BYTES` (default 32 MiB,
  floor 16 MiB) bounds persisted `assistant_text` without auto-continuing.
  Idle continues (`idle_continues`), startup retries (`startup_retries`, against
  `CURSOR_STARTUP_RETRY_LIMIT`, 3), unexpected-exit recoveries (`crash_retries`,
  against `CURSOR_CRASH_RETRY_WAITS_SECONDS = (15, 30, 60, 120, 180)`), and
  stream-ceiling continues (`ceiling_continues`) are counted separately from each
  other and from transient provider/network retries (`CURSOR_PROVIDER_RETRY_WAITS_SECONDS`,
  up to 8 retries for `RESOURCE_EXHAUSTED`, `[unavailable]`, `[aborted]`,
  `[deadline_exceeded]`, `[internal]`, `[unknown]`, `[canceled]`, `RetriableError:`,
  and transient transport/gateway errors): startup retries restart immediately without
  a wait; unexpected-exit recoveries cover unclassified non-zero exits, premature
  clean EOF after the CLI saved conversation progress on disk, and broken stdin pipes
  during startup, resetting only after persisted completed progress (a finished tool or
  assistant text on an advanced root) and failing fast on confirmed authentication,
  `NonRetriableError:`, permanent ConnectRPC codes, model/plan errors, approvals, or
  unreadable stores; idle continues send
  `go on`, whereas stream-ceiling continues close open foreground tools and active
  foreground/background `task` sub-agents with `"Cursor tool stopped before completion."`
  (marking sub-agents `"stopped"`) and send a truthful `[AgentsDock stream ceiling continue]`
  prompt naming the ceiling, open tools, background shell commands, and fresh
  `[AgentsDock interrupted sub-agents]` progress + `resume` guidance (skipped by rewind
  and native import). After 3 consecutive continues of that kind, the turn fails and
  names the per-start ceiling, measured counts/bytes, limit, and prior continue count
  (persisting any interrupted sub-agents from the final start for the next user turn).
  Every CLI start end logs raw line count, non-delta event count, byte count, and
  ceiling status (without stream content).
  A start that ended with RESOURCE_EXHAUSTED is retried the same
  way, after a wait, up to 8 times in a row; when the start waited past the
  response-cutoff threshold on an unfinished model request without a usage or
  rate-limit marker, the retry tells Cursor that the previous response was cut
  off and asks it to split large writes or tool calls into smaller steps (and
  asks for smaller pieces still on a second consecutive cutoff), and each
  RESOURCE_EXHAUSTED end logs the measured duration and chosen retry prompt;
- treats unknown schema, approval requests, missing init/result events,
  logical `is_error`, nonzero exits, and timeout/stop conditions explicitly;
- bounds assistant/reasoning/tool payloads and aggregate in-memory tool/text
  state;
- emits an empty final result plus `is_error = true` on logical failure so
  jobs, digests, and cross-chat finalizers cannot misclassify partial output;
- preserves normal AgentsDock stop, queue, artifact, diff, and lifecycle
  events.

A Canvas question is answered beside the chat, without a turn: the server
copies the chat's native session under a new id (`cursor_history.copy_session`),
resumes the copy through the same process guard with
`--mode ask --output-format json`, reads the single result object, ends the
process, and deletes the copy and its transcript. The chat's own session is
only read.

Contract v2 additionally launches Cursor through a small process guard. The
guard isolates the CLI in its own process group, forwards stop signals, closes
stdin, and ensures descendant processes are reaped. The server also emits a
bounded idle warning before enforcing the idle timeout, so a genuinely stalled
CLI cannot leave a chat permanently busy.

The CLI takes the state of its shells from an interactive login shell and runs
every tool command and hook with it, so a start-up file that sets `HOME` or
`PATH` would replace what the server passed. Every launch (turns, side
questions, Canvas edit requests) therefore names a stand-in as `SHELL`
(`cursor_agent_client.cursor_shell_environment`): it runs the shell the CLI
would have run, start-up files included, then restores `HOME` and appends the
server's `PATH` entries that the files left out. The stand-in is one file per
kind of shell under `<state>/cursor-shell/`; no run owns or removes it. The
CLI is launched unchanged when neither zsh nor bash is found, when `SHELL`
names a shell that is no executable file here or is the stand-in itself, when
the state directory's path contains the other shell's name, or when the file
cannot be written or executed.

Every Cursor execution launch (main turns, side questions, Canvas edit requests,
and title generation) also applies
`cursor_agent_client.cursor_plugin_git_environment`: if the caller did not set
`GIT_SSH_COMMAND`, it passes `ssh -o ConnectTimeout=8 -o ConnectionAttempts=1`,
and it appends `'http.lowSpeedLimit=1000' 'http.lowSpeedTime=20'` to
`GIT_CONFIG_PARAMETERS` unless those keys are already present. Cursor CLI syncs
marketplace plugins before emitting `system/init`, tries SSH first without a
connect timeout (and skips HTTPS fallback if its 30 s `ls-remote` timeout kills
a hung SSH process), and runs remote git fetches with a 30-minute timeout. These
bounds let stalled SSH or HTTP plugin fetches fail cleanly so the CLI falls back
to HTTPS, mirror/GitHub, cached plugin revisions, or skipping the failed plugin
within AgentsDock's startup budget. When the shell stand-in is active, it
restores the caller's original `GIT_SSH_COMMAND` and `GIT_CONFIG_PARAMETERS` and
unsets its internal marker variables before invoking the real shell, so user
tool commands and hooks are unaffected.

The provider session identifier is bounded/validated before persistence or
resume. A chat is bound to it when a turn succeeds. A first turn that ends in
another way (an error, a timeout, a CLI crash, Stop) binds the chat as well,
once the CLI has saved a conversation for the chat's working directory: the
next message resumes that conversation, with what the CLI had stored of the
turn by then. The chat stays unbound when the CLI saved no conversation, for
a scheduled standalone run, and when a retry within the turn begins another
conversation.
Instruction hashes and fork-memory consumption still wait for a successful
terminal result. Later turns use `--resume`.

### Prompt instruction limitation

Cursor print mode has no independently verified system/developer instruction
channel in the compatible CLI build used for this beta. AgentsServer therefore
places its stable provider prelude, session system prompt, optional fork
memory, and current user prompt in one same-role prompt envelope. Health
advertises `instruction_channel = "prompt_envelope"` and
`trusted_system_instruction_channel = false`.

The exact compatible CLI build was verified with a positional prompt, resume,
and `stream-json`; it was not available on the release host to prove equivalent
stdin semantics. For this beta the composed prompt is therefore present in
the spawned process argv (persisted/broadcast argv is redacted). This is a
documented beta limitation; do not replace it with an unverified stdin or
temporary-file transport. Sensitive helper actions remain constrained by the
server-issued per-turn authority file and ACLs.

Instruction hashes and fork-memory consumption are committed only after a
recognized successful terminal event. A stopped/failed turn reinjects them on
retry. Stable instructions are not duplicated on an ordinary successful
resume.

## Forks, resume, and scheduled jobs

- Resume by `provider_session_id`, `session_id`, or `cursor_session_id` is
  supported and uses `--resume`. Cursor local transcript import into the
  AgentsDock timeline is not supported; clients should use
  `import_history = false` and describe this as provider-context resume.
- A Cursor fork never inherits the provider ID. It preserves the permission
  mode and receives bounded memory once on its first successful turn.
- `context_mode = "chat"` and `context_mode = "standalone"` are both supported
  for scheduled and manual jobs (`interval`, `cron`, `rrule`, `archive_successful_runs`,
  `@Chat` / `@@Team` route hints, and `provider_jobs_access`), including a
  standalone Cursor run started from a Claude or Codex parent chat. Each
  standalone run starts a fresh chat with isolated provider identity,
  instruction hash, and memory state, and reports its `backend` and outcome
  back to the owning chat.
- Cursor CLI `2026.11.22` does not provide a local durable scheduled-job CLI
  or print-mode timer wakeup (its `/loop` skill uses Cloud Agent timers or
  interactive `notify_on_output` shell loops that do not survive `-p` turns).
  AgentsServer's `JobStore` scheduler and run-bound MCP `jobs` helper
  (`agentsdock_jobs.py`) are therefore the authoritative durable scheduling
  path for Cursor chats.

## Cross-chat and digest compatibility

Cursor can act as both a route-granted source and a same-server target
(`cross_chat_handoffs_v1.supported_target_backends` advertises `cursor` when
Cursor runtime diagnostics are ready) via its run-bound MCP helper.

The older context-digest workflow is provider-neutral and supports Cursor as
source or target: generation and delivery are ordinary turns in the selected
chats. Logical Cursor failures leave the digest job failed rather than sent.

## Packaging and validation

`cursor_agent_client.py`, `cursor_provider_mcp.py` and `cursor_process_guard.py` are required runtime
files in all three transports:

- `scripts/package_release.py` archive packaging;
- `install.sh` archive/staging install and import/compile validation;
- `deploy.sh` direct deploy and remote import/compile validation.

Regression tests cover the parser/command contract, executable diagnostics,
packaging parity, runner lifecycle/failure/bounds, resume/fork/standalone
isolation, and scheduled-job failure projection. Run tests with
`PYTHONDONTWRITEBYTECODE=1` so installer source-tree checks are not polluted by
test-created `__pycache__` directories.

## Run-bound internal MCP

Helper-enabled turns now use the private native-CLI MCP integration described
in [Cursor provider MCP](docs/CURSOR_PROVIDER_MCP.md). It preserves print-mode
history and Default permissions, and registers private per-run `postToolUse` /
`postToolUseFailure` hooks in the ephemeral plugin directory so active Cursor
turns receive the standard unread-mailbox hint over the run-scoped broker
without editing `~/.cursor/hooks.json`. Older Shell-based handoff limitations
in this historical integration note do not describe that new path. Native app
acceptance is tracked separately from transport and fixture tests.
