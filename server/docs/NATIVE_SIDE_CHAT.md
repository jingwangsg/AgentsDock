# Native side conversations

Side chat uses the provider's conversation context, not a projection of the
desktop timeline. No main turn, queue item, goal mutation, or provider-history
import is created by a side question.

- Codex: `thread/fork` with `ephemeral: true`, reusing that fork for follow-ups.
  Its dedicated app-server process uses the parent's workspace and selected
  permissions. Like native Codex Side chat, it can read/search files, run
  non-mutating checks and use configured tools. Inherited tasks and approvals
  are reference context; mutations require a new explicit request in Side chat.
  Subagents remain unavailable. Native approval requests use the existing
  approval UI and belong only to the ephemeral child. The main run's internal
  AgentsDock helper transport and credentials are not inherited. The source
  thread is never resumed, interrupted or modified.
  Where the server stores the side conversation, as it does for the composer's
  Side chat, the fork is saved instead of ephemeral, so that it can be resumed
  after its process was closed.
- Claude: native `side_question` control (the `/btw` operation) on the exact
  chat-owned SDK connection. Only connection acquisition is actor-serialized;
  waiting for a side answer never occupies the main-turn actor. Cancellation
  addresses only its control request. Cold connections must resume the exact
  parent identity; an empty conversation is not an acceptable fallback.
  A connected parent keeps its current settings for side questions, even if
  saved model or effort settings have changed for the next main turn.

- Cursor: the CLI has no side chat and no fork. Every question runs the CLI
  once on a new copy of the chat's native session as it stands, in the CLI's
  ask mode and on the model that a turn of the chat would run. The copy and
  what the run leaves are deleted when the answer returns, and also when the
  question is cancelled or fails. The server records the copy before it makes
  it: a recorded copy is not offered in Import Chat, and a copy that outlived a
  server which ended during the run is removed when the server next starts
  ("Copies of a session" below). Nothing is kept on the provider's side
  between questions, so the server puts the side chat's earlier exchanges in
  front of the question, each earlier answer cut at 20,000 characters, the
  bound of a Canvas comment's reply. In front of those it puts one sentence
  that says that this is a question in a read-only side chat: the CLI resumes
  the copy as the chat itself and does not know otherwise. Measured without
  the sentence: a follow-up was answered from the chat's own last reply, and a
  request for a change with "switch to Agent mode". The chat's own session is
  only read, and it can be in the middle of a turn. The same copy mechanism
  answers Canvas comments, see below.

  Ask mode is the CLI's read-only mode. Measured with CLI 2026.11.22: the agent
  reads and searches files and runs shell commands that only read (`ls`, `ps`);
  asked to edit a file or to run a command that writes, it answers that the
  mode does not allow it and makes no tool call. The mode's restriction is
  therefore the CLI's, not one this server enforces. Whether a command that
  only reads is run is the agent's decision too: one run declined
  `sleep 12; wc -c notes.txt`. A side question raises no approval request; it
  runs with `--output-format stream-json` and reports thinking, tool calls and
  interim messages as live steps.

  A question's run can execute shell commands, so its environment holds none
  of the chat's own coordinates: no chat id, no helper commands, no terminal
  session. The run of a Canvas edit request keeps them, because it needs the
  Canvas directory.

  What "read-only" rests on for a Cursor question, as measured facts:

  - The chat's session is protected by the copy. The server opens the chat's
    store read-only to make the copy, and the CLI writes under the copy's id:
    the copy's store, and its transcript in `agent-transcripts/<copy id>`.
  - The run gets none of the chat's authority. Its environment has no
    `AGENTSDOCK*` variable, so no chat id, no helper command and no provider
    authority file, and its command has no `--plugin-dir`, so none of the
    server's MCP tools.
  - The workspace is protected by the CLI's ask mode alone. The process runs
    as the server's user in the chat's directory, without a sandbox. Measured
    with CLI 2026.11.22 in five runs that asked for a file to be created, by
    a shell command or by the edit tool: the agent named the ask mode notice
    in its instructions, attempted no tool call, and no file was created. What
    the CLI does with a write that an agent attempts in ask mode was not
    observed.
  - The server takes no git baseline for a side run and appends no event to
    the chat. A write by the CLI would be neither prevented nor recorded.

  The workspace's `.cursor/cli.json` applies to a question's run as the CLI
  applies it natively. The CLI accepts permission lists in that file and no
  other key. Measured with CLI 2026.11.22: an allow list (`Shell(*)`,
  `Write(**)`) did not make an ask-mode run create a file; a deny list
  (`Shell(wc)`) blocked a command that only reads, and the same command ran
  when the run was started with `--disable-project-configs`. A turn passes
  that flag because it passes the same lists itself, merged with the entry for
  the server's own MCP tool. A side run has no such tool and so needs neither;
  the flag alone would drop the workspace's deny list.

