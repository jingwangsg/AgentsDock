# Cursor CLI local import

## Contract

- Keep `local_session_import_v1` unchanged for existing Claude/Codex clients.
  A client that understands Cursor checks `local_session_import_cursor_v1`
  (`version: 1`, `history_mode: initial_text_snapshot`) and requests
  `GET /api/local-sessions?include_cursor=true`. Without opt-in, no Cursor rows
  are returned. When `local_session_import_v1.backend_filter` is `true`, a
  client may also pass `&backend=<claude|codex|cursor|gemini>` so the bounded
  500-row cap applies to that backend alone (and bulk import resolves each
  requested backend independently so older filtered rows stay importable). The
  bulk endpoint accepts `backend: cursor` and reports success only after the
  text history is durably staged and committed.
- Retain the provider session ID and workspace. Continuation uses the existing
  Cursor `--resume` runner, not a fresh session primed with imported text.
- Prefer native metadata titles, then a human-message preview. `New Agent` is
  a placeholder. Discovery does not call a model to manufacture missing titles.
  Display a valid native name unchanged apart from bounded display sanitization;
  otherwise use the first user message (not the latest message or tool output).
  Do not prefix the project: the unchanged `cwd` field carries that information.
  If neither title nor user text is available, use `Cursor chat <short ID>`.
  Sanitize the database name before trying the native sidecar fallback.
  Import keeps the chosen label, including native names such as `New chat` or
  `Untitled`; it does not schedule automatic renaming or change Cursor's data.
  Preview extraction and initial snapshot import recognize complete AgentsDock
  instruction/current-prompt envelopes, length-delimited fork memory and
  validated authority/tool-binding/interrupted-subagents/final-result-handoff
  suffixes, unwrap later `[Current user prompt]` turns within proven
  AgentsDock-managed sessions, and omit AgentsDock internal mailbox wakes,
  server-injected retries/stream-ceiling continues, Cursor CLI synthetic
  background-task/sub-agent completion prompts, and mid-turn identical-timestamp
  `<user_query>` re-emissions. A bare bracket heading or an incomplete/lookalike
  envelope in an unmanaged native CLI session is not stripped. Projection is
  read-only and does not rewrite Cursor's on-disk files.
- Apply current/cross-instance ownership filters before the list limit and
  recheck during import. Do not expose subagents, empty sessions, ambiguous IDs,
  missing workspaces or unreadable/mismatched native stores.
- Import an initial snapshot of public user/assistant text. Strip native user
  prompt wrappers and omit tool-result/context reinjections. Preserve legitimate
  repeated messages. Unknown or changing input fails without a partial chat.
  Manual server-side resume can request the same initial history; legacy desktop
  manual-ID resume retains its previous no-history behavior. Picker resume uses
  the bulk import path with validated metadata.

## Supported source and limitations

Verified private-format adapter for Cursor CLI `2026.09.18-9a7762b`:

1. Configuration root: `CURSOR_CONFIG_DIR`, then `XDG_CONFIG_HOME/cursor`, then
   `~/.cursor`. `chats/<md5(cwd)>/<id>/meta.json` schema 1 establishes the exact
   workspace, conversation presence and subagent status. If `meta.json` exists
   as a bounded regular file (`<= 64 KiB`) whose JSON was truncated (for example
   0 bytes after a crash during a non-atomic CLI write), discovery and
   `session_directory`/`copy_session` recover read-only when an exact `cwd`
   from an intact same-bucket sibling `meta.json`, `<data-root>/projects/*/.workspace-trusted`,
   known server/sibling working directories, or `expected_cwd` hashes to the
   bucket (`md5(cwd) == bucket`), `store.db` confirms `agentId`, non-subagent
   status and a non-empty root blob, and the plaintext JSONL export is non-empty.
   Missing, symlinked, oversized, or schema-invalid sidecars are still skipped.
2. Read-only `store.db`, `meta` key `0`, hex-encoded JSON: verify `agentId`, read
   `name` and reject `subagentInfo`. No blob table, encryption key or private
   conversation content is read/decrypted. Outside import, these functions
   work on the session of a chat that this server runs (verified with CLI
   `2026.11.22`):
   - `copy_session`, for a Canvas comment or a rewind, copies the whole store
     with SQLite's backup, blobs undecoded, under a new id. It rewrites two
     fields of the copy's `meta`: `agentId`, and for a rewind
     `latestRootBlobId`, set to an earlier root that the store holds.
   - `latest_root_blob_id` reads `latestRootBlobId` from `meta` when a turn
     starts, and `has_blob` looks up one blob id. A rewind to that turn resumes
     a copy from the recorded root.
   - `prompt_roots`, only for a turn whose root was not recorded, reads the
     store's root blobs and the messages the latest root lists. It finds the
     message that carries the turn's prompt and the root that lists exactly
     the messages before it; the rewind is refused unless each is the only one.
   - `subagent_transcripts`, for a chat's subagent snapshot, reads `agentId`
     and three fields of `subagentInfo` (`typeName`, `toolCallId`,
     `rootParentAgentId`) from the `meta` of the stores beside the chat's own,
     to find the sub-agent that a `task` tool call started or resumed. The
     snapshot then reads that sub-agent's JSONL export,
     `agent-transcripts/<root session id>/subagents/<id>.jsonl`
     (SERVER_REFERENCE.md, "subagents endpoint").
3. Public JSONL export:
   `<data-root>/projects/<native-workspace-slug>/agent-transcripts/<id>/<id>.jsonl`.
   Data root is `CURSOR_DATA_DIR`, falling back to `~/.cursor`, independently
   of `CURSOR_CONFIG_DIR`. Read only bounded complete
   records from a stable file snapshot. Do not infer workspace from the slug.

This is **not** Cursor IDE/cloud history, a transcript migration, complete tool/
reasoning/image replay, or automatic synchronization of later edits made in the
native CLI. The export lacks stable message IDs and can be rewritten; it is not
passed through the append-only Claude/Codex reconciliation machinery. A missing
sidecar/export is skipped rather than generated by invoking the CLI. Archive
semantics not represented by this verified format are not guessed.

The shared scanner still has bounded traversal and a 500-row response maximum;
there is no new pagination promise. Cursor support requires a compatible client.
Old clients remain usable but do not show these new rows.

## Verification

`test_cursor_local_import.py` covers exact ID/workspace binding, title fallback,
read-only reads, unsafe/corrupt/missing inputs, subagent filtering, ownership,
legacy opt-out, stable text snapshots, duplicate preservation, durable import,
native resume argv, idempotence and rollback. Run with isolated home/state roots
as required by the [provider checklist](PROVIDER_INTEGRATION_CHECKLIST.md).

Keep fixture results, live CLI continuation and actual client acceptance separate
in the PR; adapter tests alone do not establish native runtime or GUI parity.

Local acceptance (2026-09-20): 154 focused discovery/import/title/packaging checks
and 209 Cursor/history/title regressions passed. An isolated native Electron
source app exercised the real picker and authenticated bulk endpoint against a
disposable server. A real Cursor CLI request supplied the original conversation;
after import and app reopen, a contextual follow-up returned its earlier code
word using the same native ID/workspace (exit 0). No private blobs were read by
AgentsServer. Native execution also verified independent `CURSOR_DATA_DIR` and
`CURSOR_CONFIG_DIR` handling. Mobile and packaged-app acceptance are not claimed.

Title-preservation follow-up (2026-09-21): 376 focused import, naming, ownership,
Cursor runtime, history-sync and packaging checks passed. Regressions cover
native-over-sidecar precedence, sanitization before fallback, first-human-message
selection and preserving the picker label after durable import without generation.
An authenticated test-instance restart and read-only native-metadata/list check
passed; no additional desktop/mobile UI acceptance is claimed for this follow-up.

Preview-envelope follow-up (2026-09-21): 280 focused import, naming, ownership,
history-sync and packaging tests passed. After restarting the test instance,
authenticated list labels were checked directly against the affected native
user messages. Internal instruction prefixes were absent, and source files,
existing chat identities/titles and the separate production service were unchanged.
This follow-up checks the live API, not additional GUI or packaged-app acceptance.

Official CLI references: [parameters](https://cursor.com/docs/cli/reference/parameters),
[using sessions](https://cursor.com/docs/cli/using),
[configuration](https://cursor.com/docs/cli/reference/configuration).