The desktop requires `side_questions.version: 2` and `native_context: true`.
Each request supplies `request_id`, `side_chat_id`, `question`, and, for a
follow-up, `after_request_id`. The server deduplicates receipts and verifies
the predecessor before asking the provider. Client-authored history is refused.
Claude receives its native maximum of twenty server-owned side exchanges;
Codex retains its own ephemeral transcript. No parent text budget is applied.
Codex captures the main context on its first question; Clear starts a new fork
with the latest main context. Its workspace tools can inspect current files
even when the inherited conversation predates those files.

`side_questions.backends` lists the backends whose chats this server answers
the composer's Side chat for, and the apps offer Side chat for those;
"Carriers" below says where the list comes from. A Cursor question carries the
side chat's last twenty exchanges, the number Claude replays. It sees the chat
as it stands when the question is sent, so a follow-up also sees what the chat
did in between; Clear removes the side chat's exchanges.

`DELETE /api/sessions/{session}/side-questions/{request}` cancels one request.
`DELETE /api/sessions/{session}/side-chats/{side_chat}` closes the side chat.
Both are native-operator-only and scoped to the authenticated owner and parent.
Clear, profile shutdown and server shutdown release owned resources. Idle side
contexts expire after thirty minutes without polling; stale follow-ups receive
410 rather than silently starting with different context. Cancellation/error
also closes the side conversation; the user can Clear to start again.
Durable synced side chats rebind to the chat's current provider session ID when
that ID rotates on the same backend and provider revision (for example after a
main-chat rewind, Cursor `cwd` migration, or Claude fork materialization),
preserving stored exchanges and any saved Codex side fork rather than failing
with 410.

Tests must cover real tool-result context, successive questions, cancellation
with a running parent, unchanged parent goals/transcripts, native cold resume,
HTTP ownership, request deduplication and Clear arriving before a delayed POST.
Never import the production server or use a real user chat in test setup.
`tests/test_side_chat_carriers.py` runs both entry points against a carrier
that exists only in the test: it is the check that a backend needs a carrier
and nothing else.

## Carriers: one interface for every backend

Two things ask for a side answer: the composer's Side chat and a Canvas comment
thread. One thing produces it: the backend's carrier, a class that implements
`side_questions.SideChatCarrier`. `SIDE_CHAT_CARRIERS` in `agent_server.py`
maps a chat's backend to its carrier class, and it is the only place the
callers consult to find one. Everything else reads what the carrier says:

- `health` lists a backend in `side_questions.backends` while its carrier has
  `composer` and `usable()` is true. The apps offer Side chat for that list.
- `create_native_side_chat` binds a side conversation to the chat and makes its
  carrier. The side chat stores call it for the composer.
- `create_canvas_comment_side_chat` and `canvas_comment_side_chat_available`
  do the same for a comment thread.

A new backend implements the class and adds one entry to the map. It does not
touch the routes, the stores or the Canvas code. The interface does not assume
a CLI, a process or a copied session. A new backend does not subclass
`CopiedSessionSideChat`: that class is the carrier of Cursor, and the last
branch of its `ask` builds the Cursor command. In the apps the Side
chat button follows the server's list; the text that describes the side chat
names the backends, so a new one is added there.

### What a carrier provides

A carrier has to define `provider_id` and `ask`. Every other member has a
default in the base class.

Class level, asked without an instance:

| Member | Default | Meaning |
| --- | --- | --- |
| `composer` | True | Answers the composer's Side chat. False: Canvas comment threads only. |
| `side_aware` | True | The provider knows that it answers beside the chat: a native side question, a fork that the carrier instructs. False: the provider is the chat's own CLI on a copy; the composer then says in the question that it is a read-only side question. |
| `approvals` | False | A run can wait for an approval. See "Approvals". |
| `usable()` | True | Whether this server can run the backend at all, from server state such as the runtime check. |
| `provider_id(session)` | none | The id of the chat's provider conversation, empty before it exists. |
| `provider_revision(session)` | None | What else must stay as it is for a side conversation to go on (Codex: the credential of a custom endpoint). |
| `available(session, question, edit=...)` | `provider_id` is not empty | Whether this server can answer this message for this chat now. Asked per mode: question or edit request. |

Instance level:

| Member | Default | Meaning |
| --- | --- | --- |
| `ask(question, history=..., edit=False, on_step=None, file_ids=(), runtime=None)` | none | Answers one message and returns `{"answer", "context_note"}`. `context_note` is one line about the context the answer came from; the desktop shows it under the side chat's description. |
| `lacks(history, edit=False, file_ids=(), runtime=None)` | True when `history` is not empty | Whether the provider would answer the next message without these earlier exchanges. |
| `check(session)` | passes | Raises `SideQuestionError` when the carrier cannot go on for the chat as it is now. |
| `close()` | does nothing | Ends the carrier: releases what it holds in the server. |

The constructor is the base class's. It gives the carrier `session_id`,
`binding` (`backend`, `parent_id`, `provider_revision` of the chat when the
side conversation started), `current()` (the chat's session now; it raises once
the side conversation cannot go on), `durable`, `persisted_state` and
`persist_state(value)`.

### State and lifetime

A side conversation is what the server stores: the exchanges, and what a
carrier saved for it. A carrier answers its messages for a while. The server
makes a carrier at a message that finds none, for the chat's provider
conversation as it is then, uses it for the messages that follow, and awaits
`close()`:

- after thirty minutes without a message;
- after a message that failed or was cancelled;
- on Clear;
- when the chat is removed;
- at server shutdown.

`close()` ends the carrier, not the side conversation. It releases what the
carrier holds in the server: a process, a connection, files. It is asynchronous
on every path: the idle path runs it as a task that server shutdown waits for.
It can be awaited twice for one carrier (Clear while a message is being
cancelled) and has to tolerate that.

After the first two paths, and after a server restart, the side conversation
is still stored and its next message gets a new carrier. `durable` tells a
carrier that this can happen: the composer's Side chat is durable, a Canvas
comment thread is not. A carrier handles it in one of two ways:

- It keeps the provider's side resumable. It saves what the next carrier needs
  with `persist_state(value)`, any JSON value, and its `close()` leaves that
  usable at the provider. The server keeps the value with the side
  conversation and hands it to the next carrier as `persisted_state`, which
  takes the provider's side up again, or raises `SideQuestionError(410, ...)`
  when it is gone: a follow-up never continues silently from another context.
  The Codex carrier works this way. Its durable fork is a saved thread,
  `close()` ends only the fork's process, and the next carrier resumes the
  thread.
- It keeps nothing. The provider gets the earlier exchanges with every message
  (`lacks`, below), so `close()` removes everything. The Claude and Cursor
  carriers work this way.

A carrier that removes the provider's side in `close()` and relies on it for
the next message answers 410 after every idle period. Choose one of the two.

Clear discards the saved state, and the next message starts without any. The
carrier is closed as on every other path and is not told that the cause was
Clear. What a resumable carrier left at the provider therefore stays there
unused: after Clear, a saved Codex fork remains a thread in Codex's storage.

The server ends a durable side conversation with 410 when the chat's backend or
`provider_revision` differs from its binding (such as switching a Codex chat to
another custom endpoint credential), or when a saved Codex side fork is no
longer usable. When only the chat's `provider_id` rotates on the same backend
and `provider_revision` (main-chat rewind, Cursor `cwd` migration, Claude fork
materialization, or Codex thread rollover), a durable side chat replaces any
cached idle handle, updates `parent_id` in its persisted binding, and keeps any
carrier-owned continuation state. Non-durable handles (such as a Canvas comment
question) still drop an in-flight answer with 410 if the chat's `provider_id`
is replaced during its run. A carrier's `check` adds its own reasons (Codex:
another endpoint credential, a configuration change in progress).

A Canvas comment thread uses the same carriers differently: every comment gets
a new carrier, not durable and without saved state, which is closed when the
comment is answered. The provider therefore sees the chat as it stands, and
nothing of a thread is kept on the provider's side.

### A message

`ask` is called for one message at a time per side conversation; the stores
refuse a second one while the first runs. `current()` and `check()` run before
every message and again after a question, so the answer to a question that
arrives after the chat changed is dropped. They do not run after an edit
request: the file is changed by then, and the reply is delivered whatever
became of the chat.

`history` is the side conversation so far, `[{"question", "response"}]`, at
most twenty exchanges. Providers differ in how they come to know it, and
`lacks(history, edit=...)` says which case applies:

- The provider keeps the side conversation (a fork the carrier made earlier or
  took up again): `lacks` is False, and the carrier ignores `history`.
- The carrier hands `history` to the provider (Claude's `/btw`): False.
- Neither: True. The caller then writes the exchanges into the question, in its
  own words (a side chat and a comment thread word them differently), oldest
  first and each earlier answer cut at 20,000 characters, and passes an empty
  `history`. A carrier never formats them itself.

`edit` is False for a question and True for an edit request, which only a
Canvas comment sends. The requirement, not the mechanism, is part of the
interface:

- A question can read the workspace's files and run commands that change
  nothing, and gives their output in its answer: a side chat is for looking
  things up beside the chat, so a carrier for a new backend provides both.
  Claude's `/btw` has no tools and answers from the conversation alone; that
  is its native limit, not the rule.
- A question never changes the chat's provider conversation. It does not
  change files on its own account. Whether an explicit request for a change in
  the composer's Side chat is carried out is the backend's native rule: Codex
  does it with the chat's permissions and approvals, Claude and Cursor cannot.
- An edit request changes files with the chat's own permissions.
- The carrier chooses the means: a read-only mode of the provider where there
  is one (Cursor's ask mode), an operation without tools (`/btw`), refusing
  every permission request, instructions.

`on_step`, when it is not None, is an async function that any carrier can call
with the run's tool calls and interim messages: `{"id", "kind", "title",
"status", "output"?}`, `kind` one of `command`, `file_change`, `tool`,
`web_search`, `message`, `status` one of `running`, `completed`, `failed`. A
step sent again under the same `id` replaces the earlier one. Both the
composer's Side chat and Canvas comment threads record these steps. A
comment exposes them in the optional `reply.steps`, including after the
reply ends. No provider session state or prompt is part of that field.
Each reply keeps up to 50 steps. If activity would exceed the 4 MiB
comments file limit, the oldest completed step lists are dropped first
to preserve questions and final replies.

Errors: `SideQuestionError(status, message)`. 409 means retry later, 410 that
the side conversation is over and the user has to Clear, 503 that the provider
did not answer. The apps show their own text per status. Any other exception
is reported as a failed message without its text, which can hold the prompt.

### Cancel

A message is cancelled by cancelling the task that awaits `ask`: Stop, Clear,
removal of the chat and server shutdown all do this. `ask` receives
`asyncio.CancelledError` at its current await. The carrier may await in its
handler, so a native cancel first and the end of a process after it both fit,
and then lets the cancellation continue. The caller waits until `ask` has
ended, then awaits `close()`. Because one message runs at a time, the
cancellation addresses exactly that request. There is no separate cancel
method: a second path beside task cancellation would have to agree with it.

A second cancellation can arrive while the carrier ends the first one's
process, for example Clear right after Stop. The carrier still has to wait for
the process to be gone before it removes what the process writes to.

### Approvals

Optional. A carrier whose runs can wait for an approval sets `approvals`. The
approval belongs to the side run alone: it is raised with the chat's id, shows
among the chat's pending approvals, and `current()` tells the carrier whether
the side conversation still owns it. The Codex carrier does this through the
Codex approval path. A Canvas comment bounds a carrier with `approvals` to one
hour, because an approval that nobody answers would otherwise hold the Canvas
file's edit order.

### Availability

`usable()` and `available()` answer different questions for different readers,
and neither implies the other.

`usable()` is read only for the capability list and is about the server.
Cursor's is false only where the last runtime check found no Cursor CLI. A
check that failed, a login that expired and a state that is not known yet
leave Cursor in the list, and the question itself reports the failure (503):
the apps need the capability to read, stop and clear a side chat they already
show, so a backend must not leave the list for a condition that passes.

`available(...)` is read only by a Canvas comment, before the comment is
accepted, and is about one chat and one message. When the answer is no, the
comment starts a turn in the chat only if it has no per-message options.

Claude's conditions that hold for the whole server, the Agent SDK transport
among them, are in `available` and not in `usable`. The capability has always
listed Claude, also under the print transport, where the composer's Side chat
reports the failure when a question is asked; that list is unchanged.

The composer's Side chat reads neither per message. It answers 409 for a chat
without a `provider_id`, accepts any other question and reports what `ask`
raises.

### The carriers today

| | Codex | Claude | Cursor | Antigravity (Gemini chats) |
| --- | --- | --- | --- | --- |
| Answers with | a fork of the thread: saved for a stored side conversation, ephemeral otherwise | `/btw`; a print CLI fork for edits, attachments or a Canvas runtime override | one CLI run on a copy of the session | one `agy acp` run on a copy of the conversation |
| `composer` | yes | yes | yes | yes |
| `side_aware` | yes | yes | no | no |
| Keeps the conversation | yes, the fork | no, replays `history` | no | no |
| Steps | yes | no | yes, from `stream-json` (thinking, tool calls, interim messages) | yes, from ACP's tool calls |
| `approvals` | yes | no | no | no |
| Edit request | the chat's sandbox and approval policy | full-access chats only | the chat's permission mode | chats that edit without asking only (Full access, Accept edits) |
| Environment of a question's process | without the chat's coordinates | `/btw` runs on the chat's connection; a CLI fork runs without the chat's coordinates | without the chat's coordinates | without the chat's coordinates |
| Environment of an edit request's process | without the chat's coordinates | the chat's | the chat's | the chat's |

What keeps an Antigravity question from changing files is the CLI's Default
mode and the carrier's answers to its permission requests: reading asks
nothing, a command asks and is allowed, an edit, an MCP tool and every other
action asks and is declined (`gemini_agent_client.allow_commands`). The process
runs as the chat's user in the chat's workspace without a sandbox, so a
command can still write; Cursor's ask mode has the same limit. The copy runs
under the workspace path with symlinks resolved, as the chat's turns do: under
another path of it the CLI does not find the conversation and takes the
workspace's files for files outside it. A chat started with Gemini CLI has no
conversation in the CLI's store; the carrier's `check` refuses with 409 and
that reason. The native side question route returns the reason; the synced
Side chat keeps only the status (`side_question_http_409`), which the apps
show as their message that the conversation is not available yet. Its Canvas
comments start a turn.

A copy carries the conversation's goal (the CLI's `/goal`). When the chat's
goal is active, the run sends `/goal clear` in the copy before the question
and fails if the CLI does not answer with its cancel marker, so the copy
answers the question instead of working on the goal; the chat's own goal is
unchanged.

Not behind the interface yet: the side chat store finds the thread ids of
Codex forks, which are not offered as chats to import, by the name `codex` in
the saved state, and the approval path is Codex's own. `CopiedSessionSideChat`
runs the Cursor copy and the Claude fork in one class and picks the command by
the chat's backend.

### Copies of a session

A carrier that answers in a copy of the chat's provider session, made in the
provider's own storage, has two things to prevent: the provider's CLI makes
the copy a complete session, which Import Chat would offer as a chat, and a
server that ends during the run leaves the copy behind. The side chat store
keeps a record for both, in `side_chats.sqlite3`, reached as
`SIDE_QUESTIONS.synced.store`:

- `record_copy(backend, copy_id, cwd)` before the copy exists. `cwd` is the
  chat's directory, which a CLI needs to find a session.
- `forget_copy(backend, copy_id)` once nothing of the copy is left on disk.
- `provider_thread_ids()` returns the recorded copy ids of every backend
  together with the Codex fork ids. A backend's Import Chat listing leaves
  these ids out (`local_cursor_session_candidates`, the Antigravity part of
  `local_session_candidates`).
- `recorded_copies(backend)` returns `(copy_id, cwd)` for what is still
  recorded. At server start, `remove_leftover_cursor_copies` and
  `remove_leftover_gemini_copies` remove those of Cursor and Antigravity and
  forget them; `lifespan` calls them after the sweep of orphaned provider
  processes.

All but `provider_thread_ids()` run on the event loop's thread, which owns the
store's connection. The Cursor branch of `CopiedSessionSideChat.ask` and
`AntigravitySideChat.ask` are the callers today. Another carrier that copies a session calls `record_copy` and
`forget_copy` with its own backend name, leaves the ids that
`provider_thread_ids()` returns out of its Import Chat listing, and adds the
removal of `recorded_copies(backend)` beside Cursor's at server start.

The removal at start deletes only ids that were recorded, each found by its
id (`cursor_history.session_directory`), never by a pattern in the provider's
storage. The copy that a rewind makes is not recorded: it becomes the chat's
session. Not covered: a copy whose `meta.json` was not written yet when the
server ended, that is, during the store backup and before the CLI started. It
is not a session for Import Chat and stays on disk. Also not covered: a second
server instance of the same user on the same machine reads its own record
only, as for Codex fork ids, so its Import Chat can offer this server's copy
while the copy exists.

### What a new carrier must know

What the interface does not do for a carrier, as the code stands:

- `available()` is not asked for the composer's Side chat. The apps get one
  list per server (`composer` and `usable()`) and no signal per chat; a chat
  that cannot be answered is reported by its first question.
- A second cancellation can interrupt the carrier's own cancel handler: Clear
  right after Stop cancels the task again while the handler awaits. A handler
  that has to finish, such as the end of a process before its files are
  removed, shields that wait and repeats it (`CopiedSessionSideChat.ask`).
- A new carrier can be made for a side conversation while the `close()` of its
  previous carrier still runs: after the idle period and after Clear the
  server does not wait for `close()` before it accepts the next message. A
  Canvas comment thread closes its carrier after every comment in this way.
- `close()` is not told its cause. It cannot tell Clear from the idle period
  or from shutdown.
- "One message at a time" holds per side conversation, not per chat. A chat's
  composer Side chat and each of its Canvas comment threads are side
  conversations of their own, so several carriers of one chat run at the same
  time, and beside a turn of the chat.
- The last branch of `CopiedSessionSideChat.ask` runs the Cursor CLI for every
  backend that is not Claude. A new backend does not reach it, because it has
  its own carrier class.
- Backends are still named in three places outside the map: the side chat
  store reads Codex fork ids under the name `codex`; in the desktop app,
  `SideChatPopover.tsx` keeps the Side chat button on Codex and Claude chats
  when the server lists neither; and the locale text that describes the side
  chat names Codex, Claude, Cursor and Antigravity.

## Canvas comment threads

A comment on a Canvas element, a question or an edit request, is answered in a
side chat of its comment thread. These side chats have their own store, keyed
by the thread, and the chat itself gets no turn. Every comment is answered by
a new copy of the chat as it stands. Nothing is kept on the provider's side
between a thread's comments: Claude's side question replays the thread's
earlier exchanges natively, and the others receive them with the comment.
Deleting the thread stops its running answer.
The answer comes from the carrier of the chat's backend, see "Carriers" above.

An edit request changes the Canvas file and runs the canvas check; its short
summary is the thread's reply. The chat's own conversation does not record the
edit.

What runs at the same time:

- The questions of one chat run in parallel, with each other and with a turn
  of the chat. A thread takes one comment at a time.
- The edit requests on one Canvas run one after another; edit requests on
  different Canvases run in parallel. Without this order, two copies that
  changed one Canvas file at the same time both reported their change, and
  the file held only one.
- Known limit: an edit in a side chat and a turn of the chat can both write
  the same Canvas file at the same time. Nothing orders them.
- A rewind restores the Canvas of the turn that is kept, including when a side
  chat changed the file after that turn.

Per provider:

- Codex: an ephemeral native fork for both kinds of comment. A custom chat
  keeps the endpoint and credential revision it was created with, even after
  changing or removing the default endpoint. Model discovery for that chat
  uses `session_id`. A missing revision is an error, not a switch to the
  ordinary account. Rust runs questions read-only. Edits use the chat's
  approval policy and sandbox. On Python an approval that the chat's settings require
  appears among the chat's pending approvals and is answered there. The
  comment waits for it up to an hour; while an edit request waits, the Canvas's
  later edit requests wait behind it.
- Claude: a plain question uses `/btw`, which has no tools. A question with a
  model or effort override needs a one-run CLI fork because `/btw` uses the
  parent connection's settings. The fork has no tools unless the question
  attaches files, in which case only `Read` is enabled. An edit request uses
  a CLI fork only when the chat has full access. Both kinds of fork require
  `--no-session-persistence`; they leave the parent transcript unchanged.
- Cursor: a copy of the native session that the CLI resumes and that is
  deleted once its answer returns. A question's copy has no write tools. An
  edit request's copy has the chat's permissions. In a mode that needs
  approval, nobody can approve in the copy: the edit is not applied, and the
  reply says so if the CLI says so.
- Antigravity (Gemini chats): `agy acp` resumes a temporary conversation
  copy. Questions can read and run commands as described under "The carriers
  today". Edits require Full access or Accept edits. Accept edits still
  declines requests that require separate approval. The copy uses the chat's
  upload directory and the selected model's supported thinking levels.
- OpenCode (Canvas only): export the native parent, verify its ID and working
  directory, and import it into a private temporary database. Run `--fork`
  there with the message's model, variant and `--file` attachments. The CLI
  must support `OPENCODE_DB` and report the requested database via `db path`.
  The temporary database is removed even if cancellation precedes the first
  stream event. Ask allows read tools and grants access to the chat's Canvas
  directory outside the workspace. Plan cannot edit. Full access includes the
  Canvas directory; OpenCode settings preserves the operator's native policy.

Python reads the edit target from the server-built first line before adding
history and attachments. Rust passes the mode and resolved Canvas file to the
carrier separately. Neither takes a file path from the selected element's HTML.

The server announces each change of a thread with a `canvas_comments_updated`
packet on the chat's stream, including the end of an answer. Desktop and
mobile coalesce notices and read the threads again. Both show the latest
action while the reply runs; the full list and tool outputs expand
independently. When an edit ends they check the Canvas revision and reload
a changed file.

On Python a plain comment can start a turn in the chat when the client does
not send `side_chat`, the chat has no native conversation yet, Claude cannot
take the comment as a side question, or Claude or Antigravity cannot edit
without approval. A Plan-mode OpenCode edit is rejected.

### Per-message options for Ask and Edit

`GET /api/health` advertises `capabilities.canvas_v1.comment_options: true`.
Both clients use the main composer's model list for the current backend,
including its locked choices. New comments and follow-ups each start with
the chat's selection and no attachments. Against an older server, clients
still send text but do not offer options that the server would ignore.

With `side_chat: true`, both `POST /api/sessions/{session}/canvases/{name}/comments`
and `POST /api/sessions/{session}/canvases/{name}/comments/{thread}/messages`
accept these optional fields:

- `model: string | null` selects an unlocked model from the parent backend's
  normal picker. A custom Codex endpoint keeps its binding and normal manual
  model ID rules. Omit the key to inherit the parent selection; `null` or an
  empty string selects the server default, even if the parent has an explicit model.
- `effort: string | null` selects a supported level. When changing models,
  send the main picker's `runtimeEffortAfterModelChange` result. An omitted
  effort inherits the parent's setting only if the model selection is unchanged.
  Otherwise it defaults, as does an explicit `null` or empty string.
- `file_ids: string[]` names up to 20 existing uploads from this session,
  before deduplication. First occurrence wins. `body` may be empty or omitted
  with at least one attachment. Send IDs only, never paths or file records.

The create, reply and list responses preserve the supplied selections on each
message (empty selections become `null`). A supplied `file_ids` is saved in
deduplicated order with `files`, a snapshot of `id`, `filename`, `size`,
`content_type` and `created_at` only. The carrier receives the resolved
runtime for this message and the validated attachment IDs. File delivery
uses the side-chat mechanism below; later exchanges include the earlier
filenames, not the files themselves. The uploads belong to the session, but
are not attached to a parent turn, another thread or the next message.

Invalid selections, malformed IDs, client-provided file records or paths,
and options without `side_chat: true` return 400. Missing and foreign uploads
return 404 in Python and 400 in Rust. An option-bearing comment never falls
back to a main turn. Python returns 409 before admission when the native
conversation, mode or permissions do not support the request. Rust rejects
read-only edits before storing a message and checks the binding, edit
permission and uploads again after waiting for the Canvas lock. A failure
after admission appears in the stored reply.

## Attachments, rewind, and attaching side messages to main chat

Synced side chats advertise `side_questions.attachments: true` and
`side_questions.rewind: true` in `/api/health`.

### Attachments (`file_ids`)

- `POST /api/sessions/{session}/side-chat` accepts an optional `file_ids` list
  (up to `20` uploaded session file IDs owned by the same chat). Either
  `question` or `file_ids` must be non-empty.
- Stored side exchanges persist `file_ids` and expose resolved public `files`
  metadata on `GET /api/sessions/{session}/side-chat` snapshots.
- Per-provider delivery:
  - **Codex:** image attachments are passed natively to the forked thread's
    `turn/start` input as `{ "type": "localImage", "path": ... }` items, while
    non-image files are referenced by their session-owned path in the prompt.
  - **Claude:** plain-text exchanges use native `/btw` (`side_question` control
    without tools). Exchanges that carry `file_ids` run a one-shot read-only
    fork of the parent Claude session (`--resume <parent> --fork-session
    --no-session-persistence --tools Read`) with the chat's isolated runner
    environment (preserving `CLAUDE_CODE_OAUTH_TOKEN` while keeping
    `AGENTSDOCK_*`, `CLAUDECODE`, `CLAUDE_CODE_ENTRYPOINT`, and `TMUX`
    stripped), streaming `Read` tool steps and leaving the parent transcript
    untouched.
  - **Cursor and Antigravity (Gemini):** attached files are referenced via
    their session-owned paths in the prompt on the read-only session copy.

### Rewind (`POST /api/sessions/{session}/side-chat/rewind`)

- Accepts `{ side_chat_id, to_request_id, expected_revision? }` and truncates
  the side conversation to the exchanges before `to_request_id`.
- Provider rewind runs before mutating SQLite so a failure leaves stored state
  unchanged:
  - **Codex:** each completed turn stores its private `_codex_turn_id`
    (stripped from public snapshots). Rewinding to a non-empty prefix forks the
    saved durable side thread at the last surviving turn (`thread/fork` with
    `lastTurnId`), updates the stored durable side thread pointer, and clears
    any inherited goal. Rewinding before the first turn resets provider state so
    the next question forks fresh from the parent thread.
  - **Claude, Cursor, and Antigravity:** these carriers replay the stored
    surviving exchanges directly, so truncating the stored exchange list
    rewinds the side context for subsequent follow-ups.

### Attaching side chat messages to the main chat

- Clients (Desktop and Mobile) support attaching either the full side chat, a
  single user/assistant message, or a user-selected subset of messages to the
  parent chat's composer attachment shelf without mutating the side chat.
- Text selections are formatted chronologically as Markdown
  (`side-chat-YYYYMMDD-HHMMSS.md` or `side-chat-excerpt-YYYYMMDD-HHMMSS.md`)
  and uploaded to the session's existing `/api/sessions/{session}/files`
  endpoint; any existing session files attached to selected user messages are
  carried directly by file ID (skipping empty Markdown upload when only
  attachment-only user messages are selected).

