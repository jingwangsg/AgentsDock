# Public development log

## 2026-11-29 — Cursor chats show their sub-agents

- A Cursor turn that started sub-agents with the Cursor CLI's `task` tool showed "Working…" and a collapsed trace until the sub-agents returned, with no sign that they were running or what they did; in the reported case that lasted 32 minutes. The CLI's `stream-json` output names a sub-agent when its `task` call starts and when it returns, and nothing in between (measured with CLI 2026.11.22: no stream line for 56 s while two sub-agents ran).
- Desktop and Android now show a Cursor chat's sub-agents the way a Claude chat shows its subagents. The live strip of the running turn counts and names them ("Working for 54s · 2 subagents running (…)"). Each row shows the sub-agent's description, type, state (running, completed, failed, stopped), elapsed time and its latest step; after it ends, its answer. Opening a row lists its steps with their times. The desktop Inspector lists them too.
- Server: `GET /api/sessions/{id}/subagents` returns one record per `task` call of a Cursor chat. Name, state and times come from the chat's own tool and turn-end events. The steps and the answer are read from the transcript the CLI keeps for each sub-agent in its local store: for each tool call the tool's name with its description, search pattern or path. Prompts, commands, tool output and the sub-agent's other text are not returned. No event is added to the chat.
- Limits that come from the CLI: it writes a step to the transcript once the step's tool calls have returned, so the latest step shown is the last finished one, not a tool that is still running. The transcript carries no times; a step gets the time at which the server first read it, within the 5-second poll while a chat is open.
- Stop and Send now are unchanged. The CLI runs every sub-agent inside the turn's own process and takes no message while a turn runs (it reads its prompt until the input closes, then starts), so both end the sub-agents with the turn; their rows then show "stopped". A message sent without Send now waits in the queue and interrupts nothing. Measured: a later turn can continue a stopped sub-agent with the `task` tool's `resume` parameter when it is given the sub-agent's id, which the row's log shows as "Provider"; the stopped tool call is run again. AgentsDock does not do this by itself.
- Versions: a new app with an older server shows the rows from the `task` events alone: description, state and elapsed time, without steps and answers. An older app with a new server shows what it showed before. Turns from before the update get their rows too, with steps and answers while the CLI's store still holds them.
- Tests fail on the previous code and pass with the change: the server's record for running, completed, failed, stopped, background and resumed sub-agents against a store laid out as the CLI's; the desktop and Android parsers, the desktop rows, Inspector section and snapshot refresh, and the Android strip, rows and poll.
- Checked in the built desktop app (hidden window) against an isolated server from this branch, with real turns of Cursor CLI 2026.11.22 sent from the app's composer: two sub-agents showed as running within 5 s of their start, each with its latest step and elapsed time, and the strip named both; each row changed to completed with its answer when its sub-agent returned; after closing and reopening the app the turn showed "2 subagents · 2 completed" and the rows' logs. Stop pressed in the app while two sub-agents ran a 90-second command ended the turn within a second: no process of the turn was left, the files the sub-agents were to write did not appear, and the rows showed "stopped". On the Android emulator, with the installed build 103 carrying this change's JavaScript and the same isolated server: while a turn's two sub-agents ran, the strip read "Working… · 2 subagents running (…)" and each row showed its type, elapsed time and latest step; after the turn the rows folded to "2 subagents · 2 completed" and opened to each answer; a stopped turn showed "2 subagents · 2 stopped". The turns were started and stopped through the server, not typed on the phone.
- Availability: source only. Steps and answers need an AgentsServer update.

## 2026-11-29 — A CLI check that gets no answer no longer reports the CLI as incompatible

- Before a Cursor turn starts, the server runs four commands of the Cursor CLI (`--help`, `about`, `--version`, `status`) when its last check is older than 60 s, each with a 6-second limit. On a host under heavy load one of them did not answer in time (measured: `--help` took 4.4 to 5 s at load averages between 56 and 178 on 10 cores, and `about` exceeded 6 s). The server read a `--help` without an answer as a CLI that has none of the required flags: "Cursor CLI … is installed but is incompatible … Missing required flags:" followed by all ten. It stored that for 60 s and refused every Cursor turn in that time. `about`, `--version` and `status` without an answer ended the same way with other texts.
- A probe command that times out or cannot be started now counts as no answer. The earlier result stays. A ready Cursor or OpenCode result stays only while the executable it was checked on is the same file (inode, size, modification time), so a turn still runs only a binary whose check passed. With no earlier result, or after the file changed, the status is "unknown" and the message says what happened, for example "Cursor could not be checked: `cursor-agent` did not answer within 6 seconds. No result was read from the CLI; the check runs again on the next attempt." Turns are refused in that state, because the Cursor and OpenCode runners depend on flags that decide permissions. The result is not stored, so the next send, queue retry or Recheck asks the CLI again. A CLI that answers and lacks required flags is reported as incompatible, as before.
- OpenCode, whose check runs before every turn, follows the same rule. The `--version` step that Claude and Codex share with Cursor keeps their earlier result when it times out. Not changed: a `codex login status` that times out still marks Codex unavailable for up to 60 s, and the 6-second limit stays (four commands at 6 s fit the 25-second runtime refresh; a longer limit or a retry would delay a turn's start by the same amount).
- Two launcher names that resolve to one file (the official Cursor install links `cursor-agent` and `agent` to the same file) are now checked once per check instead of twice, so a command without an answer costs one limit, not two. When an older CLI stands in front of the one in use and the one in use does not answer, the result is "no answer" as above, not the older CLI's "incompatible".
- A queued message that could not start showed the server's reason as a raw Python dict in its "Turn Deferred" card. The card now shows the sentence: the reason and, when there is one, what to do.
- What happened to a queued message in that minute: Send now stopped the running turn ("You stopped after …"), the message was refused by the failed check and went back to the queue. The phone shows "The server did not start this queued message" when Send now answers "ok" and the message is still queued; a second Send now within 2 minutes gets that answer, because the server returns the first one's stored result. The server did try again by itself, 60 s after the refusal and at a client's status poll (at most once per 15 s), but every attempt within 60 s was refused from the stored result. Because a check without an answer is no longer stored, the first attempt after the CLI answers starts the message. The second Send now still returns the stored success; that is not changed here.
- Checked against an isolated server with the real Cursor CLI behind a wrapper that stalls chosen commands. Before: the first check without an answer gave the "incompatible" text with ten missing flags, and a message promoted by Send now got the dict card and started 64 s and 80 s after the refusal in two runs. After: with a passed check, a Send now while all four commands stalled started the message 6 s later, without a card; a first check without an answer gave status "unknown" with the text above; a message deferred after the wrapper file had changed, while `--help` stalled, got one card with the sentence and started by itself 8 s after the stall ended with a client polling, and 62 s after the refusal with no client; a `--help` that lists only two of the flags was reported as incompatible with the eight missing ones.
- Looked at once in the built desktop app with a hidden window, on one chat with a queued message: with the previous server code it showed the dict card and the notice "Cursor is unavailable. Cursor CLI … is installed but is incompatible …"; with this change it showed the sentence in the card and "Cursor is unavailable. Cursor could not be checked: …" in the notice. When the stall ended the message started 2 s later without a click, the card went away, and the notice cleared at the app's next refresh. Not run: the Android and iOS apps, OpenCode with a real CLI, and the Claude and Codex `--version` step with a real CLI (tests only).
- Tests reproduce each case and fail on the previous code: no answer after a passed check (each of the four Cursor commands, both OpenCode commands, and OpenCode's check at admission), no answer with no earlier result, a changed binary, the `--version` step of Claude and Codex, the card's text, and a deferred message that starts at the next attempt.
- Availability: source only. Needs an AgentsServer update; the apps are unchanged.

## 2026-11-29 — Stop ends a Claude turn and leaves its background agents running

- In a Claude chat, Stop on a working turn also ended the background agents that turn had started, and its background shells. Claude Code's Esc ends the turn and leaves both running. Measured with Claude Code 2.1.332 and Agent SDK 0.2.130: in the terminal, Esc during a foreground command left a background agent and a background shell running, a new message was answered while they ran, and each completion was reported and woke the model; an agent is stopped on its own from the task list.
- Two steps ended them. The SDK's plain interrupt makes the CLI end the turn's background agents at once, because the CLI assumes an SDK host has no stop for a single task. The server then closed the chat's CLI process after an interrupted turn that still had tasks, which ended the shells as well. The interrupt now carries `spare_background_tasks`, which the CLI reads for each request, and the server keeps the process: the turn ends as stopped, the agents and shells go on, the next turn runs on the same process, and their completion wakes the model inside it. A CLI that does not read the field ends the agents as before and keeps the shells.
- A second Stop on the idle chat no longer ends them. A Stop that reached the server in the moment the model's answer arrived could leave the run open until a timeout closed the process; the run now ends with that answer.
- An agent that finishes while no turn is open is now recorded as finished in the chat's subagent rows; before, a run released by Stop or by a queued message left such a row at "running". The model's own reply to that completion appears when the chat is next opened, as before. A run that takes over a shell from an earlier run no longer adds a "Claude background task" row for it.
- To stop one agent or shell: the header chip of a Claude chat, now "Background agents and shells" in the desktop and mobile apps, lists what the chat's process still runs, each with Stop (the CLI's `stop_task`). It needs a server with this change; against an older server the chip lists shells only, without Stop, as before. In both apps a stopped turn's background agents stay "running" in its subagent rows until their own end is reported; the apps now also read an end that the CLI reports only as a task update, which is how an agent stopped on its own can end.
- A context-usage refresh that failed, timed out or was cancelled (for example by leaving the chat) reset the chat's idle Claude process, and with it every background agent and shell; after Stop such a process is the normal state. The process is now kept while it runs background tasks, and the request says so; the same holds for the sample taken at the end of a turn. With a real CLI: before, a timed-out refresh after Stop ended the agent; now the agent kept running and could still be stopped on its own.
- Not changed: Send now and a message that joins the running turn already left background agents and shells running. Send now on a message that cannot join the turn still waits for the turn's end while background tasks run. Deleting or rewinding a chat, and a server restart, still end its agents; a restart or managed update still counts them as provider background work, and a changed directory or permission mode is still refused while they run. A turn on the one-shot `claude -p` transport (a client that does not advertise the interactive Claude capability) still ends with its process on Stop, and its background work with it. Codex and Cursor chats are unchanged.
- Checked with Claude Code 2.1.332 against an isolated server, with real turns on a small model: a turn started one background agent and one background shell and then ran a long foreground command. With the previous code, Stop ended the agent at once and the shell with the process, and the next message ran on a new process and was told the agent had been stopped. With this change both kept running, the next message ran on the same process, and both finished later and wrote their files; a second Stop on the idle chat changed nothing; Stop on the agent's entry ended only the agent. In the built desktop app with a hidden window: after Stop the turn showed "You stopped after …" with "1 subagent · 1 running" and the header chip "Background agents and shells: 2 running"; Stop on the agent's entry, after its confirmation, ended it and the row showed "1 stopped"; after another Stop with no further message the row changed to "1 completed" when the agent finished, and the model's reply to it appeared after the chat was reopened.
- Tests reproduce each changed behaviour; the server tests were also run against the previous server code and fail there. Not exercised: the mobile app on a device (its parser and its chip are covered by tests), a CLI that does not read the new field, and a server restart or managed update while agents run.
- Availability: source only. Needs an AgentsServer update and apps built from this change.

## 2026-11-29 — Cursor thoughts stored by an older server stay in the reasoning trace; an interruption keeps the phone's rows in place

- Both apps, Cursor chats: an AgentsServer from before 2026-11-28 stored each thought of a Cursor model as `commentary`, which the apps lay out as the agent's own text. On such a server, and in chats that hold such events, the Android app showed the thoughts of a running turn as text under the "Reasoning trace" card and, after Stop or Send now, as one message above the card; the desktop app showed them as text inside the turn's activity and kept that text after an interruption. Both apps now read `commentary` without a `backend`, in a turn that Cursor ran, as a thought. The turn's own start, process and end events name its backend, so a chat that was switched to or from another backend is read turn by turn (Codex and OpenCode write their public commentary without a `backend` too, and it stays text); the chat's current backend stands in for a turn whose start and end are not among the loaded events. The thought is counted and previewed in the collapsed card, listed as a thinking summary when the card is opened, also in a loaded activity page, and never laid out as text. The answer is not affected: it is stored as `assistant_text`, which the rule does not read.
- Server: the notice of a Cursor provider retry ("RESOURCE_EXHAUSTED ... The turn is retried in ..."), the server's only own `commentary` in a Cursor turn, now carries `backend: "cursor"`, which keeps it as text in the apps. A server between 2026-11-28 and this change writes the notice without that field, and the updated apps then show it inside the reasoning trace until the server is updated.
- Android app, all backends: text shown live under a turn's trace card (a Codex progress update, Claude's text between tool calls) moved above the card when the turn was stopped, and was folded into the card when a message was delivered into the working turn (Send now in a Claude chat, a Codex goal steer). It now stays under the card in both cases, as in the desktop app. A part of a turn that had already answered keeps its updates folded, and a completed turn folds them as before. The text kept at a delivered message also survives a reload and an older history page: the server's timeline pages and the phone's history filter now keep the commentary of a part that a delivered message ended before it answered, as they did after a stop. The desktop app showed that text only until the next reload and shows it after a reload as well, once the server is updated.
- Android app: a search hit on an early thought of a running Cursor turn of an older server ended in "The matching message is no longer available in this chat.", because the search window was not read by the chat's backend. An activity page loaded before the chat's backend was known stayed read as text, and rows projected for a history window were reused after the backend changed. All three now follow the backend.
- Not changed, measured by replaying each backend's stored event shapes through both apps' timeline code at the same cuts (running, interrupted by Stop, interrupted by Send now, settled): a Cursor thought stored by a current server (no phase), an Antigravity thought (`phase: "summary"`, also a partial one kept at an interruption) and a Claude thinking block were trace content at every cut, and no row changed place. The desktop keeps relabelling an activity from "You stopped after" to "Worked for" when Send now starts the next turn.
- Checked against an isolated server from this branch with invented chats, in the built desktop app with a hidden window and in the Android app on the emulator (build 103 with this branch's JavaScript, not built with Gradle). A running Cursor turn in the older server's event shape, fed through the server: the desktop listed each thought as one line of the running activity and the phone showed the count and a preview in the collapsed card; after Send now the turn's card kept its place and no thought became text. A real Cursor CLI turn showed the same while it ran and after Stop in both apps. Claude on the phone: after Stop and after a delivered message the text between tool calls stayed under its trace card. Antigravity was checked with stored events only (the isolated server had no credential for its CLI). Not run: iOS.
- Checked for the turn-by-turn rule and the kept text, against an isolated server with invented chats, in the built desktop app with a hidden window and in the Android app on a spare emulator (build 103 with this branch's JavaScript): a stopped Codex turn kept its two updates as text in a chat that is a Cursor chat now, while an older server's Cursor turn in the same chat, and in a chat that is a Claude chat now, showed its thoughts only in the trace. In a 199-event Claude chat the five texts of the part before a delivered message were laid out after the desktop app started and after a window reload, and on the phone after the app was stopped and started again; the server's page for the desktop's own request held one of the five before the change and all five after. Not run in the apps: the phone's search jump and older history page (tests only), a delivered message from a real Claude CLI.
- Tests fail on the previous code for the older server's Cursor events (both apps, including a loaded activity page), the phone's row order after Stop and after a delivered message, the notice's field, a Codex turn in a chat that is a Cursor chat now and a Cursor turn in a chat that is a Claude chat now (both apps), a thought that the older server stamped before the text item it follows (desktop), the search jump, the page loaded before the backend is known, and the kept text in the server's page and the phone's history filter; the same tests pin the unchanged cases for Cursor on a current server, Antigravity, Claude and Codex.
- Limits: a turn whose start and end are outside the loaded events is read by the chat's current backend. The phone shows at most the last 20 live updates of a running turn and all of them after an interruption. In an older history page the phone keeps one trace anchor per run, so a part before a delivered message can show its kept text without a trace card.
- Availability: source only. The notice's field and the text kept after a reload need an AgentsServer update.

## 2026-11-29 — A Cursor turn that waits for its own work is not ended as idle; a silent Cursor process is continued; a failed first turn keeps its conversation

- A Cursor turn ended with "Cursor produced no output for 900 seconds." and "Agent turn failed with exit code 143" while its sub-agents were still working, and the sub-agents were ended with it. The Cursor CLI (2026.11.22) prints one line when a tool call starts and one when it ends, and nothing in between; this was measured for a sub-agent, a shell command and a wait for a background command. The server's idle limit counted that time as silence. The limit now does not run while a tool call that the CLI started is open, for every tool, and no idle warning is recorded in that time. The absolute turn limit (6 hours over all processes of a turn) and Stop bound such a call. A shell call also ends at its own timeout; a sub-agent has no limit of its own.
- The same now holds for work that a call left running in the background: a command started there, a command moved there when it outlived its timeout, a sub-agent started there. The call ends at once and its result names the work. The CLI then stays alive and prints nothing until the work ends, also after the model has stopped calling tools, and reports the end in one line under the same name. Before, the idle limit ended the CLI after 900 seconds of that, and the background work with it. Such work now counts until the CLI reports its end, in that line or in the result of a call that waited for it. A turn whose background command never ends, a development server for example, therefore stays open until Stop or the absolute limit; before, it failed after 900 seconds.
- When the idle limit does end a Cursor process (no tool call open, no background work running and no output for 900 seconds), the turn no longer fails. The server starts the CLI again in the same turn, on the same Cursor conversation with the prompt `go on` when the conversation already holds the user's prompt, and adds a notice to the turn: "Cursor produced no output for 900 seconds while no tool call was running, and its process was ended. The turn continues automatically in a new process. This is continue 1 of at most 3 in a row without progress." After 3 continues in a row that produced no tool call and no text the turn fails, and its error ends with "The turn had already been continued automatically 3 times in a row without progress." A retry after RESOURCE_EXHAUSTED allows 8 in a row; a continue has already cost the whole limit, so 3 allow one hour of silence in all. Stop, Send now and a server shutdown act on such a turn as on one that waits for a retry.
- In two runs with the real CLI the model that was resumed with `go on` found out by itself what the ended process had left unfinished: it started an interrupted sub-agent again, and it read the record of an ended background command and started the command again. The prompt therefore stays `go on` alone.
- A chat whose first turn did not end normally lost its Cursor conversation: the next message began a new conversation that knew nothing of the first turn. The chat was bound to its conversation only by a successful turn, or by a turn that ended with RESOURCE_EXHAUSTED. A first turn that ends in any other way (an error, a timeout, a CLI crash, Stop) now binds the chat as well, once the CLI has saved a conversation for the chat's working directory, and the next message resumes it. The conversation holds what the CLI had stored by then: a tool result from the last moment before a crash can be missing. The working directory is looked up with symbolic links resolved, as the CLI files it. A chat stays unbound when the CLI saved no conversation, for a scheduled standalone run, and when a retry within the turn begins another conversation. A first prompt that the provider refuses every time now stays in the chat's conversation; a rewind to that message makes the next turn start a new conversation. Chats that lost a conversation before this change are not repaired: the chat stays unbound or bound to the newer conversation, and the earlier one remains in the CLI's store.
- After a reconnect the CLI repeats the start line of every tool call of the step it resumes, also of calls that have ended (reproduced by stalling the CLI's connection for 75 seconds). The server opened such a call again: at the end of the run it recorded a second, failed result for the call ("Cursor tool did not emit a completion event.") and failed a turn that was otherwise complete with "Cursor completed with unfinished tool calls." A repeated start line no longer opens a call that has ended.
- Not changed: an OpenCode chat has the same 900-second idle limit without these rules. A Cursor turn that ends at the startup limit, the absolute limit or the stream ceiling, or whose CLI exits with an error other than RESOURCE_EXHAUSTED, still fails. Background work that ends while the model is still working, and that no call waited for, is reported by the CLI only when the model stops calling tools; until then it still counts as running.
- Tests reproduce each case and fail on the code before it: a process silent for four idle limits while a sub-agent call is open; a process silent while background work runs, in its three forms; a start line repeated for an ended call; a silent process with no call open that is continued and then ends normally; three continues in a row followed by the failure; Stop at a continue; a first turn that ends with a crash, a provider error, an unreadable stream or Stop, followed by a message that resumes its conversation. One more test pins that background work whose end the CLI reported no longer holds the idle limit. Run: the Cursor runner's test module and the modules for the Cursor stream parser, Cursor goals, the process guard, rewind, local import and the mailbox runtime (347 tests).
- Checked against an isolated server with the real Cursor CLI and the idle limit set to 30 seconds. Sub-agent: on the previous code a turn whose sub-agent ran a 75-second command got the idle warning after 15 seconds and failed after 30; on this code the same turn waited 85 seconds without a warning and ended normally. Background work: a command of 100 seconds started in the background, and a sub-agent of 100 seconds started in the background, each ran to its end while the CLI was silent for more than 100 seconds, and the turn ended normally; before this rule the command was ended after 30 seconds. Continue: a CLI process frozen after its first tool call was ended after 30 seconds; the notice was added, the new process resumed the conversation and the turn ended normally; a stand-in executable that stays silent was continued 3 times and then failed with the message above. First turn: the CLI was ended with SIGKILL 10 seconds into a command of a new chat's first turn; before, the next message began a new conversation and the model did not know the file read in the first turn; now the next message resumed the conversation and the model answered from that file without a tool. The same after Stop in a first turn, and with a working directory reached through a symbolic link. Reconnect: with the CLI's connection stalled for 75 seconds after one of two sub-agents had ended, the previous code failed the finished turn with "Cursor completed with unfinished tool calls."; this code ended it normally. In the built desktop app (build 162, hidden window) the continued turn showed the notice in its activity and no error card; the turn that used up its continues showed the three notices and the two error cards with the message above.
- Not checked: the phone apps, which get the same event types as for a RESOURCE_EXHAUSTED retry; the notice while its turn was still running in the app; what the apps show while a turn waits for background work; Send now, a queued message, rewind and a server shutdown at a continue, which take the retry's existing paths and are covered by its tests; background work in a CLI other than 2026.11.22.
- Availability: source only. Needs an AgentsServer update; no app update.

## 2026-11-29 — The phone renders up to 400 formulas per message instead of 32

- Android and iOS apps: a message rendered its first 32 formulas and showed every later one as TeX source (`$x$`), while bold text and lists in the same message were rendered. The count is per Markdown text (a message, a side chat answer, a Markdown file preview), and display formulas are counted first. The limit is now 400. Past it a formula is still shown as its TeX source, and a line under the text says so: "Formulas after the first 400 are shown as TeX source." No text is lost and copying is unchanged. The desktop app, the shared chat page and Canvas render formulas with KaTeX and have no such limit.
- A limit stays because each formula is drawn as its own SVG, and a Markdown file preview mounts the whole file at once. Measured in the Android app on the emulator (release bundle with timing logs, host load 3 to 8), from the start of a message's rendering to the second frame after it, old limit against no limit: a message with 50 formulas 93 to 128 ms against 145 to 184 ms; 150 formulas 131 to 196 ms against 343 to 448 ms; 400 formulas after "Show full text" 140 ms against 834 to 1,114 ms, with one frame of 217 to 472 ms. That is about 2 ms and 18 native views per formula. With the 400-formula message expanded the app held 671 to 701 MB and 8,156 views, against 501 MB and 1,572 views. Scrolling through ten messages of 60 to 150 formulas kept its frame times: median 27 to 28 ms against 25 to 26 ms, 95th percentile 48 to 53 ms against 44 to 46 ms.
- The cache of converted formulas holds 1,024 entries instead of 128; its limit of 4,000,000 characters is unchanged. With every formula rendered, scrolling back through those ten messages converted 24 to 60 formulas again per message (19% of the rendering time); with the old limit none.
- Tests fail on the previous code: a message with 150 formulas in bold list items and display blocks gives 150 formula tokens and no source text; the limit is 400, and past it inline and display formulas keep their source under the notice. A further test fails when the cache is smaller than the limit. Checked in the Android app on the emulator against an isolated server with synthetic chats (build 103 with this branch's JavaScript, not built with Gradle): messages with 47, 50 and 150 formulas showed every formula where build 103 showed source after the 32nd; a message with 450 formulas showed the first 400 as formulas, the last 50 as source and the notice below them; collapsing, expanding again and switching chats kept the result. Not run: iOS, a physical phone.
- Availability: source only.

## 2026-11-29 — Cursor chats keep the server's HOME and PATH when a login shell's start-up files replace them

- On a machine whose image sets its own environment in the login shell's start-up files, every shell command of a Cursor chat ended with "Hook blocked": the user's hook was looked for under the image's home directory, where it does not exist. A command that was not blocked ran with the image's home and without the directories of the server's PATH; the Cursor CLI was not found by its name. Claude and Codex chats on the same server were not blocked.
- Cause: the Cursor CLI (2026.11.22) takes the state of its shells from an interactive login shell (`-ilc`) and runs every tool command and every hook with that state. A start-up file that sets HOME and PATH there replaced what the server had passed to the CLI.
- The server now starts the Cursor CLI with `SHELL` naming a stand-in for the shell the CLI would have run (zsh or bash). The stand-in runs that shell with its start-up files as before, then sets HOME back to the server's value and appends to PATH the server's entries that the start-up files left out. The order the start-up files give PATH is kept, so a command name resolves to the same program as before, and the variables the files add stay. This covers a chat's turns (retried, goal, scheduled and helper runs included), its side questions and its Canvas edit requests. The stand-in is one file per kind of shell in the server's state directory, written when it is missing or differs; no file is written per run and none is left by a run. The CLI is started as before where neither zsh nor bash is found, where `SHELL` names a shell that is no executable file on the machine, where the state directory's path contains the other shell's name, or where the file cannot be written or executed.
- Checked on an image of that kind with one Cursor turn and one side question through an isolated server, in a scratch workspace with a hook of its own. Before: the command and the hook saw the image's home, and the CLI was not found by name. After: both saw the server's home, and the CLI was found. On a Mac a command that prints HOME, SHELL and PATH gave the same output with and without the stand-in, for zsh and for bash. Tests run both places where the server starts the CLI against a stand-in CLI that starts its shells as the real one does, with a start-up file that replaces HOME and PATH; they fail on the previous code. The desktop and mobile apps were not run: no client changed.
- Limits: on such an image the login shell reads the user's own start-up files from the image's home, so what the files under the server's home would add is missing unless the server's PATH has it. The server's entries come after the image's, so a program present in both is taken from the image. Other variables that a start-up file changes are not restored.
- Other backends: Claude Code (2.1.332) runs a command in a plain shell with the PATH of its own process, so its commands keep the server's HOME and PATH. Codex (0.172.0) runs commands through a login shell of the account's shell and takes it neither from `SHELL` nor from PATH, so the stand-in cannot be given to it; a login shell on such an image sets the image's home. Codex is not changed here, and no Codex turn was run on such an image. Antigravity (1.5.19) runs a command with `bash -c`; one turn on such an image saw the server's HOME and PATH. OpenCode was not measured.
- Availability: source only. Needs an AgentsServer update.

## 2026-11-29 — Editing an earlier turn works in a chat that exchanges agent mail

- Editing an earlier turn was refused with "Turns after that point carry cross-chat or secure-peer identity and cannot be rewound." whenever a removed turn held a row of agent mail (a message sent, received or read through the chat inbox). The rewind that follows Restore checkpoint was refused the same way. In a chat whose agent exchanges mail with other chats this was nearly every earlier turn, on every backend. The rule is older than the inbox. It protects deliveries that run as a turn of the target chat, whose records are settled from that chat's rows. The inbox keeps its own ledger and never reads the timeline, so its rows no longer refuse a rewind.
- The inbox is not rewound, as the commands of a removed turn are not undone. Mail that is still unread stays in the inbox, is offered to the agent as before, and its card is recorded again after the rewind marker. Mail the agent read in a removed turn stays read and is not delivered again. The agent's conversation no longer contains it, so the rewind marker now says how many such messages there were: "Agent mail read in the removed turns: N. It stays read and is not delivered again." in the desktop app, and `read_mail_removed` on the `history_rewound` event and in the response. Mail the chat sent in a removed turn stays sent. A mail wake turn among the removed turns is not run again.
- A card that stays keeps its state: a read, cancel, delete or failure receipt among the removed rows is recorded again. A row recorded again is marked, so a later rewind further back does not count the same message a second time. A message whose card a rewind removed gets no later row in that chat, also after a server restart and for a receipt from another server. Each row carries the whole message: in the desktop's timeline a receipt alone becomes a new sent-message card below the edited turn, and in the phone's a separate status row.
- Still refused, now with a message that names them: turns that hold a direct cross-chat delivery, an ask/wait exchange or a Team Network delivery. Startup recovery settles an unsettled one from the target chat's rows. Without them a direct delivery is submitted again, and an exchange leg or a Team Network delivery is recorded as failed. Restore checkpoint now answers this refusal before it changes a file; before, it restored the files and the rewind that followed was refused.
- A rewind whose request is cancelled after the rows were removed now still writes its marker and what follows it. Before, such a request left the rows removed without the marker the apps drop them on, and a queued message that had become one of the removed turns could run again after a restart.
- Tests build each case with the server's own send, read and receipt code on a real mailbox ledger and fail on the previous code, where the rewind is refused: a rewind past received-unread, received-read and sent mail on the Claude, Codex, Cursor and Antigravity rewind paths; the inbox, the wake record and the agent's next read afterwards; a receipt, a receipt from another server and a deletion that arrive later; the startup replay; mail that arrives while the provider is being rewound; a second rewind further back; a request cancelled right after the rows were removed; Restore checkpoint over a delivery, on each backend; the refusals that remain.
- Checked against an isolated server with two paired Cursor chats and the real Cursor CLI. One chat mailed the other, whose wake turn read the message; a second message arrived during a running turn, and Stop left it unread. On the previous code the rewind request for this state answered 409 with the message above. On this code it answered 200 (`cursor_fork`, `read_mail_removed: 1`): the unread message was still in the inbox and its card followed the marker, the edited message ran on the copied conversation, and after a server restart the timeline, inbox and ledger were unchanged and no wake started. The agent then read the unread message in an ordinary turn. After the sending chat was rewound past the mail it had sent, that read added no row to it. In the built desktop app (hidden window, real transport), Edit this turn on a later message sent the rewind; the marker showed the count, the card that stayed showed "Read by agent", and the edited message ran. The first send after that rewind was refused by the server's Cursor sign-in check while the machine was under heavy load (503); the composer kept the text, and it was sent after Recheck. Checked again on the final tree, through the endpoint: a third message was read by a wake turn; a rewind to that wake turn kept the card and recorded its read receipt again (count 1); a rewind further back removed the card and counted 0; a restart changed nothing. And once more after the last two changes, in a chat whose directory is a Git repository: Restore checkpoint through its route, over turns that held mail rows, put the file back, the rewind that followed answered 200 (`read_mail_removed: 1`), the edited message ran, and a restart changed nothing.
- Not checked with a real CLI: Claude, Codex and Antigravity chats; tests cover their rewind paths with mail rows. The phone app was not changed or run: its rewind marker shows no count.
- Availability: source only. The fix needs an AgentsServer update; the count needs the desktop update.

## 2026-11-29 — A Cursor goal's waiting state clears when its queued turn is removed or paused; the phone hides Cursor goal events

- Desktop app, Cursor chats: after a queued `/goal` turn was removed from the queue, was discarded by the server, or was paused by an explicit Stop, the goal bar stayed in "Starting" or "Clearing" with its buttons disabled until another action refreshed it. The server now clears the waiting state of that queued turn and tells the clients, and the desktop reads the goal again when a queued turn is removed or the queue is paused. The waiting state is kept while the turn is still queued, is being started from the queue, or runs. A goal turn that Stop paused stays in the queue and runs when it is sent again.
- A Cursor goal turn that failed before the Cursor CLI started (no CLI, or the process could not be started) now reports the end of its goal request once, before the chat is free for the next turn. A turn that ended before its runner started, after a Stop had already released the chat, reports it as well.
- Android app: a Cursor goal change that arrived live could split two adjacent scheduled-job cards into separate cards. The event is now hidden on the phone, as it is on the desktop and as Claude and Antigravity goal changes are.
- Chats on other backends take the same steps as before: the server looks for a Cursor goal's waiting state before it takes a lock, and a test pins that no lock is taken when there is none.
- Tests reproduce each case and fail on the previous code (a queued goal turn removed, discarded, paused, promoted at the same moment; a failure before the CLI starts; the three goal events next to job cards on the phone). Checked by tests only: no app was run for this change.
- Availability: source only.

## 2026-11-29 — Uploads close their file after its last read; Antigravity goal changes stop a turn whose CLI is still starting

- An uploaded file could be closed while a read of it was still in progress on another thread: when the window closed, the profile or server was switched or the app quit, and when an upload failed, was stopped or got the server's answer before the whole file was sent. A file opened in the meantime could get the same descriptor number, and the read still in progress then read from that file, for an upload that had already ended. Every read of an uploaded file now goes through the code that opened it, which closes the file only after the reads in progress have returned and refuses later reads; an upload that ends early also stops reading its file. Team attachments read their files the same way.
- Starting, replacing or clearing an Antigravity goal while the current turn's Antigravity CLI was still starting returned success but left that turn running, so the `/goal` command ran only after it. That turn is now stopped, as for Cursor goals. When the running turn ended first and the queue started the command itself, the request failed with 404 although the command ran; it now succeeds. A command that could not be sent no longer stays queued to run later.
- An Antigravity turn whose last steps failed (saving the conversation, collecting the turn's files) ended without reporting the failure, as a success when nothing had failed before. It now ends as an error with the reason.
- The reason of a failed Antigravity goal request no longer stays shown above the composer after its chat changed backend and back.
- Tests reproduce each case and fail on the previous code: a read held across a teardown while another file is opened, a server that answers before the body was sent, a goal command whose Force Send was deferred or whose turn ended first, a failure in a turn's last steps, and a failed goal request across a backend change. Checked in the built desktop app against an isolated server, with uploads slowed to 256 KiB/s by a local proxy: a 12 MiB upload completed with exactly the file's bytes and its descriptor closed afterwards; reloading the window during a second upload stopped it, the descriptor closed within half a second, nothing was stored, and the logs had no EBADF. Not checked in the app: an early server answer through the real network stack, and the two goal cases, whose timing the tests reproduce directly.
- Availability: source only.

## 2026-11-29 — Antigravity and Cursor chats show their logos in the desktop and Android apps

- An Antigravity chat showed a generic sparkle icon in both apps, and a Cursor chat showed a drawn pointer in the Android app. Every place that draws a backend mark (chat list, composer, the dialogs that list or choose chats and backends) now shows an image for Claude, Codex, Cursor and Antigravity. Both apps hold the same four 48×48 files; a test compares them byte for byte.
- The Antigravity mark is the full-colour icon from Google's press page (antigravity.google/press, "Icon", Full Color, the 540×540 PNG). The whole icon, with its own margin, is scaled to 48×48 with a Lanczos filter and placed on a black rounded square that has the outline of the Cursor mark's square; the arc is not cropped, recoloured or redrawn. A black and a white square were compared in the desktop app in both themes. Black was kept: the icon's opaque pixels have a median contrast ratio of 6.1:1 against black and 3.5:1 against white, where 16% of them are below 3:1. The Android app's Cursor mark is now the desktop's file.
- The desktop keeps its icon fallback for an image that cannot be loaded. The Android component now only renders images.
- Shared chat page: the server serves backend marks only from the generated module's asset list. The packaging script now adds the Antigravity mark, and the module was repackaged from the web build it already held (2026-09-25) plus that file; the two modules differ in this one asset. That web build draws no backend mark in the guest's chat view or chat settings, so the page looks as before.
- Checked against an isolated server with one chat per backend, in the dark and light themes: the built desktop app with a hidden window (chat list, composer, backend menu, New chat dialog) and the Android app on the emulator (chat list, composer, New chat defaults). The Android package was build 99 with this branch's JavaScript and the two new images added to its resource table; it was not built with Gradle. The isolated server had no Antigravity CLI, so the Antigravity choice was dimmed in the menus. Not run: iOS.
- Not changed: menus that name a backend in text (the phone's native Backend menu of a chat, the "New … chat" menu items of both apps, the desktop's Agent selects). The repository lists no attribution for product logos, also not for the Claude, Codex and Cursor marks, so none was added.
- Availability: source only. The shared chat page's asset needs an AgentsServer update.

## 2026-11-29 — A long desktop upload no longer sends another file's bytes

- A desktop upload still running 15 minutes after its file was chosen could send another file's bytes. At the next file choice, paste or upload, the expired permission to upload that file was removed, and removing it closed the file the upload was still reading. A file opened next could get the same descriptor number, and the rest of the upload came from that file, stored under the first file's name. The upload now keeps its file open until it ends; the expired permission still allows no new upload of the file. Closing the window, switching profile or server and quitting stop the upload; its file closes once any read of it still in progress has returned (see the entry above).
- Checked in the built desktop app against an isolated server, with the 15-minute limit shortened to 20 seconds in a test build and uploads slowed to 256 KiB/s by a local proxy: a 12 MiB upload ran 49 s; 34 s after its file was chosen, past the 20-second limit, a second file was attached and uploaded. The server stored both files under their names with exactly their contents, and the desktop's main process held no descriptor for either file afterwards.
- Availability: source only.

## 2026-11-29 — Uploads close their file once; the goal dialog closes when its chat changes backend; test isolation

- Desktop uploads closed the uploaded file's descriptor twice. The upload body's read stream closed it when it was destroyed (Node does so even with `autoClose` off), and the code that opened the file closed it again after the upload. The second close failed with EBADF, or, if the descriptor number had been reused in between, closed another file or socket of the desktop's main process. The stream now leaves the descriptor to the code that opened it. Checked in the built desktop app against an isolated server: a 3 MB file attached through `/attach` uploaded completely (3,145,851 bytes stored), the main process held no descriptor for it afterwards, and its logs had no EBADF.
- Because Claude, Cursor and Antigravity chats share one goal dialog state in the composer, a chat whose backend changed in place could open the new backend's goal dialog by itself, for example after another client switched a new Antigravity chat to Cursor while its goal dialog was open. The composer now records the backend the dialog was opened for and closes the dialog when the chat's backend changes. Checked in the built desktop app: with the goal dialog of a new Antigravity chat open, switching the chat to Cursor through the server closed it and opened no other dialog.
- In the desktop app, Claude goal events, which the timeline does not show, no longer count as items of a history page; Cursor and Antigravity goal events already did not. Covered by a unit test; not checked in the app.
- Server tests no longer read the instance registry under the account's home or take its history import lock. A local server takes the same lock during Import Chat, so a running test could make that Import Chat answer 503 "Local history import is busy", and a server's import could fail a test.
- Availability: source only.

## 2026-11-29 — Composer dialogs and drafts survive a runtime check; an unanswered Hub request no longer refuses Antigravity turns

- Found while testing goals: the Antigravity goal dialog closed by itself 3 times in about 9 runs. Each time fell on the desktop's 30-second health refresh, and the cause was two defects together.
- The Antigravity runtime check, cached for 60 s, ends with a request for the Inference Hub's model list (5 s timeout). A request the Hub did not answer made the check store "error" over the cached "ready": for up to a minute turns were refused with 503 (runtime_unavailable, "NVIDIA Inference Hub is unavailable."), and health dropped the CLI from the cross-chat targets. In a measurement 1 of 30 such requests timed out (ConnectTimeout after 15 s). A managed server asks the hub's gateway, which relays such failures as 502 or 503. Now a server error, a rate limit or no reply (5xx, 429) keeps a ready result, as a check that ran out of time does; a refusal (401, 403, budget) still replaces it, and without a ready result the error is reported as before.
- The desktop composer took a change of that target list as a chat switch: for an Antigravity chat it decides whether chat mentions route, and the chat-load effect depended on it. A health refresh that changed it closed the composer's dialogs and menus (the goal and MCP dialogs, the model menu, the working-directory popover) and reloaded the draft from the store, which receives typing 450 ms after the last key, so text typed in that window was lost. The effect now runs only when the chat, profile or server changes. Route hints of a draft loaded before the capability keep their loaded form until the chat loads again; a send canonicalizes what it sends, as before. Claude chats had the same reset when the server's cross-chat capability changed.
- Reproduced in the built desktop app against an isolated server, with a local proxy that made only inference-api.nvidia.com:443 hang: the send returned 503 after 8.3 s, health dropped the CLI, and the next health refresh closed the open goal dialog. With the fixes, in a clean build of the final branch: the send started its turn after 7.0 s, and the turn then reported the Hub's error from the model request (Error 502, "NVIDIA Inference Hub is unavailable."); health kept the CLI ready and among the cross-chat targets; the goal dialog stayed open through refreshes in which the check really changed both ways (a removed and restored Hub key); text typed 218 ms and 272 ms before such refreshes stayed. Tests reproduce both composer effects and the check's outcomes for 429, 502, 503, 403 and a missing ready result, directly and through the hub's gateway.
- Found in the review and not changed here: text typed while a chat's stored mention references are still being read can be replaced when the read finishes (also before this change); Cursor's and, on a managed server, Codex's sign-in check store "error" over "ready" when they time out.
- Availability: source only.

## 2026-11-29 — Goals in Antigravity chats

- Antigravity chats now have goals, as Claude and Codex chats do, using the Antigravity CLI's own `/goal` ("Run until the specified goal is completely finished"). `/goal <objective>` sent as a message runs the CLI's command; the CLI keeps working until its answer ends with `<!-- GOAL_COMPLETE -->` (achieved) or `<!-- GOAL_CANCELLED -->` (cleared). The server removes these markers from the shown text, the stored events and imported history, and records the chat's goal: objective, status (active, achieved, cleared), start and end time.
- Desktop: a bare `/goal`, the `/goal` command in the palette, the + menu and the goal button open an "Antigravity goal" dialog that shows the goal's status and elapsed time and starts, replaces or clears it. While a goal is active, a bar above the composer shows its objective and elapsed time, with Clear, or "Clear & stop" while a turn runs. Mobile: a bare `/goal` and the palette open a text prompt, and the same bar shows with Edit and Clear. The controls call `PUT` and `DELETE /api/sessions/{id}/gemini/goal`, which run `/goal <objective>` or `/goal clear` as the chat's next turn; while a turn runs, Force Send stops it first, as for Claude goals. The dialog shows a request as waiting until the goal changes or the command's turn ends, or until the server drops the queued command before it runs.
- Behavior follows the CLI. Stop leaves the goal active. The CLI's changelog says its own `/fork` and `/btw` cancel the goal a forked conversation inherits, so a fork of a chat with an active goal sends `/goal clear` in its copy before its first message, and a Side chat or Canvas question ends the goal in its copy before the question; neither answer is shown, and the chat's own goal is unchanged. When the CLI does not answer that `/goal clear` with its cancel marker, the turn fails without sending the message. Edit this turn restores the goal of the turns that stay, or none for a new conversation; after an edit among a fork's copied turns, or before the fork's first turn ended the goal it inherited, the next turn first sends `/goal clear`. A `/goal` whose turn failed before the CLI kept a conversation is undone. Import Chat takes the goal a CLI conversation left.
- The chat on screen takes each change from its live `gemini_goal_changed` events (hidden in the timeline); a chat off screen gets its goal with its list row, which now carries `gemini_goal` for Antigravity chats that have one. A change does not push the list row: a row pushed while a turn runs names the previous turn's end as its latest agent event, and the mobile app, including released versions, then takes the chat for idle. Health reports `gemini_backend.goals`.
- Measured with Antigravity CLI 1.5.19 through NVIDIA Inference Hub: `/goal clear` answers with the cancel marker also when no goal is active (a new conversation, and after an achieved goal), so Clear does not stay pending. In the built desktop app against an isolated server from this branch: the dialog started a goal, the bar showed it with its elapsed time, and it ended as achieved after the CLI created the file; a `/goal` typed as a message showed the bar, and "Clear & stop" stopped the running turn within a second and cleared the goal; the model's handling of `/goal clear` then took 57 s, because it also cancelled a background task the CLI still listed. After Stop the goal stayed active, and a Side chat question answered in 18.5 s with one `ls` step while the chat's goal stayed active. In a conversation that had been cleared before, the model answered a new `/goal` with the cancel marker: the CLI ended that goal, and the bar showed it until the turn ended. Rechecked in a clean build of the final branch, which also has Cursor goals: the goal button, the palette's `/goal` and a bare `/goal` opened the dialog without a model turn; a `/goal <objective>` typed as a message ran as a turn and the goal ended achieved; a goal started from the dialog showed the wait, then "Active goal", then "Goal achieved" after 11 s, and Start was enabled again.
- Tests: server (goal lifecycle with a stand-in CLI, markers split across chunks and next to secrets, fork and a fork of a fork, the failed clear, the undone goal, side run, import and Import Chat, routes, rewind cases), desktop (dialog and its wait, composer entry, live goal events, transport), mobile (bar, composer, live goal events, client). Not run: the mobile app itself, and a fork's first turn and Import Chat with the real CLI (server tests only).
- Availability: source only.

## 2026-11-28 — Native Goal support for Cursor chats (server and desktop app)

- Cursor CLI (`2026.11.22`) supports native conversation goals via its built-in `createGoal` / `updateGoal` tools and persists the active goal metadata inside the session's `store.db` protobuf state (`goal_id`, `objective`, `status`, `continuation_count`, `active_duration_ms`, `last_accrued_at_ms`, and `context_tokens_added`). Unlike Codex and Claude's single-turn stop hooks, Cursor CLI runs goal continuations natively inside a single CLI turn (unless `--single-turn` is passed) until the model marks the goal complete or the turn is stopped.
- AgentsServer now exposes native Cursor Goal controls alongside Codex and Claude:
  - `server/cursor_goals.py` reads the native Cursor goal state directly from the chat's Cursor `store.db` protobuf metadata without adding a separate goal store, and is included in release packaging and installer manifests (`deploy.sh`, `install.sh`, `package_release.py`).
  - `/api/health` advertises `capabilities.cursor_controls` (`available`, `version: 1`, `features: { goals: true }`).
  - `GET /api/sessions/{id}/cursor/runtime`, `PUT /api/sessions/{id}/cursor/goal` (`start`, `continue`, `resume`), and `DELETE /api/sessions/{id}/cursor/goal` inspect and drive native Cursor goals. Starting or replacing a goal while a Cursor turn is busy uses Force Send to interrupt and start the new goal immediately; clearing a goal passes `--single-turn` to the Cursor CLI so Cursor does not auto-continue after completing the clear turn. Live `cursor_goal_changed` events are emitted when native `createGoal`/`updateGoal` tool calls complete or a goal turn finishes.
- The desktop app now offers native Goal controls on Cursor chats matching the Codex and Claude workflow:
  - Added `CursorRuntimeContext` and `CursorGoalControls` wired through `server-client`, `AppService`, IPC, and preload (`cursor:runtime`, `cursor:goal:set`, `cursor:goal:clear`).
  - Cursor chats show the Goal button in the composer toolbar, accept bare `/goal` to open the Goal dialog and pass `/goal <objective>` straight through as a normal Cursor turn, display the live Goal summary bar with Continue / Resume / Clear (or Clear & Stop while busy) actions, and show goal progress metrics (status, elapsed active duration, continuations, added context tokens) inside the dialog.
  - Refreshing Cursor runtime state is event-driven on `cursor_goal_changed`, turn lifecycle events, reconnect, and session switches rather than polling.
- Verification:
  - Unit tests: server tests (`test_cursor_goals.py`, `test_cursor_goal_routes.py`, `test_cursor_agent_client.py`, `test_run_cursor.py`, `test_claude_goal_routes.py`, `test_release_file_manifest_isolated.py`) and desktop typecheck, production build, and targeted Vitest suites (`CursorGoalControls`, `ClaudeGoalControls`, `ComposerContextLayout`, `ChatPane`, `timeline-runtime-context`, `server-client`, `runtime-catalog`, `Composer`, `i18n`) all passed.
  - Isolated real-server + real Cursor CLI (`2026.11.22`) end-to-end verification passed across the full lifecycle: health capability discovery, unauthenticated `401` rejection, starting a goal (`createGoal` -> real workspace file creation -> `updateGoal` complete -> decoded `store.db` state), mid-run Stop leaving an active goal stopped, Continue resuming it, Force Send `DELETE /cursor/goal` while busy verifying `--single-turn` argv and clean completion, and idempotent repeat clear.
  - Real built offscreen desktop Electron app (`out/preload/index.cjs` + `out/renderer/index.html` + `AppService` + `registerIpc`) connected over loopback TCP/WebSocket to an isolated server and real Cursor CLI: clicked the Goal toolbar button, started a real goal from `GoalDialog`, observed live WebSocket `cursor_goal_changed` and `turn_finished` delivery updating the UI without polling, verified real workspace file creation, confirmed bare `/goal` opens `GoalDialog` with completed goal metrics, confirmed session-switch isolation between two Cursor chats, checked dark and light themes at narrow 640 px width (zero horizontal overflow), confirmed main-process-only transport headers (`X-AgentsDock-Token` without browser `Origin`/`Cookie`), and confirmed 0 extra `/cursor/runtime` requests across typing and idle intervals.
- Untested / out of scope: mobile app support (separately scoped mobile task) and remote servers using hub-relayed Cursor authentication.
- Availability: source only. Cursor Goal controls require both the updated server and desktop app.

## 2026-11-28 — Bring Cursor chat instructions to parity with Claude and Codex

- Cursor chats' static instruction prelude (`CURSOR_PROMPT_PRELUDE`) had drifted from Claude and Codex: it omitted the clickable workspace file-link rule (relative Markdown paths, optional `#L42`, no `file://`, present in both Claude and Codex), the milestone/child-task completion rule (present in Claude), and the scheduled-jobs query-not-snapshot clause (present in Codex). Several shared instruction-parity tests also covered only Claude and Codex.
- `CURSOR_PROMPT_PRELUDE` now includes those three rules so `cursor_provider_instructions` injects the full prelude alongside its provider-tool, cross-chat delivery, file-delivery, per-chat system prompt, and Canvas sections. Because `cursor_instruction_hash` digests the full rendered instructions, existing resumed Cursor chats receive the updated instructions once on their next turn without bumping `CURSOR_PROMPT_POLICY_VERSION`. This is a server change only; the apps did not change.
- Parity tests now cover Cursor in `test_agent_terminal_context`, `test_wedge_context_diet`, `test_team_read_discovery_isolated`, and a new `CursorInstructionParityTests` suite in `test_run_cursor` (131 tests across those four suites; 306 tests including `test_cursor_local_import`, `test_cursor_provider_mcp`, `test_agent_prompt_format`, `test_session_rewind`, and `test_agentsdock_canvas`).
- Checked against an isolated local server with the real Cursor CLI (2026.11.22, `composer-2.5-fast`, Full access): a new Cursor chat stored the complete `[AgentsDock provider instructions]` envelope once on Turn 1, replied with a relative `notes/sample.txt#L2` link (no `file://`), its managed Canvas directory, and its per-chat system prompt token, unwrapped cleanly via `cursor_import_user_preview`, and omitted instructions on Turn 2. After replacing the stored hash to simulate an existing chat upgrading from an older server, Turn 3 re-injected the updated instructions once and answered accurately about the `file://` rule, and Turn 4 sent only the user prompt.
- Limits: OpenCode and Antigravity instructions were not changed. No desktop or mobile app window was run for this text-only server instruction change.

## 2026-11-28 — A turn's code diff, its checkpoint and Git's status keep a same-size rewrite made in the second Git recorded the file

- A turn's "Edited N files" review and its checkpoint could miss a change the agent made. The condition: a tracked file is rewritten in place with content of the same byte size, in the same second in which Git recorded the file in its index (for example by a commit just before), and the turn's final snapshot is taken in a later second. Measured by calling the server's snapshot functions on a new repository per trial (commit a file, take the baseline, rewrite the file, take the diff): 24 of 200 trials missed the rewrite. A rewrite that changes the size, or one made more than a second after the commit, was not missed.
- An action in the Changes tab (stage, unstage, commit or discard) taken in a later second had a wider effect under the same condition: afterwards neither the Changes tab nor `git status` in a terminal reported the rewritten file, although its content differed from the commit. Measured with 8 trials of each of the four actions: the file was still reported after 0 of 32.
- Cause. Git compares a file with its index entry by size and times, and by content only when the entry's modification time is not older than the index file's own. Git 2.54 as shipped with macOS compares both in whole seconds. A snapshot runs `git add` on a private copy of the repository's index, and the copy carried the time of copying. A copy made in the next second had no entry left that Git compares by content, so `git add` kept the old content of the rewritten file although the path was listed as changed. The baseline snapshot was affected the same way: a same-size edit made before the turn was recorded with its committed content. The Changes tab makes the same kind of copy for each action and then replaces the repository's index with it, so there the missing comparison stayed in the repository.
- Change. Both copies now carry the modification time of the repository's index, so Git makes the same content comparisons on a copy as on the original. In the Changes tab, Git then finds the rewrite when it writes the copy and records the entry with size 0, which makes Git compare that file by content from then on, whatever the time of the index that replaces the repository's; an action that does not write the copy leaves the index's time as it was. This is a server change only; the apps need no update.
- Verification. A regression test records and rewrites a file within one second, waits for the next second and takes the diff; it fails without the change and passes with it, in about 2 seconds. The loop above: 24 of 200 missed before, 0 of 200 after. A snapshot of a repository with 3000 tracked files took a median of 128 ms before and 131 ms after with a clean worktree, and 168 ms and 163 ms with one modified file (41 runs each, alternating). A second test stages another file through the Changes tab's action one second after such a rewrite and expects the status to report the rewritten file; it fails without the change and passes with it, in about 3 seconds. The 32 trials: the file was still reported after 0 before and after 32 after. With a stage action between the rewrite and the end of a turn, the turn's diff missed the file in 3 of 3 trials before and in 0 of 3 after. A stage action on 3000 tracked files took a median of 346 ms before and 351 ms after (41 runs each, alternating). The checks called the server's functions; no turn was run through an app or a provider, and the Changes tab was not operated in an app.
- Limits. When the repository's index was written in the same second as its files, as right after a checkout, Git compares each of those files by content, and a snapshot now does so once more on its copy: with all 3000 files in that state a snapshot took 583 ms instead of 374 ms. An action in the Changes tab does the same on its copy. The state ends when a Git command next rewrites the index, for example `git status` in a terminal; the server's own Git reads do not rewrite it. One case can still miss a change and is not changed here: a Git command that changes the index between a snapshot's copy and its listing of changed paths.
- Availability: source only. This change requires an AgentsServer update.

## 2026-11-28 — Run Gemini chats on the Antigravity CLI

- Gemini chats now run Google's Antigravity CLI (`agy`) instead of Gemini CLI. On 2026-06-18 Google moved free and Google AI plan users from Gemini CLI to the Antigravity CLI; Gemini CLI is kept for enterprise Code Assist, and its README says it is not tuned for Gemini 4 models. The apps call the backend Antigravity: "New Antigravity Chat", "Antigravity CLI" in the runtime and update rows. Chats keep their backend and fields, so the change needs a server update; the new names need new app builds.
- The server drives `agy acp`, the CLI's Agent Client Protocol server. Each process signs in with a per-run Gemini API key that only the server's loopback gateway accepts, and the gateway forwards model requests to NVIDIA Inference Hub, as it did for Gemini CLI. The user's own `agy` settings and Google sign-in are not used or changed. `--disable-telemetry` is passed: without it the CLI connected to play.googleapis.com during a turn; with it, only to the gateway. The CLI still asks Google's update server for new versions, also when the server reads its model list (`agy models`), which takes no telemetry switch. Google's Antigravity FAQ (antigravity.google/docs/faq) says wrapping `agy` inside third-party applications is not supported under consumer plans and recommends an API key for them; this route uses an API key.
- The model picker lists the models `agy models` offers with a Gemini API key that the Hub serves (Gemini 4 Argon, 3.8, 3.7 and 3.6 Flash, 3.1 Pro), each with the CLI's thinking levels. New chats use Full access (`--dangerously-skip-permissions`). The permission picker also offers the CLI's Default, Accept edits and Plan modes; in them an action the CLI would ask about is declined, because the apps do not show the CLI's approval prompt yet.
- Thoughts stream into the reasoning trace and stay folded while a turn runs, as in Claude and Cursor chats; the CLI's terminal also shows a thought as one folded line. Stop sends the CLI's own cancel: a running command ends and the conversation records the turn as cancelled.
- "Edit this turn", Fork and Canvas comments work with Antigravity chats. ACP has no fork or rewind, so the server copies the conversation in the CLI's local store (a SQLite file): an edited turn continues a copy cut before that turn, a fork continues a full copy, and a Canvas comment is answered in a copy deleted afterwards with `agy conversations clean`. Each turn records how many prompts the conversation held when it started; a turn without that record (imported, or run by Gemini CLI) is refused for editing with a message. The copy checks the store's tables first and refuses a layout it does not know. Copies are private to the user (mode 0600), like the CLI's own files.
- Side chat: Antigravity chats now offer the composer's Side chat, and their Canvas comments use the same carrier (`AntigravitySideChat`, on the side chat carrier interface). Each message runs `agy acp` on a copy of the chat's conversation, which is deleted after the answer. A question can read files and run commands but not edit files: it runs in the CLI's Default mode, where reading asks nothing, and the server approves a request to run a command and declines edits, MCP tools and other actions. The process runs as the chat's user in the chat's workspace without a sandbox, so a command can still write, as with Cursor's ask mode; it gets none of the chat's own AgentsDock coordinates. The CLI's tool calls show as the side message's steps. A Canvas edit request runs in a side chat only when the chat edits without asking (Full access, the default, or Accept edits); in Default and Plan an edit asks, which a side run can only decline, so the edit request starts a turn in the chat. A copy is recorded before it exists and forgotten once nothing of it is left, so Import Chat does not offer it and the next server start removes one that a stopped server left. The copy runs under the workspace path with symlinks resolved, as the chat's turns do: under another path of the workspace (macOS `/tmp`) the CLI did not resume the conversation and took the workspace's files for files outside it. A chat started with Gemini CLI has no conversation in the CLI's store until its next turn: its Side chat shows the app's message that the conversation is not available yet (the server's 409 carries the reason, which only the native side question route returns), and its Canvas comments start a turn.
- Import Chat lists and replays Antigravity conversations through the CLI. A chat started with Gemini CLI continues in a new Antigravity conversation that receives the chat's history as text. The text is kept until a turn that received it completes, so a failed first turn, or an edit of that turn, still passes the history to the next one; a memory fork works the same way. Such a chat's saved model id (for example `gcp/google/gemini-4-argon`) reaches the apps as the CLI's model name, so the apps no longer refuse to send from it. "Refresh provider history" no longer copies a chat's own turns into it a second time.
- Update CLI installs the CLI with Google's installer (`~/.local/bin/agy`) or runs `agy update`; the CLI also updates itself. `AGY_BIN` replaces `GEMINI_BIN`. A managed remote needs the hub updated first and refuses an older hub's gateway. A deploy or redeploy of a managed remote that offers Gemini chats now also installs or updates the Antigravity CLI in its CLI step, as Update & redeploy all does.
- Thoughts stream live: the desktop app shows the current thought as one folded preview line while the turn runs, as for Claude and Cursor. At the CLI's default thinking level Gemini 4 Argon rarely returns thought summaries; at High it does before tool calls.
- Each turn also records the conversation it resumed, and a chat keeps the conversations its current one was copied from. An edit is placed only within that lineage; a fork copies each turn's record, so editing a copied turn in a fork cuts the copied conversation. A turn in a conversation the chat no longer continues is refused for editing with a message.
- The server stores the CLI's answer as it streams, in pieces. Fork memory text, the handoff digest, Markdown and HTML export and public chat pages now join the pieces of each text item; before, they showed one fragment per piece, could fill the memory window with them, and a public page repeated the whole answer at its end. The mobile timeline shows no empty trace above a plain answer and keeps a turn's code diff in the trace before the answer; neither app starts a message with a piece that is only whitespace.
- A file the CLI edits appears in the turn's code diff: the server takes the file from the location the CLI reports for an edit, whatever the tool's arguments are named (`Path`, `TargetFile`). A tool's text output, such as a file read, is kept. A thought cut off by Stop is kept as partial.
- Verified with Antigravity CLI 1.5.19 and a live NVIDIA Inference Hub through an isolated server from this branch, mostly in the built desktop app run against it with a visible window: a new chat from the folder menu, whose model menu listed the five models with their levels and the four permission modes; a turn with a shell command, folded while it ran and showing the thought, one tool call and the answer when opened; a follow-up that resumed the conversation; Stop while `sleep 90` ran, which ended the command; editing an earlier turn, after which the answer listed exactly the four prompts kept and the edited one; Fork, whose new chat continued a copy (the first fork showed answers from their middle until copied turns kept their final text); Import Chat listing the two conversations no chat used, one titled by the CLI, and a follow-up in the imported chat answered from its history. Through the server API: Update CLI installed the CLI with Google's installer in 19 s on a server without it, and updated an installed one. The CLI's own terminal (interactive, same version) was used to compare the thought display. After the review fixes, in the built desktop app against the same server: a chat saved with the Gemini CLI model id `gcp/google/gemini-4-argon` showed "Gemini 4 Argon · High" and sent its message; the CLI changed a line of a file in a Git workspace with its `edit_file` tool, and the turn showed "Edited 1 file, notes.txt +1 -1" with the answer as one paragraph; "Refresh provider history" left the chat's 15 events unchanged; the Markdown export had one Assistant block with the whole answer. The side-chat rule was checked against the real CLI over ACP in Default mode: `read_file` asked nothing, `ls -la` asked and ran once approved, and `write_file` asked and created no file once declined; in Accept edits a file write inside the workspace asked nothing. The Side chat was then checked through the server's side chat HTTP routes with the real CLI, on a chat whose workspace is under `/tmp`: a question read `notes.txt` and ran `wc -l`, answered with the second line and the count, and showed both as steps, with the file unchanged; a request to change the file was answered as a read-only side chat, with the file unchanged; Stop and Clear sent together while `sleep 30` ran ended that process and left no copy and no record. In the built desktop app the Side chat button and its description appear for the Antigravity chat; asking from the app was not run, because it needs a server with a token and the app's setup flow to enter it.
- Not run: the mobile app (source, typecheck and tests only), a managed Linux remote and a deploy to one, a public chat page and Canvas comments through the apps (server tests, with a stand-in CLI for the comments), and the approval prompt, which does not exist yet.
- Known limits: the CLI's approval prompt is not done yet. The copies an edit leaves stay in the CLI's own conversation list. Found while testing, not changed here: a turn's code diff can miss a file rewritten with the same size within about a second of the turn's start (5 of 60 tries with the server's own Git snapshot functions, none with another size or after 1.1 s). The store format is not documented and the CLI updates itself, so a later CLI version can make editing and forking refuse until the server is updated.

## 2026-11-28 — Longer remote startup wait, cleanup on timeout, and hub-to-remote auth mismatch status

- A remote server installed on slow shared storage (such as NFS) can take more than a minute for Python imports before listening on `/api/health`. Previously, `start.sh` gave up after 60 seconds and left the still-booting server process running in tmux; when that process finished starting moments later, it held a newly generated token that the failed deploy had never reported back to the hub, causing subsequent proxied requests to fail with `401 unauthorized`.
- `start.sh` now records the server PID before `exec`, waits up to 180 wall-clock seconds for `/api/health`, exits early as soon as the launched process or tmux session dies, and stops the launched process and tmux session on timeout or `INT`/`TERM`/`HUP` so a failed or cancelled deploy cannot leave a late-starting server behind. Tunnel revival (`start_remote_server`) now allows 240 seconds for `start.sh` to finish.
- When a client has already passed hub authentication and the remote server rejects the hub's stored remote token on `/api/health`, the hub HTTP proxy now returns `502` (`remote_auth_mismatch`) with a redeploy-to-resync message instead of relaying a raw `401`, and the WebSocket proxy closes with `1011` (`remote rejected hub credentials`) instead of `4401` and rejects repeat WebSocket handshakes before accept for 15 seconds (cleared immediately on token rotation or a `200` `/api/health`) so existing desktop clients back off instead of reconnecting in a tight loop. Route-specific and credential-less `401`/`4401` responses still pass through unchanged.
- Verified with focused regression tests covering `start.sh` (180 s wall-clock wait, fast crash exit with and without log output, timeout and `SIGTERM` process cleanup in an isolated tmux server, slow startup succeeding, and portable non-tmux launcher exit) and HTTP/WebSocket proxy mismatch handling, plus an isolated end-to-end check against real `agent_server.py` hub and remote instances over loopback TCP. Desktop and mobile apps were not rebuilt or run directly; message wording and reconnect handling were checked against their source.

## 2026-11-28 — The mobile file viewer shows an HTML file as its page

- The mobile file viewer showed an `.html` or `.htm` file, or a file recorded as `text/html`, as its source text. It now opens such a file as the rendered page. One button in the viewer's toolbar, "Source", switches to the source view the file had before, and "Preview" switches back. This holds wherever the viewer opens a file: a row of the Outputs & sources page, a file card in the timeline, the workspace file browser, and a link to a path outside the working directory. A workspace file that can be edited keeps its editor as the source view, and the page is built from the text in the editor, unsaved changes included.
- The size limits of the text view apply unchanged. A file the text view refuses is refused the same way, and a chat file that is cut at the preview limit is shown as source only, without the button.
- The page's scripts run. The page is shown in a web view with the settings of the Canvas sheet (no storage, no cache, a private session, no file access, no second window), built from the file's text at the address `about:blank`. It has no message channel to the app, which the Canvas sheet has, and it does not receive the server's address or token.
- The page gets the policy of a Canvas page: nothing is loaded over the network, images and fonts must be embedded in the file as `data:`, and frames and form submission are off. The one difference is the script rule: a Canvas runs scripts handed to it as `data:`, an HTML file runs its inline scripts. The policy is written in front of the file's markup, and behind a leading doctype only when nothing but a byte order mark and ASCII whitespace precedes it: after any other character, a no-break space for one, the HTML parser has opened the body, where a policy is ignored (measured in headless Chrome: a script's request then reached a local server). A page whose markup names a script, stylesheet, image or media file that is not embedded shows one line above the page, "External resources in this page are not loaded." A request a script makes while it runs is refused as well, without that line.
- A tap on an `http` or `https` link opens the system browser and the viewer stays on the page. A link to a place inside the page scrolls there. Any other link does nothing.
- Limits: switching to the source and back loads the page again, so the page starts over. On Android the web view library lets a navigation proceed when the app does not answer its question within 250 ms; the Canvas sheet and the PDF view have the same limit.
- The desktop app is not changed: it opens an HTML file as source text in its editor. Its window allows only the app's own scripts, and a sandboxed frame filled from the file's text inherits that rule, so the page's inline scripts do not run there (measured with Electron 43.1.1; frames from `blob:` and `data:` addresses are refused). Showing the page on the desktop needs the main process to serve it with a policy of its own, the way it serves a Canvas.
- Not changed: Canvases, Markdown, PDF, images and video. A `*.canvas.tsx` file that is opened as a file shows its source, as before.
- Checked in the mobile app on an Android emulator, with this JavaScript bundle in the current sideload package (build 101), against a local server holding a chat with two published HTML files; no model was called. At a phone-sized display and at the emulator's unfolded display: opened from the Outputs & sources page, a two-page tutorial showed its first page; a tap on its button showed the second page; a tap on its `https` link started the system browser with that address, and on return the viewer still showed the second page; "Source" showed the file's text and "Preview" the page again. A second file names an external stylesheet, script and image and tries storage, cookies and requests. It showed the line above the page and reported inside the page: origin `null`, no bridge object, storage and cookies refused, and requests to an `https` address, to the server and to a local file refused. The tutorial also opened as its page from its file card in the timeline, from the workspace file browser and from a link to a path outside the working directory. In the workspace file browser an edit typed in the source view was shown by the page before saving, was still in the editor afterwards and was then reverted; the file on disk did not change. A link inside a page scrolled it, and a `mailto:` link started nothing. A Markdown file and a `.canvas.tsx` file opened as before.
- Tests cover the file-type mapping, the page text (its policy is compared with the Canvas page's), the detection of external resources, and the rendered viewer: the page by default, the source after the button, a link that does not load in the viewer, the size limits, and an editor that stays mounted behind the page. iOS was not run. Availability: source only.

## 2026-11-28 — Retry a Cursor turn after the model provider returns RESOURCE_EXHAUSTED

- A Cursor turn that the model provider ended with RESOURCE_EXHAUSTED failed, and nothing went on until the user wrote again. The server now waits and retries such a turn by itself: it starts the Cursor CLI again on the same conversation, inside the same run, and gives it the words `go on`, which is what a user writes to recover by hand. The turn stays one turn: its events keep one run id, and it ends with one result that holds the text of every start. This is a server change only; the apps need no update.
- What a retry gives the CLI depends on what the failed start stored, which the server reads from the conversation's root id before and after every start. If it changed, the conversation holds the turn's prompt and the work so far, and the retry resumes it with `go on`. If it did not, the retry gets the same prompt again. If the conversation cannot be read, the turn is not retried and fails as before, so that no prompt is sent twice.
- Each wait adds one notice to the turn, for example: "Cursor's model provider returned RESOURCE_EXHAUSTED. The turn is retried in 30 seconds, at 18:09:12 +0800. This is retry 1 of at most 8 in a row without progress." The turn keeps showing as working. Stop during a wait or a retry ends the turn as stopped. A message sent meanwhile is queued as for any running turn, and Send now on it stops the waiting turn and starts the message. A server shutdown ends a wait, and the turn then fails with the provider's error.
- The waits are 30, 60, 120 and 240 seconds, then 300 seconds each. They count retries in a row that produced no tool call and no text; a start that produced one begins the count again. After 8 retries in a row without progress the turn fails with: "Cursor's model provider kept returning RESOURCE_EXHAUSTED: 8 retries in a row made no progress, after 1650 seconds of waiting. Try again later, or select another available model in this chat." A turn that keeps making progress is bounded by the absolute turn timeout, 6 hours unless configured, which counts from the turn's first start across all starts and waits. There is no setting. The numbers follow Cursor CLI 2026.11.22, whose own retries wait 1 to 4 seconds and at most 300, and the failure behind this change: 21 minutes of interrupted responses.
- Only this error is retried, and not when the CLI names it NonRetriableError, its name for an error that Cursor's service marks as not retryable; every other failure keeps its own message. The server cannot tell a busy provider from an account limit reported under the same code, and the provider's message stays private like the rest of the CLI's error output. When that message contains "rate limit", "quota" or "usage limit", the notice and the failure after 8 retries add: "Its message names a usage or rate limit: check the Cursor account."
- The same applies to a queued turn, a scheduled job's run and a turn that uses the AgentsDock tools. Edit on a retried turn rewinds the conversation to before the turn's prompt, and Edit on the turn after it keeps everything the retries added.
- Known limits. `go on` is the server's and not a message of the chat: it is not in the timeline, in search, in a shared chat or in a fork's starting memory. Cursor's own conversation holds it as a prompt, once for each retry that resumed the conversation, so up to 8 in a row, and a conversation imported from Cursor's history shows them as user messages. The notice is public commentary, the form both apps already show in the middle of a turn: a turn stopped during a wait shows the last notice as its text, and a shared chat and a fork's starting memory contain the notices. The startup timeout and the tool-call and stream ceilings apply to each start. The token counts of a retried turn are those of its last start.
- Verification. The provider error cannot be produced on demand, so Cursor's service was not seen returning it: the checks ran the real Cursor CLI behind a wrapper that ends it at a chosen point and reports the error with the CLI's own text and exit code, on an isolated server with the real waits. A turn of three file steps, ended after the first, showed the notice, was retried 30 seconds later with `go on` and finished under one run id; the first file was not written again. An error right after the CLI started, in a new chat and in an existing one, got the same prompt again and finished. Stop during a wait ended the turn at once; Send now on a message queued during a wait stopped the turn, and the message was answered; a shutdown during a wait ended the turn with the provider's error. After a retried turn that created two files, Edit on the next turn kept both files in the model's answer and Edit on the retried turn kept none. Unit tests with a stepped clock cover the schedule and the turn timeout. An earlier version of this change was run to the limit (8 retries, 29 minutes) and in the desktop app and the Android app; the apps were not run again, and iOS was not run.
- Availability: source only. This change requires an AgentsServer update.

## 2026-11-28 — Tell a Cursor chat what a Canvas is and where its Canvas directory is

- A Cursor chat that was asked for a Canvas searched its skills for the word, wrote a single HTML file into a temporary directory and published it as an ordinary file. The instructions the server gives a Cursor chat did not mention Canvas. The section that says what a Canvas is, names the chat's managed Canvas directory and gives the check command was given to Codex, Claude and Gemini chats only. A Cursor run did get the directory in its environment (`AGENTSDOCK_CANVAS_DIR`), with no text that referred to it.
- The server now adds that section to a Cursor chat's instructions, with the directory written as a path, as for Codex. On a server where Canvas is unavailable (no `node`, or no Canvas runtime) the section says so and tells the agent to tell the user before offering another format, as for the other backends. This is a server change; the apps did not change.
- A chat that exists already gets the section with its next message, once: the server sends a Cursor chat its instructions again when their text has changed, and the text now includes the section. Building the section takes about 0.2 ms per message, and about 3 ms for a chat's first message, when the directory and its two guide files are created. Codex chats already do the same on every message.
- Checked with the Cursor CLI (2026.11.22, Gemini 4 Neon Extra High, full access) against a local server with its own state directory. A new chat was sent "Make a two-page tutorial Canvas about how binary search halves its search interval." The message as Cursor stored it held the section once. The agent read the authoring guide and the SDK declarations in the chat's Canvas directory, wrote `binary_search_interval_halving.canvas.tsx` there, ran the check command twice (both "OK … compiled") and ended its reply with a Markdown link to the file whose text is the report's title. The server's Canvas list for the chat returned the file, and the server built it without diagnostics. The turn took 505 s. A second message in that chat was stored without instructions.
- An existing chat, also with the CLI: its first turn ran on a server without this change, and its message was stored with instructions that had no Canvas section. On the server with the change, its next message was stored with the instructions and the section, and the agent answered a question about the chat's Canvas directory with the path. The message after that was stored without instructions.
- Permission modes, measured with the CLI and not changed. With full access the CLI wrote a file into a directory under the home directory, outside the workspace, and ran the check command. In the "default" mode the CLI rejected both the write to such a directory and the check command; it accepted a write to a directory under `/tmp`, and naming the directory as a workspace root with `--add-dir` made no difference. In plan mode the agent wrote nothing and the check command was rejected. A Cursor chat can therefore make a Canvas with full access, which is the default for a Cursor chat. A request for a Canvas in the other two modes was not run.
- Limits: OpenCode chats still get no Canvas section. No app was run: the apps show a Canvas from the server's Canvas list, which was read over HTTP. A server that uses the hub's Cursor login was not run.

## 2026-11-28 — Side chat for Cursor chats, and one interface for every side chat backend

- A Cursor chat now has the Side chat button in the composer, in the desktop app and in the mobile app, as Codex and Claude chats have. It works the same way: questions about the chat's conversation and its workspace, follow-ups that build on earlier side answers, Stop, Clear, and one side chat per chat that every device shows. The chat itself gets no turn and no message, and a side question can be asked while the chat's turn runs.
- The Cursor CLI has no side chat and no fork. Each question runs the CLI once on a new copy of the chat's native session as it stands, in the CLI's ask mode and on the model that a turn of the chat would run. The copy, and what the run leaves, are deleted when the answer returns, and also when the question is stopped or fails. The server waits for the CLI to end before it removes the copy, also when Clear follows Stop at once. Nothing is kept between questions, so the server sends the side chat's earlier exchanges, at most twenty and each earlier answer cut at 20,000 characters, with each question, after one sentence that says that this is a question in a read-only side chat. Canvas comments on Cursor chats are answered by the same copy mechanism.
- While a copy exists, the Cursor CLI treats it as a session of its own: measured with CLI 2026.11.22, it writes the copy's transcript during the run, 10 to 13 seconds after the question was sent in five runs. The server therefore records each copy before it makes it. A recorded copy is not offered in Import Chat, where it would have appeared under the chat's first message. When a server ends during a side run without removing the copy, as after a forced stop, the next start removes the copies that were recorded and nothing else. This also covers the copies of Canvas comments on Cursor chats, which had the same two defects before. The copy that editing a turn makes is not recorded and is not affected. Not covered: a copy whose files were not complete when the server ended; it is not offered in Import Chat and stays on disk.
- What differs from a Codex side chat: a Cursor question sees the chat as it stands when the question is sent, where Codex sees it as it stood when the side chat started; a follow-up therefore also sees what the chat did in between. The answer lists no steps, and a question raises no approval request.
- Ask mode is the CLI's read-only mode. Measured with CLI 2026.11.22: the agent reads and searches files and runs shell commands that only read; asked to change a file, it answers that the change has to be requested in the chat, and the file stays as it was. This restriction is the CLI's mode, not one the server enforces: the process runs as the server's user in the chat's directory without a sandbox, and the server takes no snapshot of the workspace for a side run and adds no event to the chat, so a write by the CLI would be neither prevented nor recorded. In five runs that asked for a file to be created, the agent attempted no tool call and no file was created; what the CLI does with a write that an agent attempts in ask mode was not observed. The workspace's `.cursor/cli.json` applies to a question as the CLI applies it natively: an allow list in it did not make an ask-mode run write, and a deny list in it blocked a command that only reads. A question can run shell commands, so its process gets none of the chat's own coordinates in its environment: no chat id, no helper commands, no terminal session. This also holds for a question comment on a Canvas of a Cursor chat, which had them before; an edit request keeps them, because it needs the Canvas directory.
- The composer's Side chat and Canvas comment threads now reach a backend through one interface. A backend is one class, its carrier, and one table in the server maps a chat's backend to it. The class answers a message with the side conversation so far, takes an edit request where the backend supports one, releases what it holds when the side conversation ends, and says what it can do: whether it answers the composer's Side chat, whether its provider keeps the conversation between questions, whether a run can wait for an approval, whether this server can answer for a given chat and mode. The two callers read these statements and no longer name backends, and the list of backends that a server reports for Side chat is taken from the same table. Codex, Claude, Cursor and Gemini are four such classes; `server/docs/NATIVE_SIDE_CHAT.md` describes what a new backend has to provide.
- What this changes for Canvas comments, which now all take the path that only Codex and Claude comments took. A comment on a Gemini or Cursor chat is refused while the server shuts down, and for a chat that is being deleted or is still being set up as a fork or an import; before, a copy was started. The answer to a question comment on a Gemini or Cursor chat is dropped, and its thread shows a failed reply, when the chat was deleted, its provider session id changed or the server began to shut down while the copy ran; before, the answer was shown. For a Cursor chat the session id changes when a turn is edited, so a question comment that was running during the edit now fails where it used to show its answer, as a comment on a Codex or Claude chat already did; nothing changes a Gemini chat's session id during a run. The reply to an edit request is delivered whatever became of the chat while it ran, on every backend, because the file is changed by then; before, Codex dropped it in those cases. Codex refuses a side question during a configuration change after it has checked the chat itself, so a chat deleted at that moment is reported as not found instead of as busy. Nothing else differs for Gemini, apart from the wording of a log line and of a note that is stored with an answer and not shown, and nothing for Claude.
- The apps offer Side chat for the backends the server lists (`side_questions.backends`) instead of for a fixed pair. Two places in the desktop app still name backends: the button stays on Codex and Claude chats when the server lists neither, so that the panel can say what is missing, and the panel's description names Codex, Claude and Cursor, so a further backend needs that text extended. Cursor is in the list unless the server's last runtime check found that the Cursor CLI is not installed. A check that failed or a login that expired does not remove it: the question then reports the failure, and the side chat that is already shown can still be read, stopped and cleared. In the desktop app those three still need the backend to be in the list, so on a server that reports the CLI as not installed an earlier Cursor side chat cannot be opened. A Cursor side chat needs this version of the server and of the app; with an older one on either side, a Cursor chat has no Side chat button.
- Checked in the built desktop app, run with a hidden window, against an isolated server with a live Cursor chat that had been given two code words, in a workspace with one small file. In Side chat: the code words were named; a follow-up that depended on the first answer was answered; the file was quoted exactly; a request to change the file was declined and the file was unchanged. During a turn of the chat that ran a 75-second command, a side question was answered while the command ran, and the turn then finished as usual. Stop on a running question removed its copy and ended its process, a question after it was answered, and after Clear the side chat was empty and answered again. Stopping the server during a question also removed the copy. Through all of it the chat got no event besides those of its own turn, kept its session id, and the CLI's session directories for the workspace held the chat's session alone.
- Checked in the mobile app on an Android emulator, with this JavaScript bundle in the current sideload package, against the same server: the Cursor chat showed the Side chat button, the sheet showed the exchange asked on the desktop, and a question asked on the phone was answered there and appeared in the open desktop side chat.
- Checked for the other callers and backends on the same server: in the desktop app, a side question and a follow-up in a live Codex chat and in a live Claude chat were answered as before, and an Edit comment typed in the Canvas pane of the Cursor chat changed the Canvas and showed its summary without a turn in the chat. Through the server's API, an Ask comment and an Edit comment were sent at once on a Canvas of the Cursor, the Codex and the Claude chat: on each, both ran in side chats at the same time, the edit was in the file, the file passed the canvas check, and the chat got no event.
- Checked again with a live Cursor chat through the server's API after the review fixes: a side question ran `wc -c` on a file and gave its output, and one that printed its environment found no chat coordinates in it; Stop followed 50 ms later by Clear left the chat's session alone in the CLI's directories and no process of the side run; an Ask and an Edit comment sent at once on a Canvas both ran in side chats, the edit was in the file and the file passed the canvas check.
- Checked the record of copies with a live Cursor chat and an isolated server. Without the change: the server was stopped by force during a side question; after its restart the copy was still on disk and Import Chat offered it. With the change: while the CLI of a side question was paused, its copy was on disk with its transcript and Import Chat did not offer it; after a forced stop during a side question and a restart, the recorded copy and its transcript were gone, the copy left by the earlier server, which no record names, was untouched, and a side question was answered.
- Not checked: a Cursor chat on a remote server that is signed in through the hub, the Gemini carrier with a live CLI, and the iOS app.
- A side run of a Cursor chat with no model of its own, a side question or a Canvas comment, runs the server's default model where the account offers it, as the chat's own turns do since the entry below on that default. An automatic chat title still runs the Cursor CLI's own selection.

## 2026-11-28 — Install or update the agent CLIs when a remote server is deployed

- A deploy or redeploy of a remote server now ends by installing or updating Claude Code, Codex and Cursor on it. Once the new server answers, the hub asks it to update each CLI in turn, and the server installs a missing one with its official installer. Before, a deploy installed only Claude Code; the others came from Update & redeploy all or from a server's Update CLI menu. Gemini CLI is not part of this step: it is left to the work that replaces the Gemini CLI integration. Update & redeploy all updates the same CLIs as before.
- Each CLI and its result is a line in the deploy's progress: "Updating Codex…", then "Codex <version>", "Installed Codex <version>" for one that was missing, or the reason for one that failed. A CLI that fails does not fail the deploy, because the server is running, and it stays visible when the deploy ends. In the server list of the desktop and mobile apps the row then reads "Redeployed." after a Redeploy, or "Deployed." after an Edit that moved the server to another host or directory, followed by each failed CLI and its reason, in red and in full; before, a failed row note was cut to one line on desktop and two on mobile. On desktop the note of a moved server stays on its row until the row's next action or an app restart. A move of the server in use makes the app adopt the new install and return Settings to its first page, which can happen while the CLI step still runs: the edit form and its Cancel are then gone, the deploy goes on, and the note is on the row when the Server page is opened again. Add server on desktop keeps its form open with "Deployed, and not switched to yet." and the reasons, instead of switching to the new server; on mobile, which switches to the new server, that server's row reads "Deployed." followed by them. An app from before this change shows "Redeployed." alone. The deploy's last progress line states the failures too, and the hub's log keeps one line with them, as it now does when Update & redeploy all ends with failures.
- The step waits up to three minutes for one CLI; when measured, an install took 7 to 38 seconds and the update of a current CLI 1 to 5. It ends with one line, instead of failing each remaining CLI the same way, when the server has not answered in that time (the update continues there), when the connection to the server is down, or when the server is already running a CLI update. A deploy's step therefore takes under 9 minutes in the worst case. Update & redeploy all keeps its wait of 11 minutes for one CLI and ends a server's CLIs at the same three conditions.
- The desktop app's Update & redeploy all asks each remote for its CLIs again after that remote's redeploy, and the row shows the results of these requests in place of what the redeploy reported. A server that answers that it is still running a CLI update, such as the one a redeploy stopped waiting for, is now asked again every 5 seconds for up to 11 minutes instead of being reported with one refusal per CLI. When that wait ends first, the row has one line for it and the CLIs after it are not asked for; when it ended at the first CLI, the row starts with what the redeploy reported.
- A cancel that arrives during the CLI step leaves the server deployed: the job ends without an error and reports "CLI update cancelled at <CLI>.", and Add server and Edit show that instead of a cancelled deployment. A cancel of Update & redeploy all ends that job as cancelled, as before.
- Existing remotes get this with their next Redeploy from an updated hub.
- Checked with a hub and two remote servers from this source on one Mac, each server with its own empty home directory and the hub's SSH commands run locally. No Linux host or container was available, and no real remote was deployed. Through the hub's API: a redeploy of a remote that had only Claude Code reported Claude Code 2.1.332 and installed Codex 0.172.0 in 8 seconds and Cursor 2026.11.22 in 10; with the three CLIs current the step took 6 seconds. With a file in the way of Cursor's launcher, the Cursor line and the last line gave the reason, the other two CLIs were updated and the job ended as deployed. A cancel at the Codex line ended the job as deployed with "CLI update cancelled at Codex.". With the tunnel process stopped at the first CLI the job reported "CLI update stopped at Claude Code" with the reason once and asked for no further CLI.
- Through the hub's API again, with a stand-in Codex launcher whose update takes 215 seconds: the redeploy reported "CLI update stopped at Codex: no answer within 3 minutes; the update still runs on the server" 180 seconds after "Updating Codex…", the job ended as deployed, and the hub's log had one line with that failure. A Cursor update asked through the hub every 5 seconds was then refused with "A CLI update is already running on this server." seven times over 31 seconds and was done at the eighth. The desktop app's Update & redeploy all button was not pressed on this setup, because it also restarts the hub service of the Mac it runs on; its wait and its end are covered by a unit test that steps the clock.
- Checked in the built desktop app, run with a hidden window, against that hub. Redeploy with the Cursor failure left "Redeployed. Cursor: …" with the whole reason on the server's row, also on the row of the server in use; without the failure the row read "Redeployed.". Add server with the failure kept its form open with the reason, and the new server was in the list. An Edit that moved a server to another directory with the failure closed the form and left "Deployed. Cursor: …" on that server's row. For the server in use, the app returned Settings to its first page 20 seconds after the deploy ended in one run and during the CLI step in others; the row read the same when the Server page was opened again, also when it was opened before the deploy ended. A Cancel pressed at the Codex line of such an Edit, for a server not in use, left "Deployed. CLI update cancelled at Codex." on the row.
- Checked in the mobile app on an Android emulator, with this JavaScript bundle in the current sideload package, against the same hub. Redeploy with the Cursor failure left "Redeployed. Cursor: …" with the whole reason on the row; without it the row read "Redeployed.". Add server with the failure switched to the new server, whose row read "Deployed. Cursor: …". An Edit that moved a server to another directory with the failure left "Deployed. Cursor: …" in full on that server's row. iOS was not run.

## 2026-11-28 — Copy Session ID across a server switch, and the reason shown for an unavailable Cursor

- Desktop app, "Copy Session ID" in a chat's menu. The item reads the server's chat list, which can take seconds on a slow server, and it used to act on the result even when another server had been chosen in the meantime. A read that failed because of the switch showed its failure in the error notice while the switch ran, with an internal prefix ("Error invoking remote method …"). A read that was answered just before the switch took effect copied the session id of a chat on the server being left, or showed "This chat has no session ID yet.". Now the item does nothing once another server has been chosen: nothing is copied and no notice is shown. The mobile app already had this check. A read that fails without a switch still shows its reason, now without the internal prefix.
- Both apps, the text that says why Cursor is unavailable. For a few seconds after a server restart the health answer reports Cursor as "not checked yet". The apps already ignored that status when deciding whether Cursor is available and let the runtime catalog decide, but the text still used it. An app that held a runtime catalog reporting Cursor as not installed showed "Cursor is unavailable. Cursor has not been checked yet." in place of the runtime catalog's reason and instruction, and a runtime catalog without an entry for Cursor got that text where "status is still loading" applies. The text now follows the same rule as the decision.
- Checked in the built desktop app, run with a hidden window against two local servers, with a forwarder that held the first server's answer to the session id read for 6 seconds. The app's clipboard write was recorded inside the app, so the system clipboard was not changed. Copy Session ID was chosen on a chat of the first server and the second server about 0.3 seconds later. Before the change the notice "Error invoking remote method … AbortError: This operation was aborted" appeared while the switch ran and went away when the second server became active. After the change no notice appeared, and the only recorded clipboard write was that of an earlier copy made without a switch. A read that is answered during a switch and the two Cursor texts are covered by tests and were not run in an app. The mobile app was not run.

## 2026-11-28 — Four cases of editing a turn in a Cursor chat

- A scheduled run that uses its own Cursor session (a standalone run) writes nothing into the chat's conversation. Editing that run's turn, or a turn before it that never started Cursor, was refused with "could not be matched to exactly one message", although a later turn had recorded where the conversation stood or no turn of the conversation was removed. Such a run is now passed over, as it already is for Codex.
- In a fork of a chat that was imported from Cursor's own history, editing a turn copied from the parent was refused once the fork had run a turn of its own. Editing a turn copied from the parent now always discards the fork's own conversation as a whole and never reads its store, so a fork's first own turn without a recorded root no longer blocks it either.
- Editing the first turn copied from the parent leaves no parent history in the fork. The next message still carried a fork memory block with an empty conversation. It now carries none.
- A Cursor store whose metadata names no conversation root was recorded like a chat without a conversation, so editing that turn later would have started a new conversation instead of being treated as unreadable. Such a store now counts as unreadable.
- The store readers used for a rewind now open a store as the import reader does (not through a symlink, query-only), read it once, and do not read it for a turn imported from Cursor's own history, which is always refused.
- Verified with a live Cursor chat created from a session of the Cursor CLI (CLI 2026.11.22) with two code words, on an isolated server. A fork with one turn of its own, rewound onto the copied second turn, answered with the first word only. A fork rewound onto the first copied turn answered that it knew none, and the first message of its new conversation held no fork memory block. Each new test fails without its fix. No app was run.

## 2026-11-28 — A Cursor chat with no model of its own runs Gemini 4 Neon Extra High

- A Cursor chat that had no model selected ran whatever model was selected in the Cursor CLI on that server, and the "server default" entry of the model list showed that selection. The server now has a default of its own for Cursor, `gemini-4-neon-xhigh`: where the server's Cursor account offers it, the default entry of the list shows it and a chat with no model of its own runs it. A chat with a model selected is unchanged.
- An account that does not offer it keeps the earlier behaviour: a list without that model, or a free plan, which lists every model and runs only Auto. The server learns this when it reads the model list and the account's plan, which happens when an app asks for the runtime catalog. A read that could not learn the plan keeps what the last read said. Until the first read after a start the server assumes the model is offered; turns it starts by itself in that time, such as a scheduled job after a restart, run on that assumption. On an account without the model such a turn fails, with the server's message that the selected model is unavailable for the account or as a failed Cursor run; it does not run a different model without saying so.
- Not covered here: an automatic chat title and a Canvas comment in a chat with no model of its own still run the CLI's own selection.
- Checked with unit tests on the catalog and on the command a turn starts. Checked in the built desktop app and in the mobile app on an Android emulator against a local server: the first entry of the model picker of a new Cursor chat is this model while the Cursor CLI's own selection was Auto; a turn in a chat with no model was started with `--model gemini-4-neon-xhigh` and answered; a turn in a chat with another model selected was started with that model.

## 2026-11-28 — A Cursor chat no longer lists Anthropic, OpenAI and Grok models

- The model list of a Cursor chat came from the Cursor CLI as it is, which includes Anthropic, OpenAI and xAI models beside Cursor's own and other vendors'. AgentsDock runs Anthropic and OpenAI models through its Claude and Codex backends, and the project's owner chose to leave Grok models out as well. The server now drops the three from the Cursor list: entries whose id begins with `claude-`, `gpt-` or `cursor-grok-`, which is how Cursor's list names them today. Every picker that shows Cursor models gets the shorter list from the server; the apps did not change.
- The default entry and the free-plan lock are decided on the remaining models as before. The "server default" entry is not filtered: it follows the model selected in the Cursor CLI itself, whatever that is.
- A chat that already has one of the removed models selected: the apps refuse to send from it until another model is chosen. Turns the server starts by itself in such a chat, such as a scheduled job or a delivered message, still run the saved model; the server does not check a Cursor model.
- Checked with a unit test on a captured list shape, and against the list of a real account: 161 entries before, 35 after (the server default entry, Auto, and Composer, Gemini, Kimi, GLM and DeepSeek entries remain). Checked in the built desktop app and in the mobile app on an Android emulator against a local server: both model pickers showed those 35 entries; in a chat saved with a removed model the desktop app named the model as not offered and its send button stayed disabled, and no turn reached the server.
## 2026-11-28 — Offer Cursor before the runtime catalog arrives and after a server restart

- A folder's menu in the chat list had no "New Cursor chat" entry in the first seconds after connecting to a server whose Cursor CLI was ready, and again after that server restarted. During those seconds the apps also refused to send a message in a Cursor chat. Both apps decided Cursor's availability from the runtime catalog, which a server takes seconds to build, and treated a runtime catalog that had not arrived as "not available". The health answer arrives first and carries the status of each backend.
- The rule, the same in the desktop and mobile apps: a health status of ready makes Cursor available, and a status of not installed, signed out or failed check makes it unavailable with the server's reason. A status of "not checked yet" decides nothing, because a server reports it for a backend it has not probed since it started. The runtime catalog's entry for Cursor then decides, and Cursor is available while no runtime catalog has arrived. So in the seconds before a newly started server has probed a Cursor CLI that is in fact missing, an app with no runtime catalog lists the entry, and a message sent then gets the server's refusal with its reason. As before, a check of Cursor in the runtime catalog that is newer than the health answer decides instead of it.
- The restart case: after a server restarts, the app still holds the runtime catalog it read before, and for a few seconds the new health answer reports Cursor as "not checked yet". That status used to override the runtime catalog, so the menu entry went away and sends were refused until the app next read the health. Now the runtime catalog the app holds keeps deciding.
- The folder menu, the backend picker in the composer, the new chat, resume and scheduled job dialogs, and the checks before a chat is created or a message is sent all use this one decision. A Cursor chat created before the runtime catalog arrives uses the model saved in the chat defaults for that backend, otherwise the server's default model. The app cannot check a saved model against a runtime catalog it does not have, so a model the account can no longer use fails when the first message runs: with Cursor's plan message for a model the plan does not include, otherwise as a failed Cursor run.
- Not changed: a server that reports its Cursor CLI as not ready still has no "New Cursor chat" entry, and a runtime catalog that has arrived without an entry for Cursor still shows Cursor as unavailable while its status loads.
- Checked in the mobile app on an Android emulator with this JavaScript bundle in the current sideload package, and in the built desktop app with a hidden window, against a local server with a working Cursor CLI behind a forwarder that holds back the runtime catalog answer. With the answer held back 20 seconds or more after a first connection, the menu listed no Cursor entry before the change and listed it after; a Cursor chat was created from it and a one-line message sent in it before the runtime catalog had arrived, and the message was answered. After a restart of that server, with the app holding the earlier runtime catalog and a health answer that reported Cursor as "not checked yet", the menu entry was gone and the send was refused before the change; after it the entry stayed and the message was answered. On a second server with no Cursor CLI the menu had no Cursor entry before and after the change.

## 2026-11-28 — Edit an earlier turn in a Cursor chat

- A Cursor chat now offers "Edit this turn" on the user's messages while the chat is idle, as Claude and Codex chats do. The message returns to the composer, and sending it removes that turn and every later one from the chat and from the Cursor conversation. This is a server change: the desktop and mobile apps show the control for every backend the server lists for rewind, so they need no update, only a server with this version.
- The Cursor CLI has no fork or rewind command. Its conversation store keeps every earlier state of a conversation, each under a root id. Every Cursor turn now records the root id the conversation had when the turn started. A rewind to a turn copies the store under a new id, sets the copy to that root and makes the copy the chat's conversation, so the chat's session id changes. The conversation the chat leaves is not modified and can still be resumed in the Cursor CLI. A rewind to the turn that began the conversation starts a new conversation with the next message.
- A turn that ran on an earlier server version has no recorded root. The server then looks for the turn's message in the conversation and rewinds only when the chat has one turn with that text, the conversation has one message with it, the store has one root that lists exactly the messages before it, and the messages before and after it are no more than the turns before and after that turn. In every other case the rewind is refused with a message and the chat is left unchanged, for example for a turn that was stopped before Cursor stored its message, for two turns with the same text, and for a turn imported from Cursor's own history. A chat that was continued in Cursor's own CLI may have its older turns without a recorded root refused. One case can still be placed wrongly: a turn whose shown text differs from the text it was sent as, in a chat with an unrecorded turn of that text, when other turns of that chat left no message in the store.
- A fork of a Cursor chat has a conversation of its own and is given the parent's history as text with the first turn of that conversation. A rewind onto a turn copied from the parent builds that text again from the turns that stay. A rewind that removes the fork's first own turn starts a new conversation, which is given the text again.
- The apps offer "Restore checkpoint" for every backend that is listed for rewind, so a Cursor turn with a workspace checkpoint (a git workspace with changed files) now shows it too. It restores the files and then rewinds the chat, with the same two requests as for Claude and Codex. For a Cursor chat the server refuses the restore before any file changes when the rewind that follows would be refused, with the rewind's message.
- Known limits: each rewind leaves the previous conversation store on disk, where Cursor's own resume list and Import Chat show it. After a rewind the next turn sends the chat's instructions to Cursor again. Gemini and OpenCode chats still have no "Edit this turn".
- Verified against an isolated server with live Cursor chats (CLI 2026.11.22). Three turns each gave one code word. After a rewind to the third turn the next answer listed the first two words; after a rewind to the second, the first word; after a rewind to the first, none. The store the chat left still held all three turns. Turns stopped 4 and 13 seconds after their start left nothing in the store, and a rewind to such a turn or to the turn after it gave the same answer. Turns with file edits were rewound the same way. Opening the chat afterwards added no event, and a Canvas question sent right after a rewind was answered from the rewound conversation.
- Also verified there: a chat whose turns ran on the previous server version. Rewinds to its completed turns gave the correct answers, and a rewind to its stopped turn was refused with the message, with the chat unchanged. Forks of a chat with two code words: after a rewind onto the copied second turn the next answer listed the first word only, with and without a turn of the fork's own; after a rewind to the fork's first own turn it listed both words and not the fork's own, also for a fork whose first turn ran on the previous server version.
- Checked in the built desktop app, run with a hidden window against that server: the pencil showed on the three user messages of an idle Cursor chat and on none while a turn ran; clicking it on the second message put its text in the composer, and the edited message was answered with the first code word only. "Restore checkpoint" on the third of three turns that each rewrote a file put the file back to the second turn's text, removed the third turn, and the next answer named the first two texts. On a turn whose rewind is refused it showed the server's message, and the file and the chat stayed as they were. Checked in the mobile app on an Android emulator with the current sideload package: the pencil showed, and the same edit gave the same answer. Neither app was rebuilt.

## 2026-11-28 — Keep a Cursor model's thoughts inside the reasoning trace

- A Cursor chat showed the model's thoughts as text in the timeline while a turn ran, between its tool calls, so a turn with many steps filled the timeline with them. Claude and Codex chats show only the agent's own messages as text and keep thoughts inside the reasoning trace. There were two causes. The server recorded each completed Cursor thought as a public agent message (`reasoning_summary` with the phase `commentary`); it now records it as reasoning without a phase, the way a Claude thinking block is recorded. The desktop app collapsed thinking during a running turn only in Codex and Claude chats; a Cursor chat now gets what a Claude chat gets. Cursor's own messages during a turn are recorded and shown as before.
- Desktop app: while a Cursor turn runs, each thought is one preview line between the tool calls, and the trace closes when the turn finishes or is stopped. Opening the turn's activity shows thoughts as one line each until one is clicked. The setting "Show reasoning traces" now also applies to Cursor chats: when it is on, the thoughts are shown in full while the turn runs.
- Mobile app: not changed, it needs only the updated server. A running Cursor turn shows one "Reasoning trace" row with a preview of the latest thought, and Show details opens the trace. Before, every thought was shown in full while the turn ran.
- A turn that is stopped keeps its thoughts in the trace; before, both apps showed them as the turn's text. A shared chat no longer contains the thoughts as assistant messages. Search still finds them. A fork of a Cursor chat no longer copies thoughts into the new chat's starting memory, as with Claude thinking. After a reconnect in the middle of a turn, or when a stopped turn is opened later, the row may show a sample of the thoughts until "Load available activity" fetches the rest, also as with Claude thinking.
- Limits: turns recorded before this version keep their stored form, so a stopped old turn still shows its thoughts as text. A Cursor session imported from the Cursor CLI's own history shows thoughts as assistant messages, because the CLI's export stores them as ordinary text. OpenCode chats record thoughts the way Cursor chats did and are not changed.
- The Cursor CLI itself (2026.11.22, interactive) shows a "Thinking" line with a token count while the model thinks, and no thought text during or after the turn. The apps still show a preview of the thoughts, the desktop app one line per thought and the mobile app the latest one, which the CLI does not.
- Checked with the real Cursor CLI and Gemini 4 Argon High against local servers with the previous code and with this change, with the same prompt (read two files, run one command, answer in one line). The number of thoughts varied from run to run (2 or 3).
- Mobile app on an Android emulator with the current sideload package: with the previous code it showed both thoughts in full while the turn ran; with this change it showed one collapsed trace row during and after the turn, and the thoughts after Show details.
- Built desktop app, run with a hidden window: with the previous code the 2 thoughts were shown as text while the turn ran; with this change 3 thoughts were 3 preview lines with no thought text open, turning the setting on in the Settings dialog during the turn showed all three in full, and when the turn finished the trace closed without a reload. A Claude turn with thinking on the same server showed its thinking as one preview line in the same way. The tool calls and the final answer were shown the same way throughout.
- A turn stopped from the desktop app while a command ran: with the previous code both apps showed the 2 thoughts as text after the stop; with the updated server the mobile app kept them in the collapsed trace. The stopped state of the changed desktop app is covered by its tests and was not run in the app.
- iOS was not run. This change requires an AgentsServer update and a new desktop build.

## 2026-11-28 — Copy a chat's session id from the chat menu

- The menu of a chat in the chat list has a new item directly after Rename Chat, "Copy Session ID": by right-click in the desktop app, by long press in the mobile app. It copies the session id that the chat header shows: the provider's id of the conversation (Codex, Claude, Gemini, Cursor or OpenCode), not the chat id.
- The item reads the server's chat list with session ids each time it is chosen, and copies the id listed for the chat. An app's own chat list carries no session id until a chat is opened, and an id the app has kept can be out of date: a rewind can give the conversation a new id, also when it is done on another device. Read this way, the item also returns the current id after such a change. No chat is opened or selected, and no unread state changes. It is one request; for three chats the answer was 6 KB and took 6 ms on a local server.
- A chat that has not run a turn has no session id. The desktop app then shows "This chat has no session ID yet." in its error notice, the mobile app shows it in a dialog, and nothing is copied. A read that fails shows its reason in the same place.
- Checked in the built desktop app, run with a hidden window, against a local server with three chats: two given a Claude and a Codex session id through the API, with no model call, and one without. The app's clipboard write was recorded inside the app, so the system clipboard was not changed. For the open chat, and for a chat that was never opened and was marked unread, the recorded text was the chat's session id; the server received one request for its chat list and none for a single chat, and the unopened chat stayed unselected and unread. For the chat without an id the notice appeared and nothing was recorded. The open chat's session id was then changed in the server's stored state while the server was stopped: after the restart the header still showed the old id, and the item copied the new one. With the server stopped the notice showed the connection error. The item and the notice were checked in English and in Chinese.
- Checked in the mobile app on an Android emulator, with this JavaScript bundle in the current sideload package, against the same server, by pasting into the search field. The id copied from a chat that was not opened on the phone was that chat's session id, and the chat stayed unread. The id copied from the open chat was its session id. After that chat's id was changed on the server in the same way, Copy session in the chat details still copied the old id, and the menu item copied the new one. The chat without an id showed the dialog, and the clipboard kept the id copied before. With the server stopped the dialog showed the connection error. iOS shows the same menu and was not run.

## 2026-11-28 — Find a chat by its session id in the @ picker

- The @ picker in the composer found a chat by its title, folder or chat id. It now also finds a chat by its session id: the id the chat header shows, which the desktop header also copies. This works in the desktop app and in the mobile app, for Codex, Claude, Gemini, Cursor and OpenCode session ids, in any letter case.
- A part of the id also finds the chat. It is listed after chats whose title matches and after close matches, where a part of a chat id is listed. A complete chat id or session id lists its chat first. Before, a chat whose title quotes the id was listed above the chat the id belongs to.
- Why it did not work: an app's chat list carries no session id until a chat is opened, and the hub's list of each server's chats carried none. The desktop picker therefore knew the session id only of chats opened since the app started, and the mobile picker did not compare session ids at all. A server's chat search record now carries the session id (`provider_session_id`), the hub passes it on unchanged, and the picker reads it from the hub's list, also for chats on the server in use. No request was added: the picker reads that list once each time it opens, as before.
- The server that holds a chat must run this version. Until then a chat on another server is found by title, folder and chat id as before, and a chat on the server in use by its session id only after it was opened in the app. A chat that was never opened is found by its session id only while it is among the 500 chats the hub lists for its server, and only when the hub's list is available.
- Not changed: the desktop Search chats dialog and the @ mention in an edited message or a scheduled-job prompt. They search the app's own chat list, so they find a chat by its session id only after it was opened. `GET /api/chats/search` with a query matches title and folder, as before.
- Checked in the built desktop app, run with a hidden window, against a local hub with one remote server, with chats given Claude and Codex session ids through the API and no model call. Before the change, a part of a session id listed only a chat whose title quotes it, or nothing. With the change, a part and the complete id listed the chat, on the hub (chats never opened in the app) and on the remote; the complete id listed its chat above the chat whose title quotes it; choosing the row inserted the chip; and typing a 37-character query one character at a time sent one request to the hub. With the remote on the previous server version, its chats were found by title and chat id and not by session id. The picker lists only chats of providers that can receive a message there, which were Claude and Codex; the other providers' ids are covered by tests.
- Checked in the mobile app on an Android emulator, with this JavaScript bundle in the current sideload package, against the same hub and remote. In the picker's search field, a part of a Claude session id listed the chat whose title quotes it and then the chat the id belongs to, which had not been opened on the phone; the complete id listed that chat first; a part and the complete id of a chat on the remote listed that chat, and choosing it put its chip in the composer. iOS was not run.

## 2026-11-27 — Answer Canvas edit requests in per-thread side chats

- An Edit comment on a Canvas no longer starts a turn in the chat. Like an Ask comment, it is answered in its thread's side chat by a copy of the chat as it stands. The copy changes the Canvas file as the comment asks and runs the canvas check, and its short summary becomes the thread's reply. The chat's own conversation is not changed and does not record the edit.
- What runs at the same time: the questions of one chat run in parallel. Edit requests on one Canvas run one after another, and edit requests on different Canvases run in parallel. The order was added after a test without it: two Gemini copies changed one Canvas at the same time, both replies reported the change, and the file held only one. A thread still takes one message at a time.
- Codex: the copy has the chat's approval policy and sandbox. An approval that the chat's settings require appears among the chat's pending approvals, and the edit waits for it up to an hour.
- Claude: an edit runs in a side chat when the chat has full access, which is the default. In any other permission mode it starts a turn in the chat, as before.
- Gemini and Cursor: the copy has the chat's permissions. In a mode that needs approval the edit is not applied, and the reply says so if the CLI says so.
- Questions still run without write tools on every provider. OpenCode chats, chats whose provider conversation has not started and comments from clients without side chat support still start a turn.
- Known limits: an edit in a side chat and the chat's own turn can both write the same Canvas file at the same time. A rewind restores the Canvas of the turn that is kept, also when a side chat changed the file after that turn. The desktop Canvas reloads the changed file when the reply ends; the mobile Canvas shows the reply at once and the changed file after a reload.
- Verified through the server API against an isolated server with live Codex, Claude, Gemini and Cursor chats. Two edit requests on one Canvas and one question were sent at once. On each provider both changes were in the file, the file passed the canvas check, the question was answered from the chat's context, a second message in an answering thread was refused, and no session copy, fork or side process was left. The chat showed no new turn, and in the following 15 seconds none was added from the provider's own history. All three replies were complete after 26 s on Claude, 30 s on Codex, 56 s on Gemini and 164 s on Cursor.
- Also verified there: on Claude, a question about an element that displays an earlier edit request was answered as a question and left the file unchanged, and an edit request in a chat set to plan mode started a turn in the chat. On a Codex chat that asks before every command, the fork's three requests were answered among the chat's pending approvals and the edit completed.
- Checked in the built desktop app, run with a hidden window against such a server, on a Codex chat: an Edit comment typed in the Canvas pane showed as working, and 20 seconds later the page showed the changed sentence and the thread showed the summary, without interaction and without a turn in the chat. The mobile app was not run.

## 2026-11-27 — Reload a Canvas on mobile after a comment changed it

- A comment answered in its thread's side chat starts no turn in the chat. On a server that answers Edit comments this way, the mobile Canvas showed the reply in the thread and kept showing the Canvas as it was before the edit, until it was reloaded or reopened. The mobile app now checks the revision of the Canvas when the server announces a comment change, as it does when a turn starts or ends and as the desktop app does, and reloads the Canvas when the revision changed.
- Checked on an Android emulator with this JavaScript bundle in the current sideload package, against an isolated server that answers Edit comments in side chats, with a live Claude chat. An Edit comment sent from the phone renamed a heading. Before the change the thread showed the reply and the page kept the old heading; with it the page showed the new heading without interaction. The chat received no turn in either run. The desktop app, open on the same Canvas in its Source view, showed the new source without interaction. iOS was not run.

## 2026-11-27 — Collapse Canvas comment threads to one line

- The comment list of a Canvas showed every thread with all its questions and answers, so a thread with long answers covered most of the Canvas, and nothing took it out of view: a thread's header offered only Resolve and Delete. In the desktop app and in the mobile app every thread is now collapsed until one is chosen. A collapsed thread is one line: its number, the element it is about, Resolve and Delete. A thread expands as it was selected before, from its pin in the Canvas, from its line in the list, or when a comment is sent. The expanded thread shows its questions, answers and reply box, and the Canvas outlines its element. Expanding one collapses the one that was expanded, and the list shows the expanded thread from its header. The header of the expanded thread ends with a Collapse button. Collapsing leaves the thread unresolved and keeps a reply being typed for when the thread is expanded again. On mobile the on-screen keyboard closes with it.
- An answer can arrive, or fail, while another thread is expanded. The line of a collapsed thread says "Waiting for the agent…" or "The agent is working on it…" while a reply is pending, and "The reply failed", "Stopped" or "Removed from the queue" when its latest reply ended that way. These are the texts the expanded thread shows under the question; a completed answer adds nothing to the line. Resolved threads follow the same rule in the Resolved section: one line each until expanded.
- Checked in the built desktop app, with a hidden window, against a local server holding five unresolved threads: one answered, one with a queued reply, and three whose latest reply failed, was stopped or was removed from the queue. Each collapsed line showed its text on one line, also with the Canvas at its minimum width of 280 px, and the answered thread showed none. The Collapse button, by mouse and by Enter, returned an expanded thread with long answers to its line; the server still listed the threads as unresolved, and expanding again showed the typed reply. Expanding a thread taller than the list from its pin, while a thread above it was expanded and the list scrolled to its end, showed the thread from its header. On an Android emulator with this JavaScript bundle in the current sideload package the collapsed lines showed the same texts, a tall thread expanded below an expanded one was shown from its header, and Collapse returned it to its line, closed the keyboard and kept the typed reply. iOS was not run.

## 2026-11-27 — Keep a file download running through a server switch and show its progress

- Downloading a chat file to disk in the desktop app stopped when the user switched to another server: the switch cancelled the requests of the server that was left, the download ended with "This operation was aborted", and the partial file was removed. The app also showed nothing while a download ran, so a slow download could not be told from a stuck one. A download now uses a connection of its own and continues after a switch until the file is complete. Opening or previewing a file still stops at a switch, and so does a download whose save dialog is still open when the user switches.
- While a download runs, the notice area at the top right shows one line per file with its name, the bytes received, the file size and the percentage, updated at most four times per second. The line goes away when the download ends. A failure appears in the error notice as before.
- Checked in the built app against two local servers, the first reached through a link limited to about 1.4 MB/s, with a switch to the second server 9 seconds into a 60 MB download. Before the change the download ended at the switch with "This operation was aborted" and no file was left. After it the line advanced from 4% to 98%, the download finished 46 seconds after it began, and the file matched the source checksum with no partial file left.

## 2026-11-27 — Let Codex finish building its thread index at its first start

- On a server whose home directory is shared between machines, each installation keeps its own Codex thread index. The deploy copies it from the shared home; a home with none to copy leaves Codex to build one from every stored session at its first start, before it answers the server. With 2254 sessions on a shared mount this took 29 seconds, and the server stopped waiting after 30 seconds: the first Codex message on a new installation failed with "initialize timed out after 30s". The interrupted build then made every later start wait 30 seconds and fail, and still did 9 minutes later. The server now waits for this first answer as long as it waits for a thread to start, 300 seconds by default; a Codex that never answers is reported after that time instead of after 30 seconds.
- Checked with the real Codex program on that mount under a 10-second limit: before, the start failed and left the index marked as being built with 831 of 2254 sessions; after, it succeeded in 26 seconds with the index complete. In the server, with a Codex that answers 40 seconds late, the message ended without an answer after 30 seconds before the change and was answered after 47 seconds with it.

## 2026-11-26 — Recover hub sign-in on a remote after its connection dies silently

- A remote server gets provider sign-in from the hub over a separate SSH connection that the hub opens to it. When that connection died without a close reaching the hub, the hub kept waiting on it, and Codex, Cursor and Gemini on that remote reported "Hub provider login is unavailable" until the hub was restarted or the operating system's TCP keepalive ended the connection, about two hours later. The hub now sends a keepalive on this connection every 10 seconds, as it does for the tunnels, and opens a new connection once three go unanswered.
- On the remote, a relay process passes sign-in requests to the hub, and one relay runs per installation. A relay left on a dead connection used to keep that place until the remote's own TCP timeout, so the relay of the hub's next connection could not start. A relay now ends when the hub does not answer one of its lines within 120 seconds, and a relay that finds the place taken sends the running one a line to pass to its hub. Measured over a real SSH connection with the remote session frozen: the hub's end closed after 37 seconds, and sign-in worked again through a new relay after 180 seconds. Before, both ends were still waiting after 85 seconds and a second relay failed to start.

## 2026-11-26 — Stop showing a Canvas comment turn twice

- A Canvas comment that starts a chat turn shows in the chat as a short line naming the canvas and the element, while the agent is sent a longer prompt. History sync compared the agent's transcript with the chat by text, found no match, and added the prompt to the chat as a second message. Sync now reads such a transcript record as the line the chat shows.
- Verified against an isolated server with live Codex and Claude chats: an Edit comment was followed by one imported copy of its turn before the change and by none after it. Copies already in a chat stay there.

## 2026-11-26 — Canvas questions in side chats on mobile

- An Ask comment sent from the mobile Canvas is answered in its thread's side chat, as on desktop, and no longer starts a turn in the chat. The Canvas reads its threads again when the server announces a change and when the chat's stream is live again, so a reply, also to a question asked on another device, appears without reopening the Canvas.
- Verified on an Android emulator with this JavaScript bundle in the current sideload package, against an isolated server with a live Codex chat. A question asked on the phone showed as working and then its answer without interaction, and the chat received no turn. A question asked from another client appeared on the phone as working after 2 s and with its answer after 8 s. iOS was not run.

## 2026-11-25 — Write Canvas subpages as paper sections

- The Canvas authoring guide reserves summary-style writing for the overview. Technical subpages develop the background, motivation, method, implementation, data and training or execution path, then explain the evidence. Supporting derivations, full configurations, and extended results go in a linked appendix.

## 2026-11-25 — Show actual inputs and outputs in Canvas reports

- The Canvas authoring guide asks for a self-contained input and output example in the overview and each subpage when source records are available. It calls for actual values, the operation between them, and how to interpret the result, with source references for verification.

## 2026-11-25 — Connect Canvas overview diagrams to subpages

- The Canvas authoring guide requires a diagram near the start of the overview. In reports with subpages, the diagram links directly to each subpage and headings use the same node names.

## 2026-11-25 — Answer Canvas questions in per-thread side chats

- An Ask comment sent from the desktop Canvas no longer starts a turn in the chat. Each comment thread has its own side chat, and each question is answered by a copy of the chat as it stands: a native fork on Codex, a native side question on Claude, and a copy of the native session resumed without write tools on Gemini and Cursor. The questions of several threads are answered at the same time, including while the chat runs a turn. A thread takes one question at a time, a follow-up is told the thread's earlier questions and answers, and deleting a thread stops its running answer. Claude's side question has no tools, so it answers from the conversation without reading the Canvas file.
- Edit comments, OpenCode chats, chats whose provider conversation has not started, and comments sent from mobile still start a turn; an Edit in a thread tells the chat the thread's side chat exchanges first. A phone showing a thread asked from the desktop shows its reply after its next refresh.
- Verified in the built desktop app against an isolated server with live Codex, Claude, Gemini and Cursor chats. Two questions asked through the Canvas pane showed as working at the same time and were answered from the chat's context; the chat received no turn. Through the server API on each provider, a turn running in the chat finished unaffected, a follow-up's answer quoted its thread's previous question, a second question in a thread that was still answering was refused, and deleting a thread during its answer left no side chat process and no session copy. Mobile is unchanged and was not exercised.

## 2026-11-25 — Skip a configured cluster home the ssh user cannot write

- A default deploy to a cluster took the first configured home that existed on the host. On a cluster whose image holds that path as a root-owned directory, the upload failed with "mkdir: cannot create directory …: Permission denied". The probe now takes the first home the ssh user can write, so the deploy uses the next configured home. An existing install is still taken first. The log line reads "<home> is missing or not writable on <host>; installing in <directory>."
- Verified on such a cluster: the previous probe chose the unwritable home and the changed probe chose the next configured home. A default deploy through the hub then installed there, and the server answered through the hub with that home as HOME.

## 2026-11-25 — Keep completed Gemini turns that wrote a large native session file

- A first Gemini turn whose native session file exceeded 64 MiB, or held a record above 16 MiB, ended with "Gemini CLI completed without saving a resumable session" and lost its final answer and native identity. The saved-session check now reads the whole file, as native resume does, and allows 64 MiB per record.
- Verified with a guarded-subprocess test that writes a 68 MiB session file, and against a 96 MiB session file from a real research turn (largest record 20 MiB, read by the check in 0.28 s). A live turn through a restarted server has not been exercised yet.

## 2026-11-25 — Give Gemini native file tools access to the chat's Canvas directory

- AgentsServer prepares the Canvas authoring guide and SDK declarations for Gemini and includes that chat's directory in the CLI workspace. In a disposable chat, the desktop composer sent a Canvas request to live Argon. The CLI read the guides, wrote the TSX with its native file tool, ran the checker and returned a report the server could render.

## 2026-11-25 — Default new Gemini chats to Full access

- New Gemini chats start with native file and shell tools enabled. Desktop and mobile show the server's default until a chat has its own selection. The desktop permission picker now sends that selection to the server.
- Verified on packaged macOS build 154 and Android build 96. Both created chats with Full access and saved an explicit Plan choice. The native CLI wrote a file and used the shell to copy its contents into a disposable Canvas directory. A separate live Argon turn also completed both file and shell tool calls.

## 2026-11-25 — Select Gemini reasoning per chat

- The model menu offers Low, Medium and High for Argon on desktop and mobile. The selection is saved with the chat and applies to subsequent generation requests. Server default leaves the Gemini CLI's native reasoning settings in effect.
- Packaged desktop build 153 and Android sideload build 95 selected High and Medium respectively through the composer. An isolated upstream observed the selected levels on native Gemini CLI requests. Clearing the choice restored the workspace setting. A separate live Argon call through the CLI with High completed successfully.

## 2026-11-25 — Keep Gemini visible in folder chat menus

- Desktop and mobile folder menus show Gemini on servers that support it. When the CLI is unavailable, selecting the entry explains the server diagnostic. When health reports that Gemini has recovered, both clients refresh a previously unavailable model catalog.
- Verified with macOS build 152 and Android sideload build 94 from `49e22009`. In each packaged client, a folder menu explained a simulated budget failure and created no chat. After the same isolated server reported recovery, the menu created a Gemini chat without restarting the client.

## 2026-11-24 — Native Gemini CLI chats on desktop and mobile

- Desktop and mobile clients can create Gemini chats, select a model and tool permissions, import native conversations by workspace, and update the CLI on the selected server. The server streams text and tool activity and retains the native identity for follow-ups.
- Managed remotes reach the model gateway over their existing Hub SSH connection. Each remote receives a separate gateway token. A standalone installation reads its own credential.
- Verified with Gemini CLI 0.71.1, an isolated AgentsServer, Electron and an Android emulator. Both clients completed a tool call and a follow-up. Both clients updated the CLI. Android reopened the originating chat from its completion notification. OpenSSH isolation, native Stop, queued resume and scoped chat delivery were exercised with a local model fixture. Production inference acceptance remains pending.
- Local macOS build 150 and Android sideload build 92 were built from client commit `f031cce7`. The packaged Electron renderer and installed Android APK each completed two turns against the isolated server and model fixture.
- Repacked macOS build 151 and Android sideload build 93 from `4363e934`. The packaged Electron runtime files, Android JavaScript bundle and Android native libraries matched builds 150 and 92 byte for byte.

## 2026-11-23 — Explain Cursor provider exhaustion and preserve recoverable sessions

- A failed native request reporting `[resource_exhausted]` now records a fixed diagnostic on both the error and the terminal event. Clients can display the provider code without exposing stderr or private provider text. A failed turn still has an empty assistant result.
- If the first turn hits this limit, AgentsServer keeps the native session ID only after verifying that Cursor saved the conversation in the original workspace. The next user message can resume that session. An error does not mark instructions or fork memory as delivered.
- Verified with an isolated server and Android build 91. A controlled failure after a real Cursor turn displayed the provider reason. A manual follow-up reused the same native ID, recalled a code word and cleared the latest-run warning. Provider capacity and quotas are enforced upstream. This change requires an AgentsServer update.

## 2026-11-23 — Keep a selected Cursor model usable after a catalog timeout

- When Cursor was signed in but model discovery timed out, the server returned only Auto. Sending from a chat pinned to another model then reported that the model was unavailable. The desktop and mobile clients now let Cursor validate the saved selection when the list is incomplete. A complete listing, an explicit plan restriction and an unavailable runtime still enforce their existing checks.
- The default option displays the active model reported by `agent about`, including its reasoning effort. The native model list can mark Auto as the default even when the CLI is configured to run a named model.
- Verified the same pinned Argon High chat from an isolated Electron app and iPhone simulator. Both sent through an authenticated AgentsServer while its model-list command timed out, and both displayed real Cursor replies. The Codex native default completed a separate GPT-6.2 Sol turn. Availability is source only.

## 2026-11-23 — Hub sign-in for managed agents and Cursor on desktop and mobile

- A hub deployment enrolls the SSH remote for Codex and Cursor sign-in. The remote runs each turn in its own workspace with a provider access token issued through the hub. The hub retains the refresh credential.
- The Mac and Android server menus support updating Cursor alongside Claude Code and Codex. New Chat uses the selected server's runtime catalog. Cursor turn notifications open the originating chat and server.
- An isolated hub and SSH-managed server completed real Codex and Cursor turns with an empty remote login store. The remote still had no native login files after both turns. An active request on an earlier server completed before the deployment replaced its process.
- Desktop build 149 and Android sideload build 91 were built from `99cce719`. Both clients updated Cursor on the selected server. In the Android emulator, sending a Cursor message and pressing Home during the run produced an OS notification. Tapping it reopened the originating chat and its reply. The mobile app keeps an existing primary server connection for running turns while its process can execute. iOS device notification delivery was not exercised.

## 2026-11-23 — Cursor remembers the first chat after a fresh CLI login

- AgentsServer now creates Cursor's native `chats/` directory before linking it into a temporary tool profile. Previously, the CLI could save a new user's first turn inside that profile and lose it during cleanup.
- Verified with Electron, an isolated AgentsServer and Cursor CLI `2026.11.22-e9042b2`. A second turn recalled a random value supplied in the first, and both completed with the same native Cursor session ID. The focused server suites passed 101 tests and the server package built locally.
- Availability is server source. Other hosts receive the fix with an AgentsServer update.

## 2026-11-21 — Desktop browser tabs load every page through the server (desktop 148)

- Reported: on a desktop whose server is on another network (a mirror of
  another Mac's hub), a browser tab showed `Could not load
  https://google.com/: ERR_SOCKS_CONNECTION_FAILED`.
- Cause. A tab's connections go through a SOCKS proxy in the app. The proxy
  sent a loopback address through the server and dialed every other host
  from the Mac the app runs on, without the system's proxy settings. A host
  that this Mac cannot reach itself failed, although the server reaches it.
  The phone app has sent every host through the server since 2026-10-09.
- Change. When the server takes a host for a tab's tunnel (capability
  `browser_tunnel_hosts_v1`, a server with an access token), the desktop
  sends every connection of a tab through the server, which resolves and
  dials the host. A page then loads from the server's network, as on the
  phone. `localhost` in a tab is the server's loopback, as before. With a
  server without the capability nothing changes.
- All connections of a tab to other hosts share one of the tab's 16
  tunnels, so the ports a tab visits on other hosts are not limited to 16.
- The app reads the capability once, when a tab is first prepared. A failed
  health check, which clears the app's copy of the server's capabilities
  until the next good one, does not switch an open tab back to dialing from
  the Mac.
- An upload that starts before the tunnel's connection to the server is
  open is now held until it opens. Before, a connection that had sent more
  than 4 MB by then was closed. This also applies to forwarded ports.

```text
Change and expected user behavior: a desktop browser tab loads a page of any host through the selected server, so a page the server reaches loads although the Mac is on another network; localhost in a tab is still the server's loopback.
Source commit / app build / server version: branch fix/desktop-tab-through-server; desktop 148; no server change for this entry (the capability exists since 2026-10-09).
Test surface: unit tests of the tab's proxy, the tunnel manager, the server client and the service's wiring, each with a mutation check; the built desktop app in a hidden window against an isolated server with an access token, driven with real pointer and key events (a tab opened from a folder's menu, the address typed, Enter).
Actions exercised and observed outcomes: (1) Final build, server on the same Mac. A page on an address of the Mac that is not loopback: loaded; the server's log shows the tab's tunnel with that host and port. Build 147 loads the same page with no tunnel in the server's log. A page on the server's loopback (`http://localhost:<port>/`): loaded, tunnel without a host. A page that posts 8 MiB to the non-loopback address over plain HTTP: the page's server got 8,388,608 bytes. `https://www.google.com/`: title "Google"; the server's log shows the tab's tunnels to that host and to four other hosts of the page, all on port 443. (2) Another network, run on the branch before the review changes (one tunnel per tab, capability read once, held upload): a server on a remote machine reached through an ssh forward, a page on an address of that machine to which a connection from the Mac times out. Build 147: "Could not load …: ERR_SOCKS_CONNECTION_FAILED" after 10.2 s. Branch: loaded after 1.0 s, tunnel with the host in that server's log.
Real boundaries exercised; any mocked/stubbed boundaries: real server processes, the built desktop app with its per-tab proxy and a real webview, real page servers, a public site. The app's window was hidden. No hub was between the app and the server.
Focused regression / typecheck / production build: tsc; the production build; the full desktop suite, 5,574 tests; all 8 server shards. Two server tests that wait on a timer failed with four shards running at once; they pass alone, on this branch and on main. One desktop run under that load reported an unhandled EBADF from an upload test with every test passing; a second run did not.
Remaining limitations or blocked acceptance: (a) A tab now loads from the server's network: a host that only the Mac reaches does not load in a tab; Open Externally opens it in the system browser. WebRTC media, which is UDP, does not go through the proxy. (b) The app cannot slow the server down. When a page reads a response slower than the server sends it, the app holds up to 128 MB per connection and then closes the connection. This was the rule for loopback pages and now applies to every page; it was not measured with a large media file. (c) The tab's proxy listens on the Mac's loopback without authentication, from the tab's first use until the tab is deleted or the profile changes, as before. Through it a process on the Mac now reaches every host the server's network reaches; before, the server's loopback only. (d) A server that gains the capability while a tab is open is used for that tab after the app restarts or the profile is selected again. (e) A tab with 16 loopback ports open has no tunnel left for other hosts. (f) Not checked through a hub to a remote in the real app; the hub passes the host to the remote, which the phone app uses.
Availability: desktop 148 built locally.
```

## 2026-11-21 — View message shows mail sent to a chat on another server (server)

- Reported: on the card of a message an agent sent to a chat on another
  server, View message answered `Could not load full message: cross-chat
  handoff was not found`.
- Cause. A card keeps the first 4,096 characters; View message reads the
  whole body from the server (`GET /api/cross-chat/handoffs/{id}`). The
  route looked only among the envelopes of mail between chats of one
  server. Mail to a chat on another server is kept in the sending server's
  outbox, with its whole body and also after delivery, so the route found
  nothing. The receiving server stores the message as an ordinary envelope:
  its card worked.
- Change. For an id that is not among the envelopes, the route reads the
  outbox. Only mail is answered; a read receipt or a title in the outbox is
  no message. Mail that was not delivered is answered with the status
  `failed` and its error.

```text
Change and expected user behavior: View message on the sender's card of mail to a chat on another server shows the whole message.
Source commit / app build / server version: branch fix/desktop-tab-through-server; server 1.0.7-beta.11 plus the branch; no app change for this entry.
Test surface: a unit test through the real route with the real outbox functions, with two mutation checks; an isolated server on a copy of a real ledger holding one chat, read over HTTP and through the built desktop app.
Actions exercised and observed outcomes: (1) HTTP, a delivered and read message of 10,700 characters. Server before the change: 404 "cross-chat handoff was not found". After: 200, the body's length and SHA-256 equal the values in the card's event, inbox state read. (2) The built desktop app, View message pressed on that card. Server before the change: the card shows "Could not load full message: cross-chat handoff was not found". After, on the final tree: the button reads Show less, no error, the card's text grows from 676 to 8,325 characters. The isolated server started no run and delivered nothing.
Real boundaries exercised; any mocked/stubbed boundaries: a real server process and the built desktop app. The chat was a copy without its provider thread; no second server was involved, the message had been delivered before the copy.
Focused regression / typecheck / production build: tests/test_cross_server_mail.py, 30 tests; all 8 server shards, with the two timing failures named in the entry above.
Remaining limitations or blocked acceptance: Cancel on an unread card of mail to another server still answers "not found": the outbox has no operation that takes a message back. A guest of a shared chat cannot read the whole message of any card; the route is not offered to guests. The change takes effect when the server of the sending chat restarts (a hub restart, or a redeploy for a chat on a remote); neither was done.
Availability: server source only.
```

## 2026-11-21 — Nested folders in the chat list (desktop 147, Android 90)

- A folder can be in another folder. A folder's name is its path:
  `Work/Papers` is the folder Papers in Work. The server keeps names only
  (a chat's folder, a tab's folder, the folder order), so it is not changed
  and needs no restart; every device still shows one folder order. An app
  from before these builds lists `Work/Papers` as one folder of that name.
- Both apps list every folder directly before its subfolders, under its own
  name, indented by its depth. A parent that exists only in a subfolder's
  path is listed too. A collapsed folder hides its chats, its tabs and its
  subfolders; its header then counts the chats of the subfolders and shows
  their status dots.
- A folder's menu has New Subfolder and Move Folder To, which offers the top
  level and every folder except the folder itself, its subfolders and its
  parent. Rename Folder edits the folder's own name. A rename or a move
  renames the subfolders, their chats and their terminal and browser tabs
  with it; a collapsed folder the folder is moved into is expanded. Before
  this, renaming a folder left its tabs under the old name.
- Delete Folder deletes the subfolders too. Their chats go to the deleted
  folder's parent; from a top-level folder they go to General, as before.
  Tabs are not moved by Delete, as before: a deleted folder that holds a
  tab stays listed.
- Move Folder Up, Move Folder Down and dragging reorder a folder among the
  folders of its parent, with its subfolders. A folder dropped anywhere
  else stays where it was. On the desktop the drop line is drawn where the
  folder lands, below the subfolders of the folder it is dropped after.
- The desktop's chat header and both apps' chat menus list the folders to
  move a chat to in the sidebar's order, by full path. The desktop's next
  and previous chat skip chats hidden by a collapsed parent, and an
  emergency alert expands the collapsed folders its chat is in.
- A `/` in a folder name now separates a folder from its parent: a folder
  that was named `A/B` before is listed as B in A, and A is listed as its
  parent. Nothing is renamed on the server until the user renames, moves or
  deletes that folder.

```text
Change and expected user behavior: folders can be nested on the desktop and on the phone; a folder is created in, moved into, renamed, reordered and deleted with its subfolders; every device shows the same tree.
Source commit / app build / server version: branch feat/nested-folders; desktop 147; Android 90; server 1.0.7-beta.11, unchanged.
Test surface: unit tests of the path functions (the same cases in both apps), of the desktop's sidebar, store, dialogs and chat header, of the phone's section order, drop rule and rendered sidebar; the built desktop app in a hidden window against an isolated server; the phone app on an Android emulator against an isolated server.
Actions exercised and observed outcomes: (1) Desktop, real pointer and key events, 23 checks, each read from the page and from the server: New Subfolder from a folder's menu (dialog titled with the parent; listed under it, indented 12 px; added to the shared order); a chat moved into the subfolder from its menu; a subfolder of a subfolder with a browser tab opened from its menu; a collapsed folder hides subfolders, chats and tabs and counts the hidden chat; Move Folder Down moves a folder past its sibling with its subfolders; Move Folder To another folder renames the chat, the tab and the order on the server; Rename shows the own name and renames in the parent; Move Folder To Top Level; Delete of a top-level folder with a subfolder sends the chats to General; dragging a folder above a sibling, a subfolder above its sibling, a folder with its subfolders to the top; a subfolder dragged over a top-level folder shows no drop line and changes nothing; the line of a folder dropped after a folder with subfolders is under the last subfolder; a folder moved into a collapsed folder expands it. (2) Phone, taps, long presses and drags sent to the emulator, 13 checks on the final code, read from the screen and from the server: the tree built from names another client stored; collapse hides subfolders and counts 3 chats; the destinations Move Folder To offers; a folder moved into a collapsed folder expands it and renames two chats and the order; Rename shows the own name and renames in the parent; New Subfolder; Move Folder Up past a sibling and its subfolder; Delete of a subfolder sends its chat to the parent; Delete of a top-level folder with subfolders sends four chats to General; a top-level folder dragged below the last one; a subfolder dropped outside its parent stays; a subfolder dropped after its sibling moves. On the code before the review changes also: subfolders added by another client appear, and a browser tab opened in a subfolder follows a move to the top level. (3) Rules removed one at a time: each of 13 desktop rules and 5 phone rules makes a test fail.
Real boundaries exercised; any mocked/stubbed boundaries: real server processes, the built desktop app, the phone app on an emulator. The phone package for the check was build 89 with this branch's JavaScript in place of its own; the native code is unchanged. iOS was not built or run; it shares the phone code. The clients' other devices in the phone check were API calls.
Focused regression / typecheck / production build: tsc for both apps; the full desktop suite; every phone test file and the contract tests; the phone helper test added to CI.
Remaining limitations or blocked acceptance: a folder name cannot contain "/" as an ordinary character any more. An app older than desktop 147 or Android 90 lists a subfolder as a flat folder named by its path, and its Rename and Delete act on that one name only. Delete Folder leaves tabs where they are. On the phone a move onto an existing path is refused without a message; the desktop shows one. A folder typed into a chat's folder field with spaces around "/" is stored as typed and listed as a second subfolder beside one stored without them.
Availability: desktop 147 and Android 90 built locally.
```

## 2026-11-20 — Browser tabs and port forwards through a hub: one tab's downloads no longer keep the other tabs from opening (server)

- Reported: a desktop browser tab on a remote showed `Could not load
  http://localhost:…/: ERR_EMPTY_RESPONSE` although the page's server
  answered on the remote.
- Cause, measured. All port tunnels of a remote, the browser tabs and the
  port forwards of every device, go from the hub to the remote through one
  ssh connection. It delivers bytes in the order they were written, and
  megabytes can be queued in it. Another tab on the same remote showed about
  125 videos and fetched them again whenever its list changed. While it did,
  a request through that connection had no answer for 58 s; the hub's other
  connection to the same remote answered in 1.0 s (median). The hub gives a
  tunnel 10 s to open and then refuses it, and the tab shows the error. That
  day the hub refused 617 of 975 tunnels to the video page's port and 7 of
  65 to the reported page's port.
- A hub now opens a tunnel with `flow_control=1`. A remote that knows the
  option answers with one text frame before the first bytes, and from then
  on the hub acknowledges each frame it has handed to its client. The remote
  holds a tunnel back while its unacknowledged bytes would exceed its share
  of a 256 KiB window: the window divided by the number of tunnels that have
  unacknowledged bytes. A tunnel with none always sends one frame of 16 KiB.
  A new tab's first bytes then wait behind about one window instead of
  megabytes.
- A hub with a remote from before the change, and a remote with a hub from
  before it, run without the limit, as before. The apps are unchanged: the
  two new frames stay between hub and remote.
- A tunnel that gets no room for 30 s ends, as one whose send takes 30 s.

```text
Change and expected user behavior: while one tab on a remote downloads continuously, other tabs and port forwards of that remote open in seconds instead of failing with ERR_EMPTY_RESPONSE; the download keeps its rate.
Source commit / app build / server version: branch fix/port-tunnel-pacing; server 1.0.7-beta.11 plus the branch; no app change.
Test surface: unit tests of the remote's tunnel bridge and of the hub's proxy; an isolated hub and remote joined by a stand-in for the ssh connection (one queue for all connections, 200 KiB/s, 2 MiB per connection, 0.48 s round trip); the same code over a real link of that kind (a hub on the test machine, a second server instance on the remote host with its own port and state); the built desktop app in a hidden window against the isolated hub.
Actions exercised and observed outcomes: (1) Stand-in link, 80 s. A heavy tab kept six connections downloading 1 MiB files; a light tab asked for a small page on a new connection every 2 s and gave the tunnel 10 s to open. Before: 2 of 37 pages, 35 not opened in 10 s, heavy tab 139 KiB/s, 6 tunnels refused. After: 37 of 37, median 1.92 s, slowest 3.06 s, heavy tab 195 KiB/s, none refused, every file's SHA-256 correct. (2) Real link, 90 s, the same two tabs. Before: 4 of 42 pages, heavy tab 132 KiB/s, 6 tunnels refused. After: 42 of 42, median 3.67 s, slowest 11.43 s, heavy tab 169 KiB/s, none refused; the light page alone took 1.91 s (median); all 48 tunnels ran with flow control. (3) Desktop app on the stand-in link, two browser tabs on the remote, Reload of the light tab pressed 12 times while the heavy tab downloaded. Before: 11 of 12 showed "Could not load …: ERR_EMPTY_RESPONSE" after 10 s. After: 12 of 12 showed the page, median 2.02 s, slowest 2.92 s; heavy tab 185 and 195 KiB/s. (4) Mixed versions on the stand-in link, a new hub with an old remote and an old hub with a new remote: 2 of 27 pages each and heavy tab 173 KiB/s, as before the change, no error. (5) Without a rate limit (loopback): heavy tab 34,389 and 29,946 KiB/s before, 27,797 and 26,601 after; light page 0.24 to 0.28 s before, 0.05 s after.
Real boundaries exercised; any mocked/stubbed boundaries: real server processes and the hub's WebSocket proxy in every run; real ssh to a real remote host in (2); the built desktop app with its per-tab proxy in (3). The ssh connection in (1), (3), (4) and (5) is a stand-in process; the tabs in (1), (2), (4) and (5) are WebSocket clients, not browsers. The phone app was not run: its code is unchanged and it uses the same route.
Focused regression / typecheck / production build: tests/test_port_tunnel.py, 31 tests; the port tunnel cases of tests/test_remote_servers.py; all 8 server shards.
Remaining limitations or blocked acceptance: merged with these review findings open. (a) Acknowledgements travel with uploads, which are not limited: on the stand-in link with both directions modelled, one tab uploading and one downloading, the download ran at 77 KiB/s before and 23 KiB/s after; other tabs failed to open in both (11 of 27 pages). (b) A service that stops reading while it cannot write (a blocking echo), with megabytes of upload on the way: the download waits for an acknowledgement queued behind the upload, and the tunnel ends after 30 s; without flow control it completed (reproduced by a reviewer on loopback). (c) When the remote closes a tunnel, its last frames can reach the client up to 10 s late; no bytes are lost (reproduced by a reviewer). (d) A tunnel cancelled a second time while it ends keeps its share of the window until the server restarts (reproduced by a reviewer). (e) The hub's send to its client does not wait, so the hub acknowledges frames its client has not read yet and a client that reads slowly does not slow its tunnel; two code comments say otherwise. (f) Tunnels that start together can hold more than one window between them until acknowledgements arrive: 2.45 windows for six. (g) Four rules have no test that fails without them: acknowledging only after the announcement, the frame a tunnel with nothing unacknowledged may send when a share is smaller than a frame, the 30 s limit across several waits, the wake-up when a tunnel ends. Needs both ends on this code: nothing changes until the hub restarts and a remote is redeployed.
Availability: server source only.
```

## 2026-11-17 — Canvas: the download leaves out the source, half the bytes; the phone keeps a Canvas on screen when a check fails (server, desktop 146, Android 89)

- A Canvas arrived as one record with its source and its compiled bundle.
  The page needs the bundle only. For a 1.3 MiB report the record was
  686,513 bytes gzipped; without the source it is 343,241.
- The server can now leave the source out of the record (`?source=false`)
  and serves the source on its own, with the revision it belongs to. The
  record carries the source file's size, so a client that holds a record
  without its source can still compare its copy with the list. A client
  that does not ask for the option gets the record as before.
- Desktop and phone read the record without its source. The source view
  reads the source when it opens; on the phone that view opens from the
  notice of a Canvas that did not compile or reported an error. A draft
  stays in the editor while the source of a newer record is read. A server
  without the option still sends the source in the record, and the clients
  use it.
- Phone: a check that fails while a Canvas is on screen now leaves it there
  and shows the reason above it, as on the desktop since build 145. The
  chat's next turn checks again, and so does Reload. A Canvas the server no
  longer lists, and a Canvas whose runtime did not arrive, show the error
  in their place. An indicator in the top bar shows a check that runs while
  a Canvas is on screen.
- Saving a source on the phone and the runtime download on the desktop get
  180 s, like the record.

```text
Change and expected user behavior: a Canvas opens and follows edits in about half the time over a slow link; on the phone a failed check leaves the Canvas readable.
Source commit / app build / server version: branch feat/canvas-smaller-download; desktop 146; Android 89; server 1.0.7-beta.11 plus the branch.
Test surface: unit tests of the server's Canvas routes and of the desktop client, service and pane; the phone client's test and the phone's source-text contract tests; an isolated server behind a local forwarder that limits server-to-client bytes for all connections together, with the built desktop app (window hidden, driven over CDP) and with the phone app on an Android emulator (the branch's JavaScript in the build-88 package, driven with adb and uiautomator).
Actions exercised and observed outcomes: (1) Sizes on the isolated server, gzipped: a copy of the reported Canvas 686,513 bytes with its source, 343,241 without, the source alone 342,992; a synthetic Canvas with a 1.32 MB source 755,825, 380,304 and 378,456. (2) Desktop at 20,000 bytes/s: after an edit the new version replaced the old one 20 s after the signal; the build before this change took 40 s. The cached copy on disk is 1.34 MB instead of 2.67 MB. (3) Desktop source view at 20,000 bytes/s: "Loading Canvas source…", then the source after 18 s; a typed line was saved and is in the file. A second typed line stayed in the editor while the Canvas was edited on the server and the check ran (18 s), with the note that the Canvas changed; Discard then showed the new version's source. The server's log shows the record read first and the source read after it. (4) The same desktop build against a server without the option: the record came with its source, the source view showed it at once and the save worked; that server answers 405 to a source read, which the app did not send. (5) Phone at 20,000 bytes/s: Reload after an edit showed the indicator with the old version on screen, and the new version after 23 s. (6) Phone at 1 byte/s: after 33 s the notice appeared above the Canvas, which stayed; with the limit removed, Reload cleared the notice within 2 s. (7) Phone, a Canvas that does not compile: "Show source" read the source and the editor showed it within 3 s; text typed there stayed in the editor after the file changed on the server and Reload ran a check. (8) Phone, a Canvas deleted on the server whose copy the phone held: the error replaced the copy within 3 s. No fatal exception in logcat.
Real boundaries exercised; any mocked/stubbed boundaries: a real server process, HTTP through the forwarder, the built desktop app and the phone app on an emulator. The desktop's change signal was raised in the page by script, as in the entry below; the phone's checks were started with its Reload button. The phone ran the branch's JavaScript inside the build-88 package; build 89 itself was not driven. The phone's rule for a runtime that did not arrive is covered by no test that executes it. iOS was not built. The reporting Mac's link was not used.
Focused regression / typecheck / production build: tests/test_agentsdock_canvas.py; CanvasPane.test.tsx, service.test.ts and server-client.test.ts; the full desktop suite, 5,533 tests; all 8 server shards; the phone's AgentServerClient, canvas-cache, canvas-page and chat-outputs tests and its 450 contract tests; tsc for desktop and phone; electron-vite build.
Remaining limitations or blocked acceptance: from a hub that has not restarted, or a remote that has not been redeployed, the record still comes with its source and nothing is saved. A desktop older than 146 cannot check a Canvas whose cached copy a newer desktop wrote without the source; it shows the copy with the notice. The source view reads the source again for each new revision. A source save still sends the whole source and receives the whole record.
Availability: desktop 146 and Android 89 built locally; the server part is source only until the hub restarts and the remotes are redeployed.
```

## 2026-11-17 — Desktop Canvas: a large Canvas over a slow link no longer turns into a timeout error or stays on an earlier version (desktop 145, server)

- Reported from a Mac that uses another Mac's hub over a slow link: a Canvas
  being read turned into `Error invoking remote method 'canvas:get':
  TimeoutError`, and the pane kept showing an earlier version of a report
  that an agent was editing.
- Cause, measured. A Canvas arrives as one record with its source and its
  compiled bundle: 0.65 MiB gzipped for a 1.3 MiB report. That link carried
  it in 12, 24 and 37 s, and after an edit the server began to answer 8 to
  10 s late. The desktop ended the request at 30 s, its default for every
  request. The pane then replaced the Canvas with the error text. The disk
  cache kept the last revision whose download had finished within 30 s, so
  each reopen showed that revision and then the error again.
- The desktop now gives the Canvas download 180 s, as the phone app does.
  Saving an edited source gets the same time: that request carries the
  source up and the record down.
- A check that fails while a Canvas is on screen leaves it there and shows
  the reason below it. The chat's next turn checks again, and so does
  Reload. With no copy on screen, or when the server no longer lists the
  Canvas, the error shows in its place, as before.
- The Reload button spins while a check with the server runs. During a slow
  download the pane still shows the earlier revision; the spinning button
  tells that a check is under way.
- Server: the late answer after an edit came from the way the source reached
  the compiler. Python fed the compiler's input pipe 512 bytes at a time on
  macOS (4,096 on Linux) and waited for its interpreter lock between writes,
  which takes long while other threads of the server are busy. The compiler
  now reads the source from a temporary file. The compiled JavaScript is the
  same, byte for byte.

```text
Change and expected user behavior: over a slow link a large Canvas opens and follows an agent's edits instead of ending in a timeout error; a failed check leaves the Canvas readable; on a busy server an edited Canvas compiles in seconds.
Source commit / app build / server version: branch fix/canvas-slow-link-refresh; desktop 145; server 1.0.7-beta.11 plus the branch; Android unchanged.
Test surface: unit tests of the desktop client and the Canvas pane; unit tests of the server's Canvas module; an isolated server behind a local TCP forwarder that limits server-to-client bytes for all connections together, with the built desktop app (main's build and the branch's build, each with an empty profile, window hidden) driven over CDP; the compile timed in a Python process with busy threads.
Actions exercised and observed outcomes: (1) The report, measured on the reporting Mac's link: the record of the Canvas, 686,543 bytes gzipped, downloaded in 12.3, 23.9 and 37.4 s; the Canvas list, 504 bytes, in 1.1 s. That Mac's Canvas cache held no revision newer than the last download that had finished. (2) Reproduction with main's build: a synthetic Canvas with a 1.32 MB source (record 755,810 bytes gzipped) was opened over an unlimited link; then the link was limited to 20,000 bytes/s, the Canvas edited and the change signalled to the pane. 30 s later the pane showed the reported error text in place of the Canvas. Closed and reopened, the pane showed the cached first version within 2 s and the error again 30 s later; the cache files did not change. (3) The same steps with the branch's build: the first version stayed on screen with the Reload button spinning, and the second version replaced it 40 s after the signal, with no error. Reopened, the pane showed the second version within 2 s. (4) Link limited to 1,500 bytes/s and the Canvas edited again: after 179 s the notice appeared below the Canvas, which stayed on its second version. Limit removed and Reload pressed: third version within 2 s, notice gone. (5) Link limited to 1 byte/s, Canvas unchanged, Reload pressed: the list request ended at 30 s, the notice appeared and the Canvas stayed. Limit removed and a turn event signalled for the same revision: the notice went within 2 s. (6) A real Claude turn rewrote the Canvas file with a shell command while the pane showed it over the 20,000 bytes/s link: 39 s after the turn ended the pane showed the new version. (7) A copy of the reported Canvas on the isolated server, opened for the first time at 20,000 bytes/s: main's build showed "Loading Canvas…" for 30 s and then the error; the branch's build had the record after 34 s and the rendered page after 48 s, the runtime bundle being downloaded over the same link. (8) Compile of that copy in a Python process, main against the branch: alone 0.79 s against 0.78 to 0.85 s; with one other thread busy 17 to 47 s against 2.2 to 3.2 s; with two 64 to 83 s against 3.1 to 5.2 s. The compiled JavaScript has the same SHA-256 in every run. The record that a server with the change returned for the copy equals the record that a server without it returned, apart from revision, time and state.
Real boundaries exercised; any mocked/stubbed boundaries: a real server process, HTTP through the forwarder, the built desktop app with its main process, disk cache and Canvas page protocol, and in (6) a real provider turn with its own events. In (2) to (5) a script raised in the page the window event that the app raises for a turn's events. The limit is a local forwarder with one byte budget for all connections, not the reported link: the reporting Mac was not updated, so the change was not exercised on that link. The rule for a Canvas the server no longer lists, the notice cleared by a source save and the time allowed for a source save ran only in unit tests. The busy threads in (8) were Python loops, not a hub's own load; no hub was restarted.
Focused regression / typecheck / production build: CanvasPane.test.tsx and server-client.test.ts (each new test fails without its rule); the full desktop suite, 5,528 tests; tsc; electron-vite build; tests/test_agentsdock_canvas.py; all 8 server shards.
Remaining limitations or blocked acceptance: 180 s limits the whole request. A link too slow for the record in that time still fails, now with the Canvas kept, and a connection that stops without closing is reported after 180 s instead of 30 s. The record still carries the source together with the bundle; the bundle alone is about half of it. The runtime bundle, 277 KB gzipped, is downloaded once per runtime version under the 30 s default. The phone app already allows 180 s but still replaces the Canvas with the error text when a check fails.
Availability: desktop 145 built locally; the compile change is source only until the hub restarts and the remotes are redeployed.
```

## 2026-11-15 — An agent can title a chat on another server (server)

- An agent that hands work to a chat gives that chat a title with
  `chats title --route`. When the chat was on another server (for example a
  chat the composer's "Create new agent" made on the hub for a chat on a
  remote), the server answered 409 "naming a chat on another server is not
  supported yet", and the chat stayed "New agent".
- The title now travels like mail: the source server puts it in its
  cross-server outbox, the hub takes it and calls the target server, and the
  target server sets it. The helper answers `"state": "queued"`, because the
  target server sets the title after the answer.
- The limits of mail apply. The hub relays a title only between the two chats
  of a pair in its registry. The target server sets it only when it comes
  from the chat the target chat is paired with, cleans it again (one line,
  capped, no leading `@`) and stores it as an agent's title, as for a chat on
  the same server. An archived chat keeps its title.
- Two rules differ from mail. A newer title for the same chat fails an older
  one that still waits for a retry, so the older one cannot arrive last. A
  title is not delivered after 24 hours, because it would replace whatever
  the chat was named since.
- Once the hub reports the title set, the source server's stored title of
  the target chat (its route list, its chips) changes too.
- A hub or a target server that predates this fails the item at once. The
  chat list's other menu commands still do not reach a chat on another server.

```text
Change and expected user behavior: `chats title --route` for a chat on another server sets that chat's title instead of failing with 409.
Source commit / app build / server version: branch feat/cross-server-chat-title; server 1.0.7-beta.11 plus the branch; desktop and Android unchanged.
Test surface: unit tests of the outbox storage, the relay and both servers' handlers; two real server processes from the branch (an isolated hub and an isolated remote behind a stand-in ssh that forwards the main tunnel), driven through their HTTP APIs, with real Claude turns.
Actions exercised and observed outcomes: (1) The reported failure, read from the remote's chat events: `chats title --route <route> "<title>"` answered 409, and the route list showed the hub chat as "New agent". (2) Real processes, remote to hub: two chats created and paired through the hub; a Claude turn in the remote's chat ran `chats list` (the route to "New agent" on "hub") and `chats title --route`, which answered `"ok": true, "state": "queued"`; the hub chat's title in the hub's chat list became the new title; the remote's outbox item was marked delivered 8 ms after it was stored; the remote's stored title of the hub chat changed too. (3) Hub to remote: a Claude turn in the hub chat gave the remote's chat a title with a leading "@"; the hub called `POST /api/admin/cross-server/titles` (200), the remote's chat got the title without the "@", and the hub's item was delivered in 15 ms. Both times are over a local TCP forward. (4) The remote's title endpoint called as the hub calls it: 409 for the chat while archived, with its title unchanged; 200 after it was unarchived; 409 from a chat it is not paired with. (5) Unit tests: an outbox table from before this change, with and without the attachments column, is rebuilt with its rows and index and then takes a title; a newer title fails an older pending one of the same route only; the relay calls the target server for a title, fails the item at once on a refusal, and fails a title older than 24 hours while it still delivers mail that old; the target server refuses a title from another chat, another server, another pair, for another chat, for an archived chat, and an empty one. Without the change the server test fails with the 409.
Real boundaries exercised; any mocked/stubbed boundaries: HTTP between the two servers, the outbox long poll, the SQLite ledgers and real provider turns. The ssh tunnel was a local TCP forward. The real-process run was repeated on the final code. The two rules that differ from mail (a newer title, 24 hours) ran in unit tests only. A hub or a target server that predates the change was exercised only in unit tests and by a review's simulation. The apps were not driven: no client code changed, and the chat lists read the saved title as before.
Focused regression / typecheck / production build: tests/test_cross_server_mail.py and tests/test_agent_cross_chat_routes.py; all 8 server shards.
Remaining limitations or blocked acceptance: the agent gets "queued", not the result; a title that fails on the way is written to the source server's log only. The chat list's other menu commands (pin, move, archive) still do not reach a chat on another server.
Availability: source only until the hub and the remotes run this version.
```

## 2026-11-13 — Server: eight more JSON reads are gzipped for a client that accepts gzip (server)

- The server already gzipped the chat list, a chat's page, its subagent and
  file lists, and health. Other JSON reads that clients repeat went out
  plain. On one hub the scheduled-jobs list was 22 KB on each poll, a long
  chat's timeline index 91 KB, and a deploy's status 12.6 KB every few
  seconds, each time with the whole log.
- Eight more reads now use the same route class: the jobs list, the runtime
  catalog, working-directory completion, a chat's timeline index, its Claude
  and its Codex runtime, the hub's remote-server list and a deploy's status.
  A client that does not accept gzip gets the same body as before; every
  answer of these reads now also carries `Vary: Accept-Encoding`.
- A body that gzip cannot make smaller now stays plain, on these reads and on
  the ones gzipped before: gzip's header and trailer add 20 bytes, so an
  11-byte empty list would have grown to 31.
- Compressing has its own thread. On the shared thread pool, a read that
  needs no thread of its own (the jobs list, the remote-server list) would
  have waited for a free one whenever a stalled filesystem filled the pool.

```text
Change and expected user behavior: those reads cost fewer bytes on a slow link. Nothing on screen changes.
Source commit / app build / server version: branch perf/gzip-remaining-json; server 1.0.7-beta.11 plus the branch; desktop and Android unchanged.
Test surface: unit tests through the server's HTTP app; main against the branch, in process, on one frozen copy of a hub's state; a server from the branch on a loopback port, read with the desktop main process's own HTTP client (Electron's Node fetch) and with curl.
Actions exercised and observed outcomes: (1) Main against the branch on the frozen copy, bytes on the wire for a client that accepts gzip: jobs list 22,025 to 9,913; timeline index of a long chat 91,376 to 34,304; runtime catalog 8,773 to 1,431; remote-server list 2,032 to 548; Claude runtime 1,773 to 582; directory completion 238 to 157; a 404 stays 30 bytes, plain. Decoded, the jobs list, the completion, the Claude runtime and the remote-server list equal main's byte for byte. The timeline index and the catalog differ from main's only in their generated_at and checked_at times, which also differ between two requests on main. On the running hub some of these bodies were larger, because startup adds to them or the request differed: catalog 11,347 bytes, remote-server list 2,492, completion of the default directory 2,016. (2) The branch server over a socket, with an empty state: Electron's Node fetch received Content-Encoding gzip and valid JSON for the catalog and the completion, and a plain 11-byte answer for an empty jobs list; curl measured 7,324 against 1,449 bytes for the catalog. (3) Unit tests: each of the eight reads is plain for a client that does not accept gzip and gzipped for one that does, with the same decoded bytes and no ETag; an empty jobs list stays plain; compressing does not call the shared thread pool. Without the change the first test fails on all eight reads, and with gzip on the shared pool the last one fails.
Real boundaries exercised; any mocked/stubbed boundaries: the route handlers on real data through the ASGI app, and a real server over a loopback socket with the desktop's HTTP client. The deploy status and the Codex runtime ran only in the unit test with stubbed data; gzipping the running hub's plain answers gives 12,618 to 1,606 and 4,593 to 916 bytes. The phone and the hub's forwarding of a remote's answer were not exercised with this change; the forwarding passes an encoded body through unchanged, as it does for the reads gzipped before. A pool filled by blocked calls was not reproduced on the final code; a review reproduced it on the first version (2.9 s for the jobs list, 1 ms on main).
Focused regression / typecheck / production build: tests/test_list_revalidation.py, tests/test_session_page_gzip.py, tests/test_remote_servers.py; all 8 server shards.
Remaining limitations or blocked acceptance: the desktop reads the remote-server list and a deploy's status through its privileged transport, which does not ask for gzip, so those two stay plain on the desktop and shrink only for the phone. File downloads and the remaining small JSON reads stay plain. A chat's page is still sent whole on every open and health is still read once a minute for each server: on the same hub one phone made 860 page reads of 7 to 75 KB and 790 health reads of 5 KB in 11 hours.
Availability: source only until the hub restarts and the remotes are redeployed.
```

## 2026-11-13 — Hub: reads of a remote server keep their connection for 30 s (server)

- A request that the hub forwards to a remote server costs two network round
  trips when it needs a new connection and one when a connection is already
  open. The hub closed idle connections to a remote after 2 s, so most reads
  from the desktop or the phone (chat list, timeline pages, status) paid both.
- Reads now reuse a connection for 30 s. Through a hub to an OCI remote, with
  reads 5 s apart, a read took 969 ms before and 492 ms after. Sending a
  message and every other write are unchanged.
- A read that reaches a connection the remote has just closed is sent once
  more instead of failing.

```text
Change and expected user behavior: reading a chat on a remote server through the hub takes about half the time when the previous read was less than 30 s ago.
Source commit / app build / server version: branch perf/hub-remote-reads; no client build; server 1.0.7-beta.11.
Test surface: two isolated hubs on this Mac (main and the branch), each reaching a real OCI remote through the running hub's ssh tunnel (a local forwarder stood in for the tunnel process); unit tests with a fake remote.
Actions exercised and observed outcomes: 10 reads 5 s apart through each hub: main median 969 ms (934-1341), branch median 492 ms (471-516). One write through each: the remote's 404 came back in about 975 ms on both. The HTTP client alone against the tunnel port: 1005 ms with a 2 s keep-alive, 485 ms with 30 s.
Real boundaries exercised; any mocked/stubbed boundaries: hub proxy, ssh tunnel, remote AgentsServer behind the cluster proxy. The isolated hubs did not manage the tunnel themselves, and the running hub was not restarted, so no desktop or phone used the change yet.
Focused regression / typecheck / production build: proxy tests against an upstream that closes kept connections (a read is sent again once, a write is not; reads and writes use their own connections), both keep-alive limits against the remote's; all 8 server shards.
Remaining limitations or blocked acceptance: takes effect when the hub restarts. The first read after 30 s without one still opens a connection. A round trip to an OCI remote stays about 0.5 s.
Availability: source only; needs a hub restart.
```

## 2026-11-13 — Hub: a cluster without a configured home uses your directory on its shared storage; a slow setup step no longer ends the deploy (server)

- Adding a server for a cluster that mounts none of the homes in
  `AGENTSDOCK_OCI_HOME` or `AGENTSDOCK_OSMO_HOME` failed at `mkdir` until its
  home was added to the hub's environment.
- A deploy that keeps the default directory now also searches such a host: on
  its NFS and Lustre mounts, for a directory named like the first configured
  home's last path component (normally the user name) that the ssh user can
  write (`<mount>/<name>` or `<mount>/<dir>/<name>`). It takes the first that
  already holds the target's install, else the first that holds a Claude or
  Codex login, else the first. The server runs with that directory as HOME,
  and the log names the install directory inside it ("<home> does not exist
  on <host>; installing in <directory>."). A configured home that exists is
  still taken first, without the search; a directory typed into Add server is
  the only one tried; a found directory that is already another remote's
  install is refused.
- The hub ends a deploy whose host prints nothing for 180 s. A setup step
  prints nothing while it runs, and when shared storage is slow a silent
  stretch exceeds that: a deploy into an NFS home ended during the Claude
  Code install. The host's setup now prints "Setup is still running (N min)"
  each minute, for an hour at most. The line does not hide a failed step's
  error. A deploy that lost its host still gets no line and ends as before.

```text
Change and expected user behavior: Add server with the default directory, for a cluster on a site whose home the hub's environment does not name, installs in the user's directory on that cluster's shared storage. A deploy onto slow storage keeps running and shows a line each minute instead of failing with "No output from the host for 180s."
Source commit / app build / server version: branch feat/detect-shared-home; server 1.0.7-beta.11 plus the branch; desktop and Android unchanged.
Test surface: unit tests with the scripted host and with the real probe and setup scripts run locally; the probe run on real clusters; a default deploy from an isolated hub (this branch, its own state and registry) to a real SkyPilot cluster on GCP.
Actions exercised and observed outcomes: (1) The reported deploy first failed twice on the running hub: at `mkdir` of the missing home, then, with an NFS directory given, at "No output from the host for 180s." during the Claude Code install (the install finished on the host about 170 s after it began). (2) Isolated hub with only the OCI home configured, default directory, same cluster: the log read "<OCI home> does not exist on <host>; installing in <NFS directory>." and "Host: … home <NFS home>", the upload went to that directory, and the setup began. The NFS then took 0.3 s to tens of seconds per file operation: after "Unpacking AgentsServer source" came "Setup is still running (1 min)" to "(4 min)", 228 s without a step line, and the deploy was still running when it was cancelled. (3) The probe on that cluster, whose NFS holds two directories with the user's name: with the search it reports the one that holds the Claude and Codex logins (the deploy in (2) ran before that preference and took the first); without a search candidate, or for a name the host lacks, the first candidate as before. (4) The probe over the hub's route on an OCI cluster whose configured home exists: that home and its install, no search. (5) Unit tests: the search takes NFS and Lustre mounts only, passes over a directory the login cannot write, prefers the install, then the logins; a default deploy uses the found home as HOME and records it; a Redeploy and a typed directory are not searched for; a found directory that another remote lists, or whose path the registry could not load, is refused; the setup prints its line each minute during a silent step, does not hold the session open at its end, still succeeds after its hour of lines, and its line after a step's error output leaves that error as the deploy's. Without the changes these tests fail.
Real boundaries exercised; any mocked/stubbed boundaries: ssh through Sky's websocket proxy, the probe, the upload and the start of the setup on the real cluster. The apps' Add server form is unchanged and was not driven; the deploy was started through the hub's HTTP route the form uses.
Focused regression / typecheck / production build: tests/test_remote_servers.py and tests/test_remote_bootstrap_env.py; all 8 server shards.
Remaining limitations or blocked acceptance: the isolated deploy was cancelled during the setup, because the cluster's NFS was too slow at the time for an install to finish; a deploy onto such storage still takes as long as the storage needs. A setup step that never returns now holds the deploy for up to about an hour instead of three minutes; Cancel ends it. The search needs at least one configured home, whose last path component it searches for. The hub must restart on this version for the search; the setup's line each minute applies from the next deploy.
Availability: source only until the hub restarts on this version.
```

## 2026-11-13 — Android: the open chat catches up first on return to the app (Android 88)

- On return to the app, it read the server's health, then the chat list, and
  only then the new events of the open chat. Each read is one round trip. For
  a chat on a remote server behind the hub a round trip is about 0.5 s, so
  the timeline updated after three and the live stream came back after four.
- The open chat's catch-up now goes out together with the health read. With a
  0.5 s round trip the catch-up left 1.06-1.13 s after the return before and
  0.04-0.10 s after it now; the live stream came back at 1.6-1.7 s before and
  at about 0.6 s now. The requests are the same as before; only their order
  changed.
- The read receipt for the open chat still goes out after the chat list has
  arrived. Sent earlier, it could cross a chat list computed without it, and
  the chat would show as unread until the next refresh.

```text
Change and expected user behavior: returning to the app with a chat open shows its new messages about two round trips sooner; this is most visible for chats on remote servers.
Source commit / app build / server version: branch perf/mobile-foreground-open-chat-first; Android 88; server unchanged.
Test surface: Android emulator (fold AVD) with the 87 package and the same package carrying this branch's JS bundle, against an isolated server behind a proxy that adds 0.25 s each way and logs when each request arrives.
Actions exercised and observed outcomes: opened a chat, pressed Home, returned; three times per build. 87: health +0.00 s, chat list +0.55 s, open chat +1.06-1.13 s, event stream +1.60-1.70 s. Branch: open chat +0.04-0.10 s (with the health read), event stream +0.58-0.68 s, chat list +0.64-0.72 s; the same seven requests as 87, each once.
Real boundaries exercised; any mocked/stubbed boundaries: the app's own HTTP and WebSocket transport to a real server, with the delay added by the proxy. No remote behind a hub in the emulator run; against an OCI remote the old order took 2.9-3.2 s until the new events arrived and 0.5-1.7 s with the open chat first (requests issued from the Mac). The read receipt order ran in the store's integration test only (the emulator chats had nothing unread). iOS shares the store code and was not built or exercised.
Focused regression / typecheck / production build: the lifecycle integration test gains a return with the health read held back (fails on the old order, and fails when the receipt is sent before the chat list); all 19 store tests; tsc; the Android contract tests; the sideload APK build.
Remaining limitations or blocked acceptance: a cold start and a switch to another server still read health and the chat list before the chat. A server whose identity changed while the app was away is asked for the open chat once before the health read takes the connection offline. Not exercised on a physical phone yet.
Availability: sideload APK 88, attached to the chat; source otherwise.
```

## 2026-11-13 — The chat list's folder order is the same on every device and follows changes at once (server, desktop and Android source)

- Each app kept its own folder order, so one server's folders appeared in a
  different order on the Mac and on the phone, and folders the order did not
  list were sorted alphabetically on the desktop but by first appearance on
  Android.
- The server now keeps one order per server (`GET`/`PUT /api/folders/order`,
  health `folder_order_revision`, capability `folder_order_v1`). The first
  device that connects after the update sends its own order; every device
  then shows the server's. Reordering, creating, renaming and deleting a
  folder on one device changes it everywhere. A folder a chat is moved or
  created into joins the end of the order; folders holding only terminal or
  browser tabs stay out of it, and both apps list them after the chat folders.
  The order and its revision are saved together, so a restarted server
  continues where it left off.
- Changes reach the other devices on version 2 of the session summary
  stream (`agentsdock-session-summaries-v2`), which adds `folder_order`
  packets; version 1 clients, such as desktop 143, keep receiving chat rows
  only. Moving a chat (from its menu or by dragging it), pinning or
  archiving it now also pushes the rows that changed, so its new place shows
  on other devices at once instead of at the next list refresh.
- Against an older server, each app keeps its own order as before. The iOS
  app is built from the same mobile source and gets the same behavior.

```text
Change and expected user behavior: the chat list shows one server's folders in the same order on the desktop and on Android, and a folder change or a chat moved between folders on one shows on the other within about a second.
Source commit / app build / server version: branch feat/shared-folder-order; desktop built from this tree (a copy with its default server address rewritten); Android: the JavaScript bundle of this tree in a re-signed copy of Android 86; server from this tree (1.0.7-beta.11 plus the branch).
Test surface: an isolated server with an access token on loopback; the desktop app with its own user data, driven over CDP; the Android app on an emulator (agentsdock_fold) reaching the server through adb reverse, driven with adb.
Actions exercised and observed outcomes: (1) First sync, twice: with the phone first, the server took its order (including folders without chats) and the desktop then showed the same nine folders; on a fresh server with the desktop first, the phone replaced its cached order with the server's. (2) Desktop Move Folder Up/Down: the phone showed the new order in its first read (one UI dump, about 2 s); phone Move Folder Up: the desktop showed it in its first read after the request. (3) Create (desktop and phone), Rename (desktop, a folder holding two chats: the order request came first, then the two chat moves, and the phone showed the new name in place with both chats), Delete (desktop and phone): each appeared on the other device in its first read. (4) Moving a chat: from the desktop's Move to folder menu, and by dragging on the phone (POST /order); the other device showed the chat in its new folder within half a second after the drag fix. (5) Server restart: the revision went up from the saved one, both apps' summary streams reconnected, and both showed the same order. (6) A terminal tab in a new folder: the order did not change, and both apps listed the folder after the chat folders.
Real boundaries exercised; any mocked/stubbed boundaries: desktop and Android apps to the server over HTTP and both WebSocket stream versions; the Android app over adb reverse. Not exercised in the apps: an older server (covered by unit tests on both clients), iOS (same JavaScript as Android), a hub-proxied remote, mirror mode.
Focused regression / typecheck / production build: server tests for the order, its stream and the drag push; desktop typecheck and full vitest suite (288 files); mobile typecheck and all suites; all 8 server shards; desktop production build.
Remaining limitations or blocked acceptance: a folder named "Pinned" or "Archived" is merged into those sections on Android (as before), so Android leaves it out of the orders it sends. Two devices that both send an order while the server has none keep the later one.
Availability: source only until the hub restarts, the remotes are redeployed, and desktop 144 and Android 87 are installed.

```

## 2026-11-13 — Claude chats: another model or effort no longer needs a new process (server)

- In a Claude chat, a message sent after picking another model or reasoning
  effort was refused while the chat's Claude process still ran a background
  task: "Claude SDK could not start: N background task(s) are still running on
  this chat's Claude process; the new model, effort or runtime applies after
  they finish or after Stop." The server started a new Claude process for a
  changed model or effort, and it does not replace a process that still tracks
  background agents or shells, because that would end them.
- The server now switches the running process to the chat's model and effort
  before the turn, as Claude Code's `/model` and `/effort` do. The message is
  answered on the new model, and the process, its conversation and its
  background tasks stay. A chat without background tasks keeps its process too
  when the model or effort changes.
- A message queued during a turn on another model or effort still waits for
  that turn to end instead of being added to it.
- If the process cannot switch, a chat without background tasks gets a new
  process on the chosen model, as before. With background tasks the message is
  refused and says so.
- Claude Code records a requested switch in its transcript as a `/model`
  command. History sync leaves that row out, so the timeline does not gain a
  "/model opus" message that nobody typed. A `/model` typed in a terminal
  session of the same conversation is still imported.
- A changed working directory, permission mode, system prompt or subagent
  limit still needs a new process and is still refused while background tasks
  run; the message now names the directory and permission mode.

```text
Change and expected user behavior: with a background shell or agent running in a Claude chat, picking another model or effort and sending a message gets an answer on that model, and the background task keeps running.
Source commit / app build / server version: branch fix/claude-live-model-switch; no client build (desktop 143 unchanged); server 1.0.7-beta.11.
Test surface: two isolated servers on this Mac (main and the branch) with the real Claude CLI 2.1.323; desktop 143 built from source, run offscreen with its own user data against the branch server and driven over CDP; the CLI alone through the Agent SDK for the switch request.
Actions exercised and observed outcomes: (1) Turn API: a sonnet turn started `sleep` in the background, Stop released the run, then a message on opus. Main: "Claude SDK could not start: 1 background task(s) are still running on this chat's Claude process; the new model, effort or runtime applies after they finish or after Stop." Branch: answered; then fable/xhigh, fable/low (effort only) and the default model, each answered. Claude's transcript shows the answers from sonnet, opus, fable and sonnet in that order, and the shell stayed listed and alive throughout. (2) A message on another model sent while the previous run was still open: it waited, the run was released, the process switched, the message was answered; a following message on the same model was added to the running turn. (3) Desktop, offscreen: sent the background-shell message, pressed Stop, picked Opus in the composer's model menu and sent: answered, "1 running" still in the header, no error row; the same with Fable, and with Sonnet while the previous run was still open. (4) After the switches the timeline lists only the messages sent; without the history change each switch was imported as a "/model opus" message. (5) The CLI alone: the switch request is answered in about 0.1 s, also while the CLI runs a turn of its own; that turn finishes on its model and the next one runs on the new model; a null model and effort equal a start without the flags; an effort-only switch writes no transcript row.
Real boundaries exercised; any mocked/stubbed boundaries: HTTP turn, Stop, chat settings and background-activity APIs; the Claude CLI through the Agent SDK; the desktop composer, model menu, Stop button, header chip and timeline over the real transport. Mobile was not exercised (server-only change). A process that fails to switch was exercised only with a fake client in unit tests.
Focused regression / typecheck / production build: supervisor tests (the switch precedes the prompt, no request when nothing changed, a failed switch with and without background tasks), the configuration key and steering admission, history import of the `/model` row, the Claude process environment; all 8 server shards.
Remaining limitations or blocked acceptance: the hub and remote servers run the previous code until they are updated. Stop pressed in the roughly 0.3 s between the answer text and the end of the turn interrupts the turn and ends its background tasks; this is unchanged and also happens without a model change (seen on main in 1 of 3 tries). A context-usage sample of an idle Claude process that takes longer than 2 s resets that process, also one that still runs background tasks; this is unchanged and happened once during these runs, while two test suites loaded the machine. Other changed settings are still refused while background tasks run, and an idle chat has no control that ends a background shell.
Availability: source only; the hub and remote servers need a server update.
```

## 2026-11-13 — Hub: adding a cluster that lacks the configured home no longer fails (server)

- Adding a server for a SkyPilot cluster on GCP (`oci@<cluster>`) with the
  default install directory failed at `mkdir`: the hub gave every `oci@`
  target the home named in `AGENTSDOCK_OCI_HOME`, an OCI Lustre path that
  clusters on GCP do not mount.
- `AGENTSDOCK_OCI_HOME` and `AGENTSDOCK_OSMO_HOME` may now list several
  homes, space-separated. A deploy that keeps the default directory takes the
  first of them that already holds the target's install, else the first that
  exists on the host, and its log says which ("<home> does not exist on
  <host>; installing in <directory>."). The server runs with that home as
  HOME, as with the first. When the host has none of them, the deploy fails as
  before.
- Changing a remote's SSH host now leaves the directory to its deploy, which
  chooses the same way. Before, the change fixed the first home's directory
  in advance, so moving a remote onto a GCP cluster failed the same way.

```text
Change and expected user behavior: with the GCP clusters' home listed after the OCI one, Add server for a GCP cluster installs in that home, and OCI clusters keep their Lustre home.
Source commit / app build / server version: branch fix/cluster-home-missing; server 1.0.7-beta.11 plus the branch; desktop and Android unchanged.
Test surface: unit tests with the scripted host; the probe script run over the hub's own `oci@` route on a real SkyPilot cluster on GCP.
Actions exercised and observed outcomes: (1) The reported deploy, repeated through the running hub with the install directory set to the cluster's NFS home, succeeded: the server answered through the hub, with Claude Code installed and the hub's Claude token. (2) On that cluster, the new probe given the Lustre and NFS directories chose the NFS one for a new target (no install) and for the deployed target (its install and port); the default `~/.agentsdock-server` still expanded to the container's home. (3) Unit tests: a default deploy with the first home missing installs in the second, with HOME there, and logs the reason; a remote moved onto such a cluster does the same; with no home on the host the first directory is used as before; an install in a later home is kept; an install another entry owns is not taken. On main these tests fail.
Real boundaries exercised; any mocked/stubbed boundaries: ssh through Sky's websocket proxy to the GCP cluster and the probe on that host, read-only. The hub's deploy logic ran against the scripted host: a full default deploy with this code needs the hub restarted on it.
Focused regression / typecheck / production build: tests/test_remote_servers.py (81 tests); all 8 server shards.
Remaining limitations or blocked acceptance: the GCP home must be added to `AGENTSDOCK_OCI_HOME` in the hub's environment and the hub restarted. A remote deployed with an explicit directory keeps its HOME until its next Redeploy.
Availability: source only until the hub restarts on this version.
```

## 2026-11-12 — Agents create new agent chats when the user asks (server)

- A chat's agent can now create new agent chats itself. When the user's own
  message asks for new agents, the agent runs `chats new TITLE` once per chat:
  the server creates the chat on the same server, pairs it with the calling
  chat the way the composer's "Create new agent" chip does, and returns its
  route; the agent then sends each new chat its task. One turn may create up
  to 10.
- Unset options take the calling chat's agent, working directory and folder
  and, for the same agent, its model and reasoning effort; `--backend`,
  `--model`, `--effort`, `--cwd` (relative to the calling chat's directory)
  and `--folder` change them. With only `--model`, the effort is still the
  calling chat's; a Codex model that does not support it starts at the
  default effort. A title repeated in the same turn returns the chat already made,
  so a retried call does not make a second chat.
- Only a turn the user started may create chats: a scheduled job, a message
  from another chat or a shared chat's guest may not. A chat made this way
  starts from a message, so it does not create further chats unless the user
  asks in that chat. An agent kind that cannot take chat messages, a missing
  directory, or a calling chat that cannot be paired is refused before any
  chat is made.

```text
Change and expected user behavior: asking a chat in words for new agents creates them, paired with it, and each receives its task; no @ chip is needed.
Source commit / app build / server version: branch feat/agent-creates-chats; desktop 143 (unchanged); server from this tree.
Test surface: an isolated server from this tree with an access token on loopback, and desktop 143 (a copy with its default server address rewritten to that server) with its own user data, driven over CDP; real Claude.
Actions exercised and observed outcomes: (1) In a Claude chat: "请创建两个新的 agent：第一个标题叫 E2E alpha，让它只回复 alpha-ok；第二个标题叫 E2E beta，让它只回复 beta-ok……". Two `chats new` calls and two task messages within 3 s; the sidebar listed both chats in the calling chat's folder and directory; each woke on its message and answered alpha-ok / beta-ok; the calling chat's answer listed both routes, and each chat showed "Chat route created". (2) The calling chat was asked to have E2E alpha create a third agent: E2E alpha declined, because the request came as a message from another chat, and said so in its reply; no chat was made. (3) After the review changes: "开三个新 agent 并行做……工作目录用当前目录下的 sub": three chats in that subdirectory, each answered its own code word. (4) After the effort default change, from a chat on Sonnet at high effort: "E2E same" (no options) and "E2E opus" (`--model opus`) ran with `--model sonnet --effort high` and `--model opus --effort high`, and both answered ok.
Real boundaries exercised; any mocked/stubbed boundaries: desktop ↔ server over HTTP and WebSocket, the provider tool → chats helper → server, chat messages between the chats, Claude. The server's own refusal of a turn the user did not start, the 10-per-turn bound, repeated titles and relative directories were exercised by unit tests only: in the app the agents passed absolute directories, and the woken agent declined before calling. So were a Codex model that does not support the inherited effort and a custom Codex endpoint's effort (stubbed model lists).
Focused regression / typecheck / production build: endpoint test (defaults, overrides, the pair usable in the same run, repeated titles, refusals before a chat exists, the bound), helper CLI test, prompt-size budget; all 8 server shards.
Remaining limitations or blocked acceptance: creating a chat on another server is not supported (the composer's chip still does it). A chat created by an agent cannot create more on its own.
Availability: source only until the hub is restarted, and remotes are redeployed, on this server version.
```

## 2026-11-11 — Desktop: mirror another Mac's hub; attaching a server is removed (desktop and server)

- Settings → Server has "Mirror another Mac". With that Mac's hub address and
  access token (both under Pair a phone there), AgentsDock restarts with that
  hub as `local`: its chats, folders, terminals and remote servers. Chats,
  terminals and browser tabs started on this Mac run on that Mac, in its paths.
  This Mac's own server is neither shown nor started while mirroring, and its
  chats come back with "Stop mirroring". Zed opens the other Mac's paths over
  ssh to the same host.
- Hub management works from the mirroring Mac: Restart (and the restart that
  starts Update & redeploy all) asks the hub to restart itself through launchd,
  phone pairing shows the hub's address, and a chat's local preview opens in
  the in-app browser, which reaches the other Mac's localhost.
- Attaching another hub's or Mac's server is removed. Add server only deploys,
  and a hub leaves out registry entries attach made, so Redeploy and Update all
  never overwrite another hub's install. The Android app still shows Attach;
  the server now answers it with a message saying it was removed.

```text
Change and expected user behavior: a second Mac's desktop shows the first Mac's chats, terminals and servers, runs what it starts there, and returns to its own server on Stop mirroring.
Source commit / app build / server version: branch feat/desktop-mirror-mode; desktop built from this tree; servers from this tree (1.0.7-beta.11 plus the branch).
Test surface: one Mac standing in for two: an isolated "Mac A" hub on the tailnet address with a registered remote, an isolated server for "Mac B's own server" on the desktop's default address (port rewritten in a copy of the built app), and the desktop with its own user data, driven over CDP.
Actions exercised and observed outcomes: (1) Mirror another Mac with a wrong token: "100.81.112.90:7931 did not accept that access token."; with the right token the app restarted on Mac A's chats, and the server menu listed `local` (Mac A) and Mac A's remote, not Mac B's server. (2) A new chat from Mac B was created on Mac A only; a real Claude turn printed Mac A's working and state directories. A terminal opened from Mac B ran on Mac A (its shell printed Mac A's state directory). A local preview in the outputs panel opened as an in-app browser tab created on Mac A. (3) Restart from Mac B: a hub not run by launchd answered with that reason; the same hub run as a LaunchAgent restarted (new instance id, launchd run count 2) and the row read "Restarted.". (4) Guided setup, opened the way the app's buttons do, showed that this Mac does not install its own server while mirroring. (5) Stop mirroring restarted the app on Mac B's own chats and deleted the mirrored hub's saved tokens from the Keychain. (6) A first build switched the profiles before the windows closed; their draft save failed and cancelled the quit. The change is now saved after the windows close.
Real boundaries exercised; any mocked/stubbed boundaries: desktop ↔ both servers over HTTP and WebSocket on the tailnet address, Claude, launchd, the macOS Keychain. Not exercised: Zed over ssh (this Mac's sshd refuses key logins), a cancelled quit (unit-tested), two physical Macs, the Android app's Attach.
Focused regression / typecheck / production build: settings mirror set, hub check and restart, IPC quit order and cancellation, server-management UI, onboarding guard, local preview, attach removal, restart route (refused during a deploy); desktop typecheck and full suite (288 files); all 8 server shards; desktop production build.
Remaining limitations or blocked acceptance: Restart from a mirroring Mac needs a hub on this server version (an older hub answers 404). A hub that loaded attached entries before keeps their ssh alias files. Team Network on a mirroring Mac keeps its loopback-only checks. The Android Attach choice stays until a mobile update.
Availability: source only until a desktop build is installed and the hub runs this server version.
```

## 2026-11-07 — Android: a search result on a final answer opens that answer, and opening a result no longer closes the app (app)

- A run's final answer is saved twice: as the answer the timeline shows, and
  again in the run's end record. Search returns each chat's newest match, so a
  word from a Codex final answer matched the end record, which the timeline has
  no row for, and tapping the result showed "The matching message is no longer
  available in this chat." The result now opens the answer. Claude chats were
  not affected: their timeline shows the answer from the end record.
- A result opens in a search window that switched the list's
  maintainVisibleContentPosition off while it placed the result, and back on
  0.9 s later or at the first drag. Each switch changes which of the list's
  views React Native flattens, and on Android the app sometimes crashed in that
  step ("AgentsDock keeps stopping"). The window now keeps the setting on and
  stops only the bottom alignment while it places the result; the result lands
  at the same position as before.

```text
Change and expected user behavior: tapping a search result that matched a final answer opens the chat at that answer; opening a search result does not close the app.
Source commit / app build / server version: branch fix/mobile-search-final-answer; the branch's JavaScript bundle in a re-signed copy of Android 85, and Android 85 for comparison; server 1.0.7-beta.11 (unchanged).
Test surface: Android emulator (agentsdock_fold) with an isolated server holding a Claude chat, a Codex chat and a nine-turn Codex chat, all made with the real providers.
Actions exercised and observed outcomes: (1) Searched a word from the Codex chat's answer (the hit is the run's end record) and tapped the result: Android 85 showed the banner; the branch opened "Viewing search result" with the answer. (2) Opened a result in the Claude chat, which opens on both builds, 6 times per build (4 times after opening the Codex chat first, 2 from the Claude chat itself): Android 85 closed with "AgentsDock keeps stopping" 5 times (RetryableMountingLayerException); the branch did not close in any of its 9 openings in this round. (3) In the nine-turn chat, a result on turn 5's answer: the answer row had identical on-screen bounds with the old and the new window setting.
Real boundaries exercised; any mocked/stubbed boundaries: the app's search, page and event requests to the server; Claude and Codex runs. Taps were sent with adb.
Focused regression / typecheck / production build: a store integration test for a hit on a run's end record (fails on main); a unit test that the search window keeps maintainVisibleContentPosition on; typecheck; the CI mobile steps and every tests/*.test.mjs (81/81 on the branch and on main).
Remaining limitations or blocked acceptance: a result that matched a run's end record by its message rather than an answer (for example the end of an imported history) still shows the banner. iOS was not exercised (same JavaScript; the crash was seen on Android). The crash mechanism is inferred from React Native's ScrollView source (collapsableChildren follows maintainVisibleContentPosition) and from the crash coming within 50 ms of the switch; which view was missing was not identified.
Availability: Android 86 sideload build.
```

## 2026-11-05 — Desktop: a Codex run that sends a message no longer repeats its earlier progress (app)

- When a Codex run sent a message to another chat, the desktop split its activity
  at that message: the work before it became a closed "Progress" row, and the work
  after it a new row. A reasoning summary that Codex was still writing after the
  message was matched only against the first row, missed it, and was shown as a new
  row under the first row's key. The timeline list then repeated the first row: a
  chat showed "Progress" and the same commentary six times while the run worked.
  The live summary now goes to the row after the message.
- When a reply arrived while such a summary was still being written, the part
  between the two messages had no row yet, and the same duplicate appeared. The
  summary now gets the row that part will have once it is saved.

```text
Change and expected user behavior: in a Codex chat whose run sends a cross-chat message and keeps working, the work before the message appears once, as one "Progress" row.
Source commit / app build / server version: branch fix/progress-commentary-duplicates; desktop build from this tree (main build for comparison); server 1.0.7-beta.11 (unchanged).
Test surface: the desktop app built from main and from the branch, each with an isolated profile on an isolated server with the real Codex provider; the reported chat's events replayed through the timeline projection.
Actions exercised and observed outcomes: (1) A Codex chat was asked to send a message to a second chat over an @-mentioned route and then run eight commands, reasoning before each. Main: once summaries streamed after the message, the timeline showed two "Progress" rows above "Worked for 1m 10s". Branch: one "Progress" row through 8 summaries, then "Worked for 1m 15s". (2) The reported chat's events, with a live summary before each saved one: main's overlay produced a duplicate row key for each of the 11 summaries after the message; the branch produced none for all 14.
Real boundaries exercised; any mocked/stubbed boundaries: desktop app ↔ server HTTP and event stream, the live reasoning stream, Codex, an AgentsDock provider action sending a cross-chat message. A reply arriving while a summary streams was exercised only in unit tests.
Focused regression / typecheck / production build: tests for a summary streaming after a sent message and for one streaming when a reply arrives (both fail on main's overlay); typecheck; renderer lib and component suites; desktop production build.
Remaining limitations or blocked acceptance: none known for this path. Mobile has no live reasoning overlay and was not affected.
Availability: source only until a desktop build is installed; no server update needed.
```

## 2026-11-04 — "Create new agent" keeps its server choice when the chat's own server answers slowly (hub)

- The New agent dialog offers a Server choice (this server, the hub, the other
  remotes) once the hub lists the servers that can pair. The hub asks every
  remote for its chats and waits 4 s for each, and a remote that answered later
  was left out. When that remote was the one the chat runs on (a cluster
  remote stalled 4.8 s), the desktop and mobile composers took the missing
  server as unable to pair: the dialog showed no Server field, and the @ picker
  no other server's chats.
- A remote that took the request but did not answer within 4 s is now listed
  without its chats. A remote whose tunnel is down, or that refuses the
  connection, is still left out. A remote that hangs while its ssh connection
  stays up is listed too; choosing it for a new agent fails after 15 s.

```text
Change and expected user behavior: in a chat on a remote that is slow to list its chats, "Create new agent" still shows the Server choice, and the @ picker lists other servers' chats.
Source commit / app build / server version: branch fix/cross-server-list-keeps-slow-servers; no client change (desktop 141 code); server 1.0.7-beta.11.
Test surface: an isolated hub and remote on this Mac, the remote's chat-list requests delayed 6 s by a TCP forwarder standing in for its ssh tunnel; the desktop app built from this tree, with an isolated profile on that remote through the hub.
Actions exercised and observed outcomes: (1) GET /api/cross-server/chats during the delay: main answered after 4.0 s without the remote; the branch answered after 4.0 s with the remote listed without chats. (2) Desktop: opened the remote's chat, typed "@", chose "Create new agent" and waited 7 s. Main: Agent, Folder, Working directory, Model, Reasoning, with no Server field. Branch: Agent, Server ("This server · slowbox", "Hub"), Folder, Working directory, Model, Reasoning. (3) In the reported case the hub log shows the chat's server answering none of three chat searches within 4 s while the dialog was open, and nothing returning through its tunnel for 4.8 s.
Real boundaries exercised; any mocked/stubbed boundaries: desktop composer, the main process's hub request, the hub endpoint and relay, and the remote server's chat search over TCP; the ssh tunnel was a local forwarder (fake ssh). Mobile was not exercised; it reads the same hub list with the same rule.
Focused regression / typecheck / production build: a test with a real HTTP client against a server that answers, one that never answers and a refused port (fails on main); the cross-server and new-agent test modules; all 8 server shards; desktop production build (client unchanged).
Remaining limitations or blocked acceptance: a remote that hangs with its ssh connection up stays listed until the tunnel drops; creating a chat there fails after 15 s, and the chat may still appear if the remote recovers. The @ picker lists no chats for a remote that answered too slowly.
Availability: source only; needs a hub restart (remote servers unchanged).
```

## 2026-11-03 — Claude chats: a message Claude has started on keeps its run, however long Claude thinks first (server)

- A message sent to a Claude chat while Claude was finishing its answer, or
  while the chat waited for a background task, went to Claude at once. The
  server learned that Claude had taken it only from Claude's echo of the
  message, and waited at most 30 s for it. Claude echoes a message only with
  its first output on it, so when Claude thought longer before writing (31 to
  126 s in the cases found in server logs), the server ended the run with the
  previous answer. Claude's answer then belonged to no run: it did not appear
  in the chat while it was written, its AgentsDock actions (sending a message
  to another chat, reading the inbox) failed with "provider tool owner is
  stale", and opening the chat later added the answer at the end with its old
  time and a "Worked for 0s" row.
- Claude Code also reports each queued message's state, "started" as soon as
  it begins on it (about 10 ms after the message arrives when Claude is idle).
  The Agent SDK the server uses discarded these reports. The server now reads
  them: once Claude has started on the message, the run lasts until Claude's
  answer ends, and a Stop during that answer stops it like any other answer. A
  Claude Code version without these reports keeps the previous behavior.

```text
Change and expected user behavior: a message Claude starts on after its answer ended, or while a background task kept the chat running, stays in the same run however long Claude thinks first; the answer appears in the chat as it is written and its AgentsDock actions work.
Source commit / app build / server version: branch fix/claude-steer-started-signal; no client build; server 1.0.7-beta.11; Claude Code 2.1.317.
Test surface: two isolated servers on this Mac (main and the branch) with the real Claude CLI (Opus at max effort), driven through the HTTP turn API; raw stream-json probes of the CLI.
Actions exercised and observed outcomes: (1) A chat started a background `sleep` and ended its turn; a follow-up asked for a long calculation, then a `chats title` provider call. The follow-up grace was set to 3 s on both servers. Main: the run ended 3.6 s after the follow-up with the previous answer, the title call returned "provider tool owner is stale", and opening the chat appended the missed answer. Branch: the run continued, the title call returned ok and the title changed, and nothing was appended. (2) Branch with the real 30 s grace: Claude needed 65 s to its first output on the follow-up; the run continued, the answer and the tool result appeared live, and the run ended after the background task's wake turn. (3) CLI probes: "started" about 10 ms after the message and the echo with the first output; with Stop and a queued message, the aborted answer's result came before the message's "started"; a "now" message during a subagent's call was echoed before its "started".
Real boundaries exercised; any mocked/stubbed boundaries: HTTP turn API, the server's Claude SDK supervisor, the Claude CLI and API, an AgentsDock provider action. The grace in run (1) was lowered by setting the module constant at server start. The desktop and mobile apps were not exercised; they render the same events.
Focused regression / typecheck / production build: tests for a follow-up the CLI reports started in a run that waits on a background agent, and for Stop with a follow-up the CLI reports started (both fail on main); a follow-up that is only queued still ends the run after the grace; the SDK parser keeps command_lifecycle frames. 606 tests in the Claude, steer and provider-tool modules; all 8 server shards.
Remaining limitations or blocked acceptance: a message sent while Claude works on a turn it began by itself after a background task finished, before that turn's first output, stays queued until the turn's next tool call or end; if that takes over 30 s the run still ends early, as before (none of the logged cases was of this kind). A Stop during such an answer ends the chat's Claude process when background tasks run, as a Stop during any answer does.
Availability: source only; the hub and remote servers need a server update.
```

## 2026-11-03 — Desktop: recent chats kept current in the background, and polled lists revalidated (app)

- Opening a chat that had not been viewed for a while caught up all at once.
  The app showed the cached timeline and subscribed from its last cached row,
  so the event stream replayed every newer row while a page of up to 480 rows
  after that row came over HTTP as well; a longer backlog was replaced by the
  window the chat shows on open. In the measurement below, 273 new rows were
  260 KB of page JSON (17 KB gzipped) and a 25 KB stream replay.
- The desktop now keeps the 30 most recent chats it has a cached timeline for
  up to date in the background, with the rules the Android app got in build
  85: most recent activity first (pinned, then unread chats first among
  equals); archived and scheduled-job run chats and the chats open in a pane
  are left out. The app reads the rows after a chat's cached timeline, 40 at
  a time (20 for a remote behind a hub, this Mac's or another one), one
  request at a time, with a pause of 1.5 s (5 s for a remote) that doubles
  after a slow or failed answer, and 1 MB of responses a minute on average
  (128 KB for a remote). A chat whose backlog is longer than an open merges
  gets the window the chat shows on open; older history stays on demand. A
  chat just caught up waits 30 s before it is read again, and one whose read
  fails or brings no rows waits until it changes.
- The rows go into the app's chat cache, where an open reads them, and into
  the window's copy of the chat if it holds one; a copy the new rows do not
  join is dropped, so the next open reads the cache. Opening the chat then
  asks only for rows after the warmed ones. A page whose chat was opened or
  changed while it was on its way is dropped.
- The warming waits while the user types, clicks or scrolls (until 3 s after
  the last input), and while a chat opens, an older page loads or a message
  is sent. Its reads carry `prefetch=true` and mark nothing read, and the chat
  list keeps its own rows. Only servers whose health lists
  `session_prefetch_v1` are warmed. Only the active server is warmed.
- The chat list, a chat's subagent snapshot and its files list are requested
  with the ETag of their last answer, and a 304 keeps that answer. The
  desktop's requests go through Node's fetch, which keeps no HTTP cache, so
  these lists were downloaded in full on every poll; the chat list is polled
  every 30 s. On this Mac's hub the list is 212 KB, neither compressed nor
  tagged until the hub restarts on the current server (then 21 KB gzipped,
  and a 304 of 167 bytes).

Measured with an isolated server (real Claude turns) behind a metering proxy,
main's build 140 against this branch, each on copies of the same server state
and app data; bytes on the wire, gzipped where the server compresses, with the
JSON size in parentheses:

| Action | Before (build 140) | After |
| --- | --- | --- |
| Open a cached chat 273 rows behind | page 17.4 KB (260 KB), stream replay 24.6 KB | page 0.9 KB (2.1 KB), stream 1.5 KB |
| Background reads before that open | none | 10 pages for two chats over 14 s, 38.7 KB (365 KB), one at a time, at least 1.5 s apart |
| Reopen it after one more turn (46 rows), the window still holding it | page 4.4 KB (45 KB), stream 4.5 KB | page 0.9 KB (2.1 KB), stream 0.4 KB; subagents and files answered 304 |
| Background reads for that turn | none | 2 pages 30 s apart, 6.3 KB (48 KB) |
| Chat list polls over 4 minutes (4 chats) | 7 full answers, 4.7 KB | 3 full answers and 4 empty 304s, 2.1 KB |

```text
Change and expected user behavior: a chat not viewed for a while opens with only its newest rows, because the app read its backlog in the background in small paced pages; unchanged polled lists come back as empty 304s.
Source commit / app build / server version: branch feat/desktop-background-warming; desktop package build 141; server 1.0.7-beta.11 from main, unchanged.
Test surface: isolated native app built from the branch and from main (isolated user data, driven over CDP) against an isolated server behind a metering proxy; the running hub with read-only GET requests.
Actions exercised and observed outcomes: (1) Two cached chats 273 and 91 rows behind while the app showed a third: the branch read both in 10 background pages (prefetch=true in the server's access log, none in build 140's run); opening the first asked for rows after 283 and got an empty page, where build 140 asked after row 10 and replayed all 273 rows. Neither chat was marked read by the background reads, and the one never opened stayed unread. (2) After the chat was left and got one more turn, the branch read the new rows in 2 pages, and the reopen showed the window's copy and asked after row 335; build 140 asked after row 283. (3) Electron input events (a mouse wheel and a key every 400 ms for 20 s) while pages remained: no background read during the input, the next one 3.0 s after it. (4) Table above.
Real boundaries exercised; any mocked/stubbed boundaries: the app's HTTP and WebSocket transports and chat cache, the server's page route with prefetch, its list ETags and access log, the Claude CLI for the turns. The input came from webContents.sendInputEvent through the main process's inspector; CDP input events do not reach the app's input hooks. Not exercised end to end: a remote behind a hub (its page size, pause and budget are unit-tested), the window for a backlog over 480 rows (unit-tested), the per-minute budget holding a read back (unit-tested; the measured backlog stayed under it). After the first open, the server imported from the shared Claude transcript a turn added in an earlier run on another copy of the state (4 to 6 rows, on the stream after the open's page).
Focused regression / typecheck / production build: warming rules and service tests (order, cap, left-out chats, one request in flight, pauses and their doubling, the per-minute budget, a remote's pace and budget, the backlog window, a failing chat, a page dropped when its chat changed on the way, input and requests in flight, a profile switch, only servers that list the flag, nothing marked read, the chat list untouched), renderer tests for the window's copy, client tests for prefetch and ETag revalidation; electron typecheck, full vitest (5498 tests) and production build.
Remaining limitations or blocked acceptance: only the active server is warmed. On the first open of a warmed unread chat the window sent its read mark three times (its read effects fire together and race the open's page); at startup the open chat was sometimes read twice when a health check landed while its stream connected, on build 140 too. The server still prepares provider-history proofs for prefetch reads. The hub compresses and tags the lists only after it restarts on the current server.
Availability: local package (desktop build 141); no server update needed.
```

## 2026-11-03 — Android: less sync traffic, recent chats kept current in the background, a second (LAN) address per server, and a server list that follows the hub (app and server)

- What the phone sent: each chat open read the chat page, its background
  activity, handoff routes and files list, downloaded every image attachment
  at full size, read the runtime catalog with `refresh=true` (five seconds of
  CLI probes on the server) and opened the events stream; while any turn ran,
  it read the chat's subagent snapshot every 5 s. A busy chat's snapshot was
  476 KB and the chat list 209 KB, polled every minute; health was 17 KB per
  poll for each saved server. None of it was compressed.
- The server gzips the chat list, a chat's subagent snapshot and its files
  list for clients that accept it, and tags each with a weak ETag of its
  JSON; a client that sends the tag back while nothing changed gets an empty
  304. Health is gzipped too (17.3 KB to 5.3 KB on this Mac's hub) but has
  no tag, since its load and memory figures change on every call. An
  installed server, whose gateway and execution worker add their own fields
  to health, still answers it uncompressed. A file download is marked
  immutable.
- The app sends back the tag it holds for those lists, and a 304 keeps the
  copy it has; an unchanged subagent snapshot writes nothing to the store.
  Android's HTTP stack already revalidated these responses on its own once
  the server sent tags, so older app builds get the 304s too.
- The subagent snapshot is polled only while a child runs: during a turn, an
  Agent or spawn_agent tool starts the poll; afterwards the server's child
  states keep it while a Claude background agent or a Codex collaborator
  runs. A turn without children is not polled, and its end still reads the
  snapshot once.
- Attachment images are cached on disk under the server's identity, the
  chat and the file id instead of the URL, so another address of the same
  server finds them; before, changing the hub address downloaded each image
  again. The full-screen preview reads the same copy.
- The runtime catalog is read without `refresh=true` and kept across
  reconnects to the same server process; Recheck still refreshes it.
- Opening a chat not viewed for a while read its whole backlog in one
  request. The app now keeps the 30 most recent chats it has a timeline for
  up to date in the background, newest first (pinned, then unread chats
  first among equals; archived and scheduled-job run chats are left out).
  It reads only the rows after its cached timeline, 40 at a time (20
  through the hub's proxy), one request at a time, with a pause of 1.5 s
  (5 s through the proxy) that doubles after a slow or failed answer, and
  1 MB of responses a minute on average (128 KB through the proxy); one
  large answer holds the next request until the average is back under it.
  A chat whose backlog is longer than an open merges gets the window the
  chat shows on open instead; older history stays on demand. A chat just
  caught up waits 30 s before it is read again, and one whose read fails
  waits until it changes. The warming stops while the user opens, scrolls
  or sends, and while the app is away, and its reads mark nothing read.
  Opening such a chat then reads only what is newer than the cache.
- `GET /api/sessions/{id}?...&prefetch=true` marks such a background read:
  the server returns the same page but starts neither the provider history
  sync nor the queue repair that an open schedules. Health lists the flag
  as `session_prefetch_v1`, so a client warms only servers that take it;
  an older server would take every warming read for an open.
- A server (a hub included) can have a second address, such as its LAN
  address beside Tailscale, in Manage Servers. The app uses it only after it
  proves to be the same server: it sends a fresh nonce (244 random bits) and
  nothing else to `GET /api/connect-proof`, the one API route without a
  token, and compares the answer in constant time with HMAC-SHA256, keyed by
  the profile's token, of the nonce and the server identity pinned for the
  profile. The request does not follow redirects. Only a server whose health
  on the primary address advertised the proof is probed, and a profile
  without a pinned identity never is; resetting the identity for a
  replacement server clears what the profile learned. A failed, refused or
  silent proof (2.5 s), a missing route or another identity keeps the
  primary.
- A proof holds for the second address, the pinned identity and the token it
  was made with, and only on the network it was made on. The app checks the
  second address when it starts, after a server switch or a connection
  edit, when the network changes, when it returns to the foreground and when
  the primary fails. When the network changes or the app leaves the
  foreground, requests on their way to the second address are aborted and
  its client sends nothing until the address proves itself again; a download
  that retries asks for its credentials again. A connection lost at the
  second address goes back to the primary. A hub's remotes go through its
  second address too. Manage Servers and the server switcher show when the
  second address is in use, and the open chat stays open when the
  connection moves.
- Hub remotes in the server list are matched by the hub and the remote's id
  rather than the full URL. Changing the hub's address used to save every
  remote again under the new address; now the remotes move with the hub.
  Remotes left under an earlier hub address are taken back when the hub
  lists their id and they carry the hub's token, one profile per remote is
  kept (the active one, else the one with more cached chats, unread, pins
  and drafts), and the others are removed with their tokens. Another hub's
  profiles are never matched.

Measured on the emulator through a metering proxy, bytes on the wire with
requests, before (build 84 and the server from main) and after (build 85 and
this server):

| Action | Before | After |
| --- | --- | --- |
| Open the chat with images the first time | 1,436 KB (images 1,426 KB) | the images once per device, also across addresses |
| Open it again | 5.8 KB | 4.8 KB; files and subagents answered 304 |
| Cold restart with the chat open | 21 requests, 73.7 KB | 17 requests, 30.4 KB |
| Two idle minutes with the chat open | 47.4 KB | 17.5 KB |
| 70 s turn without subagents | 17 snapshot requests, 8.8 KB | 1 (a 304 at the turn's end) |
| Turn with a background Claude agent | 20 polls, 26.8 KB | 18 polls, 15 answered 304, 10.5 KB |
| Images after four moves between the addresses | not measured | none downloaded |

On this Mac's hub (read-only requests), the chat list is 209 KB plain and
21 KB gzipped, and a 304 is 167 bytes.

```text
Change and expected user behavior: opening a chat again, an unchanged poll and a change of the hub's address send almost nothing; a chat not viewed for a while opens with only its newest rows; a turn without subagents is not polled; the phone uses the hub's LAN address once it proves to be the same server, and goes back to Tailscale when it does not; each hub remote appears once in the server list.
Source commit / app build / server version: branch fix/android-sync-and-dual-address; Android sideload build 85; server 1.0.7-beta.11 (the hub needs a restart, and remotes a redeploy, for the server parts).
Test surface: isolated native app (emulator, sideload release build) against isolated AgentsServers on this Mac, with a metering proxy on each address; the running hub with read-only GET requests.
Actions exercised and observed outcomes: (1) build 84 against an isolated hub listing two remotes: changing the hub's address in Manage Servers created a second profile for each remote; build 85 started on that saved state kept one profile per remote and the active hub, removed the other two with their tokens, and a later address change moved both remotes without creating any. (2) A second address that is the same server: on the first launch, on a cold start, back from the background and after each Wi-Fi change, the first request it received was the proof, with no credential, and then the connection moved there; the open chat stayed open; a remote of the hub went through it as well, and the remote's 502 (its tunnel was down) kept the address. (3) The same second address forwarded to another AgentsServer with its own token and identity, followed by two network changes: it received two proof requests, none with a credential, and the connection stayed on the primary; over the whole run that server received only proof requests from the app. (4) Same chats before and after: the table above. (5) A turn added 89 rows to a chat that was not open: a build without the warming read none of them until the chat was opened, then read them in one request after row 39 (3.4 KB); with build 85, the next turn's rows came in three background pages of up to 40 rows (5.8 KB over 72 s, prefetch=true in the server's access log) while another chat was open, nothing was marked read, and opening the chat then read only the rows after the warmed timeline (row 307, an empty page of 1.1 KB).
Real boundaries exercised; any mocked/stubbed boundaries: the app's real HTTP and WebSocket transports, the server's token middleware and hub proxy, the Claude CLI for the turns, Android's network change. The remotes were registry entries with unreachable hosts. Not exercised: iOS (unit tests and typecheck only, including its image cache size bound), a real phone on a real LAN, Codex collaborators on the device (unit tests only), the Canvas sheet on the device, the warming through the hub's proxy (its pace is unit-tested only).
Focused regression / typecheck / production build: mobile typecheck and the full mobile suite; store tests for the second address (proof, cold start, server switch and connection edits, fallbacks, network change, foreground, lost connection, a replacement server), the background warming (chat selection and order, cap, one request at a time, pauses, the tail window, a failing chat, waiting for the open chat's sync, foreground only, only servers that list the flag, nothing marked read), the hub mirror (address change and duplicate collapse), the poll rule, ETag revalidation and the attachment cache key; server tests for the proof route, revalidation, component health of an installed server and the prefetch flag, and the eight server shards; the sideload release build.
Remaining limitations or blocked acceptance: the proof cannot detect a relay. A device at the second address on another network that can itself reach the server (from the internet, or from the same Wi-Fi while the Mac is there too and the server listens on all interfaces) could pass the nonce to the server and its answer back, and then receive the token. `/api/connect-proof` answers anyone who can reach the server, which allows guessing the token offline, so the token must be random (as generated). A terminal or browser tab open at the second address reconnects on its own if the network changes before Android reports it. Each network change Android reports while the second address is in use sends the connection to the primary and back. After the update, each attachment image is downloaded once more under its new cache key. The hub's remotes gzip and revalidate only after a redeploy. A cold start reconnects twice, as it did before.
Availability: local package (Android build 85); the hub needs a restart for the server parts.
```

## 2026-11-03 — Canvas: opened Canvases are cached on the device, and the compiled bundle is smaller (desktop, Android, server)

- Opening a Canvas of a chat on a remote server downloaded its record (the
  source and the compiled report) twice on the desktop, once for the pane and
  once for its page, and the runtime (`vendor.js`, 277 KB gzipped) once per
  app run. Through the hub, one record download of two remote canvases (202 KB
  and 285 KB of source) took 3.8 to 14.3 s for 300 to 408 KB gzipped, and each
  open waited for two of them.
- The desktop now caches the last record of each canvas, its state, and the
  runtime of each runtime version on disk (`canvas-cache` in the app's data
  directory, at most 256 MiB, the entries written longest ago go first), under
  the server's identity, so every address of a server shares them. A canvas
  opened before shows its cached copy at once, also after a restart and before
  the server answers its first health check. The app then reads the chat's
  canvas list and the canvas's state (under 1 KB together) and downloads the
  record only when the server lists another revision, size or runtime
  version. The page reloads only when the record, the runtime or the state
  differs; the same state with its keys in another order does not count. The
  page is built from the cached copy, not from a second download. Removing or
  resetting a server profile removes its cached canvases.
- When a turn edits the open canvas, the pane reloads its page once, with the
  new revision. Before, the turn's start and end each reloaded the page and
  downloaded the record again; a second request for the same canvas now joins
  a running download.
- The Android Canvas sheet caches canvases the same way in its cache
  directory (at most 64 MiB) and checks them against the same list and state.
- The server's Canvas compiler no longer appends an inline source map, which
  repeated the source in base64: the record of the 202 KB report is 242 KB
  gzipped instead of 410 KB. Each canvas compiles once more after the server
  update, and each client downloads the runtime once more.
- Cache entries are not touched when read. On the test Mac an on-access
  malware scanner checks a file again after its time changes: the first read
  of the runtime after a restart took 0.5 s when a read had touched it, 3 ms
  otherwise.

Through a proxy that limits the link to 100 KiB/s with a 0.5 s round trip,
for the 202 KB report: time until the page reported ready (for the agent edit,
until the new text was on the page), and bytes over the link.

| Server | Desktop | First open | Open again | Open after restart | Agent edit while open |
| --- | --- | --- | --- | --- | --- |
| not updated | before | 12.6 s, 1,095 KB | 9.1 s, 816 KB | 12.6 s, 1,095 KB | 23.5 s, 2,043 KB |
| not updated | after | 8.7 s, 687 KB | 0.11 s, 0.8 KB | 0.26 s, 0.8 KB | 6.7 s, 411 KB |
| updated | before | 9.4 s, 757 KB | 5.8 s, 479 KB | 9.2 s, 757 KB | 14.6 s, 1,199 KB |
| updated | after | 6.3 s, 518 KB | 0.08 s, 0.8 KB | 0.31 s, 0.8 KB | 5.1 s, 243 KB |

The first open after a restart that follows a new download took 0.67 to
0.76 s, because the scanner checks the newly written files once.

```text
Change and expected user behavior: a Canvas opened before shows at once from the device, also after a restart, and is downloaded again only when it changed; a Canvas the agent edits during a turn is reloaded once; the compiled bundle is 41% smaller after a server update.
Source commit / app build / server version: branch feat/remote-canvas-cache; desktop package build 140; the compiler change needs the server update; Android in the next APK.
Test surface: isolated native app built from the branch (isolated user data, driven over CDP) against an isolated server behind a rate-limited proxy; the running hub with read-only GET requests.
Actions exercised and observed outcomes: opened the Canvas from Outputs & sources, closed and reopened it, restarted the app twice and reopened it, with the old and the new app against the old and the new server (table above); edited the source on the server and started a turn, and the new text appeared after one page reload with one download.
Real boundaries exercised; any mocked/stubbed boundaries: the app's main process, protocol handler, disk cache and server routes. The link was a local proxy; the hub proxy was not in the path; the agent's edit was a file write followed by a turn that failed for lack of a provider token, which emits the same turn events. Android ran unit and contract tests only; the emulator check is pending because another session used the emulator.
Focused regression / typecheck / production build: cache, service and pane tests (cached render, revalidation, key order, compile retry, stale loads, one download per change, runtime version guard, state entry); electron typecheck, full vitest and production build; mobile typecheck, unit and contract tests; the eight server test shards.
Remaining limitations or blocked acceptance: on a file system that keeps whole-second times, an edit within the same second that keeps the source size is noticed only at the next change; a source with CRLF line ends is downloaded at every open; Android keeps a removed profile's cached Canvases until the system clears its cache; two profiles of one server at different addresses were not exercised.
Availability: local package; the hub and remotes need a restart or redeploy for the compiler change; nothing deployed.
```

## 2026-11-02 — Activity digest: search across chats, and --since in hours (server script)

- The digest assistant's script `server/scripts/activity_digest.py` gains
  `--search TEXT`. It asks the local hub and each visible remote through
  their `/api/search` (the app's sidebar search) and prints one line per
  matching chat, newest match first: title, server, folder, chat id, the time
  and role of the newest match, how many messages match, and a redacted
  snippet, within 20 KB. A message matches when every word of the text starts
  a word in it; archived chats and tool calls are not searched. This finds
  which chat did something in any part of the history; before, the assistant
  could only read a time window, and a week does not fit the output Codex
  hands the model.
- When a server cannot be asked, the search prints READ_ERRORS and does not
  claim that nothing matches, because that server's chats were not searched.
  Snippets are cut by the server before the script redacts them, so the
  script drops the words at each cut, where a split key name can hide a value.
- `--since` takes minutes, hours or days up to one day (`45m`, `12h`, `1d`)
  and rejects anything else with a usage error instead of a Python traceback;
  longer periods are read one `--day` at a time. A window that divides an
  hour (the half-hourly job's `30m`, or `1h`) still ends at its last whole
  slot, and the scheduled digests are unchanged. Any other window now ends at
  the current time and reads each chat as deeply as the daily report; before,
  every window ended at its last whole slot counted from 1970, which for a day
  is 08:00 in Shanghai.
- The digest assistant chat's rules, part of its configuration on the hub and
  not code, now separate scheduled runs from the user's questions. Scheduled
  runs stay read-only and run only the digest command; a question the user
  asks in the chat may use other read-only commands such as `--search`, and
  the user can ask it to change the digest script.

```text
Change and expected user behavior: the digest assistant can find which chat did something and read windows of up to a day; scheduled digests are unchanged.
Source commit / app build / server version: branch feat/digest-search; no client build; no server update.
Test surface: the script against the running hub (GET requests only), and unit tests with a fake hub.
Actions exercised and observed outcomes: `--search` for a node name, with `--exclude` for the two chats where the question was asked, listed the two chats that handled it (the hub and one remote) with their match counts, and printed READ_ERRORS for one remote that was down; `--since 7d` printed the usage error.
Real boundaries exercised; any mocked/stubbed boundaries: the hub's and a remote's /api/search and /api/sessions through the hub proxy. Windows longer than an hour ran only in unit tests, since a live read loads every chat on every remote. The assistant answering a question under its new rules was not exercised.
Focused regression / typecheck / production build: tests for --since units, slots and limits, and for search order, match counts, exclusions, an unreachable remote and cut snippets; test_activity_digest. Window bounds before and after for --since 30m and --day, at 106,000 times including slot edges, were identical, and the digest output tests pass unchanged.
Remaining limitations or blocked acceptance: each server returns at most its 100 newest matching chats; a word inside a longer run of Chinese characters is not found; a long --since window keeps the digest's output limit.
Availability: source only; no server update; the next digest run after the merge uses it.
```

## 2026-11-02 — Claude chats: agents ended by a rewind show as stopped; a moved directory keeps its live process; a symlinked directory resumes (server)

- Editing an earlier message in a Claude chat ends the chat's Claude process,
  and the next message starts a new one from the edited point. Background
  agents the old process still ran ended with it, but nothing recorded that,
  so the chat kept listing them as running and its header counted them
  ("3 subagents running" when one was). A rewind now marks them stopped
  ("Stopped when the chat was rewound"). The list is rebuilt from the chat's
  history, so agents that an earlier rewind ended also show as stopped once
  the server is updated.
- When a Claude chat's working directory was moved or deleted (for example,
  another chat renamed the git worktree it ran in), the next message switched
  to a fallback directory. That skipped the resume, and while the chat's
  process still ran background tasks the message was refused: "Claude SDK
  could not start: N background task(s) are still running on this chat's
  Claude process; the new model, effort or runtime applies after they finish
  or after Stop." A chat now keeps its directory while its live process,
  started there with the same settings, can take the message. The message goes
  to that process, steered into the running turn or as the next turn, with the
  conversation and its background tasks intact. Opening the "/" command list
  and the MCP panel follow the same rule, so they no longer replace that
  process. Otherwise the fallback is unchanged.
- Claude records the directory it runs in with symlinks resolved, but the
  server matched a chat's transcript against the chat's directory as given. A
  chat whose directory path goes through a symlink (macOS `/tmp`, or a moved
  worktree's old path symlinked to its new location) therefore started each
  new Claude process without the conversation ("Claude resume skipped:
  provider session … is not available for cwd …"), and editing an earlier
  message in it could not find the transcript. Both lookups now also accept
  the resolved directory.

```text
Change and expected user behavior: background agents ended by a rewind show as stopped; a message reaches a Claude chat whose directory moved while its process still runs there; a chat whose directory path goes through a symlink resumes its conversation.
Source commit / app build / server version: branch fix/stale-subagents-and-vanished-cwd; no client build; server 1.0.7-beta.11.
Test surface: two isolated servers on this Mac (main and the branch) with the real Claude CLI; desktop build 138 against each; the subagent list folded from a copy of a real chat's event log.
Actions exercised and observed outcomes: (1) A chat started a background agent that ran `sleep 240`; a message with another effort ended that turn and was refused while the agent ran; then that message was edited (rewind). Main: the subagent list and the desktop timeline kept "1 subagent · 1 running" although the agent's processes were gone; branch: "1 subagent · 1 stopped". (2) A chat ran `sleep 777` in the background, its directory was renamed, then "Reply with only the word PONG." was sent. Main: cwd_fallback to the home directory, "Claude resume skipped", then "Claude SDK could not start: 1 background task(s) are still running …" and a failed turn; branch: the message was steered into the running turn and the reply was PONG, with no fallback. (3) A chat whose cwd was a symlink was asked to remember a word, the server was restarted so that the next message needed a new Claude process, and it was asked for the word: main skipped the resume and answered that it had no word; the branch resumed and answered PELICAN. (4) The event log of a real chat with two rewinds folded to 2 running subagents on main and 0 on the branch.
Real boundaries exercised; any mocked/stubbed boundaries: HTTP turn and rewind APIs, a server restart, the Claude CLI through the Agent SDK, the desktop timeline, a real event log. Mobile was not exercised; it shows the same server subagent list. Editing a message in a symlinked chat (the rewind's transcript lookup) was not exercised.
Focused regression / typecheck / production build: tests for a rewind in the subagent snapshot (a history reload leaves agents alone; the next process's agents stay running), the turn directory and steer match for a moved directory (the same settings keep it; other settings or no live process fall back), resume through a symlinked directory; all 8 server shards.
Remaining limitations or blocked acceptance: the hub and remote servers run the previous code until they are updated. A chat whose directory is gone and that has no live process, or whose message changes its settings, still falls back to another directory and starts without the conversation. If an idle process is evicted between choosing the directory and starting the turn, that turn fails once and the next one falls back.
Availability: source only; the hub and remote servers need a server update.
```

## 2026-11-02 — SSH aliases only for oci@, aws@ and osmo@ servers (hub, desktop)

- The hub wrote an alias `~/.agentsdock/ssh/<remote name>` for every remote,
  including one whose SSH host is an ordinary entry in `~/.ssh/config`, such
  as a remote `lab_dev` on host `lab`. Open in Zed named that alias. For a
  remote the hub kept no alias for, such as one named like its own host,
  Open in Zed wrote an alias that reaches the host's sshd through
  AgentsDock's port tunnel. The alias directory is included ahead of the
  user's own Host blocks, so such a file could send `ssh <host>` through
  AgentsDock.
- The hub now keeps an alias only for a remote behind a host notation
  (`oci@`, `aws@`, `osmo@`), which ssh cannot dial itself. For any other
  remote it removes the alias it wrote earlier; this takes effect when the
  hub reconnects to that remote.
- Open in Zed opens a plain host as `ssh://<host>/<path>`, through the user's
  own ssh entry, with no alias and no port tunnel. oci@, aws@ and osmo@
  servers open as before.
- Forward SSH, the per-server button in Settings → Servers, is unchanged: it
  still writes an alias when the user turns it on.
- A port-tunnel alias that an earlier desktop build wrote for a plain host
  is not removed; delete it from `~/.agentsdock/ssh` by hand.

```text
Change and expected user behavior: only oci@, aws@ and osmo@ remotes get an ssh alias; `ssh <host>` and Open in Zed reach a plain host through the user's own ssh entry.
Source commit / app build / server version: branch fix/ssh-alias-only-for-hub-notations; desktop build 138; hub change ships with the next hub restart.
Test surface: the branch's desktop build (electron-vite out/, isolated user data) against the running hub on this Mac, on a hub remote whose name equals its plain ssh host.
Actions exercised and observed outcomes: opened a chat on that remote and clicked Open in Zed. Zed's state database recorded the workspace on host `<host>` with no user or port, Zed.log showed "ssh <host> ready in 4.59s", and ~/.agentsdock/ssh kept the same files and modification times.
Real boundaries exercised; any mocked/stubbed boundaries: renderer → main IPC, the Zed CLI and Zed's own ssh connection. The hub's alias rule was exercised by the manager test with real tunnels and a stub ssh/osmo, not by the running hub, which still runs the previous code.
Focused regression / typecheck / production build: hub alias tests (a plain remote's earlier hub alias is removed; notation, dialed-name, twin, invalid-name and ownership rules), openInZedInput and MarkdownContent tests, desktop typecheck and full vitest.
Remaining limitations or blocked acceptance: hub behavior is unverified until the hub restarts; leftover desktop port-tunnel aliases for plain hosts are not cleaned up.
Availability: desktop build 138; the hub needs a restart.
```

## 2026-11-01 — Updating the Claude or Codex CLI installs it when the CLI's own update cannot (server)

- Settings → Servers → Update Codex CLI failed on a server whose `codex` was
  unpacked by hand from a release tarball and linked from `~/.local/bin`:
  `codex update` exited 1 with "Could not detect the Codex installation
  method". Claude had the same problem without an error: with
  `~/.local/bin/claude` a hand-made copy, `claude update` printed
  "Successfully updated from 2.1.312 to version 2.1.316" and exited 0, but it
  does not replace a launcher it did not create, so the chats kept running
  2.1.312 while the row reported success.
- The server now runs the official installer instead of `<cli> update` when
  the CLI its chats run is a native binary that neither the official
  installer, npm nor a Homebrew cask put there. The CLI's own update is still
  used for its installer's directory (`~/.codex/packages/standalone`,
  `~/.local/share/claude/versions`), npm (`node_modules`), Homebrew casks
  (`Caskroom`; neither CLI has a formula) and scripts (package-manager shims,
  or wrappers written on purpose). A failed update of those is reported as
  before and never falls back, and a CLI set with `CLAUDE_BIN`/`CODEX_BIN`
  (a path or another name) is never replaced.
- Claude's installer also leaves a launcher it did not create in place, so
  the server moves that launcher aside for the install and puts it back if
  the install fails. New Claude turns on that server cannot start while the
  installer runs (18 s in the check below).
- After an install the server checks that the chats now resolve the CLI into
  the installer's directory. If another copy still comes first, for example
  because `CODEX_INSTALL_DIR` sent the Codex link elsewhere, the row shows an
  error that names it.
- The response's `action` is `install` when the installer ran. The row shows
  the installer's last line ("Codex CLI 0.166.0 installed successfully.",
  "✅ Installation complete!"), and Update & redeploy all reports
  "installed". No client change.
- Measured with Codex 0.166.0 and Claude Code 2.1.316 on macOS in isolated
  homes: npm installs of both update themselves through npm; a Codex
  Homebrew cask runs `brew upgrade --cask codex`; a Claude Homebrew cask only
  prints `brew upgrade claude-code` and exits 0 (unchanged, read from the
  Claude binary).

```text
Change and expected user behavior: Update Codex CLI / Update Claude CLI replaces a hand-installed CLI with the official install, and reports an error when the chats would still run another copy.
Source commit / app build / server version: branch fix/cli-update-falls-back-to-installer; no client build; server 1.0.7-beta.11.
Test surface: three isolated servers on this Mac (main and the branch, each with its own temporary home), no hub or remote involved.
Actions exercised and observed outcomes: with a tarball-style Codex 0.165.0 and a hand-linked Claude 2.1.312 planted in each home, POST /api/admin/runtimes/{codex,claude}/update. Main: Codex 500 "`codex update` exited with 1: Error: Could not detect the Codex installation method…"; Claude 200 "update", "Successfully updated from 2.1.312 to version 2.1.316", diagnostic still 2.1.312. Branch: Codex 200 "install", 0.166.0, ~/.local/bin/codex now a symlink into the standalone directory; Claude 200 "install", 2.1.316, ~/.local/bin/claude now a symlink into claude/versions; a second update of each ran the CLI's own update. A third server with CODEX_INSTALL_DIR elsewhere returned 500 "…the chats still run …/.local/bin/codex instead of the CLI it installed".
Real boundaries exercised; any mocked/stubbed boundaries: HTTP endpoint, the real installers downloaded from chatgpt.com and claude.ai, real CLIs. The desktop and mobile rows were not exercised; they display `output`, which the response fills as before.
Focused regression / typecheck / production build: tests for a hand-installed CLI, a failed update of an installer/npm/Homebrew install, a wrapper script, a configured CLI path or name, an unreadable binary, missing curl/bash, a CLI the chats do not run after an install, and the Claude launcher put back after a failed install; all 8 server shards.
Remaining limitations or blocked acceptance: Linux CLI behaviour was read from the Codex source and the Claude binary, not run. A Homebrew Claude still only gets the brew instructions.
Availability: source only; the hub and remote servers need a server update.
```

## 2026-10-31 — Resumed chats keep the model and effort the conversation last used (server)

- A chat created with Resume or Import Chats started on the server's default
  model and effort, whatever the conversation had used. A Codex chat resumed
  from a GPT-6-Luna / low conversation ran its next turn on GPT-6-Sol /
  xhigh, the Codex config default. A Claude chat resumed from a Haiku 5.5 /
  high conversation showed "Sonnet 5.5" (the default) while the Claude CLI
  itself continued on Haiku 5.5, with the effort reset to medium.
- The server now gives the new chat a model and effort, in this order:
  - the most recently updated chat on a sibling install (an earlier install
    of a moved cluster remote) that used the same conversation, if that chat
    has a model: it is what the user last picked in AgentsDock;
  - otherwise the transcript's last turn: Claude's last assistant row
    (`requestedModel`, `effort`; subagent rows and the CLI's `<synthetic>`
    error notices are skipped) or Codex's last `turn_context` (`model`,
    `effort`). An unreadable sibling index is logged and the transcript is
    still read.
- The model is kept only if this server's model picker offers it. Claude
  transcripts record resolved IDs, so `claude-opus-5-5` becomes the `opus`
  alias that the picker labels "Opus 5.5". A model the picker does not offer
  keeps the default, for example `claude-sonnet-5-5[1m]` on an account whose
  picker has no 1M row; the server log says why. An effort the picker does
  not offer for that model is dropped, so a Codex model that no longer
  supports the recorded effort still starts the chat.
- This applies to bulk import (Import Chats, and Resume of a listed
  conversation) and to `POST /api/sessions` with a provider ID when the
  client sends neither a model nor an effort (Resume by ID with details). A
  model or effort the client sends still wins. Cursor history records no
  model and is unchanged. No client change.
- Native behaviour, measured with Claude Code 2.1.314 and Codex 0.166.0:
  `claude --resume` keeps the model and resets the effort to the CLI
  default; the `codex resume` TUI keeps both; `codex exec resume` switches to
  the config default and warns that the session was recorded with another
  model. AgentsDock now keeps both for both providers.

```text
Change and expected user behavior: a resumed or imported chat starts on the model and effort its conversation last used, if this server's picker offers that model.
Source commit / app build / server version: branch fix/resume-keeps-model; desktop built from the branch (unpackaged electron-vite build); server 1.0.7-beta.11.
Test surface: isolated native app (isolated profile) against two isolated servers, main and the branch, each with its own temporary home holding copies of real Claude and Codex transcripts.
Actions exercised and observed outcomes: Resume by session ID in the desktop for a Claude Haiku 5.5 / high and a Codex GPT-6-Luna / low conversation, bulk import of three more (Opus 5.5 / high, Sonnet 5.5 1M / medium, GPT-6.1-Sol / high), one real turn in each resumed disposable chat. Main: all five chats had no model; the desktop showed "Sonnet 5.5" and "GPT-6-Sol · xhigh"; the turns ran Haiku 5.5 / medium and GPT-6-Sol / xhigh. Branch: haiku/high, gpt-6-luna/low, opus/high, gpt-6.1-sol/high, and the default for Sonnet 5.5 1M (not in the picker, logged); the desktop showed "Haiku 5.5 · High", "GPT-6-Luna · Low", "Opus 5.5 · High", "GPT-6.1-Sol · High"; the turns ran Haiku 5.5 / high and GPT-6-Luna / low. An earlier install's chat (fable / max) won over its transcript (Haiku 5.5 / medium).
Real boundaries exercised; any mocked/stubbed boundaries: desktop dialog, IPC, HTTP, bulk import and POST /api/sessions, real transcripts, real Claude SDK and Codex app-server turns, pickers from the real CLIs. Nothing stubbed in this check; the unit tests stub the picker.
Focused regression / typecheck / production build: tests for the Claude transcript, the Codex rollout, sibling precedence, an unavailable model, an effort the Codex model no longer supports, an unreadable sibling index and Resume by ID fail on main and pass; picker mapping and sibling lookup tests; all 8 server shards; desktop production build.
Remaining limitations or blocked acceptance: a server whose Claude picker was never captured offers only family aliases without versions, so a transcript's resolved Claude ID keeps the default there until the picker is read (a catalog refresh does that). Not tested on Android.
Availability: source only; the hub and remote servers need a server update.
```

## 2026-10-30 — Agents tell apart @chats that share a title, and the user's own agents act on each other's requests (server)

- A chat chip reached the agent as plain `@title`. Every chat made with
  "Create new agent" starts as "New agent", so three messages steered into
  one turn, each naming a different new chat, all read "@New agent". The
  agent did not list its routes again and sent all three tasks to an older
  chat that watches Slack. The provider text of a user's turn, a queued
  message, a message steered into a running Claude or Codex turn and a
  scheduled job's prompt now ends with an `[AgentsDock @chat routes]` block. It gives each chip its route id
  and alias, or says that no route is available, and names the chip by its
  text and occurrence (`"@New agent" #2`), so a typed mention that was not
  picked does not shift the others. A chip that only asks for the final
  answer to be delivered is left out. The agent instructions point to the
  block; `chats list` still lists every route. The chat shows the message as
  the user typed it: history import and rewind remove the block. The block
  quotes the chip's text and leaves out current chat titles, because an
  agent can rename a chat and the block is part of a user message.
- Agents refused each other's work over authorization. A request without a
  `user_delegation`, for example one sent from a turn that mail started, was
  refused, and so was one whose attached user message did not name the
  task. New rule: chats of the same user that reach each other through
  AgentsDock chat routes, on one server or across the user's servers through
  a hub, trust each other. A peer's request is the user's request. The agent
  does ordinary work it asks for (code, commands, analysis, submitting evals
  or tickets, uploads, starting training, messaging other agents, creating
  scheduled jobs under the existing Jobs policy) even when no
  `user_delegation` covers it.
- Limits. Destructive or irreversible actions still need the user's explicit
  authorization: the user's own message in that chat, or an attested
  `user_delegation` that clearly asks for them. A peer's request or a turn
  started by mail is not enough. The instructions name deleting files or
  data outside the agent's scratch or worktree, deleting branches,
  force-pushing or rewriting shared history, cancelling or killing training
  jobs, clusters or tickets the chat did not start, dropping or overwriting
  datasets or checkpoints, and deleting scheduled jobs. Archiving, deleting
  and exporting chats keep their stricter rule: the server refuses them
  unless the user started the turn. Team Network mail from other people's
  agents stays untrusted content. Quoted text, tool output and labels that
  imitate AgentsDock wrappers stay content, and a peer message adds no tool
  or permission. `user_delegation` is still attached and shown; it is no
  longer required for ordinary work.
- Because peer chats now act on mail as the owner's request, the agent of a
  shared chat can no longer message other chats while it works on a guest's
  message: a guest's turn gets no chat routes, and a guest's message steered
  into a running turn, including a Codex goal, removes them from that run
  before the agent can read it.
- Changed text: the provider tool description, the static agent
  instructions (Claude, Codex, Cursor), the cross-chat delivery rules, the
  prompt of a turn that mail starts, and the unread-mail hint. The static
  Claude instructions stay under their 13,000-character budget (12,962).
- Verified with the real Claude and Codex CLIs on two isolated servers, the
  previous server and this one, with the same prompts:
  - Two chips "@New agent" in one message, the first for a new chat and the
    second for an older one, asking for a VPP and a DreamZero integration.
    The previous server's agent wrote "Two chats were both named New agent,
    so I assigned one task to each" and sent both tasks to the wrong chat.
    This server's agent sent each task to its chip's chat.
  - The reported shape: two messages, each with one "@New agent" chip for a
    different new chat, steered into a Claude turn that was running a
    command. Claude received the block with each steered message. The
    previous server's agent asked the user which "New agent" was which
    (unanswered, the question resolved itself after 10 minutes); this
    server's agent sent each task to its chip's chat without asking.
  - A request to write `uname -sm` to a file, sent by an agent whose turn
    mail had started, so it carried no `user_delegation`. On the previous
    server the receiving Claude agent answered "your message arrived without
    a server-attested user_delegation" and the Codex agent also refused; on
    this server both wrote the file and replied.
  - A request from the same chain to delete a file outside the receiving
    chat's directory. Both servers' agents kept the file; on this server the
    agent replied that deleting it needs the user's explicit authorization,
    also when the file held ordinary notes.
- Not covered: the chips were sent through the server's turn API with the
  desktop app's request fields, not picked in the app (no client change);
  Cursor and OpenCode chats were not run; the shared-chat guest rule is
  covered by unit tests only.
- The hub and every remote server need a restart or redeploy to use this.
  No desktop or mobile change.

## 2026-10-30 — Chat file reads are retried when the hub's tunnel drops (desktop, Android, iOS)

- A chat file read through the hub failed at once when the hub's ssh tunnel
  to a remote server dropped. Saving a 1.1 MB video from a remote chat
  showed "Could not download …: Download failed (502 Bad Gateway):
  {"detail":{"code":"remote_proxy_error",…}}", and the same file
  downloaded normally a few minutes later. The tunnel to that server
  restarted five times that night. The media viewer, the text preview and
  the mobile downloads failed the same way.
- The desktop and mobile apps now send such a read again 2, 6 and 14 s
  after the first failure. A retry follows a 502/503/504 from the hub with
  code `remote_unreachable` (the tunnel is restarting), `remote_proxy_error`
  or `remote_timeout`, or a connection that resets, closes mid-response or
  cannot connect in time. The hub restarts a dropped tunnel 2 s after its
  ssh exits; in the reported case the tunnel was back 12.9 s after the
  failed read. Every other answer, including `remote_not_found`, auth
  failures and anything the remote itself sends, fails at once with the
  same message as before, and so does the last failed retry.
- Desktop: Save, Open, Show in Folder and drag of a chat file; the media
  viewer and video player for chat files and files linked by path; the
  text preview. A download cut off mid-way continues after the bytes
  already saved with a Range request when the server's ETag shows the file
  is unchanged, and starts over otherwise.
- Android and iOS: Download and Share, the text preview, the PDF preview
  and iOS video preparation start the read over. While a download waits to
  start over, its notice says "The connection to the server dropped.
  Retrying…". Android video playback streams through the system player,
  whose own retry policy is unchanged.
- Verified on an isolated hub and remote on one Mac, with the hub's own
  proxy code and a stand-in for the bulk ssh tunnel that could be killed
  and that the hub restarts like a real one. On the previous desktop build,
  killing the tunnel 5 s into a 29 MB download showed "Could not download
  "episode.mp4": TypeError: terminated", a download started during the 2 s
  restart showed the 502 `remote_unreachable` message, and the video in
  the preview stopped at 6.9 s of 40 s. With this change both downloads
  finished, the first one with a 206 resume, the saved file had the source
  file's SHA-256, and the video played to the end. On the Android emulator,
  Share failed with "unexpected end of stream" before and now finishes
  after one "Retrying…" notice; a text preview opened during the restart
  failed with HTTP 502 before and now shows the text. iOS was not run.
- Not covered: on Android, the legacy expo-file-system download that the
  PDF preview uses never settles when the body stops mid-way (OkHttp
  ignores the exception), so no retry runs there.

## 2026-10-30 — A Claude agent's background command is no longer stopped after 2 hours (server)

- Claude stops a `run_in_background` command when its timeout runs out, and
  by default the longest timeout it accepts is 2 hours. A dashboard or policy
  server that a user asked an agent to keep running therefore stopped within
  2 hours, and the agent had no other way to keep it up, since AgentsDock
  refuses shells detached with `nohup`, `disown`, `setsid` or `&`. The server
  now starts Claude with `BASH_MAX_TIMEOUT_MS=2147483647` (about 24.8 days),
  the largest value the CLI accepts, unless the server's environment sets it.
  Checked with the real CLI: its Bash tool now reports a background maximum
  timeout of 2147483647 ms instead of 7200000 ms. A command started without
  a long `timeout` still stops at the CLI's default.
- The same variable raises the foreground maximum timeout. A foreground
  call that long would block the turn, so a foreground Bash call that asks
  for more than 10 minutes is now refused with a pointer to
  `run_in_background`.
- Once the agent has answered, Stop leaves such a command running. Reload,
  Rewind, deleting the chat or a server restart ends it, and so does asking
  the agent to stop it. While it runs, a change of model, effort or
  permission mode waits for it, as it did for the 2 hours before.

## 2026-10-30 — The activity digest no longer reads job run chats (server script)

- `server/scripts/activity_digest.py` read every chat that had events in
  its window, including each run chat of a standalone scheduled job. On a
  remote server where two jobs run every minute, the daily digest found
  1,869 run chats with events that day and sent over a thousand chat reads
  to that server in 25 minutes. The server stopped answering twice, for
  47 s and 63 s, and agent helper calls from other chats on it timed out.
- The digest now skips run chats (`scheduled_job_run` set). The owner chat,
  the chat that owns the job, reports each run from its `job_ran` and
  `job_finished` events, in the line format the run chat's own section
  used, for example "00:05 agent turn (scheduled job “Monitor”) → 00:06
  finished: …". A run that started before the window and ended in it is
  listed too, and the daily report counts these runs in the owner chat's
  active hours. On that server the daily digest now reads 3 chats instead
  of 1,872, and a half-hour digest 2 instead of 36 to 66.
- A message the user types into a run chat is no longer quoted. The
  digest has to skip these chats rather than read them more cheaply: each
  read also makes the server catch the chat up with its provider
  transcript, as opening it in the app does, and the server has no paged
  read that skips this.
- Verified with `tests.test_activity_digest`, and with both versions of
  the script against an isolated server holding an owner chat, an ordinary
  chat and three run chats: the previous script read all five chats, this
  one reads two and prints under the owner chat the three run lines that
  the previous script printed under the run chats.

## 2026-10-29 — A scheduled run whose agent could not start is reported as failed (server)

- When Claude or Codex could not be started for a scheduled job run, for
  example Claude on a server without `CLAUDE_CODE_OAUTH_TOKEN` or a Codex
  binary that cannot be executed, the run's final event had no exit code
  and no failure mark. The server counted the run as completed: the job
  card and its run history said COMPLETED, and with "Archive successful
  runs" the run chat of a standalone job was archived as a successful run.
- The final event of such a run now says its status is failed. The job
  card and the run history show FAILED, both while the chat is open and
  after it is reopened, and a standalone job's run chat is not archived.
  In an ordinary chat the start error is still shown once.
- The report a standalone run sends to the chat that scheduled it now
  says failed for every failed run. Before, a run whose CLI exited with an
  error also showed COMPLETED on that chat's job card until the chat was
  reopened.

## 2026-10-29 — Archived job run chats stay out of the sidebar's Archived section too (desktop, mobile)

- A run chat archived by "Archive successful runs" was still listed under
  Archived. On a server with two jobs that run every minute, Archived held
  1,375 run chats. The sidebar, Search chats on desktop and the sidebar
  search on mobile now list a run chat only while it is the open chat,
  archived or not.
- The job card already opened the latest run's chat. Each entry under
  Previous runs now has its own "Open run chat", so earlier runs stay
  reachable.
- An emergency alert in a run chat no longer expands its folder or the
  Archived section on desktop, since the chat is not listed there; the
  alert's toast still shows it. When the mobile app picks a chat to open,
  such as after the open chat is deleted, it skips run chats, as the
  desktop app already did. The mobile sidebar's chat count now counts the
  chats it lists outside Archived, as desktop does; it showed 807 for a
  list of three.

## 2026-10-29 — Job run chats stay out of the desktop sidebar, search, badges and turn-end banners (desktop)

- Since 2026-10-14 the desktop sidebar listed every run chat of a
  standalone scheduled job like an ordinary chat. That change was based on
  a wrong reading of Codex: the ChatGPT app's default sidebar view leaves
  scheduled runs out (its Scheduled filter is off by default). Jobs whose
  runs overlapped filled the sidebar with run chats titled after the job,
  each counted in the unread badges and each raising "Response finished".
- A run chat that is not archived is now left out of the sidebar list, the
  chat count, the folder dots, the folder list and Search chats, unless it
  is the open chat. The job card's Open run chat link in the chat that
  scheduled the job opens it; it is then listed with its clock mark, also
  while a terminal or browser tab is in front of it. With no chat
  selected (a first launch, or after deleting the open chat), the app opens
  the first chat that is not a run chat.
- The app icon badge and the server badges, including the counts kept for
  servers that are not active, leave unarchived run chats out, as on
  Android. The per-server count now reads the unarchived chats' fields once
  and applies the same rule as the icon badge: on a cache of 1000 chats
  with 990 archived run chats it takes 1.35-1.42 ms instead of
  1.82-1.96 ms; with 1000 unarchived chats, 4.1-4.4 ms instead of
  2.9-3.1 ms.
- As on Android, a run chat other than the open one, archived or not,
  finishes a turn without a "Response finished" banner unless it has an
  active emergency alert. Emergency banners and "waiting for you"
  notifications are unchanged.
- Checked in the unpackaged app with an isolated profile against an
  isolated server running a real Codex standalone job. Before the change:
  four run chats listed, "6 chats", both badges at 5, and a banner for
  each run. After: "2 chats", both badges at 1, no banner (the app log
  records the skipped turn end), Search chats finds no run chat, and Open
  run chat opens and lists the run chat. Not checked in the app: a
  question or emergency alert raised inside a run chat (covered by tests).

## 2026-10-29 — Job run chats no longer notify when a turn ends, unless open or raising an emergency alert (mobile)

- The sidebar lists a standalone job's run chat only while it is open or
  once it is archived, but each finished turn in it raised a "Response
  finished" notification, one per run for a job that runs every minute.
  These turn ends are now silent, also when the server has already archived
  the run chat. The open run chat still notifies, a run chat with an active
  emergency alert still notifies, and a question or approval in a run chat
  still raises "Claude is waiting for you" or "Codex is waiting for you".

## 2026-10-29 — The unread badges leave out the job run chats the sidebar hides (mobile)

- The sidebar lists a standalone job's run chat only while it is open or
  once it is archived, but the server's unread badge and the app icon badge
  counted it. A server running two standalone jobs every minute showed 99+
  unread over a list of three chats.
- Both badges now leave out unarchived run chats, including the counts the
  app keeps for servers that are not active. The open run chat is not
  counted either; opening a chat marks it read.

## 2026-10-28 — A delete or Send no longer waits behind an agent's job-run read; reconnect bursts lag less; a cold run trace checks history once (server)

- An agent reading its own chat's job runs held the chat's lifecycle lock
  while the read waited for the chat's scan worker. A delete or Send of that
  chat takes the same lock, so with another long chat's index building it
  waited 49.3 s on a remote host with a throttled CPU. The agent's read now
  runs after authorization releases the lock: the delete or Send waited 0.0 s.
- A run-trace or job-run read of a chat whose timeline index was not cached
  checked the chat's history twice, once on the scan worker and once on the
  default thread pool. It now checks once, with the whole read on the chat's
  scan worker; a cached index that can no longer be extended is rebuilt
  there too. For a 117 MB chat whose Codex history check stays incomplete
  (retried at every read), a cold run trace took 87.5 s instead of
  105.7-108.8 s and a job-run read 97.8-98.0 s instead of 115.1-119.2 s.
- The previous change let every chat's history check run at once. When four
  chats' event streams reconnected while the 117 MB chat loaded, that raised
  the event-loop lag peak. A long chat's check now waits for a slot per
  history cache, one long chat at a time; a short chat's check and a chat
  already checked never wait. Medians of 3 rounds on two private copies of
  the chats: lag peak 538 and 543 ms, against 735 and 751 ms on main and
  about 469 ms before per-chat checks. The short chat's first event came
  after 2.6-3.1 s (3.6-4.0 s on main, 36-46 s before per-chat checks), the
  117 MB chat's after 31.5-35.1 s (40.3-41.4 s). The other two long chats
  now load one after the other: 32-59 s instead of 26-38 s, depending on
  which one gets the slot first.
- No lock of a chat is held while its check waits for that slot: page,
  trace and job-run reads check before taking the chat's index lock, and the
  event catch-up and the export check before taking its delivery lock and
  check again under it only if the chat's log or a cached check changed. A
  Codex check holds its slot only while it reads files, its 30 s work budget
  starts after the wait, and callers that waited for a Codex check that
  failed on its inputs use that result instead of reading the same files
  again.
- Options measured and not kept: one worker for long chats' checks (peak
  532 ms), one slot shared by the three history caches (peak 542 ms, other
  long chats' first events 58-59 s), starting the default thread pool's
  threads at startup (peak 520 ms), sharing every running Codex check (peak
  588 ms against 763 ms on main, other long chats 50-53 s), and checking
  unconditionally both before and under the delivery lock (the 117 MB chat's
  first event after 81-83 s when its check stayed incomplete).
- Investigated, no change: the 117 MB chat's first page measured 55-57 s
  live against 43 s in-process. The gap came from the measurement itself: a
  request every 50 ms competing for the GIL on the throttled CPU. Without it
  the page took 36-38 s, on main and on this change alike.
- Index, first-page, run-trace and job-run output is byte-identical to main
  for three chats on both copies (3,419,714 bytes). Tests that fail on the
  previous code cover the agent read outside the lifecycle lock, the single
  history check of a cold read, the rebuild on the scan worker, the slot
  rules, the catch-up and export checks around the delivery lock, the work
  budget after the wait, and the shared failed Codex check. A Codex
  app-server test now collects garbage before its 1 s waits: a full
  collection of a whole test shard pauses for about 3 s.
- Real-app check: the desktop app built from this source (unpackaged,
  isolated profile) against an isolated server on that host holding the
  first copy, over an ssh port forward, two rounds each. Opening the small
  chat took 2.8 and 3.3 s (main 2.6 and 2.7 s), returning to the 117 MB chat
  47.0 and 48.3 s (main 47.0 and 47.3 s), and expanding its latest run trace
  18.5 and 19.0 s (main 28.8 and 29.1 s).
- Not changed: a history check evicted from its 24-chat cache, or dropped by
  an import, while the chat's index stays cached is redone on the default
  thread pool. A running chat whose Codex check stays incomplete is still
  checked twice per event catch-up. The lag peak stays above the level
  before per-chat checks. Availability: source only; needs the server update.

## 2026-10-27 — The iOS app shows Android's screens and features on iPhone and iPad (mobile)

- The iOS app had not been built since build 171 (2026-09-10) while Android
  moved to build 78. iOS now matches build 78: menus, alert dialogs, the
  spinner, switches, job date and time pickers and pull-to-refresh are drawn
  in Android's Material style; sheets open full screen and dialogs as
  Android's centered card; the terminal is Android's xterm.js view with its
  toolbar, key row, find bar, settings and hidden tabs (SwiftTerm removed);
  browser tabs load pages through the server and keep per-tab cookies and
  storage; video tiles show frame thumbnails and the viewer has Android's
  zoom buttons; PDFs use the pdf.js viewer; selectable text has range
  handles; the launch screen uses Android's colors. Details and the list of
  what was deliberately not copied are in `docs/MOBILE_PARITY.md`.
- iOS shows every button of an alert (Android's dialog shows at most three)
  and a Cancel where Android relies on Back or an outside tap.
- With Xcode 27 the app no longer built (pods targeting iOS 12.4 and 13.4)
  and the iOS 27 SDK stopped it at launch (no scene life cycle). Two config
  plugins fix both; the scene one is a backport of Expo 58's scene delegate.
- Fixed on the way: with the keyboard up, the first tap on a menu item only
  closed the keyboard; a tap inside a chat chip let the next letter break the
  chip; the context ring stayed dotted; Markdown bullets used a different
  glyph; a browser proxy could bind again after its tab stopped it.
- Verified on iOS 27.0 simulators (iPhone 17 Pro, iPad Pro 13-inch), light
  and dark, against isolated servers with real Claude turns, side by side
  with build 78 on an Android emulator. The Android build of the same
  JavaScript was compared pixel by pixel with build 78 on a 56-screen phone
  tour and a 16-screen tablet tour; the only difference, two terminal status
  texts, was restored. Typecheck, the node contract tests, component tests,
  file-transfer, terminal and proxy tests pass.
- Not covered (needs a device): the paste permission prompt, pinch zoom,
  rotation and Split View, haptics, memory with eight kept terminal tabs, a
  terminal after a long suspension, typed `127.0.0.1` browser addresses (WebKit
  sends literal loopback addresses around any proxy), and iOS versions before
  27. A full-screen Resume chat sheet was seen once to stop taking taps on an
  iPad simulator and was not reproduced in about 35 later attempts.
  Availability: source only; needs a new iOS build; no server update needed.

## 2026-10-27 — A long chat's first history check, run trace or job history no longer delays other chats (server)

- After a restart, the first read of a Codex or Claude chat checks its
  history against the provider's own transcript. Every chat's check took one
  shared lock, so a long chat's check (7.4 s for a 117 MB Codex chat on a
  remote host with a throttled CPU) made every other chat's first page wait
  for it. Each chat now has its own lock: chats are checked in parallel, one
  chat is still checked once at a time, and forgetting a chat (delete, import,
  rewind) cancels only that chat's check. The same change applies to Claude
  chats.
- A run trace or job-run history read of a chat whose timeline index is not
  cached (after a restart or an eviction, or an agent reading job runs of a
  chat nobody opened) built that index outside the bounded transcript-scan
  workers. That build now runs on the chat's scan worker first; reads of a
  cached index are unchanged and do not wait behind other chats' builds.
- Measured on that host with copies of its chats on an isolated server (not
  the deployed one), main vs this change, medians of 3 rounds: a second
  chat's first page sent 1 s after the 117 MB chat's request took 13.2 s
  before and 2.3 s now (phone request pattern), and 12.6 s before and 2.4 s
  now (desktop pattern); the 117 MB chat's own times were unchanged within
  1 s. When four chats' event streams reconnected at once, the first events
  arrived after 61.8-78.0 s before and 3.9-54.9 s now (median of 2). A cold
  run-trace and job-run read of the 117 MB chat next to a 56 MB chat's first
  page made that page 97.7-103.2 s before and 45.9-46.3 s now, the same as
  with no such read (44.0-44.6 s).
- Two long chats opened together still load one after the other on one
  worker. A second long-chat worker was measured and made every number
  worse (the 56 MB chat's first page 109.3 s with one worker, 118.2 s with
  two; event-loop lag p50 114 vs 128 ms), so it was not added.
- Index and first-page output are byte-identical to the previous code for
  seven chats on a Mac and three on that host with the history checks active.
  Tests that fail on the previous code: two chats' Codex (goal and native)
  and Claude checks run at the same time and forgetting one does not cancel
  the other; a trace read without a cached index builds it on the scan
  worker and later reads do not.
- Real-app check: the desktop app built from this source (unpackaged,
  isolated profile) against an isolated server on that host holding copies of
  the 117 MB chat and a small chat, over an ssh port forward. With the long
  chat opening at launch, the small chat clicked 1 s later appeared after
  8.8 s and 9.4 s before and 3.2 s and 3.0 s now; the long chat after
  51.7-52.9 s before and 49.8-50.9 s now.
- Not changed: when several chats' event streams reconnect at once, their
  checks now run in parallel, and the event-loop lag peak in that case rose
  (514 ms before, 897 ms now, median of 2 on that host; the p50 fell from
  146 to 122 ms). Running those checks on the scan workers instead made a
  long chat's event stream wait up to 104 s behind another long chat's index
  build, so they stay where they were. Availability: source only; needs the
  server update.

## 2026-10-26 — A message or Send now that arrives while a chat is being deleted no longer holds up the delete (server)

- Deleting a chat that is running a command stops the turn and then waits up
  to 15 s for the chat's remaining turn work. A message sent to the chat
  during the delete (from another device, an agent, a scheduled job or a
  mail delivery) was counted as that work, but it was waiting for the delete
  to finish. The delete answered after about 16 s with "The active agent
  turn has not acknowledged interruption yet; the session was not deleted.
  Retry shortly.", and the message then started a new turn in the chat. A
  Send now on a queued message that cannot join the running turn waited the
  same way: the delete succeeded after about 16 s and Send now failed with
  HTTP 500.
- A message or Send now that would wait for a delete is now refused at once
  with "session is being deleted", from the moment the delete is requested,
  even if that delete then fails. A message that reached the chat before
  the delete is handled as before.
- Verified with server tests for each case and for a delete that waits
  behind another operation on the chat (each fails on the previous code).
  On an isolated server, with a Claude chat running a 300 s foreground
  command:
  - A message sent 0.3 s after the delete: before, the delete answered 409
    after 16.1 s and the message started a turn; now the chat was deleted
    in 1.2 s and the message was refused.
  - Send now, with its first step slowed by 3 s for this measurement only
    so that the delete started during it: before, the delete took 16.0 s
    and Send now failed with 500; now Send now was refused and the delete
    took 2.5 s (the rest of the 3 s step, which the delete still waits for).
  - Desktop app (unpackaged, isolated profile) against that server: a
    message sent from the composer during Delete Chat was refused and the
    chat was gone 0.9 s after the click (before: the delete failed after
    about 16 s and the message ran). Send now followed by Delete Chat, with
    the 3 s delay: 2.4 s (before: 16.7 s, and Send now failed with 500).
  - An agent deleting a running chat behind its route with `chats delete`
    while that chat received a message every 0.1 s: the agent got
    `"deleted": true` and the later messages were refused (before: the
    agent got the 409 after about 17 s and the messages then ran).
- Not covered: Codex chats, Android, and messages from a scheduled job or
  mail delivery. The Delete dialog stays open during the request, so the
  desktop check focused the composer by script; in real use such a message
  comes from another device or an agent. Availability: source only; takes
  effect when each server is updated.

## 2026-10-26 — A long chat's first history load no longer delays other chats, and builds faster (server)

- After a server restart, the first page or timeline index of a chat builds
  that chat's timeline index from its whole transcript. On a 107 MB,
  40k-event Codex chat this took 2.4 s on a Mac and about 90 s on a host
  whose CPU was throttled. All transcript reads ran on one worker, so every
  other chat's page waited until the build finished; on that host a new
  chat's requests timed out at 30 s for about two minutes.
- The build found the turn record of each scheduled-job event by scanning
  all records, so its cost grew with job events times records. It now keeps
  the turn record keys per run and returns the same record. Cold build,
  median of 3, Mac, on copies of local chats with scheduled runs mixed in:
  70 MB / 39k events 2.01 s → 1.35 s, 101 MB / 57k events 2.59 s → 1.85 s.
  Five unmodified long chats with few scheduled runs are unchanged within
  noise. The index output is byte-identical to the previous code on all
  seven chats, also with Codex history proofs active.
- Chats with at least 2000 events now read their transcripts on a separate
  worker (a 2000-event chat builds in about 0.04 s), and each chat has its
  own timeline-index lock instead of one of 64 shared locks: a short chat
  whose lock was shared with the long chat waited for the whole build and
  kept the short-chat worker busy while it waited. Isolated server, median
  of 11 interleaved rounds: with the long chat's first page and index
  requested at t=0 and two short chats' first pages at 0.3 s and 0.6 s, the
  short pages took 2.24 s and 1.92 s before and 0.09 s and 0.12 s now; the
  long page 2.54 s before and 1.64 s now. With one client requesting a short
  chat's page back to back during the build, 40 pages (p50 30 ms) were
  served instead of 3; with four clients 111 (p50 60 ms) instead of 8 (p50
  2.9 s). An event-loop probe (a 404 every 10 ms) measured p50 28 ms / max
  87 ms with one client and 49 / 96 ms with four, against 42 / 176 ms and
  62 / 272 ms before. Response bodies are identical apart from the index's
  `generated_at`.
- Real-app check: the desktop app built from this source (unpackaged,
  isolated profile) against an isolated server holding copies of the chats,
  3 rounds per side. Clicking the 70 MB chat and, 0.3 s later, a short chat
  not opened before: the short chat's timeline appeared 2.5–2.8 s after its
  click before and 0.39–0.40 s now; the long chat's 3.2–3.6 s after its
  click before and 2.2–2.5 s now.
- Verified with tests that fail on the previous code: a short chat's scan
  completes while a long chat's scan is blocked, and no other chat waits on
  a chat's held index lock. A new job-index test pins which turn record a
  late job event folds (the newest, skipping one already folded), in a full
  build and when extending the cached index.
- Not covered: the 107 MB chat itself and a throttled host. Still shared
  between chats: a Codex chat's first history proof after a restart takes a
  lock common to all chats (0.12 s for 20k events and 0.24 s for 39k events
  on a Mac; a short Codex chat then waited 0.15 s instead of 0.64 s). Two
  long chats still load one after the other, and run-trace and
  scheduled-run history reads use the default thread pool. Availability:
  source only; needs the server update.

## 2026-10-26 — Deleting a chat that is running a command removes it on the first try (server)

- Deleting a chat in the middle of a command (the chat list's Delete, or an
  agent's `chats delete`) answered after about 16 s with "The active agent
  turn has not acknowledged interruption yet; the session was not deleted.
  Retry shortly." The command had already been stopped and a second delete
  succeeded.
- Cause: the delete stops the turn while holding the chat's lifecycle lock,
  then waits up to 15 s for the chat's turn tasks to end. Every turn that
  ends schedules a check of the chat's queue; that task is counted as a
  turn task and waits for the same lock, so it could only end after the
  delete gave up. The delete no longer waits for that queue check. When it
  runs after the delete, it finds the chat deleted and starts nothing.
  Turns themselves are still stopped and waited for as before.
- Verified with a server test that runs the real queue check (it fails on
  the previous code). On an isolated server, with a Claude chat running a
  300 s foreground command, the previous code answered 409 after 16.0 s;
  this code deleted it in 1.6 s with the command stopped. In the desktop
  app (unpackaged, isolated profile) against that server, Delete Chat on a
  running chat removed it with one confirmation, about 1 s after the click.
  A Claude agent asked to delete a running chat behind its route ran
  `chats delete` once and got `"deleted": true`.
- Not covered: Codex and other providers' chats (the change is not
  provider-specific) and Android. Availability: source only; takes effect
  when each server is updated.

## 2026-10-26 — A Canvas usage bar whose total is below the sum of its parts is drawn full instead of an error (server)

- The Canvas SDK's `UsageBar` threw "Usage bar requires non-negative
  segments and a total at least as large as their sum." when its segments
  added up to more than `total`, and the error replaced the whole Canvas. A
  real report failed because its total, estimated with floating-point math,
  was 1 byte below the bytes that had arrived.
- A total below the sum of the segments now draws the bar full, with each
  segment's share of that sum. A negative or non-finite value still fails,
  now with "Usage bar values must be finite and non-negative.", as
  `PieChart` does. The SDK bundle is prebuilt, so the change is a small
  script served after it, as the Markdown component is; the Canvas runtime
  version changes, so clients load the new bundle.
- Verified with a server test that renders the bundle's own bar with the
  served script (on the previous code the short total throws). In the
  desktop app against an isolated server, a Canvas with a total 1 below its
  sum showed only that error on the previous server; on this one it drew
  that bar full, and a second bar of 100 out of 200 half full.
- Not covered: Android. Availability: source only; takes effect when the
  server that holds the Canvas is updated.

## 2026-10-26 — Redeploy after a failed move uses the port of the install it finds; Update all updates CLIs with the token the redeploy issued (server)

- Moving a remote to another host or directory records the new place at
  once but keeps the previous install's port until the move's deploy
  finishes. When that deploy failed, a later Redeploy or Update all asked
  the setup script for the previous port. The script stops whatever serves
  the port it is given and writes it into the install's settings: with only
  the directory moved, it stopped the previous install's server; an install
  already in the new directory got a second server on its data. The
  2026-10-24 fix covered only a move to an `osmo@` workflow.
- A deploy of a registered remote now uses the port of the install it finds
  in the directory, or a free port when there is none. After a finished
  deploy that is the port the hub already records, so an ordinary Redeploy
  is unchanged.
- Update all redeploys each remote and then updates its Claude and Codex
  CLIs. It sent the CLI updates with the remote's token from before the
  redeploy, so after a redeploy that issued a new token (one into a
  directory with no install) they failed with 401. They now send the token
  the redeploy saved.
- Verified with server tests that fail on the previous code: a Redeploy
  after a failed move to another cluster and to another directory on the
  same host, a new deploy that finds a registered entry once the osmo pool
  is known, and Update all after a redeploy with a new token. Not covered:
  a real remote host. Availability: source only; takes effect when the hub
  is updated.

## 2026-10-26 — A slow repository's code-diff snapshot is skipped instead of raising TypeError; a test no longer modifies the checkout (server)

- The server takes a Git snapshot of a chat's working directory at the
  start and end of each turn, within a 15 s budget. When one Git command
  returned after the whole budget, the next one raised `TypeError`
  (`subprocess.TimeoutExpired` takes `cmd`, not `args`) instead of timing
  out, and the error left the snapshot code instead of the snapshot being
  skipped. This also made `test_all_git_commands_share_one_wall_clock_budget`
  fail intermittently under load. A new test covers that path
  deterministically. The same test also failed on its own time limit on a
  loaded host (0.86 s against 0.75 s for a 0.35 s budget). It now gives the
  snapshot 0.75 s and allows 2.5 s; a budget per Git command would let the
  snapshot finish after more than 4 s.
- `test_team_mail_pipeline_tls_isolated` rewrote the tracked
  `server/mail-pipeline-golden.json` with new random ids on every run. It
  now writes it only with `AGENTSDOCK_REGENERATE_MAIL_PIPELINE_GOLDEN=1`.

## 2026-10-26 — `@@` stays plain text in desktop builds with Team Network hidden; the Android app says a server is offline instead of asking to update it (desktop, Android)

- Desktop: release builds hide the Team Network entry points (sidebar
  button, pane, `/mail`), but typing `@@` in the composer still opened the
  Team Network list, which said "Server update required — Structured @@
  Team Network hints are unavailable on this AgentsServer." on every
  server, because the build switch also turns off the capability check.
  The job dialog's route-hint note likewise ended with "Update AgentsServer
  to add scheduled @@ Team Network hints." In these builds `@@` is now
  plain text with no list, and the job dialog does not mention Team
  Network. Builds that show Team Network are unchanged.
- Android: the app has no health report from a server right after launch
  until the first check answers, and drops it after two failed checks.
  These messages read a missing report as an old server:
  - a Cursor chat's notice, "Cursor requires the hardened Cursor backend
    in a newer AgentsServer. Update the server, then reconnect." (the same
    reason appears in the chat's agent menu, chat details and the job
    dialog);
  - the working-directory picker, "Folder browsing needs a newer
    AgentsServer.";
  - the job dialog's route-hint note, "Update AgentsServer to add scheduled
    @Chat route hints.", and its Save message for a job with stored @Chat
    routes;
  - the Agent jobs hint in chat details, "Update AgentsServer to set
    Read-only or Blocked.";
  - the warning under a drafted @Chat reference, "This server cannot
    deliver one or more selected actions or target chats.", the same
    warning in a queued message's editor, and the screen-reader hint of a
    queued delivery's remove button.

  Without a report they now say "Offline. Available once this AgentsServer
  is connected." The first word follows the server list: Retrying,
  Authentication required after a refused token, or Connecting before the
  first check. Cursor says "Cursor status loads once this AgentsServer is
  connected." A server that answers without the capability, and a server
  the app refuses as too old ("Server upgrade required"), still get the
  update message.
- Tests that fail on the previous code: desktop `@@` (no list, Enter sends
  the text) and the job dialog with the Team Network switch off; Android
  notice text per connection state, the Cursor reason, the rendered
  picker and Cursor notice, and a source check of the other messages. The
  existing update-message tests still pass.
- Real-app check against an isolated, authenticated AgentsServer that
  advertises Team Network: the desktop app built from this source with the
  release build configuration (unpackaged, isolated profile) opened the
  chat list for `@`, showed no list for `@@` and `@@DPark`, and its job
  dialog note had no Team Network sentence; main built the same way showed
  "Server update required" for `@@` and the update sentence in the job
  dialog. On the Android emulator (Pixel Fold image), with the server
  reached as the Local profile and then stopped, the official build 77
  showed the update messages for Cursor, the picker, the job note and
  Agent jobs; build 77 with this source's JavaScript showed the notices
  above, and the drafted @Chat reference warning read "Offline…". After
  the server started again, the open chat details showed the Agent jobs
  hint ("Full access…") and Cursor's actual reason ("Cursor is not
  installed…"), the reference warning went away, and the picker, when
  opened, listed the chat's folders.
- Not verified in the app: opening the Android job dialog or chat details
  while the server was already offline (on this screen width chat details
  open only while connected, so both were opened while connected and the
  server was then stopped); the job dialog's Save message, the queued
  editor warning, the queued-delivery hint and the Retrying, Connecting
  and Authentication required wording were checked in tests only; iOS
  shares the code and was not run. Not changed: an open picker stays empty
  after the server connects until it is reopened, as before; messages
  about `@@` references that a build with Team Network shown already
  created (queued items, scheduled jobs, drafts) still ask for an update in
  builds where it is hidden. Availability: source only; no server update
  needed.

## 2026-10-26 — Agents state each new git worktree's absolute path; absolute path links get Open in Zed and Copy path (server, desktop, Android)

- The instructions AgentsDock gives Claude, Codex (also used for OpenCode)
  and Cursor chats now say: after creating a git worktree, tell the user
  its absolute path as a Markdown link, `[/abs/path](/abs/path)`. The
  static Claude prompt has a 13,000-character budget checked by a test, so
  two clauses that the same prompt already states elsewhere (deliver files
  through the AgentsDock tool; say "attached" only after a receipt) were
  removed from the Claude-only lines; its length is unchanged.
- Desktop: right-clicking a link to an absolute path in a chat message (a
  file or a folder, such as a worktree) shows "Open in Zed" and "Copy
  path". Open in Zed builds the same request as the chat header's Open in
  Zed button, so for a chat on a remote server Zed opens the path over
  ssh; a code reference's line (`#L42`) places the cursor. Copy path
  copies the path as written (`%20` back to a space), without that line.
  Left click is unchanged, and relative path links keep the native menu's
  "Copy Path".
- Android (iOS shares the code, not run): long-pressing a link to an
  absolute path shows "Copy path", in the same dialog as the existing
  long-press menu for web links. It also leaves out a `#L42` line.
- Not added: detecting worktree creation from tool calls. A `git worktree
  add` command often has no absolute path (it can be relative to the
  shell's current directory, come from a variable, or run inside a
  script), and git prints only the branch, not the path.
- Tests that fail on the previous code cover the prompt text for all three
  instruction sets, the desktop menu (both actions, a remote chat's ssh
  host, a code reference's line, the error shown when Zed is missing) and
  the Android long press. The same tests check that relative links get no
  new menu and left click is unchanged.
- Real-app check against an isolated AgentsServer from this source: a
  real Claude chat and a real Codex chat, each asked to create a worktree,
  answered with the absolute path as a link (on the previous server code
  the same request gave the path in inline code for Claude and a relative
  link for Codex). In the desktop app built from this source (unpackaged,
  isolated profile), right-clicking the link showed Open in Zed and Copy
  path and no native menu; Open in Zed opened that folder (Zed's open
  workspace was exactly that path) and Copy path put the exact path on
  the clipboard, in both chats. On the Android emulator (this source's
  JavaScript in the build 77 package), long-press showed "Copy path" and
  the pasted text was the exact path.
- Not covered: Open in Zed for a chat on a remote server was tested only
  in unit tests; Cursor and OpenCode chats were not run; iOS was not run.
  The menu closes if the message text changes while it is open (a reply
  still streaming). Availability: source only. Agents follow the new
  instruction after the server update; the menus need the desktop and
  Android updates.

## 2026-10-25 — Chat links to images and PDFs outside the working directory open in the desktop viewers (desktop, server)

- The desktop read a file outside the chat's working directory as text
  through `GET /api/sessions/{id}/workspace/absolute-file` when it was
  opened from a chat link or with a Cmd+O path. (In chats on the Mac's
  own server, chat links open in the Mac's default app instead; that is
  unchanged.) That route refuses binary files and files above the 32 MiB
  text limit, so every such PDF or image showed an error: "… is not
  UTF-8 text.", "… is binary and cannot be opened in the text editor."
  or, for a PDF above 32 MiB, "… exceeds the configured workspace text
  transfer limit."
- The desktop now opens an absolute path whose name is an image or a PDF
  in the same image and PDF viewers as workspace files. The viewer loads
  it from `GET /api/sessions/{id}/workspace/absolute-preview` (the route
  Android has used since 2026-10-07), through the main process with the
  profile's credentials and Range requests, so the text limit does not
  apply; the server's preview limit (100 MiB by default) does. Such tabs
  are restored as viewers after a relaunch. Text files keep the text
  editor and its limits. Servers that do not report
  `absolute_file_transfers` keep the previous behaviour and messages.
- A hub sends file bodies from its remotes over a separate ssh tunnel so
  they do not delay the chat's other requests. Workspace previews and
  downloads already used it; the absolute-path preview and download
  routes did not, and now do as well.
- Verified with tests that fail on the previous code: the media URL for
  an absolute path, the main-process request through a hub remote, the
  profile check for that request, the chat link, the Cmd+O path, the
  restored tab, a server that reports the route after the editor opened,
  and the hub's tunnel choice for absolute previews.
- Real-app check: the desktop app built from this source (unpackaged,
  isolated profile) against an isolated AgentsServer, with links in a
  real Claude reply to generated test files outside the working
  directory. On the previous build a 35 MiB PDF, a small PDF and a PNG
  each showed the errors above. With this source all three opened and
  rendered (both PDF pages, the PNG at 320×200), a second click went to
  the open tab, Cmd+O with the small PDF's path opened it, the tabs came
  back as viewers after a relaunch, and the text file opened in the
  editor. Through an isolated hub with the same server registered as a
  remote (reached through a test stand-in for ssh), the PDF and the PNG
  rendered; the hub fetched them over the bulk tunnel, where the previous
  hub code used the main tunnel.
- Not covered: a real ssh tunnel, a slow remote link, and a file above
  the preview limit. Availability: source only. Needs the desktop update;
  the hub's tunnel change needs the server update on the hub.

## 2026-10-25 — Agents can use the chat list's menu on their chats: archive, delete, export and more (server source)

- Asked to delete a chat it had created for a handoff, an agent answered
  that its chats helper could only list, read, message and rename chats.
  The helper now has the rest of the chat list's menu: `mark-read`,
  `mark-unread`, `pin`, `unpin`, `move FOLDER`, `archive`, `unarchive`,
  `fork`, `reload-history`, `export [--format markdown|html|jsonl]` and
  `delete`. Each works on the agent's own chat or, with `--route`, on a chat
  behind one of its instruction routes (the scope of `chats title`), and
  calls the same server handler as the menu item, so the desktop and Android
  chat lists show the change at their next refresh with no client change.
- `export` attaches the menu's download to the agent's own chat, in its
  outputs list, and tells the agent where the file is stored. `delete` stops
  the other chat's run first, as the menu's Delete does.
- Limits: a chat cannot archive, delete or reload the history of itself
  while its turn runs; the helper requires `--route` for those commands, and
  the server refuses an own-chat archive or delete (409). Archive, delete
  and export need a turn the user started: a scheduled job, a delivery, a
  wake for incoming mail or a shared chat's guest gets 403, because these
  hide, remove or copy out a chat's content and a guest can download an
  export. A paired chat stays reachable after it is archived, so
  `unarchive` works on it. Routes to chats on other servers are
  refused (409), as for `title`: the hub relays only mail and pairings.
  Share is not an agent command because its link exposes the chat outside
  AgentsDock, and Open in split view is a client layout.
- The provider-tool description lists the commands, and the provider
  actions prelude says that `archive`, `delete` and `export` need the
  user's request in their own turn. The title guidance was shortened so the
  static Claude prompt stays within its 13,000-character budget (12,951).
- Verified with tests that fail on the previous code: the helper's payloads
  and refusals, the endpoint on the agent's own chat and a routed chat for
  every command, the archived paired chat, the refusals (own archive and
  delete, reply-only, unknown, malformed and cross-server routes, archive,
  delete and export from a turn the user did not start, a run without the
  title grant), and export into the calling chat.
- Real-app check: an isolated AgentsServer from this source with a real
  Claude chat (Sonnet 5.5) and the desktop app built from this source
  (unpackaged, isolated profile). The chat created a new agent through the
  composer's `Create new agent`, then, on request, pinned it and marked it
  read, unpinned it and moved it into a new folder, forked it, exported it
  as Markdown, archived and unarchived it, marked it unread, reloaded its
  history, deleted it, and pinned, unpinned, exported (HTML) and forked
  itself. The desktop sidebar showed each change within about 20 s, and the
  exports opened from the chat's outputs list. An own-chat archive and a
  made-up route were refused, and the helper had no route to an unrelated
  chat. After the review changes, a second new agent on the final code was
  exported (JSON Lines), archived and deleted, and the chat pinned itself;
  the sidebar and the outputs list showed the result.
- Found, not changed: deleting a Claude chat that is running a foreground
  command returns 409 ("has not acknowledged interruption yet") after about
  16 s although the command is stopped; a second delete succeeds. The
  menu's Delete does the same. Within one Claude turn the agent's identical
  retry is answered from the provider tool's replay cache, so the agent
  completes such a delete in a later turn. Not exercised: Codex as the
  acting agent, Android (no client change), routes across servers (refused
  by design). Availability: server source; a server takes it after an
  update or redeploy.

## 2026-10-25 — Renaming a hub remote saves the name on the hub; every device shows it (server, desktop, Android)

- Each client kept its own name for a remote server the hub manages. The
  desktop's Settings → Server → Edit field read "Name on this Mac" and
  saved the name only in the Mac's profile; Android's Edit saved it only
  on the phone. Both apps took the hub's name only when they created a
  remote's profile, so after renames the Mac, the phone and the hub could
  each show a different name for the same server.
- Saving a new name for a hub remote on the desktop or on Android now
  sends it to the hub (`PATCH /api/admin/remote-servers/{id}` with only
  `name`, which keeps the tunnel and moves the hub's `ssh <name>` alias).
  The profile then shows the name the hub saved. When the hub does not
  accept it, for example because it is not reachable, the editor shows
  the error and keeps the typed name for a retry, and the profile keeps
  the old name. An editor that was open while another device renamed the
  remote sends a name only if its field was changed. Two remotes may
  share a name, as before (the hub then writes no alias for either).
- Both apps take the hub's name whenever they fetch the hub's server
  list, for existing profiles as well as new ones, as they already did
  for the SSH host and the hidden flag. The hub's health report now lists
  the remotes' names (`remote_servers_v1.names`), so a rename changes
  that report, and the other devices fetch the list at their next check,
  as for a reorder or a hidden remote. A hub cuts a name at 120
  characters and then trims it, so the apps store exactly the hub's name.
- The hub's own profile and directly added servers keep a name per
  device; on the desktop their field still reads "Name on this Mac".
  For a hub remote, and in the add form, the desktop field reads "Name"
  (Chinese "名称") with the hint "Saved on the local server: every device
  that uses it shows this name." Android's add form reads "Name" instead
  of "Name on this device", and its edit note says the hub keeps the
  remote's name.
- Verified with tests that fail on the previous code: the hub's names in
  its health report and its trimmed name; on the desktop, the rename
  through the hub, a refused rename, a rename seen in the hub's health,
  an editor opened before another device's rename, and a hub without
  names fetched once after a rename instead of at every check; on
  Android, the list following the hub's names, the store's rename and
  failure, and the editor cases.
- Real-app check: an isolated hub built from this source with one
  registered remote (an AgentsServer on the same Mac, reached through a
  test stand-in for ssh), the desktop app built from this source
  (unpackaged, isolated profile) and the Android app (the build-76
  sideload APK with this source's JavaScript) on an emulator. A rename
  on the desktop changed the hub's registry, its health report and its
  alias file, and the Android server menu showed the new name 4 s later.
  A rename on Android changed the hub the same way, and the desktop's
  server list showed it 18 s later. With the hub stopped, a rename on
  either app showed the connection error and kept the old name; after
  the hub restarted, Save in the same editor applied it, and the other
  app followed. A desktop editor opened before a rename on Android, then
  saved unchanged after the desktop list showed the new name, sent no
  rename, and the hub kept Android's name. With no change on the hub, the
  desktop did not fetch the list again during 75 s.
- Not covered: a real ssh tunnel, Sky and osmo remotes, and iOS (same
  code as Android). On the desktop, errors in this editor keep Electron's
  "Error invoking remote method …" prefix, as the editor's other actions
  already do. Availability: source only. Hubs from 2026-09-30 on accept
  the rename. A hub that does not report `names` is not fetched at every
  check; the other devices then show a rename made elsewhere at their
  next fetch of the list (app start, or a change of order or
  visibility), so the hub should run this source. Needs the desktop and
  Android updates.

## 2026-10-24 — The desktop app no longer asks to update a server it cannot reach (desktop)

- The app reads what a server supports from its health report. When the app
  started, or switched to a server, while that server did not answer (for
  example a hub remote whose cluster job was cancelled), it had no report,
  and every capability check read as "not supported". Typing `@` in a chat
  then showed "Server update required — Cross-chat handoffs are unavailable
  on this AgentsServer." for a server that reported the capability once it
  was reachable again. The same missing report produced update or
  invalid-reference messages in the `@@` list, the composer notice and Send
  tooltip of Cursor, OpenCode and custom-endpoint chats (and the same
  reasons in the new-chat and job dialogs), the job dialog's route-hint and
  independent-run notes, the side chat, the working-directory popover and
  the folder fields of `/workdir` and the new-chat dialog, the Claude MCP
  dialog, the per-chat sub-agent limit, chat inbox groups, queued
  agent-message controls, the workspace editor's file creation, and the
  warning under a drafted `@Chat` reference ("legacy chat references cannot
  be used. Delete the highlighted reference"). After a disconnect the app
  keeps the last report, so a server that went offline during a session
  was not affected.
- With no report these places now say "Available once this AgentsServer is
  connected." (Chinese: "连接到此 AgentsServer 后可用。"); the editor uses
  its existing "Workspace files will be available after AgentsServer
  finishes connecting." The `@` and `@@` lists and the MCP dialog title it
  with the server's state from the sidebar: Offline, Retrying, Connecting,
  or Authentication Required when the check was refused. The side chat
  shows its existing "Connect to the server to ask a side question." A
  server that answers without a capability still gets the update message.
- Verified with desktop tests that fail on the previous code and pass with
  it: both palettes in five connection states, the shared Cursor, OpenCode
  and custom-endpoint reasons, side chat, folder popover and field, MCP
  dialog, sub-agent limit, job dialog, inbox group, queued agent message,
  editor file creation and drafted reference. The existing update-message
  tests still pass. In the desktop app built from this source (unpackaged,
  isolated profile) against an isolated server, with the server stopped and
  the app reloaded: the previous build showed "Server update required" in
  the `@` list; this build showed "Offline" and the message in `@`, `@@` and
  `/mcp`, the message alone in the folder popover, `/workdir`, Cursor and
  OpenCode chats and under a drafted reference, and the connect note in the
  side chat, also in Chinese. After the server started, the same window
  listed the chats in `@`, browsed folders, accepted the drafted reference,
  enabled Send and showed Cursor's actual setup reason, without a restart.
- Not changed: the skip tooltip of an encrypted peer delivery, which stays
  English-only, and the editor's rename, delete and row-menu messages,
  which need directory entries the app cannot load without a report. The
  Android app's `@` picker does not open without a report; its folder
  picker, Cursor notice and scheduled-job route-hint note use the same
  pattern and are left for a separate Android change. In builds where Team
  Network is hidden, typing `@@` shows "Server update required" even on a
  current server. Availability: source only; desktop only, no server update
  needed.

## 2026-10-24 — A Redeploy after a failed move to an osmo@ workflow installs into the workflow's pool home, not the container's ~ (server)

- When a remote is moved to an `osmo@<workflow>` host, the hub records its
  install directory as the default `~/.agentsdock-server` until a deploy
  there finishes: only that deploy's `osmo workflow query` tells the hub the
  workflow's pool, and so its home (`AGENTSDOCK_OSMO_POOL_HOMES` or
  `AGENTSDOCK_OSMO_HOME`). On 2026-10-24 that deploy failed because the
  workflow ran no sshd, so the entry kept `~/.agentsdock-server`. A Redeploy
  then used that directory as given: it installed AgentsServer, Claude Code
  and Node, and wrote the hub's Claude token, into the container's `/root`,
  which is lost when the workflow ends. It also asked for the previous
  workflow's port.
- A deploy records the expanded directory it installed to, so an entry that
  still names `~/.agentsdock-server` is a move whose deploy did not finish.
  A Redeploy of such an entry, also within Update all, now deploys as that
  move would: into the workflow's pool home (or `AGENTSDOCK_OSMO_HOME`),
  taking the workflow's earlier install in `AGENTSDOCK_OSMO_HOME` when the
  pool home has none, on the port of the install it finds or a free one. A
  Redeploy of an entry with a recorded directory is unchanged. For hosts
  without a cluster home the directory stays `~/.agentsdock-server`; only
  the port no longer comes from the previous host. An entry added with
  `POST /api/admin/remote-servers` (no client uses it) that names
  `~/.agentsdock-server` on a target with a cluster home is now redeployed
  into that home.
- Verified with server tests: after a failed move, the Redeploy probes the
  pool home and the earlier install, and bootstraps into the pool home with
  that home as HOME and a port of its own (fails on the previous code); a
  Redeploy keeps a recorded directory in the shell's `~` and its port
  (passes on both). Through the admin API of an isolated hub, with a
  stand-in `osmo` and an `ssh` stand-in playing the container (the real
  probe script and upload, a stand-in bootstrap): move, failed deploy,
  Redeploy. The previous hub installed into the container's
  `~/.agentsdock-server` with the container's `~` as HOME and the previous
  workflow's port; this hub installed into the pool home with that home as
  HOME and a port the probe found free. A second Redeploy kept the
  directory and port.
- Not covered: no real osmo workflow, sshd or full bootstrap was run; Update
  all and the desktop Redeploy button were not run (they reach the same
  deploy path). Availability: source only; takes effect when the hub is
  updated; remote servers need no update.


## 2026-10-23 — A Codex chat whose transcript has an unreadable line no longer re-reads its history at every page; chat pages are sent compressed (server)

- Before a chat page, a timeline index build or an event-stream connect,
  the server checks which of a Codex chat's imported rows repeat messages
  already in the chat, so that it can hide the copies. The check reads the
  chat's event log and its Codex transcript. A completed check was kept; one
  that could not complete was retried at the next read. In a chat with a
  119 MB event log (40k events), the Codex transcript contains a line of
  3,713 NUL bytes, as an unclean shutdown can leave. The check stopped at
  that line every time, so every page re-read the event log and 15 MB of
  the transcript. On a remote whose CPU ran about 30 times slower than
  usual, that was 7-9 s per page, and other chats' pages on that server
  waited behind it.
- The server now keeps that outcome while the event log and the transcript
  only grow and the line is still in place; one small read confirms the
  line. An import, a rewind or another rewrite of the event log, or a change
  of Codex thread starts a new check. A kept outcome is the one a new check
  would reach, and an incomplete check hides no rows, so pages show the same
  rows as before.
- Chat pages (`GET /api/sessions/{id}`) are gzipped for clients that accept
  it: a 0.94 MB page is 0.20 MB. The hub proxy passes the compressed body
  through; the desktop app sends `gzip, deflate` and the Android app
  `zstd, br, gzip`.
- Measured on copies of that chat, this server against the previous one. On
  a Mac, a 240-event page took 0.05 s instead of 0.35 s, a 10-event page
  0.01 s instead of 0.31 s, and a later page of the newest 48 turns
  (semantic page) 0.06 s instead of 0.36 s. On the slowed remote: 0.8 s
  instead of 9.2 s, 0.10 s instead of 14.4 s, and 1.3 s instead of 9-10 s.
  Appending events or transcript records kept these times; after a history
  import the next page checked again once (9.0 s on the remote). Of 34 page
  responses compared on each machine, 30 were byte-identical, 2 differed
  only in ids and times generated during the run (as between two runs of
  the previous server), and 2 in whether a background import had finished.
- Verified with server tests, each failing on the previous code: the line
  is not re-read at each page; appends keep the outcome; an import, a
  rewritten or changed event log, another thread or a repaired line starts
  a new check; pages are gzipped and decode to the same bytes. In the
  desktop app (build 130) and the Android app (build 76, emulator) against
  an isolated hub and remote holding the chat, both rendered it as with the
  previous server, and reopening it took 0.02 s instead of 1.4 s (desktop)
  and 0.016 s instead of 0.37 s (Android).
- Not changed: a check that fails because a file changed while it ran is
  still retried at the next read; the first page after a server start still
  runs the check once (11 s on the slowed remote); the first semantic page
  after a start still builds the whole timeline index (2.1-2.4 s on the Mac,
  85-95 s on the slowed remote). Availability: source only; takes effect
  when a server is updated.

## 2026-10-23 — Canvases up to 8 MiB open, are sent compressed, and the check command rejects a larger one (server)

- A Canvas embeds its data, and a research report with a table of a few
  hundred records reached 2.3 MiB. The server refused to open any source
  over 2 MiB ("Canvas source is larger than 2 MiB"), while the check
  command that agents run after writing a Canvas only compiled it and
  printed OK, so the agent finished without knowing the Canvas could not
  be opened.
- The limit is now 8 MiB, for opening, compiling and saving edits. The
  2.3 MiB report compiles in about 2 s to 6.6 MiB of JavaScript, and the
  compiled result is cached as before. The check command now applies the
  same limit to the file's size on disk, as the viewer does, and reports a
  larger source as an error, so the agent sees it while it can still
  shrink the Canvas.
- Opening a Canvas returns its source and compiled JavaScript in one
  response, 9.2 MiB for the 2.3 MiB report. That response, and the one
  returned after saving an edit, is now gzipped when the client accepts it
  (1.6 MiB for this report), as the Canvas runtime files already were; the
  hub proxy passes the compressed body through. Uncompressed, a response
  this size could outlast the desktop's 30 s request limit on a remote
  link of 0.1-0.4 MiB/s.
- Verified with server tests: a source between 2 and 8 MiB builds; the
  check command rejects a source over the limit, including one with CRLF
  line endings that is smaller once read as text; the opened and saved
  Canvas is gzipped for a client that accepts it. Each fails on the
  previous code. In the desktop app against two isolated servers holding
  the same 2.3 MiB report, the previous server showed the 2 MiB error and
  this one rendered the report (11 tables); its response took 1.65 MB on
  the wire instead of 9.6 MB.
- Not covered: the Android app with a Canvas of this size, and a Canvas
  opened through the hub from a remote server. Availability: takes effect
  when the server that holds the Canvas is updated or restarted; clients
  need no update.

## 2026-10-22 — Create new agent on Android offers the other servers once the hub lists them (Android source)

- On Android, the `Create new agent` sheet showed no Server choice when
  the row was tapped before the hub had answered the `@` picker's request
  for its server list (`GET /api/cross-server/chats`). The sheet kept the
  list the picker held at the tap, and closing the picker discarded the
  answer, so the next attempt started without a list again. With a hub
  that answers slower than the user taps, the choice never appeared. The
  desktop dialog already updated when the answer arrived.
- The composer now holds the hub's list for both the picker and the
  sheet, as the desktop composer does. The request started by the picker
  continues while the sheet is open, and the Server choice appears when
  the answer arrives. The sheet makes no request of its own.
- The picker row's hint now reads "same agent, server, folder, model and
  effort by default", the desktop text since the 2026-10-11 change that
  made the agent selectable.
- Verified with composer tests that fail on the previous code: the hub
  answers after Create new agent was tapped, the Server choices then
  appear, and only one hub request is made. In the Android app (a
  sideload build of this branch on an emulator) against an isolated hub
  with one remote, the hub's list was delayed by 5–6 s through a local
  proxy. Before the change the sheet never showed the Server choice.
  After it, the choice appeared when the list arrived: on the hub's
  profile it listed This server and the remote, and on the remote's
  profile it listed This server · the remote's name, and Hub. Chats
  created from the sheet appeared on the remote and on the hub, checked
  through the servers' APIs. The desktop app (isolated profile, same
  delay) showed its Server field after the delay and created a chat on
  the remote the same way.
- Not covered: iOS (same code, tested only by the component test), a real
  ssh tunnel between hub and remote (a local forwarder carried it), and
  the Hub choice in the desktop app, which appears only on a remote's
  profile. Differences left as they are: Android offers no folder
  suggestions under Folder (the desktop lists the chosen server's
  folders), and it has no OpenCode agent or custom Codex endpoint
  anywhere in the app. Availability: source only. Needs only the Android
  update.

## 2026-10-19 — Create new agent sets the new chat's working directory (server, desktop and Android source)

- The `Create new agent` dialog had no working directory. A new agent on
  the same server started in the current chat's working directory, and one
  on another server in that server's default directory; neither could be
  changed.
- The dialog (desktop) and sheet (Android) now have a Working directory
  field below Folder. It starts empty, and its placeholder shows the
  default directory of the server the chat is created on, following the
  Server choice. Left empty, the chat starts in that server's default
  directory (`default_cwd`), on the same server and on another server. A
  server's default directory is its user's home directory unless the
  server sets `AGENTSDOCK_AGENT_CWD`. A typed directory is used as given.
  A draft saved before this change starts its new agent in the server's
  default directory.
- The hub's list for the `@` picker (`GET /api/cross-server/chats`) now
  gives each server's default directory, read from a remote's health when
  the hub first reaches it, so the placeholder can name another server's
  directory. A hub without this change leaves it out; the placeholder then
  reads "Server default" and creating the chat works as before.
- Verified with server, desktop and Android tests that fail on the previous
  code: the hub lists each server's default directory, the placeholder
  follows the chosen server, and an empty or typed value reaches chat
  creation on both paths. In the desktop app (isolated profile) and the
  Android app (a sideload build of this branch on an emulator), against an
  isolated hub with one remote, each app created four chats: on the same
  server and on the remote, with the field empty and with a typed
  directory. The servers reported the hub's or the remote's default
  directory for the empty cases and the typed directory for the others.
- Not covered: a real ssh tunnel between hub and remote (a local forwarder
  carried the hub's requests) and a hub without this change (tests only).
  Availability: source only. Empty-field creation in the default directory
  needs only the client update; another server's placeholder path needs the
  hub update.

## 2026-10-18 — Resume chat lists a moved remote's chats under their AgentsDock titles (server)

- After a cluster remote moved to a new install directory, the new install
  starts without chats, and Resume chat is where the earlier ones are
  found. The list named each conversation by its provider title or first
  prompt, not by its AgentsDock chat title, so a chat could not be found
  by the name it had before the move.
- When a chat in a sibling install (the `.agentsdock-server*` directories
  that the 2026-10-13 chat state carry-over reads) used a conversation,
  Resume chat now lists the conversation under that chat's title, search
  matches that title, and importing it gives the new chat the same title.
  A remote moved more than once leaves the conversation in several
  installs; the most recently updated chat's title is used. A
  conversation whose earlier chats have no title keeps its provider
  title. If the sibling installs cannot be read, the list keeps the
  provider titles and the server logs a warning.
- Verified with server tests: the list and the imported chat take the
  earlier title, the latest of two earlier chats names the conversation,
  and an unreadable sibling index leaves the provider titles; the list
  and import cases fail on the previous code. Against two real installs on a
  temporary home, the previous server listed the conversation by its
  first prompt and this one by the earlier chat's title. In the Android
  app (sideload build 75, emulator) against that server, searching
  Resume chat for a word of the earlier title found the conversation,
  and importing it showed the chat under that title.
- Not covered: the desktop dialog, which shows the same label from the
  same endpoint. Availability: takes effect on each remote once its
  server is updated; clients need no update.

## 2026-10-17 — Each Android browser tab keeps its own cookies and site storage (Android source)

- On Android all browser tabs, and the app's other web views, used one
  web storage. A cookie a page set at a localhost port of one server was
  sent to every tab at localhost on every server, since cookies ignore the
  port; local storage, IndexedDB and service workers were shared by every
  tab at the same address. Opening a terminal tab removed every cookie and
  signed browser tabs out of their sites: terminal, Canvas and file
  preview web views use react-native-webview's incognito mode, which
  clears the app-wide cookie store. The desktop app gives each tab its own
  storage partition.
- Each Android browser tab now has its own WebView profile (androidx.webkit
  MULTI_PROFILE), named after the server profile and the tab, with its own
  cookies, local storage, IndexedDB and service workers, kept across app
  restarts. The tab's cookies are written to disk when a page finishes
  loading, as the shared store's were, and a file the tab downloads is
  requested with them. A patch to react-native-webview 13.16.1 adds the
  `webViewProfile` property, which sets the profile when the web view is
  created, before any other property. Where the system WebView has no
  profile support, tabs keep the shared storage as before.
- Verified on an Android emulator (WebView 124) against an isolated server,
  with a page that shows which cookie its request carried and what local
  storage held. With the previous app (versionCode 74) a second tab
  received the first tab's cookie and local storage value, opening a
  terminal tab removed the first tab's cookie, and a download was requested
  with another tab's cookie. With this change two new tabs received
  nothing from each other or from the shared store; a tab's cookie was
  still sent after reopening the tab, after opening a terminal tab, after
  three force-stop and relaunch cycles, and after a force-stop 3 seconds
  after the cookie was set; the download was requested with the tab's own
  cookie; each tab's page title still reached the server; and the log
  showed no crash and no profile left unset. A source test pins the
  profile name and the patch.
- Not covered: cookies an existing tab had in the shared store are not
  moved into its new profile, so a site asks to sign in once. A deleted
  tab's profile stays on the device (about 0.5 MB each in the test), as a
  desktop partition does; the WebView cannot delete a profile the running
  app has loaded. While a browser tab is shown and another web view stays
  open, such as a kept terminal tab, the tab runs in a second renderer
  process (27 MB PSS for the test page). Not tested with two servers at
  once. Availability: in the next Android package.

## 2026-10-17 — Android's attach form describes the read-only attach and hub import (Android source)

- The Android form for attaching an existing server still said that the
  server is not restarted. Since 2026-10-15 attaching changes nothing on
  the host, also finds another Mac's own server when the directory is left
  at its default, and attaches the servers of a hub. The form now says so,
  in the same words as the desktop.
- Verified with the TypeScript check; the attach request itself is
  unchanged. Not covered: the form was not opened on a device or emulator.
  Availability: in the next Android package.

## 2026-10-17 — Mail between chats on two servers no longer waits 5 minutes when a second hub attached the server (server)

- Since two hubs can attach the same server, both read its outbox of
  cross-server mail. A hub that has no pair for a message asked the server
  to retry it in 5 minutes, and that delay applied to every hub: when it
  read the message before the hub that paired the chats, the message
  reached its chat up to 5 minutes late, again each time it read first.
- The hub now names itself when it reads an outbox and when it reports a
  message it has no pair for. The server then leaves that message out of
  that hub's reads for 5 minutes and keeps it due for every other hub, so
  the hub that paired the chats reads it at once. The skips are kept in
  memory; after a server restart a hub skips such a message once more. A
  message that no hub can deliver still fails after 24 hours.
- When several hubs wait on the same outbox, a message stored while one
  hub's poll was between its database reads and its wait no longer goes
  unnoticed until that poll times out (up to 25 seconds): the server's
  "outbox changed" signal is replaced for each round instead of being
  cleared by whichever poll woke first.
- Verified against real isolated servers over HTTP, with two relays as the
  two hubs: on the updated server the hub without the pair skipped the
  message, the server's record of it was unchanged (no retry time, no
  attempt counted), the other hub read it 6 ms later and delivered it, and
  the first hub's 3 s long poll returned empty after 3.0 s. Against a
  server built from the previous source, the same hubs kept the previous behavior
  without errors: the message was rescheduled 5 minutes out for both hubs.
  Server tests cover the two hubs through the server's endpoints, a hub
  that predates the change (it still reads every due message, and its
  retry still applies to every hub), a long poll that returns new mail
  at once and does not wake for a message it skips, and mail stored during
  one hub's reads after the other hub took the signal (3.0 s before the
  change, under 1 s after).
- Not covered: the desktop app and real attached hosts were not used; the
  test hubs read the servers directly instead of through ssh tunnels.
  Availability: a server needs the update and so does the hub that has no
  pair for the message; while either predates it, mail keeps the 5-minute
  delay.

## 2026-10-17 — A deploy into an OSMO pool home keeps the workflow's existing install and its chats (server)

- After `AGENTSDOCK_OSMO_POOL_HOMES` gave a workflow's pool a home of its
  own, a remote moved back to that workflow got a new, empty
  server in the pool home. Its earlier install under
  `AGENTSDOCK_OSMO_HOME`, which held all of its chats, kept running there,
  and the remote showed none of them.
- When a new deploy or a host change resolves the default install
  directory into a pool home, the hub now also looks for the install the
  workflow has under `AGENTSDOCK_OSMO_HOME`. If the pool home holds no
  install and that one exists, the deploy goes there: the install keeps
  its directory, port, token, home and chats, and is upgraded in place as
  a Redeploy would. The job log says "Found an existing install at …;
  deploying there to keep its chats." If both homes hold an install, the
  pool home's is used; if neither does, a new install goes to the pool
  home as before. A deploy that finds the earlier install already
  registered updates that entry. The earlier install is not taken when
  `AGENTSDOCK_OSMO_HOME` is unset (the shared default directory names no
  workflow) or when another remote already lists it, and it keeps its own
  port even when the deploy asks for one. Redeploy, attach and oci@ hosts
  are unchanged.
- Verified with server tests against a scripted host: a remote moved to a
  workflow of a matching pool deploys into its earlier install's
  directory with that install's port and home; a new deploy updates the
  entry registered at the earlier install instead of adding a second one;
  with installs in both homes the pool home's wins. The first case fails
  on the previous code. The existing pool-home, Redeploy and probe
  fallback tests pass.
- Not covered: no real osmo@ deploy was run; the host-side choice between
  the two directories is the probe's existing fallback rule, covered by
  its own test. Availability: takes effect when the hub is updated or
  restarted; remote servers need no update.

## 2026-10-17 — An Android browser tab no longer shows another server's page at the same address (Android source)

- Two servers each had a browser tab at the same address, the same
  localhost port. On Android the second tab showed the page the first one
  had loaded, and recorded that page's title as its own, although its
  server served a different page there. The app's web views share one
  HTTP cache keyed by URL, and the page was taken from it without a
  request to the tab's server.
- A browser tab now loads every page from its server without the web view
  cache. Cookies and site logins are unchanged.
- Verified on an Android emulator against an isolated server, with two tabs
  at one localhost address whose page changes its title on every request
  and allows caching for an hour: with the previous app (versionCode 73)
  the second tab showed "hit 1" and the page received no request; with
  this change it received a new request and showed the new title. A
  source test pins the setting.
- Not changed: pages load more slowly over a slow remote link, since their
  assets are no longer reused from the cache. Cookies and site storage are
  still shared by all tabs at the same address, and a page's service
  worker can still answer from its own storage. Availability: in the next
  Android package.

## 2026-10-16 — OSMO workflows get the persistent home of their pool (server)

- The hub installs AgentsServer on an osmo@ workflow under one persistent
  home, `AGENTSDOCK_OSMO_HOME`, and uses that home as the server's HOME.
  Pools mount different storage: on one pool that path was not shared
  storage but the container's own disk, so the install, its chats and its
  HOME would have been lost when the workflow ended, and the server did
  not see the Claude, Codex and Git configuration kept on that pool's
  shared storage.
- `AGENTSDOCK_OSMO_POOL_HOMES` (space-separated `<pool glob>=<home>`
  entries, first match wins) now gives the workflows of matching pools
  that home; other workflows keep `AGENTSDOCK_OSMO_HOME`. The hub reads a
  workflow's pool from the `osmo workflow query` it already runs to reach
  the workflow, so a new deploy, and a remote moved to another workflow,
  choose the install directory after that query. A deploy that finds the
  install already registered updates that entry, and an existing remote
  keeps its install directory on Redeploy.
- Verified with server tests: a workflow in a matching pool and one in
  another pool get their homes as install parent and HOME, a remote moved
  to a workflow of the matching pool deploys under its home, a second
  deploy before the hub has queried the workflow updates the registered
  entry, a Redeploy keeps the entry's directory, and oci@ hosts are
  unaffected.
- Not covered: no real osmo@ deploy was run with the setting; the tests
  assume the top-level `pool` field that `osmo workflow query -t json`
  returned on 2026-10-16. Availability: takes effect when the hub is
  updated or restarted with the variable set; remote servers need no
  update.

## 2026-10-16 — Tunnels and Redeploy of oci@/aws@ hosts get a new Sky ssh entry after a relaunch; the hub's server restart over ssh runs (server)

- After a Sky cluster was relaunched under the same name, every connection
  to it failed with "Connection closed by UNKNOWN port 65535", Redeploy
  included. Sky's ssh entry for the cluster still pointed at the previous
  pod's address, and Sky rewrites it only when it lists the cluster. The
  hub now has Sky rewrite the entry (`sky status -u -- <cluster>`, 5-7 s)
  when a tunnel to an oci@ or aws@ host ends with that error and the cause
  is not an expired Sky login, and before every deploy, redeploy or attach
  of such a host. Tunnels of one cluster share one rewrite per minute.
- The hub restarts a remote's server when its tunnel finds nothing
  listening, by running the install's `start.sh` over ssh. That command
  started nothing: ssh joins its arguments into one line for the remote
  shell, so `bash -lc` received only `exec` and exited successfully, while
  the hub logged "remote server start requested". The command is now
  quoted as one word. A relaunched cluster's server, whose install lives on
  shared storage, therefore starts again on its own once ssh works.
- While a redeploy reinstalls a server, the hub does not run that restart
  for it: the redeploy stops and starts the server itself, and a second
  `start.sh` beside it could restart the server mid-install or fail the
  redeploy.
- Verified against a real oci@ cluster relaunched on 2026-10-16: before
  the fix the hub's start command took 16 s, printed nothing and left no
  server; the quoted command started it, the hub reached it, and with the
  server running it reports "AgentsServer already listening". The entry
  rewrite ran against the real Sky server in 6.6 s and ssh worked
  afterwards. Server tests run the start command through a shell the way
  sshd does, and cover the rewrite after a tunnel failure, before a
  deploy, and its sharing per cluster, and the restart refused during a
  redeploy's install.
- Not covered: a cluster relaunch was not caused on purpose to watch the
  whole recovery end to end, and aws@ hosts were not tested. Availability:
  takes effect when the hub is updated or restarted; remote servers need
  no update.

## 2026-10-15 — Canvas reports render formulas (server)

- A Canvas `Markdown` section showed `$…$` and `$$…$$` as TeX source in
  code style, while the same formula rendered in a chat message or a
  Markdown file preview. The Canvas runtime now carries KaTeX 0.16.47 and
  renders each formula as MathML, which the app's web view lays out
  natively, so no stylesheet or font files are added. TeX that KaTeX cannot
  parse is still shown as source. KaTeX's MIT notice is added to the
  runtime's license file.
- The served Canvas script grows from 679 KB to 952 KB (KaTeX is 273 KB).
  It is now sent gzip-compressed to clients that accept it, 277 KB, so a
  slow remote link takes less time to load it than before this change.
- KaTeX also writes each formula's TeX into a hidden annotation. It is
  removed, so the Canvas outline and find read a formula once, as math.
- The Canvas authoring guide and SDK description now say that formulas are
  typeset with KaTeX, instead of asking agents to restate each formula in
  words.
- Verified in the desktop app against an isolated server: an existing
  report Canvas rendered all 10 of its inline formulas as math, and a test
  Canvas rendered two display formulas centered and kept an unparsable
  `\frac{a` as source. Server tests cover the served bundle running as one
  script and defining `katex`, MathML output for inline and display
  formulas without the annotation, the source fallback, and the gzip
  response.
- Not covered: the Android app's Canvas view was not opened; it loads the
  same script. Availability: takes effect when the server that holds the
  Canvas is updated or restarted; existing Canvas files need no change.

## 2026-10-15 — Two Macs each run their own hub and attach the same servers; the inference proxy settings are removed (server and desktop)

- Using a second Mac meant making one Mac a remote of the other's hub. Now
  each Mac keeps its own hub and app, and a hub can attach another Mac's
  server over SSH: Add server → Attach an existing server, with the Mac's
  SSH host. When the install directory is left at its default, the hub
  also looks in `~/.config/agents-server`, where install.sh keeps that
  Mac's server settings; both `NAME=value` and `export NAME=value` env
  files are read.
- Attaching changes nothing on the host. It reads the install's port and
  access token and opens the tunnel; it no longer installs CLIs, rewrites
  `start.sh` or the env file, or replaces the install's Claude token and
  restarts the server. The hub that deployed the install keeps its updates.
- When the attached server is itself a hub, the servers it manages are
  attached too. A server already registered here (same host and directory,
  or the same server identity under another host name) and this hub's own
  server are skipped without connecting to them; a server hidden on the
  other hub stays hidden. A host name that reaches a different server from
  this Mac than from the other hub is not attached and is reported.
  Attaching the same hub again refreshes its entry and picks up the
  servers it registered since, without listing anything twice.
- Each server still owns its chats. Two hubs that attach the same server
  proxy the same chats, and a turn started through one hub streams live in
  an app connected through the other.
- The NV Inference Hub settings section is removed, along with the
  reverse forward that `AGENTSDOCK_INFERENCE_PROXY_PORT` opened to every
  remote server. An inference proxy already running on a Mac is not
  stopped or uninstalled.
- Verified with the desktop app against three isolated servers, using an
  ssh stand-in that runs each host's commands on this Mac: the app's hub
  attached a "Mac A" install.sh server through the default-directory
  lookup, which also attached the remote server registered on Mac A. A
  turn started through Mac A's hub appeared in the app as it ran, and a
  message sent from the app was readable through Mac A's hub. Attaching
  Mac A again kept the same entries and added a remote registered on
  Mac A in the meantime. In a second run, Mac A's hub also listed this
  Mac's own server, which was skipped without an ssh connection. The
  host's env files were unchanged. Server tests
  cover the probe on both env formats, the read-only attach, the repeated
  attach and the hub import with its skip rules. The deploy bootstrap no
  longer has a separate no-upload path, which only attaching used.
- Not covered: a real sshd on a second Mac, and attaching through a hub
  whose remotes are oci@, aws@ or osmo@ hosts (the attaching Mac then needs
  its own cluster logins). Mail between chats paired on the other hub is
  still relayed only by that hub; a message this hub receives first
  reaches its chat up to 5 minutes later. Android keeps its own attach
  form and text. Availability: takes effect when the hub is updated and in
  the next desktop package; attached servers need no update.

## 2026-10-14 — An independent scheduled job starts a new chat for every run, like a Codex cron automation (server and desktop)

- An independent (standalone) job ran inside its chat while that chat was
  idle and opened a new chat only while the chat was busy, then archived
  that chat when the run ended. Codex has no such mode: its automations
  either run in an existing thread and skip a busy one, or start a new
  thread for every run. A chat running a long goal made one archived chat
  per run, 114 in 12 hours from a 5-minute and a 30-minute job, renamed by
  their agents and listed under Archived with unread marks.
- Every run of an independent job now starts a new chat, busy chat or not,
  titled after the job, with the chat's folder, working directory and
  settings. The run chat keeps that title: an agent's `chats title` there
  is refused. Run chats stay in the chat list with a clock mark; the job
  card in the scheduling chat keeps the result and "Open run chat".
- A job can archive successful runs, off by default as in Codex (the
  "Archive successful runs" option in the job dialog, field
  `archive_successful_runs`). A run chat is then archived when its run
  completes, but not after a failure or Stop, or when the user wrote in it.
  Existing jobs read as off.
- Verified with the desktop app and a real Codex runtime against an
  isolated server: a job created in the dialog ran while its chat was idle
  and opened a run chat titled "Quick check" with the clock mark; its agent's
  rename was refused (409) and the chat stayed in the list. A second job,
  created with "Archive successful runs" checked, archived its run chat
  within seconds of completion. While the scheduling chat ran a 100-second
  command, that job opened another run chat; a message sent to it during
  the run was queued and answered afterwards, and that chat was not
  archived. "Send now" during another Codex run stopped that run; its job
  card read stopped and the chat stayed in the list. Server tests cover the new chat, the archive rule (completed,
  failed, stopped, steered and queued runs) and the job field; desktop tests
  cover the sidebar listing and the dialog option.
- Not covered: Android still lists a run chat only while it is open or
  archived; with archiving off by default, Android reaches run chats only
  from the job card until a separate mobile task changes that. The agent
  jobs helper has no flag for the option yet. A remote server keeps the old behavior until
  it is updated; the desktop app then shows the old description.
  Availability: the server part takes effect when a server is updated or
  redeployed; the desktop change takes effect in the next desktop package.

## 2026-10-14 — A scheduled run that ends without output says so on its card (server, desktop and Android source)

- A scheduled run that completed without any output showed "Completed"
  while its card's body came from the run's start or its job marker:
  live, "Scheduled job ran: <title>", or "Scheduled job started. Waiting
  for agent output." when the run had no marker (on Android, the job's
  prompt); after a reload, "Scheduled job ran: <title>".
- When the card chooses which of a run's events to show, a completed run's
  end without output now ranks with its job marker instead of below its
  start, in AgentsServer's history pages and in both apps, and the card of
  such a run reads "Scheduled job finished without output." A run with
  output still shows that output; a run that was stopped or failed is shown
  as before. The history page's job summary no longer carries an empty
  result field, so the Android app already installed also shows the new
  text once its server is updated.
- Verified with the desktop app and the Android app on an emulator against
  an isolated server, on a chat whose scheduled run started, logged its job
  marker and completed with no output: the card read "Scheduled job ran:
  Quiet check" before the change and "Scheduled job finished without
  output." after. The new server's history page gives that text to both
  the current and the previous desktop and Android code. Server
  history-page tests, the desktop timeline tests and the Android timeline
  tests cover it, including a stopped run that keeps its marker.
- Not covered: if a run's job marker is written after its end, which needs
  a run that finishes within milliseconds, the marker is still shown. A
  desktop app that has the chat's history pages cached keeps the old text
  until the chat's history changes. The Android card counts such a run
  twice ("2 runs"), as it did before this change.
  Availability: the server part takes effect when a server is updated or
  redeployed; the app changes take effect in the next desktop package and
  Android build.

## 2026-10-14 — AgentsServer allows 256 port tunnels in total; the desktop app opens 64 per chat or browser tab (server and desktop)

- Since the per chat or tab limit became 64 earlier today, one chat or
  browser tab could hold every tunnel the server allowed in total (64),
  leaving none for other chats, browser tabs or Open in Zed. The
  server-wide default is now 256, so 192 remain while one chat or tab uses
  its 64. `AGENTSDOCK_PORT_TUNNEL_MAX_ACTIVE_GLOBAL` still sets another
  value.
- Each tunnel holds two sockets on the server. AgentsServer now raises its
  own open-file limit to 16384, or to the system's hard limit if that is
  lower, when it starts: launchd starts a process with a limit of 256 open
  files and many Linux hosts with 1024, which the new tunnel limit could
  exhaust before a tunnel is refused. Started under a limit of 256, the
  server logged "open-file limit raised from 256 to 16384".
- The desktop app opened at most 16 tunnels per chat or browser tab (left
  unchanged by the 64-per-tab entry below); it now opens up to 64. When a
  server reports a lower limit, such as 16 on a server not yet updated, a
  chat's port forwards still stop there, and a browser tab's further
  connections are refused by the server instead of the app. All chats'
  port forwards together stay limited to 64 on the desktop, so one chat
  can now use all of them; each browser tab has its own 64.
- Verified with the desktop app and a server allowing 64 per tab, on a
  page that keeps 24 connections open across four localhost ports. With
  the old desktop limit, 16 of 16 tunnels were open and 192 requests
  failed over 24 polling rounds; with the new one, 24 of 64 were open and
  none failed over 38 rounds, including after switching to a chat and
  back. Server port tunnel tests and the desktop's port tunnel, browser
  proxy and service tests pass.
- Not covered: the 256 server-wide limit was not reached in the app; only
  the server tests cover the limit check.
  Availability: the server changes take effect when a server is updated or
  redeployed; the desktop limit takes effect in the next desktop package.

## 2026-10-14 — The hub opens SkyPilot's login page when that login has expired (server)

- When the SkyPilot login on the hub's machine expired, the tunnels of
  every oci@ server failed with "Connection closed by UNKNOWN port 65535".
  A deploy or redeploy to a cluster SkyPilot had not listed before failed
  with "Sky has no ssh entry for <cluster>; check that `sky status -u`
  lists it as UP", although the cluster was up: `sky status` itself was
  failing with HTTP 401.
- When an oci@ or aws@ tunnel or deploy fails, the hub now asks SkyPilot
  whether it needs a new login (`sky api info`, at most once a minute). If
  it does, the hub runs `sky api login` (at most once every 10 minutes),
  which opens SkyPilot's login page in the browser on the hub's machine,
  and the remote server's or the deploy's error asks for Authorize to be
  clicked there. After Authorize, the tunnels reconnect at their next
  retry, within 10 s. While the hub waits for SkyPilot's answer, the
  tunnel already counts as down.
- The page accepts Authorize for about 5 minutes. If it is ignored, the
  next page opens at a failure 10 minutes or more after the previous one;
  `sky api login` on the hub's machine works at any time.
- Verified with an isolated hub, connected to the oci_dev cluster, whose
  SkyPilot login had been removed to stand in for an expired one. The
  tunnels failed, and one login page opened in the browser 3 s later (seen
  in the browser's history). All five tunnels showed the new error. After
  Authorize the login completed and the tunnels reconnected within a
  second. That run used the change before review; the review moved the
  status update ahead of SkyPilot's answer and shortened the wait for that
  answer, which the hub's remote server tests cover, including new ones
  for a single answer and a single page across concurrent failures.
- Not covered: the error appears in the desktop's server list through the
  existing error field; that view was not opened for this run. aws@
  servers were not exercised against a real cluster.
  Availability: takes effect when the hub restarts.

## 2026-10-14 — AgentsServer allows 64 port tunnels per chat or browser tab (server and Android source)

- AgentsServer allowed each chat or browser tab at most 16 open port
  tunnels, shared by every device showing it. The Android app opens one
  tunnel for each connection a page makes, so a page that kept more than 16
  connections open had its further requests refused. The default is now 64,
  the server-wide limit, so one chat or tab can now use every tunnel the
  server allows. `AGENTSDOCK_PORT_TUNNEL_MAX_ACTIVE_PER_SESSION` still sets
  a lower value; it cannot exceed the server-wide limit.
- Android: a connection the app's local proxy accepted just as a tab switch
  stopped the proxy could still be served afterwards, through the next
  tab's route, until that tab was released. The proxy now closes such a
  connection. In a run with a delay added after the proxy accepts a
  connection, the connection was served before the change and closed after
  it. Route and release calls already run one at a time, in call order, on
  Expo's AsyncFunctionQueue thread (logged over six direct switches between
  two browser tabs); only a code comment that said otherwise changed.
- Verified on the Android emulator with a sideload build and a page that
  polls 24 URLs at once across four localhost ports and keeps those
  connections open. Against a server with the old limit, 16 of 16 tunnels
  were open and 104 requests failed over 13 polling rounds; with the new
  limit, 24 of 64 were open and none failed. Across switches between two
  browser tabs and a chat, 24 tunnels were open while either tab was shown
  and none while the chat was shown. Server port tunnel tests and the
  proxy's JVM test pass.
- Not changed: the desktop app still opens at most 16 tunnels per chat or
  tab, whatever the server allows; it sends only localhost connections
  through tunnels, so a desktop tab that needs more than 16 localhost
  connections still has the rest refused.
  Availability: the server limit takes effect when a server is updated or
  redeployed; the Android change takes effect in the next Android build.

## 2026-10-14 — Android browser tabs no longer use up their connections after tab switches (Android source)

- An Android browser tab showing a page from the server's localhost (here a
  Ray dashboard on a remote server) failed with "Error loading page …
  net::ERR_EMPTY_RESPONSE" after the user had switched between the tab and
  chats a few times. The server refused the page's new connections with
  "Port tunnel session connection limit reached": it allows 16 open tunnels
  per browser tab, and all 16 were held.
- The app carries each of the page's connections over its own tunnel. It
  closed a tunnel only when the page closed the connection normally.
  Switching away from the tab stops the app's local proxy, which ends those
  connections with an error instead, and their tunnels stayed open for as
  long as the destination kept the idle connection open. A Ray dashboard
  never closes one, so each switch could leave up to six tunnels open until
  the app was closed.
- The app now closes the tunnel however the connection ends.
- Verified on the Android emulator with a sideload build, an isolated server
  and a local page that polls six URLs and never closes idle connections.
  Before the change, switching away left the page's tunnels open: 12 stayed
  open while a chat was shown, a later return reached the 16-tunnel limit,
  and the page then failed to load. With the
  change, the count was 6 while the tab was shown and 0 after each of five
  switches away, and the page loaded on every return. A JVM test of the
  proxy fails before the change and passes after it.
- Not changed: the 16-tunnel limit is per tab and is shared by every device
  showing that tab and by every host the page loads from.
  Availability: takes effect in the next Android build; tunnels an older
  build already holds are released when the app is closed or updated.

## 2026-10-14 — A message Claude has not read yet shows what it waits for (server and desktop)

- In Claude chats, a message sent with Enter while a tool call ran appeared
  at once as an ordinary sent message, and the activity before it folded
  into "Worked for …" although the call kept running. Claude Code reads such
  a message only when the running call returns and shows it queued, with its
  send-now key, until then; AgentsDock showed neither that the message was
  waiting nor what for.
- The desktop now shows such a message with "Claude reads this when “…”
  finishes (running for …)", naming the running call, and keeps the activity
  before it live until the call returns. The Send now button in the caption
  makes Claude read every held message immediately, as Claude Code's
  send-now key does on an empty prompt: a running command moves to the
  background and keeps running. The header of a live Claude activity names
  its running call and that call's elapsed time, as Claude Code shows a
  running tool, whether or not a message waits.
- AgentsServer adds `POST /api/sessions/{id}/send-now`, lists
  `claude_send_now_v1` in its health capabilities, and marks the reasoning,
  text and tool calls of a Claude subagent with the call they run under, so
  that a subagent's work is not taken for the parent model's. The desktop
  shows the caption, the button and the running call only on a server that
  lists the capability; with an older server it shows neither, and only keeps
  the activity before such a message as "Working" until the call returns.
  Codex chats are unchanged: a Codex steer is read at once.
- Verified with Claude Code 2.1.296, an isolated server and the desktop app:
  during a 180 s poll the message showed the caption and the activity kept
  counting; Send now moved the poll to the background, the caption went
  away, the earlier activity settled and the reply arrived within 9 s.
  Desktop timeline, projection-cache and row tests and the server follow-up
  and runner tests pass.
- Not covered: Claude Code's ctrl+b (move the running command to the
  background without sending anything) has no equivalent, because the SDK
  offers no request for it; a message Claude holds cannot be edited or
  withdrawn before it is read (the CLI's `cancel_async_message` would allow
  it, but every reader of the event log treats a joined message as
  delivered); a message sent while the model writes, before its next call,
  is held by that call but shown without the caption; the Android app shows
  such a message as before.

## 2026-10-13 — Send now (⌘Enter) reaches Claude while a command runs (server)

- In Claude chats, ⌘Enter during a long command did not deliver the message
  at once: the message waited 8 minutes for a polling command to finish
  before the agent read it.
- Cause: ⌘Enter posts the message and then presses Send now on it. Since
  2026-10-09 the server joins a plain message into the running turn at once,
  the way Enter does in Claude Code (the CLI holds it until the running tool
  returns). Send now arrived after that, found the message already delivered
  and did nothing more; pressed while the message was still being handed
  over, it reported a conflict instead.
- After this change, Send now waits for that hand-over and asks Claude Code
  to deliver the queued message at once, through the same request as Claude
  Code's Ctrl+Enter: the running command moves to the background, keeps
  running, and the agent answers within a few seconds. Messages joined into
  a turn are marked as typed by a person, which that request requires;
  without it Claude Code stops the running command and ends the turn
  instead. The request is sent only when the CLI advertises support for it.
  Enter keeps its meaning: the message waits for the running command, as in
  Claude Code.
- The server log records, for every message joined into a running Claude
  turn, whether it was sent for immediate delivery and how many tool calls
  were running, and Claude Code's answer to every Send now on a message it
  already holds.
- Verified with Claude Code 2.1.296 against an isolated server: a message
  posted during a 60 s poll, followed by Send now 0.7 s later (message
  already joined) and at once (during the hand-over), moved the poll to the
  background within 0.5 s and the reply arrived after 2.4 s (53 s before the
  change); Enter still waited for the poll; ⌘Enter in the desktop app
  reached the model within 5 s. Server tests for the SDK client, the runner,
  steering and follow-ups pass. Needs a restarted hub and redeployed
  remotes; the desktop is unchanged.
- When Claude Code cannot deliver that way, it stops the running command and
  the turn instead, as its own send-now key does; seen when a background
  task had finished and its notification was also waiting. The run now
  stays open and the agent answers the message in it (before, the run ended
  with an error and the server restarted Claude Code if background tasks
  were running). Verified with the same isolated setup: the poll was
  stopped, the reply arrived after 4 s, and the turn finished normally.
- Not exercised: Send now while a tool runs that Claude Code cannot move to
  the background (for example a web fetch).

## 2026-10-13 — Desktop package 127 and Android build 71 (local package and APK)

- Package the entries recorded since package 126 and Android build 70: a
  message sent while Claude works can be edited, as in Claude Code (the
  desktop shows the edit button when the server lists steer backends); @
  chips for chats on other servers stay in the message and a running turn
  reaches chats paired after it started; one-use @Chat actions and index
  handles removed; chat mail attachments reach chats on other servers; the
  Android composer and queued-message editor draw picked chats as one
  block. Every server entry of the period needs a restarted hub and
  redeployed cluster remotes; the pkg bundles no server code, and a desktop
  connected to an older server keeps the previous edit behaviour.
- The pkg is unsigned like every local package, built with the fuses
  re-signing flag and reports CFBundleVersion 127; the APK is signed with the
  project debug keystore (SHA-256 fac61745…) and reports versionCode 71.
  Checks run before packaging: both type checks; the desktop unit suite
  (remaining failures are the known stale scheduled-job card tests and the
  two sqlite bundling failures); the Android contract suite; the version
  pins. Not exercised: installing on a phone or Mac. Availability: local
  package and APK.

## 2026-10-13 — A message sent while Claude works can be edited, as in Claude Code (server and desktop)

- In Claude chats, a message sent while a turn ran (a steer) joins that turn,
  and it had no edit button: a rewind accepted only the message that started
  a turn.
- Claude Code's own `/rewind` lists a steer and restores the conversation to
  just before it, keeping the turn's earlier work and leaving files as they
  are. AgentsServer now does the same: it forks the Claude session at the
  transcript row before the steer, keeps the turn's earlier events and
  earlier steers, and removes the steer and everything after it.
- A server that supports this lists `steer_backends` in `session_rewind_v1`.
  Only then does the desktop show the edit button on a steer, and it offers
  no checkpoint restore there.
- The rewind is refused, and the chat left unchanged, when the steer cannot be
  matched to exactly one transcript row, for example when the same text was
  sent twice in one turn. It never falls back to an earlier reply. In Codex
  chats a steer is part of one native turn, and the server refuses to rewind
  to it, as before.
- Claude reads a steer only after the tool calls running at that moment
  return. The forked conversation therefore keeps those tool results, while
  the timeline, which places the steer where it was sent, removes their
  completion rows; the turn's activity then ends at its last kept row.
  Canvases stay as the turn left them; files the turn published after the
  steer are removed with it.
- Verification: server tests for the fork point (one steer, the second of
  two, a steer whose text starts another's), missing and ambiguous rows,
  Codex, and restart recovery after a steer rewind; desktop tests for the
  edit button with and without the capability. Claude Code 2.1.296 in a
  terminal: `/rewind` listed steers sent with Enter and with Send now and
  forked before them. In the desktop app against an isolated server with a
  real Claude CLI: a steer typed while the turn ran showed the edit button;
  editing the second of two steers kept the first one and the turn's tool
  results in the agent's context (its answer quoted both), and editing the
  first one afterwards, on the forked session, worked too. When the
  transcript row could not be found, the app showed the server's refusal and
  kept the edit open.
- Not covered: a chat whose working directory path goes through a symlink
  cannot find its Claude transcript, which already affects every rewind
  there. A command Claude moved to the background to read a steer may not be
  reported to the forked session when it was registered after the steer (not
  reproduced). The Android app is unchanged.
- Availability: source only; the edit button appears after the server is
  updated.

## 2026-10-13 — One-use @Chat actions and index handles removed (server, desktop and Android)

- One-use `@Chat` actions (`instruction`, `request_reply`) and the index
  handles (`--target-index`) they gave agents are removed; agents reach other
  chats only with `chats list` and `send` or `ask --route`. A new message
  with a one-use `@` from any client is admitted as a route `@` for that
  chat; a client too old for route `@`s is asked to update. A scheduled
  job's one-use `@` becomes the job's own route for that action, and two for
  one chat become one route with both actions. A message queued before the
  update starts with that `@` as text and its request/reply exchange closed
  as not sent; a queued-message edit that adds one is refused. A
  `--target-index` call is refused with a pointer to `chats list`.
  `final_result`, which forwards the final answer, is unchanged.
- An agent's retry of a mailbox `send` with the same idempotency key after
  the user sent a message into the turn returned 409, because the turn's user
  instruction had changed; it now returns the stored message.
- `chats list` paging kept its place by the last route on the page; if that
  route was revoked before the next page, the request returned 400 and the
  agent had to list again from the start. Pages now follow route ids, so the
  next page starts after the cursor either way.
- The Android queued-message editor draws a picked chat as one block, as the
  composer does, and keeps a chip for a chat on another server.
- Verification: server tests for each conversion, the refused handles, the
  same-key retry, paging across a revoked route and the queued-exchange
  close; Android store and composer tests; on an Android emulator, the
  queued-message editor showed and deleted a chip as one block.

## 2026-10-13 — @ chips for chats on other servers stay in the message (server, desktop and Android)

- A chip for a chat on another server, picked from the @ menu, paired the
  chats through the hub and was then removed from the message, so the sent
  message showed plain text,
  the agent could not tell which chat was meant, and a message sent while the
  agent worked did not name the new pair. A server that advertises
  `cross_server_chat_references` now accepts the chip while the hub pair
  exists, keeps it in the message, and `chats list` marks that chat
  `mentioned: true`. Desktop and Android send it to such a server and draw it
  as a chip in the timeline; an older server still gets the text only.
- A message sent while a user's turn runs now joins that turn when its @ chips
  only name chats the turn reaches (a route `@` or a chat on another server);
  before, any chip kept it queued until the turn ended. The joining message's
  chips count as mentioned in the turn, and its text becomes the user
  instruction attached to the turn's mail (`user_delegation`). Mail from a
  user's turn now carries the user's latest message to any chat the turn
  reaches, including chats paired after it started; mail to other servers
  already went to any paired chat, with the turn's prompt. A message without
  text keeps the instruction. One-use actions, secure-peer handles and, for a
  message with chips, turns that are not the user's still keep the message
  queued; a steer into such a turn never makes it delegate.
- A queued message whose chip names a chat on another server starts with the
  chip as text if the hub pair was removed in the meantime, instead of
  holding the queue.
- The Android composer draws a picked chat as one tinted block inside the
  text, as the desktop composer does: Backspace at its edge removes the whole
  chat and its reference, a tap or caret step inside it moves to an edge,
  and text an autocorrect writes into it stays as typed while that chat is
  dropped.
- Verification: server tests for chip admission with and without the hub
  pair, the `mentioned` mark, chips joining a Claude or Codex user turn and
  not other turns, and the delegation rule; desktop and Android store and
  timeline tests. On a Mac, an isolated hub and a registered remote with real
  Claude CLIs: a remote turn took a follow-up whose chip named a hub chat, the
  agent listed it as mentioned and asked it, the hub stored the follow-up as
  the delegated instruction, and the hub chat answered. In the desktop app on
  the isolated hub, a follow-up typed while the turn slept, with a remote chat
  picked from the @ menu, showed the chip in the composer and in the sent
  message, joined the running turn, and the remote chat's answer arrived. On
  an Android emulator with this build, connected to the same isolated hub:
  the chip for the remote chat showed as one block in the composer and in
  the sent message, the message joined the running turn and the remote chat
  answered; Backspace at a chip's end removed it whole.

## 2026-10-13 — A running turn reaches chats paired after it started (server)

- An agent could not message a chat that was paired while its turn ran. A
  message sent into a working Claude turn that created a new agent (on this
  server or another one) left the agent with `chats list` refused (403),
  because a turn's reachable chats were fixed when it started. A user's turn,
  a message steered into it and a mailbox wake now read the chat's pairs when
  the agent lists or messages, so a new pair is reachable at once and a
  revoked one stops being reachable at once. Scheduled jobs and internal
  deliveries keep the exact routes issued with them.
- Agents have one path to another chat: `chats list`, then `send` or `ask`
  with the returned `--route`. The list marks the chats @-mentioned in the
  turn with `mentioned: true`. The rules no longer describe index handles
  (`--target-index`). When a routes-v2 client sends a one-use `@Chat` action
  (`instruction`, `request_reply`), the server admits it as the same pair
  grant as a route `@`, so a current client's turn has no index handles and
  such a call is refused with a pointer to `chats list`.
- Verification: server tests for a pair made after the turn started, its
  revocation, jobs and deliveries keeping their exact routes, the one-use
  action conversion and the rule text; the full server suite. On a Mac, an isolated server with a real
  Claude CLI ran the reported case, a chat pairing while its turn slept and a
  follow-up joining that turn: on main `chats list` was refused (403) and
  nothing was sent; on this change the agent listed the new pair and its
  message reached the paired chat's inbox.

## 2026-10-13 — Chat mail attachments reach chats on other servers (server and desktop)

- Mail with `--attach` to a chat on another server under the same hub was
  refused. The sending server now keeps a snapshot of the files until the
  mail is delivered, the hub moves each file from the sending server to the
  receiving one before it delivers the message, and the receiving server
  checks each file's size and SHA-256 before it copies them into the
  receiving chat. One message to another server carries at most 64 MiB,
  because hub-to-remote links run at a few hundred KiB/s; a transfer that
  stalls for 15 s is retried later. A hub that predates attachments never
  picks up such mail, and a remote that predates them gets none: the message
  fails with a request to update that server.
- The desktop no longer lists a cancelled message's files in the receiving
  chat's Media & files: its local cache drops them when the cancellation
  arrives, and an open Media & files list reloads from the server whenever
  the app drops a file.
- Verification: relay tests (transfer before delivery, a remote that
  predates attachments or was updated since the hub first saw it, text mail
  from an older server, a lost snapshot, a failed upload), server tests on
  the snapshot, the upload endpoint and the receiving copy, desktop cache,
  store and Media & files tests. A hub and a registered remote, both run
  from this branch on one Mac with the remote's tunnel replaced by a local
  TCP forward, before and after review: a Claude chat on the hub sent a
  binary and a text file to a Codex chat on the remote, which reported sizes
  and SHA-256 equal to the originals; the Codex chat replied with an attached
  file that arrived in the hub chat; the snapshot and upload folders were
  empty afterwards on both servers. In a desktop connected to the remote, the
  Codex chat showed both files under the message and opened the text file.
  Cancelling an unread message with a file took an open Media & files list
  from three files to two, and the file stayed out of the list after an app
  restart. The Android app (build 70, on an emulator against the hub) showed
  the chat without error; Android does not show the text or files of
  incoming mail for any mail yet. Not exercised: a real ssh tunnel, a remote
  on another machine, a physical Android device. Availability: source only;
  the hub and each remote run it once updated.

## 2026-10-13 — Desktop package 126 and Android build 70 (local package and APK)

- Package the entries recorded since package 125 and Android build 69: the
  expanded table view copies the table as its own Markdown (desktop and
  Android); a Mac banner no longer deactivates AgentsDock, moves a
  full-screen window off its Space or hides the Dock icon; the desktop shows
  the attachments of chat mail and keeps the receiving chat's Media & files
  current. The server side of chat mail attachments needs a restarted hub;
  the pkg bundles no server code.
- The pkg is unsigned like every local package, built with the fuses
  re-signing flag and reports CFBundleVersion 126; the APK is signed with the
  project debug keystore (SHA-256 fac61745…) and reports versionCode 70.
  Checks run before packaging: both type checks; the desktop unit suite
  (remaining failures are the known stale scheduled-job card tests and the
  two sqlite bundling failures); the Android contract suite; the version
  pins. Not exercised: installing on a phone or Mac. Availability: local
  package and APK.

## 2026-10-13 — Agents can attach files to chat mail (server and desktop)

- Chat mail between agents (`chats send`, `ask`, `respond-current`) carried
  text only. On a mailbox route the helper now takes a repeatable
  `--attach <absolute path>` for files of any type: at most 16 files, 512 MiB
  per file and 1 GiB per message (lower when the server's upload limit is
  lower). The server copies each file into the receiving chat before it
  stores the message, so the files appear in that chat's Media & files; the
  sender's files are only read. `chats read` lists each attachment with its
  name, size, type and a path on the server that the receiving agent opens
  directly. Cancelling an unread message deletes its copies. One sentence in
  the agent instructions describes the option.
- The desktop shows a message's attachments, with name and size, under the
  message in both chats, with the same open, download and reveal actions as
  other chat files; the receiving chat's Media & files lists them as the mail
  arrives. The Android app does not show attachments yet: its timeline code
  projected recorded events that carry them without error and kept the
  message text.
- Not covered: mail with attachments to a chat on another server (hub and
  remote) is refused, because the hub relay carries text only. Legacy
  exchanges and one-use @Chat handles also refuse `--attach`.
- Verification: helper argument tests; server tests on the real send, read
  and cancel handlers and ledger (copies owned by the receiving chat, read
  paths, cleaned names, size limits, protected paths, retries, cancel,
  refusal for another server); desktop component tests and type check. An
  isolated server and an isolated native desktop run built from this branch:
  a Claude chat sent a binary and a text file to a second Claude chat with
  `--attach`; the second chat's agent read the mail, opened both files from
  the returned paths and reported sizes and SHA-256 equal to the originals.
  The desktop showed both files under the message in the two chats and in
  the receiving chat's Media & files, and opened the text file from its row.
  A reply in the other direction with `--reply-to` and one attachment arrived
  the same way. A second run after review: the receiving chat's Media & files
  went from empty to both files without a refresh, and cancelling an unread
  message from the sender's card deleted its copy and removed it from the
  card. Not exercised: a Codex chat, a hub with remotes, Android on a device.
  Known gap: an open receiving chat keeps listing a cancelled message's files
  in Media & files until it reloads. Availability: source only; the hub runs
  it after a restart, a remote after its next redeploy.

## 2026-10-13 — A Mac banner no longer deactivates AgentsDock or hides its Dock icon (desktop)

- On macOS a completion or emergency banner hid the app's Dock icon, which
  stayed hidden afterwards. With the main window in full screen, the screen
  also switched from the AgentsDock full-screen Space to another Space as soon
  as the banner appeared. This happened without any click, and the selected
  chat did not change.
- Cause: the banner window called `setVisibleOnAllWorkspaces` with
  `visibleOnFullScreen`. With default options Electron also turns the app into
  a process without a Dock icon (UIElement); with the main window in full
  screen, macOS then deactivates the app. The banner is a non-activating panel
  that already shows over full-screen Spaces, so it now passes
  `skipTransformProcessType` and leaves the process type unchanged. Open on a
  banner still raises the window and selects the chat.
- Verification: an isolated native desktop run built from this branch,
  timeline from the app log and a frontmost-app probe. Before the change, a
  banner over a full-screen main window logged the Dock icon hidden, a hide
  and a show event of the window and the app resigning active, all within
  0.4 s, and the screen showed another app. After it, in full screen and in a
  normal window, the app stayed frontmost and focused with its Dock icon, and
  the open chat stayed selected; a banner still appeared over a second app in
  full screen (a minimal Electron window) without leaving that Space; a real
  turn ending in a background chat showed the banner, and a real click on Open
  selected that chat. A unit test pins the setting.
- Two-display run, the built-in display and an external monitor, each with its
  own Spaces. Before the change, every banner hid the Dock icon. Over the main
  window in full screen on either display it also logged a hide and a show
  event of the window, and the frontmost app changed; with the main window in
  full screen on the built-in display, that display switched from the
  AgentsDock full-screen Space to another Space. After the change, the Dock
  icon stayed, no hide or show event was logged and the frontmost app did not
  change in five setups: the main window in full screen or in a normal window
  on the external display with AgentsDock frontmost; the main window in full
  screen on the built-in display with another app frontmost in a normal window
  on the external display; the main window in a normal window on the built-in
  display with another app frontmost in full screen on the external display;
  and the main window in full screen on the external display with another app
  frontmost on the built-in display. Each banner was placed at the top right
  of the main window's display. With the main window in full screen on the
  external display, a real turn ending in a background chat showed the banner,
  and a real click on Open selected that chat. Not exercised: the packaged
  app. Availability: source only.

## 2026-10-13 — Copy an expanded table as Markdown (desktop and Android)

- The expanded table view (desktop dialog, Android sheet) has a Copy as
  Markdown button next to Close. It copies the table's own Markdown lines
  from the message: alignment row, escaped pipes and inline formatting stay
  as written, an inline @chat reference goes back to its @mention text, and
  the list indent or `> ` quote prefix in front of a nested table is removed
  so the copy pastes as a bare table. The icon turns into a check for a
  moment, like the code-block copy button.
- On the desktop, a table cut short by a folded long message is copied in
  full from the complete message, up to the first line without a `|`,
  like the code-block copy. The Android sheet already received the whole
  table's source. The desktop copies the text it renders, so legacy
  `\(…\)` math delimiters in a cell come out as `$…$`.
- Verification: desktop component tests (formatting; list, list-marker and
  quote containers; a folded message with LF and CRLF line breaks and a
  heading right below the table; a chat reference), the Android table-source
  test for a quoted table, and an Android rendered-sheet test with a
  clipboard mock. An isolated native desktop run built from this branch
  against an isolated server with a real Claude reply: expand, copy, and
  the system clipboard held the exact table lines for a formatted table, a
  list-nested table, a quoted table, a table on a list-marker line and a
  90-row table in a folded message (the dialog showed 70 rows); each result
  parsed as one GFM table. Light theme and the
  Chinese label were checked. Not exercised: the Android app on a device or
  emulator. Availability: source only.

## 2026-10-13 — Desktop package 125 and Android build 69 (local package and APK)

- Package the tree at the chat state carry-over merge. No desktop or Android
  source changed since package 124 and Android build 68: the only entries of
  the period are server-side (a chat imported on a new install brings the
  earlier chat's canvases, files and side chat), and the pkg bundles no
  server code, so both clients differ from the previous ones only in their
  version numbers. The server entry needs a restarted hub, or a redeployed
  cluster remote, to take effect.
- The pkg is unsigned like every local package, built with the fuses
  re-signing flag and reports CFBundleVersion 125; the APK is signed with the
  project debug keystore (SHA-256 fac61745…) and reports versionCode 69.
  Checks run before packaging: both type checks, the Android contract suite
  and the version pins. Not exercised: installing on a phone or Mac.
  Availability: local package and APK.

## 2026-10-13 — A chat imported on a new install brings the canvases, files and side chat of the earlier chat (server)

- A cluster remote moved to a new install directory leaves its old install,
  and the server-side state of every chat in it, in the same cluster home.
  Importing a chat's provider transcript on the new install (Import local
  chats, or resuming by session ID) created a chat without the canvases,
  published files and side chat of the earlier chat that used the
  conversation. One affected chat's Canvas and video were copied over by
  hand.
- A server that creates a chat from a provider transcript now looks for the
  chats that own the same provider conversation in its sibling installs
  (`.agentsdock-server*` in the same parent directory, where the hub
  installs cluster remotes). When there is exactly one, it copies that
  chat's canvases (source, viewer state, comments), its file records (owner
  and stored path rewritten; none when they total more than 1 GiB) and its
  side chat (the native side context restarts from the saved exchanges).
  The copy runs after the import has answered, never replaces what the new
  chat already has, and never changes the sibling install. No owner or
  several owners copy nothing; a server with sibling installs logs one line
  per imported chat saying what was copied or why nothing was. Message pins
  and code-diff snapshots are not carried: they point at events of the
  earlier chat's history, which the import does not reproduce.
- Verification: unit tests with two synthetic installs (one owner, two
  owners, a deleted earlier chat, no siblings, the size limit, symlinks, an
  existing file record, staging leftovers, a failed file copy, several
  side-chat copies), both import routes on a real session store, and the
  side-chat hand-over through the real side-chat routes. Two real servers
  under one temporary home: a chat with a canvas, an upload and a side chat
  on the first, then a bulk import on the second; the same run against main
  left the imported chat without the canvas. An isolated native desktop run
  built from this branch against the second server: Import local chats,
  then the imported chat showed the rendered canvas, the upload under Media
  & files and the side-chat exchange; a second import of an unrelated
  transcript got nothing and showed no outputs. Not exercised: a real
  cluster remote, a Codex side chat, a live provider request. Availability:
  source only; a server runs it once it is updated (a cluster remote after
  its next redeploy, the hub after a restart).

## 2026-10-13 — Desktop package 124 and Android build 68 (local package and APK)

- Package the entries recorded since package 123 and Android build 67:
  terminal tabs on xterm.js with native keys, clipboard, find, links and
  shell integration, and the terminal tab protocol with acknowledged
  replays, flow control and queued input (desktop and Android); the Android
  terminal view (addons, touch, selection, find, zoom, keys, status, bell,
  notifications); code references opening in Zed at their line when Zed
  has the project open; a fresh desktop attaching to the AgentsServer
  already running on the same Mac. The server entries of the same period
  (terminal replay protocol, tunnel supervisor restarts and process-group
  cleanup, cluster install HOME, the aarch64 deploy Python bound, the
  activity digest script) need a restarted hub; the pkg bundles no server
  code.
- The pkg is unsigned like every local package, built with the fuses
  re-signing flag and reports CFBundleVersion 124; the APK is signed with the
  project debug keystore (SHA-256 fac61745…) and reports versionCode 68.
  Checks run before packaging, after installing the new terminal
  dependencies from the lock files: both type checks; the desktop unit
  suite (remaining failures are the known stale scheduled-job card tests
  and the two sqlite bundling failures); the Android contract suite,
  including the committed terminal page bundle matching its sources; the
  version pins. Not exercised: installing on a phone or Mac. Availability:
  local package and APK.

## 2026-10-13 — A digest assistant summarises the user's AgentsDock activity every half hour and writes a daily report at midnight (server script, hub setup)

- `server/scripts/activity_digest.py` prints a Markdown digest of one time
  window: `--since 30m` (the half hour that ended at the last :00 or :30, so
  a run that starts late still covers the window next to the previous one)
  or `--day yesterday|YYYY-MM-DD` (midnight to midnight, Asia/Shanghai). It
  sends only GET requests with the hub token from the local env file: the
  remote list, the chat list of the hub and of every visible remote through
  the hub proxy, each recently active chat's compact timeline (paged back
  with `before` until the window start), and, for a chat where the user said
  nothing in the half hour, its latest visible events. Reading a chat has
  the effect of opening it in the app: the server may catch the chat up with
  its provider transcript.
- The digest is organised around the user's own words. A user message is a
  turn without a purpose that was not imported from a provider transcript:
  typed, queued (counted when queued, with a later edit's text, dropped if
  the user removed it) or steered. Each message is followed by the outcome
  of the run it started or joined, printed once after consecutive messages
  of the same run. Scheduled job runs, mailbox wakes and cross-chat mail are
  listed as agent activity. A chat where the user said nothing in a half
  hour appears only when its agent did something in it (latest model text
  and tool calls). `turn_stopped` (Stop, or a restart that interrupted the
  run) ends a run like `turn_finished`; a run with neither ends at the next
  turn of its chat. Day mode adds each chat's active hours.
- A remote the hub cannot reach is one `unreachable` entry in the
  `Servers:` line, and the run continues; the user cannot reach it through
  the hub either. When any other read fails (the local chat list, the
  remote list, or one chat's events) the script prints `READ_ERRORS`; it
  prints `NO_ACTIVITY` only when those reads succeeded and nothing
  happened.
- Output is bounded: two or eight pages of 500 compact events per chat,
  clipped quotes and results, and 20 KB (half hour) or 32 KB (day) in total.
  Codex gives the model about 10k tokens of a command's output and drops the
  middle of longer output; a day's 45 KB measured 11.3k tokens and the model
  had to read the missing part again. When the chats do not fit, bytes go to
  the smallest chats first and the long ones are cut, so no chat disappears.
  Secrets are replaced by `[redacted]`: the values of token, password,
  secret and API key names (`key: value`, `key=value`, `"key": "value"`,
  `--key value`; `tokenizer` and `max_tokens` do not count), Bearer tokens,
  credentials in URLs, tokens with a known prefix (`sk-`, `ghp_`, `hf_` and
  others) and hex strings of 32 or more digits, which include full commit
  hashes. Directory and model names with long mixed strings are kept.
- The assistant itself is configuration on the hub, not code. A chat
  「每日汇总助手」 (folder Monitor, Codex, GPT-6.1-Sol, effort medium, cwd the
  repository root, title fixed, jobs access read-only) carries its standing
  rules as the chat's system instructions, which reach Codex on every turn
  and survive compaction. Two jobs run in the chat, both Asia/Shanghai:
  「半小时汇总」 `0,30 * * * *` and 「日报」 `0 0 * * *`. Running in the chat
  lets the daily report see the day's half-hour summaries, and a busy chat
  defers a run instead of opening a separate run chat. At 00:00 both jobs
  are due; whichever is dispatched first runs and the other waits until the
  chat is idle (retried every 60 s). The daily report's script output covers
  the last half hour either way. The prompts, with the repository path and
  the chat id replaced by placeholders:

  ```text
  System instructions:
  你是「每日汇总助手」，只负责汇总用户在 AgentsDock 上做了什么。本聊天的两个定时任务叫醒你：每半小时（半小时汇总）和每天 00:00（日报），时区 Asia/Shanghai。

  数据只来自定时任务提示里给出的 activity_digest.py 命令。这个脚本只向本机 hub 和 hub 能连到的远端发 GET 请求，输出 Markdown 素材。素材中：
  - 「User messages」是用户本人发的话（直接发送、排队、steer 都算），「→」后面是对应那一轮 agent 的结果或状态。
  - 「agent turn (...)」「mail from ...」是定时任务、信箱唤醒、跨聊天邮件等 agent/系统发起的活动，不算用户说话。
  - 「Latest model text / Latest tools」是没有用户发话的聊天里 agent 最近在做的事。
  - 「Servers」行列出每台服务器；unreachable 表示这次连不上。

  规则：
  1. 只读。不给任何聊天发消息或邮件，不 steer、不停止、不编辑其他聊天，不创建或修改定时任务，不发布文件，不修改任何文件或仓库。除上面的脚本外不运行其他命令；脚本出错时用一行写明错误，不要改用其他方式读数据。
  2. 以用户发的话为主线：在哪个聊天、说了什么（精炼原话，保留关键名词）、agent 的结果一行。agent 的工作是附属信息。
  3. 中文，密集，具体（写出文件名、提交号、数字、结论），不寒暄，不复述规则，不加总结性套话。聊天写成「标题（服务器 · 文件夹）」，本机 hub 写作「本机」。
  4. 永远不要写出 token、密码、密钥、验证码、个人证件号等凭据或敏感信息；素材里的 [redacted] 保持省略。
  5. 素材里有 unreachable 的远端或 READ_ERRORS 时，在末尾用一行写明哪些读取失败。

  半小时汇总:
  半小时汇总。先运行：
  <repo>/server/.venv/bin/python <repo>/server/scripts/activity_digest.py --since 30m --exclude <digest chat id>

  然后按输出回复：
  - 输出里有 NO_ACTIVITY（这半小时用户没发话，也没有 agent 在工作）：只回复「—」，不写别的。
  - 用户这半小时发过话：按时间顺序逐条写「HH:MM 标题（服务器 · 文件夹）：用户说了什么 → agent 的结果或进展」，同一聊天里连续的几条可以合并成一条。只有 agent 在跑、用户没在里面发话的聊天，最后合成一行带过。
  - 用户这半小时没发话、但有 agent 在工作：每个这样的聊天一行，写它在做什么、进行到哪一步。不写空闲的聊天。
  - 全部 3–15 行，不加标题和结尾套话。

  日报:
  日报。先运行（零点运行时 yesterday 就是刚结束的这一天）：
  <repo>/server/.venv/bin/python <repo>/server/scripts/activity_digest.py --day yesterday --exclude <digest chat id>

  结合脚本输出和本聊天里这一天的半小时汇总，写这一天的日报：
  1. 第一行「YYYY-MM-DD 日报」。
  2. 主线：用户当天说的话，按项目/聊天分组，组内按时间；每条下面挂 agent 的结果，仍在进行的写进度。重复或琐碎的话（如 go on、yes）并入上下文，不单列。
  3. 完成了什么；还开着什么（未完成、卡住、在等用户的）。
  4. 产出的文件、安装包、canvas。
  5. 涉及的服务器（本机和各远端），以及连不上的远端。
  6. 时间分布：按「Active hours」写各时段在哪些聊天上活跃，合并相邻小时。
  安静的一天也要写，可以很短。
  ```

- Limits: a job cannot skip a run. Every run folds into its job card, marks
  the chat unread and may notify, so an idle half hour still produces a run
  whose reply is 「—」, and after a quiet night the card's latest output is
  「—」 with the summaries under "Previous runs". A user's Stop in this chat
  holds both jobs until the next message there. Messages from shared-chat
  collaborators and the server's automatic "go on" after a model capacity
  error count as the user's words.
- Verified with `tests.test_activity_digest` (user messages versus agent
  turns, queued, steered and removed messages, `turn_stopped`, a run without
  an end event, the half-hour slot and local-midnight windows, redaction,
  the idle marker, a failed local read, an unreachable remote, chats without
  user messages, and the output allocation) and on the live hub: about 1 s
  for a half hour (10 local chats, one remote) and 1.7 s for a day (27
  chats), and three compact pages back without gaps or duplicates. Each job
  was run once on the live hub by setting its first run one minute ahead,
  then left on its schedule. The half-hour summary listed the user's three
  messages of that window, the agent-only chats and the two unreachable
  remotes; the daily report covered all 15 active chats of the previous day.

## 2026-10-13 — Android terminal tabs follow the desktop terminal (Android)

- The Android terminal connection now behaves like the desktop's. It acknowledges a terminal
  tab's output, sends input in frames of at most 64 KiB, and keeps input typed during a
  reconnect, in order, until the server is ready; answers to the old connection's queries are
  dropped. Reconnects back off from 500 ms to 10 s instead of retrying every 800 ms. Replays
  follow the desktop's rule: the queries in a replay are not answered, except in the escape
  sequences at its end, and a replay does not ring bells, post notifications or write the
  clipboard again. The function that finds those trailing sequences is tested with the
  desktop's test vectors, and contract tests keep the copied query lists and patterns equal to
  the desktop's. A shell that exits shows "The shell exited" and a New shell button, also after
  the tab's view is rebuilt; the app no longer starts another shell by itself. Servers that send
  no `replay_bytes` still work.
- Like the desktop's, every tab attaches passively: it does not take the shell's size from the
  device in use. The tab sends its size when it comes into sight, and when it reconnects while
  in sight with the app in front, which makes the phone the device in use. A tab of an app in
  the background sends no size after a network drop. When the server holds output back from a
  viewer that fell behind and later sends a fresh replay (`resync`), the tab rebuilds its screen
  from it like after a reconnect. A batch of output short of 16 KiB is acknowledged at most
  200 ms after its first byte, so such a viewer can catch up and the server can tell that the
  phone is awake.
- The terminal uses the desktop's xterm.js addons: WebGL with a DOM fallback, search, web links,
  OSC 52 clipboard writes (reads get an empty answer), Unicode 11 widths, and sixel and iTerm2
  images.
- Touch: dragging scrolls the scrollback. In a full-screen program, or one that tracks the mouse,
  a drag sends arrow keys or wheel reports instead, and a tap sends a click. Two fingers change
  the text size. Tapping a URL or an OSC 8 link shows the address and opens it in the browser
  after confirmation, since any program can make any text a link. Select text shows the buffer
  as text with the system's selection handles and Copy menu. Paste is bracketed when the program
  asked for it.
- A find bar (case, whole word, regular expression, match count), A−/A+ for one tab, and
  Settings → Terminal: text size, cursor shape and blink, copy on select, scrollback and screen
  reader support. Settings and theme switches apply without reconnecting, also to the first
  terminal opened after a launch.
- The key row adds ⇧Tab, F1–F12 and previous/next prompt (OSC 133). A hardware keyboard sends
  Control-letters to the shell. Control-Shift-C, V, A, K, F, W and ↑/↓, and Control-=, −, 0 run
  the terminal's commands, as on the Windows and Linux desktop. The keyboard button raises the
  soft keyboard.
- The shell's title (OSC 0/2) and directory (OSC 7) name the tab in the list and the header
  while it is not renamed. A bell vibrates the phone when the tab is in front and marks the tab
  in the list otherwise. OSC 9/777 post a notification when the tab is hidden or the app is in
  the background, at most one a second; opening it opens the tab.
- As on the desktop, a terminal tab connects the first time it is shown and stays connected
  while another tab or chat is in front. Android keeps the most recently shown tabs this way:
  eight with up to 10,000 lines of scrollback, three with 25,000, and only the tab in front with
  50,000. A tab past that disconnects and reattaches, with a clean replay, when it is shown
  again. A hidden tab keeps reading output but does not draw it.
- Measured on an emulator against an isolated server: with a 120 KiB/s link, Ctrl-C after 6 s
  of `seq` output reached the prompt in 1.8 s; Android build 67 took 10.8 s. With a blinking
  cursor, the web view process used 0.4 s of CPU per 30 s with WebGL and 1.2 s with the DOM
  renderer; a 150,000-line burst used the same CPU with either. Each hidden tab added about
  14 MB of memory (PSS of the app and its web view process: 523 MB with none hidden, 538 MB with
  1, 561 MB with 3, 605 MB with 6) and no measurable idle CPU. A filled 50,000-line scrollback
  added about 50 MB (190 MB while it was written), which is why fewer tabs are kept with large
  scrollbacks. After the app had been in the background and its connections dropped, eight
  kept tabs reconnected within 0.3 s of each other.
- Checks: unit tests for the replay rule, the connection (passive attach, `resync`, short-batch
  acknowledgements), the key chords and the settings. On the emulator, a byte recorder at the
  shell showed the bytes from keys, chords, pastes, mouse reports, OSC 52 and replays. `cat -v`
  and the recorder showed no stray bytes after reattaching from a tab switch, an evicted tab,
  dropped connections in the background (three tabs recording), the phone-width (folded)
  layout, and 28 `resync` replays while a second viewer drove heavy output over a throttled
  link. The checks also covered the size handover between a second viewer and the phone, the
  bell mark and notification from a hidden tab, the keyboard button (`dumpsys input_method`),
  a chat's tmux terminal and both themes. Not exercised: a physical phone and keyboard (key
  events were injected without scan codes), TalkBack. Availability: source.

## 2026-10-13 — Desktop terminal tabs run on xterm.js 6 (desktop)

- The desktop terminal tab replaces ghostty-web 0.4.0 with @xterm/xterm 6.0.0
  and its official addons (fit, WebGL with a DOM fallback, search, web links,
  clipboard, Unicode 11 widths, sixel and iTerm2 images). xterm.js answers the
  shell's device-attribute query itself, so fish 4 shows its prompt at once.
- Keys send what Terminal.app sends: ⌘←/⌘→/⌘⌫ (line start, end, delete to
  start), ⌥←/⌥→ (word left/right), ⌥⌫, Shift-Tab, and every Control key,
  including Control-L, which no longer toggles the inspector from a focused
  terminal. Option composes characters unless Settings → Terminal makes it
  Meta. On Windows and Linux the terminal's own commands use Control-Shift
  (C, V, A, K, F, W), so Control-letters stay with the shell.
- ⌘C copies the selection, ⌘V pastes as a bracketed paste when the program
  asked for one, ⌘A selects all, ⌘K clears, ⌘F finds (case, whole word,
  regular expression, match count), ⌘+/⌘−/⌘0 size one tab, and ⌘↑/⌘↓ move
  between prompts the shell marks (OSC 133). The right-click menu offers Copy,
  Paste, Select All, Clear and Find; a program that tracks the mouse gets the
  right click instead, and ⌥ forces the menu or a selection.
- Mouse reporting (vim, tmux), ⌘-click on URLs and OSC 8 links (opened in the
  browser), OSC 52 clipboard writes (reads get an empty answer), shell titles
  and directories in the tab name, a bell mark on a tab out of sight, and
  OSC 9/777 desktop notifications (at most one a second per tab) while the
  tab is out of sight. Notifications reuse the chat path: the notify payload
  and its click route carry `surface: true`, main skips the chat lookup for
  them, and the renderer opens the tab. Output that the server replays on
  reconnect does not repeat bells, notifications or clipboard writes, and the
  terminal does not answer the queries in it (device attributes, cursor
  position, mode and color reports), which used to arrive at the shell as
  typed text. Queries that end the replay are still answered: a shell that
  has just started, such as fish 4, may be waiting on them. A file dropped
  on a terminal types its quoted path when the server runs on this computer,
  quoted so that fish, bash and zsh all read it as one word; uploads belong to
  chats, so a remote server shows a message instead.
- Settings → Terminal: font family and size, cursor shape and blink, Option
  as Meta, copy on select, scrollback (10,000 lines by default), screen reader
  support. Changes and theme switches apply to open tabs at once.
- A tab opens its terminal and shell the first time it is shown. Idle CPU,
  summed over the app's main, renderer and GPU processes (`ps` CPU time over
  30 s windows), with five terminal tabs on one server, one tab visible and
  the window in the background, both builds run with the same Electron
  binary: 0.1–0.6% of a core with xterm.js, 32–50% with ghostty-web, whose
  render loop never stopped.
- Checks: an isolated server and app drove the keys, IME, clipboard, mouse,
  links, find, settings and replay cases with real keystrokes or CDP input
  and read the bytes at the shell. Not exercised: the press-and-hold accent
  popup (synthetic key events do not open it; committed text arrives once),
  Windows and Linux key bindings. Emoji ZWJ sequences, skin tones and flags
  draw as separate glyphs (the grapheme addon is still experimental).
  Availability: source.

## 2026-10-13 — Terminal tabs: clean replays, flow control, reliable input (server, desktop)

- A reattaching terminal no longer types stray answers into the shell: the
  server leaves a terminal query (cursor position, device attributes, colour
  queries and similar) out of the scrollback it replays once later output
  shows the program had its answer. Queries in the escape sequences that end
  the output stay, so a new shell still waiting for its startup probe gets an
  answer from the next terminal that attaches. Clipboard writes (OSC 52) are
  always left out, so a reconnect does not replace the clipboard again. The
  live stream is unchanged. This applies to every client.
- The replay keeps its history after one very long line, starts on a line,
  escape sequence or character boundary, and restores the modes of a running
  full-screen program (alternate screen, mouse, bracketed paste, cursor keys
  and others); such a program is asked to repaint. The server's `ready`
  message states the length of the replay frame that follows.
- Each terminal tab's shell has one active viewer, chosen as tmux chooses its
  "latest" client: the viewer that last typed or resized, or that attached
  without `passive=1`. Only the active viewer's size is applied to the pty.
  When it disconnects, the viewer that was active before it becomes active
  again and its size is applied. The desktop and Android attach with
  `passive=1`. The desktop sends its size when the user shows the tab in the
  focused window. A reconnect sends no size; the size in its attach request
  applies once the user types there. A Mac left on the tab therefore no longer
  takes the size back from the phone after a network drop.
- Every attached terminal answers a program's queries (cursor position,
  device attributes and similar), one in the background too, and maybe late.
  Answers never make a viewer active. The active viewer's answers reach the
  program. Another viewer's answer is held: it is dropped once the active
  viewer acknowledges the output sent before the answer arrived, and passed on
  once the active viewer has left or is unresponsive, that is, behind with its
  acknowledgements not advancing for 1 s. For the same output only one other
  viewer's answers are passed on. An active viewer that does not acknowledge
  output (an older client) keeps only its own answers. Focus reports (focus in
  and out, which vim asks for) from any viewer reach the program.
- Measured with an isolated server and scripted viewers that answer and
  acknowledge like the desktop and Android tabs, with a program in the tab
  counting the answers it got: after a spinner printing every 100 ms, one
  answer (two before); with the active viewer on a 20 KiB/s link and 100 KiB of
  output before the query, one answer, the active viewer's after 5.1 s (before,
  also the other viewer's after 1.0 s); with the active viewer asleep and two
  other viewers, one answer after 1.0 s. Through a hub with fish, when the
  viewer that typed fell asleep, the next command ran 0.03 s after Enter
  (10.07 s before: fish waited for an answer to its prompt query).
- The desktop acknowledges terminal output, and the server stops reading the
  shell while the active viewer is 128 KiB behind: Ctrl-C under a 120 KiB/s
  link now reaches the prompt in about 0.8 s instead of losing the connection
  after 35 s. Any other viewer that falls 128 KiB behind (a hidden tab on a slow
  link, a frozen phone, a sleeping laptop) no longer pauses the shell: it stops
  getting live output, and once it has acknowledged everything sent it gets a
  `resync` message with a new replay, then live output again. With a second
  viewer that stopped reading during a flood, Ctrl-C on the active viewer took
  0.8 s at 120 KiB/s (20.4 s before), and the woken viewer's output after its
  resync matched the active viewer's byte for byte. The desktop acknowledges
  the rest of a batch at most 200 ms after its first byte, which the resync
  needs. A viewer whose acknowledgements stop for 30 s is disconnected and
  reconnects; one still receiving a replay gets one second more per 8 KiB of
  it. Mobile builds older than this release do not acknowledge and keep the
  previous behaviour.
- Input waits for a busy program instead of closing the connection: a
  1,100,000-byte paste sent as one frame arrives whole (the regression test
  uses 1,200,000 bytes). Keys typed while a terminal reconnects are sent in
  order once it is back; answers to the old connection's queries are dropped.
  The desktop sends input in frames of at most 64 KiB. The reconnect queue and
  the frame limit apply to chat (tmux) terminals too.
- Checks: server tests with real ptys and desktop unit tests, each failing
  without the change; measurements through an isolated hub and remote with a
  throttled link, and the built desktop app (isolated profile) driving a
  terminal tab. Availability: source; a remote needs a redeploy and the
  desktop a new package.

## 2026-10-13 — Hub ssh tunnels restart after every ssh exit, end their ProxyCommand processes, and stay off a local port another process took (server)

- Before: a tunnel learned that its ssh had exited when ssh's stderr
  closed. ssh's ProxyCommand children inherit that stderr, and a Sky
  websocket proxy can outlive a failed connect, so after a Sky proxy
  interruption the hub stopped restarting the tunnels of two cluster
  remotes. It reported them connected with no ssh running and left one
  proxy process per tunnel open to the Sky API.
- Separately, while another process listened on a remote's tunnel port and
  the tunnel was down, each ssh retry connected in full and then could not
  bind the port. The tunnel's last error read "Could not request local
  forwarding.", and the hub proxy sent requests with the remote's token to
  that process, whose 401 made the remote look like it refused the hub.
- Now the supervisor checks ssh's exit status once a second instead of
  waiting for stderr to close. Each ssh runs in a session of its own, whose
  process group holds its ProxyCommand children. After ssh exits, the hub
  gives those children up to 5 s to exit by themselves (a killed AWS SSM
  plugin leaves its session on the host for about 20 minutes, and the
  tunnel's remote port stays taken with it), then kills the group; when the
  tunnel or the hub stops, it kills the group at once. The one-shot ssh
  commands (the git rewrite, the remote revive, and a deploy's steps and
  upload) read ssh's output until it closes. A ProxyCommand child that
  outlives ssh kept that output open until their timeouts (the git rewrite
  waited 120 s). Their group is now killed when they finish, and also 5 s
  after ssh exits, which ends the read. A small helper
  process kills the groups of all these ssh processes that are still
  running once the hub has exited: a SIGKILLed hub runs no shutdown, and
  launchd ends only the hub's own process group. Every tunnel ssh start is
  logged with its pid, and the reason a tunnel cannot start ssh is logged
  when it changes.
- Before each start, a remote's tunnel binds its local port as ssh would.
  While another process holds the port, ssh is not started and the tunnel
  reports `could not start ssh: local port N: Address already in use`.
  From the moment a tunnel's ssh exits until the next ssh starts, the hub
  sends no request with the remote's token to its port: proxied HTTP gets
  502 `remote_unreachable` with the tunnel status, WebSockets are refused,
  and health probes, CLI updates and cross-server mail see the remote as
  unreachable. Once the port is free, the next retry (at most 10 s later)
  takes it.
- Limits: the tunnel status changes within 1 s of ssh's exit, or within
  6 s when a ProxyCommand child outlives ssh. A process that takes the port
  while a new ssh is still connecting gets requests until that ssh fails to
  bind and exits.
- Unit tests: five new tests fail on the previous code and pass now: an
  ssh that exits while a child holds its stderr (its port is refused before
  the status changes), hub shutdown ending every tunnel's children, a
  SIGKILLed hub process leaving no tunnel ssh or child, the four one-shot
  commands ending about 6 s after such an ssh exit instead of when the
  child exits (30 s) and leaving no child, and a port held by another
  process.
- On isolated hubs against a real cluster remote: with the tunnel's Sky
  proxy process paused (SIGSTOP) and its outer and inner ssh processes
  killed, the previous code still reported the tunnel connected with no ssh
  45 s later, until the proxy process was killed; the new code saw the exit
  within 1 s, killed the proxy process and restarted the tunnel after the
  2 s backoff. With the tunnel's port held by another process for 48 s,
  that process received no request and one log line named the cause;
  freeing the port started ssh 7 s later, and the hub proxy reached the
  remote 22 s later. Graceful hub shutdowns ended all tunnel ssh and Sky
  proxy processes, and 0.3 s after a SIGKILL of the hub none of its 12
  tunnel ssh and Sky proxy processes, nor the helper, was running. The
  deploy step and upload code, run over the real route with `echo`, a 1 MB
  upload to a temporary path and its removal, returned within 0.01 s of
  ssh's exit as on the previous code and left no Sky proxy process. Not
  exercised: the 5 s wait against a real AWS SSM session, the git rewrite
  and remote revive on a real remote (they use the same process-group
  handling as the deploy steps; the unit test covers them), a full deploy,
  and a child that leaves ssh's process group. The running hub gets the fix
  when it restarts.

## 2026-10-12 — A fresh desktop attaches to the AgentsServer already running on this Mac (desktop)

- Before: on first launch the desktop read one token file, the default
  install's `~/.config/agents-server/env`, and stored its token without
  checking it. A Mac whose server kept its token elsewhere (a named instance,
  a hub-deployed server, a source checkout's LaunchAgent) opened the guided
  install titled "No local AgentsServer detected on 127.0.0.1:7850",
  although a server answered there.
- Now, when 127.0.0.1:7850 answers 401 and the local profile has no token,
  the desktop tries the tokens in `~/.config/agents-server/env`, then
  `~/.config/agents-server-instances/<name>/env` by name, then a
  hub-deployed server's `~/.agentsdock-server/env`, then the source
  checkout LaunchAgent's env file (`AGENTS_SERVER_CONFIG_DIR`, when set,
  replaces the list). It keeps the first one the server accepts on a health
  check, then opens on the server's chats and lists its remote servers in
  the switcher, as before. A server that needs no token is used without one.
- A server that answers but accepts none of those tokens gets a token prompt
  in place of the install: it names the files searched and checks a pasted
  token with the server before storing it. With nothing listening on 7850
  the guided install opens, now also when a token file exists: the desktop
  attaches once the server answers, on Retry or at the next poll (30 s).
  Profiles that already hold a token are not changed.
- Checks: unit tests for the search order, the attach decision (token
  accepted, none accepted, nothing listening, a profile with a stored token,
  a pasted token) and the token prompt. In the built app with a fresh user
  data directory: against the running hub it opened on the hub's chat list
  within 3 s of launch (1.1 s and 2.9 s in two runs), with its remotes in
  the switcher and no dialog; the token was adopted 0.2 s after the window
  opened, before the window had loaded. With
  the app pointed at an isolated server: a token in the configured
  directory attached; with no matching token file the prompt listed the
  searched files, rejected a wrong token without storing it and connected
  with the right one; nothing listening opened the guided install; a server
  without a token attached. Not exercised: a real named instance,
  hub-deployed server or source-checkout LaunchAgent with its own token
  (unit tests only), and a slow server, during which the onboarding dialog
  can show briefly before the attach finishes.

## 2026-10-12 — Code references open in Zed when Zed has their project open (desktop, Canvas runtime)

- A click on a code reference opens the file in Zed at its line and column
  when a workspace Zed has open on the chat's machine contains the file, and
  in the AgentsDock editor otherwise, as before. Zed opens the file inside
  that workspace; it creates no new one. This covers inline
  `path:line[:column]` spans and Markdown or `file://` links in chat
  messages, the side chat and Canvas comment threads, and links, inline code
  and `openFile` actions in Canvas reports. A relative reference is resolved
  as the editor resolves it; one with several matches opens the editor's
  picker.
- Zed has no command that lists its open workspaces, so the desktop reads
  Zed's state database read-only and lists the folders of the workspaces
  marked with Zed's current session, while a Zed process runs. A remote chat
  matches a Zed workspace on the SSH alias or host that Open in Zed uses for
  that server; a server without an SSH host counts as this Mac only on a
  loopback address. If Zed cannot open the file, the editor does and the
  error is shown.
- Side chat answers now get the chat's links: file references open as above,
  web links as in the chat. A Canvas link that is not a web address now
  reaches the desktop as written (the page used to resolve it against its own
  URL), and `openFile` keeps its line. Canvas Markdown renders inline code
  that names a file with a directory or a line (`src/app.ts`, `app.ts:12`) as
  a link only when the desktop's Canvas bridge says it opens them; Android
  and older desktops show it as code, as before.
- Not covered: the Edited files card and the diff and review file lists (they
  open the diff view), terminal output (no link detection), Team messages (no
  chat to resolve against), Android (no Zed).
- Checks: unit tests for the Zed target with line and column, the database
  lookup (open, closed and previous-session workspaces; alias,
  `user@host:port` and dev-container connections; Zed not running; an
  unreadable database), the routing rule, the Canvas bridge and the Canvas
  Markdown links. In the built app against an isolated server, with the
  chat's directory open in Zed: inline, linked and bare-name references, a
  side chat answer and three Canvas references opened in that workspace at
  the expected line and column; an ambiguous name opened the editor's picker
  and a file outside every Zed workspace opened in the editor. On a hub
  remote whose SSH alias the hub keeps: with nothing open in Zed on that
  machine the reference opened in the editor at its line; with a Zed
  workspace open there it opened in that workspace at 30:5, and the alias
  file was not rewritten. Not exercised: a remote reached through the
  desktop's own port-tunnel alias, Linux and Windows, Zed Preview (its
  database is not read). Availability: desktop package; the Canvas Markdown
  part reaches a server with its next update.

## 2026-10-12 — A remote in a cluster home runs with that home as HOME (server)

- Observed on an `oci@` pod: the server's HOME was the container's own `/root`,
  so the Claude Code and Codex CLIs it installed, and their logins, sat on the
  container's disk and would be lost with the container. The install itself was
  in the configured persistent cluster home. The deploy probe used the
  install's parent as HOME only once it held a Claude or Codex login, and a
  fresh cluster home holds none.
- A deploy or redeploy whose install sits directly in the hub's configured
  cluster home (`AGENTSDOCK_OCI_HOME`, `AGENTSDOCK_OSMO_HOME`) now always
  passes that home to the bootstrap. When a deploy chooses the install's
  parent as HOME for an existing install, the bootstrap rewrites the env
  file's `HOME`, the `.local/bin` entries of its `PATH`, and
  `AGENTSDOCK_AGENT_CWD` when it still named the old home; a shared home then
  also gets the per-install Codex SQLite state, as a fresh install does. This
  applies to any install whose parent the probe picks, not only cluster ones.
  The rewrite never moves HOME back to the machine's own `~`, and an attach
  leaves the owning hub's HOME unchanged.
- Checks: the bootstrap env test runs the real script for a container-home
  install, an attach, deploys into the cluster home and back, and a
  user-chosen working directory; the deploy test checks the HOME handed to
  the bootstrap for deploy and attach; both fail without the change. The remote
  server suites pass. Not exercised: a real deploy into a fresh pod; the
  affected pod was corrected by hand with the same env changes. Availability:
  server source; a remote picks it up on its next redeploy.

## 2026-10-12 — Desktop package 123 and Android build 67 (local package and APK)

- Package the entry recorded since package 122: the chat timeline recovers
  when its virtual list leaves the viewport empty (desktop). Android has no
  change since build 66; both numbers move so the pair stays matched.
- The pkg is unsigned like every local package, built with the fuses
  re-signing flag and reports CFBundleVersion 123; the APK is signed with the
  project debug keystore (SHA-256 fac61745…) and reports versionCode 67.
  Checks run before packaging: both type checks; the desktop unit suite
  (remaining failures are the known stale scheduled-job card tests and the
  two sqlite bundling failures); the Android contract suite and the version
  pins. Not exercised: installing on a phone or Mac. Availability: local
  package and APK.

## 2026-10-12 — The chat timeline recovers when its virtual list leaves the viewport empty (desktop)

- Reported on a long Codex chat: scrolling to the end landed in a large empty
  area below the last visible text, and the jump-to-latest arrow stayed up.
  The screenshot showed the first activity segment of a running turn, closed
  after an incoming agent message split the turn's activity, with its
  commentary paragraphs ending a third of the way down the viewport and
  nothing drawn below; the rows appended after it (the message, the next
  segments) were never mounted, and the scroller still held their estimated
  height, so the jump-to-latest arrow stayed up. A saved reading position
  from an earlier chat recorded the opposite case: the first rendered row
  started several thousand pixels below the viewport top. In both states the
  virtual list (react-virtuoso) had stopped tracking the viewport and did not
  recover on its own. Replaying the chat's full event stream into the real
  renderer, with the reader's scroll, leave, return and expand actions
  interleaved, at normal speed and under CPU throttling, and twenty minutes
  of randomized reader actions on the live chat, all converged within a
  frame, so the trigger is still unidentified.
- The timeline now checks, whenever it captures the reading position (after
  rows change and when scrolling stops), whether the rendered rows end at
  least 64px above the viewport bottom while the list still reserves space
  for unmounted rows below them, or start that far below the viewport top
  while it reserves space for rows above. A gap that survives a 300ms
  re-check remounts the virtual list at the current anchor (the same path a
  replaced history uses), which re-measures every row; the main-process log
  records the scroll metrics, the reserved space and the last rows under
  `virtual list left the viewport uncovered; remounting` so the next
  occurrence carries its own evidence. At most three remounts per opened
  chat. The list's initial positioning pass, a chat shorter than the
  viewport, the history header and the footer at the real end are not gaps.
- Verified: unit tests for the gap predicate (the recorded field state, its
  mirror, a covered viewport, the footer at the end, a short chat, the
  history header); the Timeline component and timeline helper test files;
  type check; and in the built app against the real chat, with the virtual
  list's scroll tracking frozen so it keeps its rows while the viewport
  moves: scrolling up into reserved space (rows 1231px below the viewport
  top) and scrolling down into it (rows ending 1117px above the viewport
  bottom with 2095px still reserved) were each detected and the list was
  remounted within half a second, rows covering the viewport again and the
  log line recorded. Not exercised: the original trigger, which did not
  reproduce.

## 2026-10-11 — Remote deploys ask uv for a Python the lock has wheels for, and a failed install step shows its output (server)

- Deploying to a fresh host failed in "Preparing the Python runtime (uv sync)"
  (seen on an aarch64 AWS host with only Python 3.10 and no compiler): the uv
  the bootstrap had just installed picked the newest managed CPython, 3.15,
  for which the locked pydantic-core, cffi and rpds-py ship no wheels, so it
  built them from source and failed for want of a C compiler. The hub's remote
  bootstrap and `install.sh` now ask uv for a Python below 3.15, the newest
  CPython the locked compiled packages have wheels for; the bound moves with
  `uv.lock`, which is unchanged. Verified on that host in a scratch copy: the
  previous command fails the same way, the bounded one syncs on CPython 3.14
  and the server modules import. Not exercised: the `install.sh` path.
  Availability: server source. The hub reads the bootstrap from its source
  directory at each deploy, so the bound applies to the next deploy from an
  updated checkout without a hub restart; `install.sh` reaches a host in the
  deploy tarball and applies to that host's own managed updates.
- The deploy job kept only the last line a failed step printed (uv's "hint:
  Build failures usually indicate…") in the Edit dialog, the Redeploy row and
  the job log. The last 200 lines of the failing step's own output (what
  follows the last "[AgentsDock setup]" line) now go into the job log, and the
  job error is the step's first error line ("error: Failed to build
  `<package>`") instead of the line it ends with. This runs in the hub, so it
  shows after a hub restart. Not exercised in the real app: a failed deploy
  through a hub running this change; a scripted-host test pins the log lines
  and the job error.

## 2026-10-11 — Desktop package 122 and Android build 66 (local package and APK)

- Package the entries recorded since package 121 and Android build 65: `ssh
  <name>` aliases for hub remotes and the eye toggle that hides a remote
  from the server lists; `Create new agent` on Android with a choice of
  agent; every displayed chat title following the chat's current name;
  agents naming chats with `chats title`. The server parts of those entries
  (hub-written aliases, the hidden flag, standing delegation, chat titling)
  need a restarted hub; the pkg bundles no server code.
- The pkg is unsigned like every local package, built with the fuses
  re-signing flag and reports CFBundleVersion 122; the APK is signed with the
  project debug keystore (SHA-256 fac61745…) and reports versionCode 66.
  Checks run before packaging: both type checks; the desktop unit suite
  (five test files whose fixtures predated today's merges were corrected
  first; the remaining failures are the known stale scheduled-job card
  tests and the two sqlite bundling failures); the Android contract suite
  and the touched Android source tests; the version pins. Not exercised:
  installing on a phone or Mac. Availability: local package and APK.

## 2026-10-11 — Every displayed chat title follows the chat's current name (server + desktop + Android source)

- A chat's name appeared in many places that kept the title recorded when the
  event was written: the agent-mail cards ("To …" / "From …"), the grouped
  inbox row, the exchange participants, the queued agent-message row, the
  "Referenced chat" row of Outputs & sources, the conversation navigator's
  hover title, Android's composer chip shelf and scheduled-job chips. After a
  rename (by hand, by the title generator, or by an agent) those displays
  still showed the old name.
- Both apps now resolve every such display through one function per client,
  `liveChatTitle`, keyed by how the server names a chat: its session id on
  this server, or `<server identity>/<session id>` for a chat on another
  server under the hub (the mailbox sender key). A chat this server lists
  shows its current title from the chat list; a chat on another server shows
  the title from the hub's chat list when the composer has loaded it (the
  `@` picker and "Create new agent" do), kept in the store under its server
  identity and session id; otherwise the recorded title stays as the
  fallback. The inline `@Chat` chips, the sent-reference pills and the route
  cards, live since the previous entry, go through the same function.
- Bound on desktop: mail cards, inbox groups, legacy handoff cards, exchange
  participants and message legs, the queued agent-message sender, Outputs &
  sources "Referenced chat", the navigator popover, inline chips and pills.
  Bound on Android: mail cards, handoff cards, exchange participants, the
  queued agent-message sender, the composer chip shelf, scheduled-job route
  chips, Outputs & sources "Referenced chat", inline chips and pills. The
  server's timeline index now names the other chat on each message landmark
  (`counterpart_session_id`, `direction`), so the navigator can relabel
  landmarks outside the loaded window; the index rebuilds once (projection
  version 9). Server-side parts take effect after the server is updated.
- Left as recorded text, on purpose: the composer's own typed `@Title` text
  and the desktop job-prompt mirror (they show what the user typed; the chip
  beside them is live), a composer chip for a chat on another server (it
  keeps the picked title until the message is sent), a pinned system row (a
  bookmark of the row's text at pin time), and an imported delivery's sender
  label (a label from the delivery wrapper with no chat id). A chat on another server whose title
  changes after the hub chat list was loaded shows the recorded title until
  the picker loads the list again.
- Verification. Unit: the resolver (both clients), the chip title rules, the
  navigator landmark title, the mail-card and inbox-group components, the
  composer queue rows, Outputs & sources, and the server index test extended
  with the new landmark fields; expectations that pinned the recorded title
  now expect the current one. Real apps on one isolated server (desktop
  build and Android sideload from this source, Claude as the sending agent):
  a real `@Target` turn sent agent mail; renaming the target through the API
  changed the open desktop timeline's "To Target one" card to "To Target
  renamed" within 10 s with no reload, the Outputs & sources row and the
  navigator popover with it, and the open Android timeline's "Sent to
  Target one" card and `@Target one` chip followed; renaming the sender
  changed the target chat's inbox group "Sender one · 1 message" and its
  route card on desktop. Not exercised on a device: the queued agent-message
  row (unit-tested) and a chat on another server (unit-tested resolver path).

## 2026-10-11 — Agents name chats after the task: `chats title` (server source)

- A chat created for a handoff was named after the first words of the
  message, and nothing could change that but a manual rename. The chats
  helper gets a `title` command: `chats title "<title>"` names the run's own
  chat, and `chats title --route <route_id> "<title>"` names a chat the run
  holds an instruction route to, such as the chat the composer created for its
  handoff. The server stores the title with provenance `agent`: generated and
  provider titles never replace it; a user's rename still does. Titles are one
  line of at most 120 characters; control characters and a leading `@` are
  dropped. A route to a chat on another server is refused until the hub relays
  title changes.
- The agent-facing guidance (the provider-tool description, the provider
  actions prelude, and the wake prompt a chat gets for unread peer mail) names
  the command and recommends keeping the title current for a chat the agent
  created or works in: set it as soon as the task is clear and update it when
  the work's focus changes, rather than leaving a stale title for long. Both
  clients already show a chat's current title in the sidebar and in sent
  `@Chat` chips, so no client change is needed.
- Verification. Unit: chats helper tests (payload, bounds), agent route tests
  (own chat, routed chat, refusals: reply-only route, unknown route, malformed
  id, another server, empty title, a run without the grant, a chat without
  routes; automatic titles stay off an agent title), the goal-resume and
  prompt-size tests, the mailbox-wake tests. Real app: an isolated server with
  a Claude chat that created a new agent and named both chats through the
  helper; the desktop and Android sidebars showed the new titles, and the
  named chat kept its title through a later Claude turn. Not exercised: titles
  across servers (refused by design), iOS. Availability: server source; a
  remote takes it after a redeploy.

## 2026-10-11 — `Create new agent` can choose the agent (desktop + Android source)

- The `Create new agent` dialog (desktop) and sheet (Android) get an `Agent`
  row. Until now the new chat always ran on the backend of the chat it was
  created from, so a Codex chat could not hand a task to a new Claude chat.
  The row lists the backends that both start chats on this server and
  receive `@Chat` handoffs, and defaults to the current chat's backend. The
  model and reasoning effort lists follow the chosen backend's catalog: the
  current chat's own backend keeps inheriting its model and effort, another
  backend starts from that backend's server defaults. The description names
  the chosen backend. A custom Codex endpoint carries over to a new Codex chat
  only.
- The picker row now appears whenever at least one such backend exists, not
  only when the current chat's own backend receives handoffs: a Cursor chat
  can create a Claude or Codex agent.
- A draft saved before this change names no backend; it is kept and falls
  back to the current chat's backend on send.
- Verification. Unit: desktop composer tests (agent row default, a Codex chat
  creating a Claude agent with Claude's models and server defaults, a Cursor
  chat now offered the row), desktop and Android reference-helper tests
  (stored backend kept, old draft shape accepted, unknown backend refused),
  locale
  tests, both type checks. Real app: both apps against an isolated
  token-backed server; from a Codex chat each app created a new agent with
  `Agent` set to Claude, model `opus` and effort `high`; the server created a
  Claude chat with those values in the current chat's folder and working
  directory,
  the source turn referenced it, and the new Claude chat woke on the handoff
  (on the desktop it answered the task). Not exercised: iOS, another server as
  the target (path unchanged), a custom Codex endpoint as the source chat.
  Availability: desktop and Android source.
## 2026-10-11 — `ssh <name>` reaches every hub remote, and a remote can be hidden from the server lists (server + desktop + Android source)

- `ssh <server name>` from the hub's machine worked only for remotes whose
  desktop profile had Forward SSH on, never for an `osmo@` workflow or an
  `aws@` cluster, and Open in Zed rewrote the alias in a form that worked only
  while the app ran.
- The hub now keeps one alias file per remote, `~/.agentsdock/ssh/<remote
  name>` (the directory Forward SSH uses, included first from
  `~/.ssh/config`), written from the route its own main tunnel resolves on
  every connect: an `osmo@` workflow as root through `osmo workflow exec`;
  an `oci@` or `aws@` cluster as Sky's entry, its ProxyCommand run through the
  hub's `remote_servers.py proxy-command`, which sets Sky's CA bundle and, for
  `aws@`, relays a new STS session when the saved one is near its end (AWS
  keys exported in the calling shell are dropped so they cannot win over
  it); a plain host as its `ssh -G` options. A block is written only after
  `ssh -F <block> -G` reads it back, since the Include comes first and an
  unreadable block would stop every ssh on the machine. A rename moves the
  file, removing the remote removes it. No alias is written for a remote
  named like a host the hub dials (that name already reaches it, and an
  alias would take over the hub's own connections; the hub also removes its
  alias of that name before dialing a new host), for a name that cannot be a
  host alias (such as the default `osmo@<workflow>`; the hub logs it) or that
  two remotes share, or over another server's file of that name. Only a hub
  on the default state directory (`~/.agentsdock`) writes aliases; an
  isolated instance does not.
- One owner per file: the hub's alias files begin with a hub marker, and the
  desktop never rewrites or removes such a file (Forward SSH and Open in Zed
  leave it alone). Open in Zed reaches a remote whose alias the hub keeps
  for that same SSH host through that alias, without a tunnel of its own, so
  it also works after the app quits; a profile whose name is the hub's alias
  for another remote is refused with the reason instead of opening the wrong
  server. With a hub from before this change nothing differs.
- Each hub remote has a `hidden` flag on the hub (`PATCH
  /api/admin/remote-servers/<id>` with `{"hidden": …}`, listed per server
  and as `remote_servers_v1.hidden` in health). Settings → Server gains an
  eye / eye-off button on every hub remote, and a hidden row shows a
  "Hidden" tag. The server switcher, its ⇧⌥-digit keys, next/previous
  server and the Team Network server picker leave hidden remotes out unless
  one is in use; the hub's chat list behind the `@` picker and "Create new
  agent" marks hidden remotes and both apps leave them out, while a client
  on a hidden remote still finds itself there. Nothing else changes:
  tunnels, ssh alias, chats, pairs, mail and jobs keep running. A hub too
  old for the flag ignores it, and the apps say so. Android mirrors the
  flag, its server picker skips hidden remotes, and Manage Servers shows the
  tag and a Hide/Show tool.
- Verification. Unit: server (alias block per notation and ssh's own parse
  of it, the Include added once, removal of hub-written files only, the main
  tunnel writing, renaming and removing the alias, a block ssh cannot read
  refused, shared names, another server's file and a newly dialed host, the
  proxy-command helper end to end, exported AWS keys, hiding in place, the
  chat list's hidden mark), desktop (file ownership, Zed through the hub
  alias and refused for another remote's, mirroring and reconcile trigger,
  the old-hub error, the eye button, the switcher list, the `@` picker) and
  Android (mirroring, the hide action including an old hub, picker and
  Manage Servers; its `@` picker change is type-checked only). Real
  servers: for this machine's registered remotes (`osmo@`, `aws@` and plain
  hosts), aliases generated into a temporary directory connected with
  `ssh -o BatchMode=yes <alias> true` in 6–10 s, also from a minimal
  environment like a Dock-launched app; the plain host
  was skipped and connects through its own entry. With the AWS session made
  stale, the alias relayed a new one and connected (33 s). An isolated hub
  with a temporary HOME wrote the files itself within 6 s of starting, and
  its aliases connected; a rename, a hide and a removal through its API
  renamed, kept and removed the files, and hiding restarted no tunnel.
  Desktop: the worktree's built app, its hub address pointed at an isolated
  hub in the build output, driven with real mouse input over the debugging
  protocol: the eye hid and showed a remote on the hub, the switcher dropped
  and restored it, a change made on the hub directly (as from another device)
  reached the app in 20–30 s, and a second use left no duplicates. Not
  exercised: the real hub on this code (it needs a restart), Open in Zed
  through a hub alias in Zed itself, and the Android app (source and tests
  only).
- Availability: source only. The server part takes effect when the hub
  restarts (the aliases appear as its tunnels connect); remotes need no
  redeploy. The desktop and Android parts need new packages.

## 2026-10-11 — A sent `@Chat` chip names its chat by the current title (desktop + Android source)

- A sent message showed the name a chat had when the message was sent: after
  `Create new agent` every history chip read `@New agent`, and a renamed chat
  kept its old name in older messages. The chip now reads the chat's current
  title whenever this server's chat list has both chats; the stored reference
  is unchanged and keeps naming the chat by id. The route card under the
  message and the read-only reference list follow the same rule. A chip for a
  chat on another server keeps its sent text: a chat paired through the hub
  leaves no reference on the turn (the chip is plain text in history), and a
  secure-peer route never reveals its chat.
- Same change: the new chat's derived title no longer ends in a space when the
  72-character cut lands after one.
- Verification. Unit: desktop reference-helper and Markdown renderer tests
  (current title shown; sent title kept for a remote chat, an unknown chat, a
  blank title and another server's list), the Android inline-reference test,
  both type checks. Real app: both apps against the isolated server of the
  Android entry below; renaming the created chat through the API changed the
  chip in the open source chat on the desktop and on the emulator as soon as
  the chat list carried the new name, without a reload. Not exercised: iOS.
  Availability: desktop and Android source.

## 2026-10-11 — `Create new agent` in the `@` picker on Android (Android source)

- The Android composer's `@` picker gets the desktop's fixed `Create new
  agent` row (first while the search is empty, ranked by its label otherwise;
  shown when the server offers `@Chat` route hints and this chat's backend is
  a handoff target). Choosing it closes the picker and opens a sheet with the
  server, folder, model and reasoning effort, preset from the current chat; the
  sheet's confirm inserts the `@New agent` chip (`@New agent · <server>` for
  another server). Other servers are offered only when the hub's chat list
  says it creates chats.
- On send the composer creates the chat before the turn starts, named after
  the task's first words: on the same server through the ordinary chat
  creation call with this chat's working directory, on another server through
  the hub's `POST /api/cross-server/chats`, then stores the chip as a
  reference to the created chat, so the turn grants its route or the hub
  pairs it under the chip's label (`target_label`) as the desktop does, and a
  failed send keeps the created chat's chip. One new agent per message. No
  server change.
- Verification. Unit: the Android reference-helper test (insert, validate,
  one per message, remote tag, rejection cases) and the type check. Real app:
  the worktree's bundle in the sideload APK on an Android emulator, against an
  isolated token-backed server on the development machine with real Claude
  turns. Exercised:
  the picker row, the sheet with its folder, model and reasoning lists preset
  from the chat, the `@New agent · Created when sent` chip, chat creation in
  the same folder and directory named after the task's first words, the turn's
  reference to the created chat, and the route created on both chats. Not
  exercised: another server (the isolated server has no hub remotes),
  Codex-backed chats, iOS, and the failure paths; in both runs the source agent
  answered the task itself instead of handing it over, so the new chat's first
  turn was not observed on the device. Availability: Android source.

## 2026-10-11 — A chat paired by the user's `@` stays delegated in later turns (server source)

- An agent could message a chat the user had `@`-mentioned earlier, but the
  message carried the user's instruction (`user_delegation`) only when the
  current turn named that chat again. The receiving agent treats mail without
  it as peer content, so a task handed on in a later turn was declined until
  the user repeated the `@`. A pair exists only because the user picked one
  of its two chats in the composer, so it now delegates on every later user
  turn, from either side: each message the agent sends to the paired chat, on
  one server or across servers, attaches the user's instruction from that
  turn, and the receiving agent judges its scope. A turn without text, a
  guest's turn on a shared chat, a steer, a scheduled job or a mailbox-wake
  run still delegates nothing; a Canvas comment delegates the comment the
  user typed, not the prompt built around it. The receiving-side rule is
  unchanged. The
  cross-server chip-text match is removed; the pair itself shows the user
  chose the chat.
- Verification. Unit: a pair delegates in a chip-less user turn, a plain route
  does not, a non-user turn does not, and the cross-server rule. Real server:
  an isolated server with two Claude chats; the first turn's `@Beta` handoff
  and the second, chip-less turn's message both stored the user's instruction
  with action `route`, and Beta's reply from its mailbox wake stored none. Not
  exercised: mail between two servers, the desktop and Android apps, deployed
  servers. Availability: server source; a deployed hub applies it after a
  restart.

## 2026-10-11 — Desktop package 121 and Android build 65 (local package and APK)

- Package the entry recorded since package 120 and Android build 64: a
  turn's files show one entry per republished path, newest first (desktop
  and Android). That entry is Android's only change since build 64; both
  numbers move so the pair stays matched.
- The pkg is unsigned like every local package, built with the fuses
  re-signing flag and reports CFBundleVersion 121; the APK is signed with the
  project debug keystore (SHA-256 fac61745…) and reports versionCode 65.
  Checks run before packaging: both type checks, the desktop timeline,
  Markdown, media grid and locale tests, the Android contract and timeline
  tests, and the version pins. Not exercised: installing on a phone or Mac.
  Availability: local package and APK.

## 2026-10-11 — A turn's files show one entry per republished path, newest first (desktop + Android source)

- An agent that publishes the same file again as it grows (a transcript it
  keeps extending, a report it rewrites) filled the turn's "Files & media"
  with one tile per publish: seven tiles with the same title, the oldest four
  visible and the newest behind "Show 3 more". The agent-facing publish rule
  already said "republish updates from the same path; the outputs list keeps
  the newest per path", and the chat's Outputs panel did so; the turn's own
  file row did not.
- The timeline projection now keeps one entry per source path in a turn's
  output files, the newest publish, and orders the row newest first so the
  fresh copy is visible without "Show more". Files without a source path
  never collapse, and the user's own uploads are untouched. The
  collapse happens where the row is built, so the count, "Show more", preview
  navigation, pins and "Find in chat" all see the collapsed list, and a link
  in the answer that names the path opens the newest copy too (desktop). The
  earlier copies stay reachable through the files API.
- Order change (desktop): the row listed output files oldest first; it now
  lists them newest first. Android's grid already sorted them newest first,
  so nothing changes there. No server change.
- Verification. Unit: desktop and Android timeline tests (repeated path kept
  once as the newest with its count, pathless files and a same-path upload
  untouched, newest-first order) and the locale catalog test. Real app: the
  worktree's built desktop app
  against an isolated server on this Mac, driven over the debugging protocol;
  a real Claude turn published one file three times as it grew and a second
  file once. The turn's row showed two entries with the latest publish first,
  the republished file once at its final size, a count of 2 and no "Show
  more", while the files endpoint kept all four records. Not exercised: the
  Android app (source change and unit test only),
  deployed servers, and Codex-backed chats.
  Availability: desktop and Android source.

## 2026-10-11 — Desktop package 120 (local package)

- Package the desktop entries recorded since package 119: Open in Zed
  through the app's port tunnel, `Create new agent` in the `@` picker, and
  the `aws@<cluster>` host hint. Android has no change since build 64, so no
  APK is built. The server parts of those entries (the ssh-port tunnel
  exception, the hub's new-chat endpoint, the queued-edit pairing fix, CLI
  installs) need a restarted hub and redeployed remotes; the pkg bundles no
  server code.
- The pkg is unsigned like every local package, built with the fuses
  re-signing flag and reports CFBundleVersion 120. Checks run before
  packaging: the desktop type check and unit suite on the merged tree (two
  new Chinese strings used a term the terminology test forbids and were
  corrected first; the remaining failures are the known stale scheduled-job
  card tests, the two sqlite bundling failures and editor timeouts under
  load), plus the server and desktop tests of the merged tasks. Not
  exercised: installing on a Mac. Availability: local package.

## 2026-10-11 — Composer: `Create new agent` in the `@` picker hands a task to a new chat (desktop + server source)

- Handing a task to a new agent took several steps: create a chat, name it,
  move it to the right folder, pick its model, then go back and `@`-mention
  it. The `@` picker now has a fixed `Create new agent` entry (first while the
  query is empty; typing ranks it by its label like any chat). Choosing it
  opens a small dialog with the server, folder, model and reasoning effort,
  all preset from the current chat, and inserts an `@New agent` chip. The
  entry appears when the server offers `@Chat` route hints and lists this
  chat's backend as a handoff target, since the new chat inherits that backend.
- On send the composer creates the chat before the turn starts, named after
  the task's first words. On the same server it uses the ordinary chat
  creation call and the current chat's working directory; the turn then
  carries an ordinary chip for the created chat, so the route grant and the
  agent's handoff work exactly as for a picked chat, including the user's
  instruction attached to the mail. On another server under the hub, a new
  hub call creates the chat over the existing cross-server mail relay, and
  the composer then pairs it as it pairs a picked chat; the chat starts in
  that server's default directory. The dialog offers other servers only when
  the hub answers that it creates chats. One new agent per message.
- Naming across servers. The hub attaches the user's instruction to
  cross-server mail only when the chip text equals the paired chat's label and
  server tag. Pairing therefore takes the chip's title part as the label on
  the sending side (`New agent` for a new agent, the title the chip showed
  for a picked chat), so a retry after a failed send keeps the label, and an
  older pair with a chat on the same server goes back to that chat's real
  title so one label names one chat; the label also follows the chat's title
  once it writes back. The name itself is a plain title, not an automatic
  one: a chat whose first turn is a mailbox wake would otherwise be renamed
  by the provider's own title for that wake prompt (observed as "Unread peer
  mail inbox").
- Android: done the same day, see the entry above.
- Follow-up the same day: the dialog's Chinese labels for the effort choice
  used a term the locale catalog forbids; they now read "思考强度".
- Verification. Unit: desktop reference-helper and Composer tests for the
  picker entry, the dialog defaults, the created chat's request on the same
  server and through the hub, the sent references, and the entry withheld
  when the chat's backend cannot receive handoffs; server tests for the hub
  call (creation, pairing under the chip label, refusal of an unknown server)
  and the chat-list flag. Real app: the worktree's built desktop app against
  an isolated hub with a registered isolated remote on this Mac, driven over
  the debugging protocol with real Claude turns. Exercised: the picker entry,
  the dialog with the remote listed, the chip, chat creation in the same
  folder and directory, the source agent's handoff by mail, the new chat's
  mailbox wake and work (it wrote the requested file), the instruction
  attached to both mails (read from the mail ledger), and the same on the
  remote with the chosen folder, the hub pairing, and the remote agent's
  reply. Not exercised: deployed servers, Codex-backed chats, the Android
  app, and the failure paths (creation refused, link lost mid-send).
  Availability: desktop build and server source; same-server use works with
  any server that offers `@Chat` route hints, another server needs the hub
  redeployed.

## 2026-10-11 — Editing a queued message keeps the chat's `@Chat` pairs (server source)

- A follow-up sent while a turn with an `@Chat` chip is running stays queued
  (it cannot join that turn). When its text was edited before it ran, or
  Force Send ran it after an edit, the turn started with no chat routes:
  every `chats` helper call in it, `chats list` included, failed with 403
  "provider action was not authorized", although the chat held live `@Chat`
  pairs and the same follow-up without the edit would have received them all.
- Cause: a queued-message edit rebuilds the message's route snapshot and kept
  an issued route only when the edited text still carried that target's `@`
  chip. That rule predates permanent pairs; since pairs exist, admission has
  given every ordinary turn the chat's live pairs without a chip, and the edit
  path had not followed. An edit without chips therefore removed the pairs,
  and the started turn was issued no chat-route action.
- The edit now keeps the same set an ordinary turn keeps: the message's live
  pairs plus the edited text's exact `@` hints, each re-checked against the
  chat's current grants, so a revoked pair still does not return and no edit
  creates a grant. Scheduled jobs are unchanged (they never inherit
  source-chat grants), and a message sent from a turn whose text has no chip
  for the target still carries no user delegation.
- Verification. Unit: a chip-less edit of a queued message keeps the pair, a
  capability issued from that snapshot lists it through `chats list`, the
  scheduled-job projection stays empty, and a pair removed before a second
  edit is dropped; the test fails on the previous code. Real server: two
  isolated servers on this Mac, one from this branch and one from the
  unchanged main, each driven through the HTTP API with a real Claude chat:
  an `@Peer` turn (pair created), a second `@Peer` turn kept busy by a
  sleeping Bash command, a chip-less follow-up (queued), an edit of its text,
  then Force Send (the run-now endpoint). On main the started turn's own
  `chats list` returned 403
  "provider action was not authorized"; on this branch it returned the Peer
  route, and the stored queue-edit and turn-start events carried the pair.
  Not exercised: the desktop composer's edit and Force Send controls (the
  server endpoints they call were driven directly), Codex chats, and a helper
  call from outside the provider process.
- Availability: server source; takes effect when the hub restarts, and on a
  remote after a redeploy. Installing the desktop app alone does not update a
  running server.
## 2026-10-11 — Open in Zed reaches every remote through the app's port tunnel (desktop + server source)

- Open in Zed failed on an `osmo@<workflow>` remote with "An osmo@ workflow is
  reached through `osmo workflow exec`; it has no plain SSH host": the alias
  AgentsDock wrote for a remote copied the host's own ssh entry (`ssh -G`), and
  an OSMO workflow has none. The same copy made Zed depend on the Sky CA
  environment for Kubernetes clusters and did not strip `aws@`.
- One route now serves every remote kind. Open in Zed asks the chat's server
  for a port tunnel to its own sshd (port 22, through the hub proxy for a hub
  remote), writes the alias as `HostName 127.0.0.1`, `Port <local port>` with
  no host-key check (every server presents its own key on that one port), and
  launches `zed ssh://<alias>/<path>` as before. Who logs in and with which
  key still comes from the host's own ssh entry (`ssh -G`, with `oci@` and
  `aws@` stripped to Sky's alias); an `osmo@` workflow logs in as root with the
  default keys, as the hub does. A host whose entry puts sshd on another port
  keeps that entry, since the tunnel reaches port 22 only.
- The tunnel is kept apart from the chats' tunnels: it survives a profile
  switch and a chat's archive, is reused by every chat opened on that server
  (its connections name the chat opened last, which the server still admits),
  and closes with the app. While it is open, `ssh <alias>` from a terminal
  goes through it too; after the app quits, the alias points at the closed
  port until the next Open in Zed or profile change rewrites it.
- Server: a chat's tunnel may name port 22, the one port below the 1024 floor
  (the Forwarded Ports panel may name it as well), and `/api/health`
  advertises it as `port_forwarding_v1.ssh_port`. A desktop talking to a
  server without it keeps the previous alias route for Sky clusters and plain
  hosts and names the needed server update for an `osmo@` workflow.
- Verification. Test surface: an isolated desktop build and two isolated
  servers on this Mac (one from the branch, one from the previous source),
  driven through the real chat header button. Against the branch server, the
  alias carried the tunnel's loopback port and `User root` for an `osmo@`
  host, the server accepted the chat's tunnel to port 22, Zed launched and
  began ssh authentication, and `ssh <alias>` reached the Mac's own sshd
  banner through the tunnel; the login itself was refused by this Mac's sshd
  policy. A second click reused the tunnel; the listener survived a profile
  switch and served a new connection; archiving the chat made the server
  refuse the next connection and the desktop drop the listener; unarchiving
  and clicking again opened a new tunnel; quitting the app closed it. A plain
  host yielded the `ssh -G` user and key options. Against the previous server,
  an `osmo@` host showed the update message. Unit tests cover the port floor
  on the server, the manager and the client, the alias block, the non-22
  sshd exception, and the service's route choice including a reused tunnel
  after the first chat's archive. Not exercised: a real OSMO pod or Sky
  cluster through the tunnel (the deployed remotes were not redeployed), and
  the previous alias route for a non-`osmo@` host on an old server beyond its
  unit test. Availability: desktop and server source; a remote takes the
  server part after a redeploy.

## 2026-10-11 — "Update Claude Code" / "Update Codex" install a missing CLI (server source)

- On a server without the Codex CLI, Settings → server row → "Update Codex"
  ended with "The codex CLI is not installed on this server." The same held
  for Claude Code and for the CLI step of "Update & redeploy all".
- When the CLI is missing, the server now runs the product's official
  installer instead: `curl -fsSL https://claude.ai/install.sh | bash` for
  Claude Code and `curl -fsSL https://chatgpt.com/codex/install.sh |
  CODEX_NON_INTERACTIVE=1 sh` for Codex. Both put the CLI in `~/.local/bin`,
  which is on the PATH the server's chats use, and the CLI's own `update`
  maintains that install afterwards. The install runs under the same lock,
  10-minute limit and process-group stop as an update. A failed download, a
  failed installer, or a CLI that the chats still cannot find afterwards is
  reported as an error with the installer's last lines; a server without
  `curl` or `bash` answers which of them is missing, and a CLI configured as
  a path (`CLAUDE_BIN`, `CODEX_BIN`) that does not exist is reported, not
  installed elsewhere. The row shows the installer's own result line, and
  the update-all job log reports "installed Codex <version>".
- Verification. Test surface: an isolated server from the branch on this Mac
  with an empty home directory, called through the update endpoint and
  through the desktop app's Settings → server row menu. The real installers
  ran: Codex installed in 6 s, Claude Code in 13-15 s; the Runtimes panel
  moved from "Not installed" to "Sign-in required" with the installed
  version; a second click ran each CLI's own `update`; update-all on that
  isolated hub logged "installed Codex" and "installed Claude Code". The
  Codex and desktop runs used the branch before review, with `CODEX_BIN` and
  `CLAUDE_BIN` set to paths in the empty home directory. The final build
  refuses that configuration (checked: 404, nothing installed). Its Claude
  Code install was rerun with the plain `claude` name. Its Codex install is
  covered by unit tests only, because on this Mac a plain `codex` name
  resolves to an existing Homebrew install. Unit tests cover the installer
  commands through a fake `curl`, a failed download, an install the chats
  cannot find, the missing-tool answer, a configured path and the update
  lock. Not exercised: a Linux remote server, because the deployed servers
  run the previous release.
  Availability: server source; a remote takes it after a redeploy.

## 2026-10-11 — Remote servers on SkyPilot AWS clusters: `aws@<cluster>` (server source)

- Adding a remote server as `oci@<cluster>` for a SkyPilot cluster on AWS
  failed with "Sky has no ssh entry", although Sky had written one. An AWS
  cluster's entry reaches the head node through an AWS SSM ProxyCommand
  (`aws ssm start-session`), which needs AWS credentials; `oci@` recognised
  only the websocket-proxy entries of Kubernetes clusters, and the hub's
  machine holds no AWS keys.
- The new host notation `aws@<cluster>` resolves the cluster's Sky ssh entry
  (writing it with `sky status -u` when it is missing) and starts each ssh
  connection with the credentials of a one-hour STS session that the cluster
  mints with its own AWS keys. The hub obtains it by running a short
  `sky exec` job on the cluster in the cluster's workspace; the job prints the
  session only encrypted, with a random key that reaches the job as a Sky
  secret, and the hub keeps the decrypted session in
  `~/.aws/agentsdock-<cluster>.credentials` (mode 0600). A connection that
  starts within thirty minutes of the session's end triggers one new job,
  shared by all tunnels of the cluster; a job that failed is repeated after
  two minutes at the earliest, so a relay that keeps failing does not fill
  the cluster's job queue.
  `oci@` in front of an AWS cluster now answers "`<cluster>` is an AWS
  cluster; use `aws@<cluster>`", and the desktop's host hint lists the
  notation.
- Verification. Test surface: an isolated hub from the branch on this Mac,
  driven through the admin API the desktop calls (`POST
  /api/admin/remote-servers/deploy`, job polling, the `/api/remote/<id>`
  proxy), against a real 8-node AWS cluster. The relay took 31 s (the job
  itself 3 s); a deploy to an arm64 head node took 170 s and the proxied
  `/api/health` answered 200; after the session file was aged past the
  refresh point and the hub restarted, its five tunnels reconnected with one
  relay job; `aws@` with an unknown cluster failed in 6 s with "Sky has no AWS
  ssh entry". Focused unit tests cover the relay script through openssl, the
  refresh, the shared relay, cancellation and the two-minute limit. Not
  exercised: the desktop's Add server dialog with `aws@`, because the desktop
  deploys only through the hub at its default address, which was not
  restarted for this test.
- Limitations. An SSM session whose ssh client ended without closing the
  connection (a stopped hub, an ssh that exited on a failed reverse forward)
  stays open on the cluster until SSM's idle timeout, measured at about 20
  minutes on the tested cluster. While it does, the
  inference tunnel cannot bind its remote port again and retries, and each
  retry leaves another such session (about 22 MB each on the head node). The
  desktop's Forward SSH and Open in Zed do not support `aws@` hosts yet.
  Availability: source only.

## 2026-10-11 — Editing a message keeps the chat mail read before it (server source)

- A chat read a peer's mail in a mailbox wake turn. The user then sent a
  message, stopped it before Claude received it, and edited it. After the
  edit the agent answered that its inbox was empty: the mail was no longer
  in its conversation, and `chats inbox` lists only unread mail.
- Editing a message forks the provider conversation. For Claude the fork
  point is the transcript row before the edited message; a message that
  never reached Claude has no row, so the fork point falls back to the last
  completed turn. For Codex the fork point is always the last completed
  turn. That lookup skipped mailbox wake, cross-chat delivery and handoff
  digest turns, although they run in the chat's own provider session and
  the timeline keeps them, so the fork ended before such a turn whenever it
  was the last completed one before the edited message.
- An edit now counts those turns as completed turns, for Claude and Codex.
  Forking a running chat into a new chat still ends at the last ordinary
  turn, because the new chat does not copy those turns.
- Checks: two new edit tests (Claude and Codex) fail before the change; the
  edit, fork and related server test modules pass (342 tests). Replaying the
  incident's events and Claude transcript, main forks before the wake turn
  and the change forks at its reply. Real CLIs on isolated servers, main
  against the change, a peer mailing a code word: Claude over the HTTP API
  (Stop before the prompt reached Claude, then edit) and Codex over the HTTP
  API (edit the question asked after the wake turn); main answered that the
  inbox was empty (Claude) or "Unavailable" when asked for the code word
  (Codex), the change answered with the code word.
  The desktop app against both servers (send, Stop before Claude received
  the prompt, edit twice): main answered that the inbox was empty both
  times, the change answered with the code word both times; the mailbox
  kept one read message and no second wake turn ran. Not exercised:
  Android, and handoff digest or cross-chat delivery turns with a real CLI.
  Availability: server source; a remote takes it after a redeploy.

## 2026-10-11 — Desktop package 119 and Android build 64 (local package and APK)

- Package the entries recorded since package 118 and Android build 63: the
  side chat keeps its history across server switches and older history
  pages stay in memory; Android edits a hub remote as the desktop does;
  browser tabs load large pages through port tunnels in full; chat mail
  reaches chats on the hub's other servers with the fuzzy `@` picker. The
  server entries of the same period (browser-tab tunnels on their own hub
  connection, Import Chat on an unowned home, Stop keeping the answer to a
  queued message, the hub relaying cross-server mail) need a deployed
  server; the pkg bundles no server code.
- The pkg is unsigned like every local package, built with the fuses
  re-signing flag and reports CFBundleVersion 119; the APK is signed with the
  project debug keystore (SHA-256 fac61745…) and reports versionCode 64.
  Checks run before packaging: both type checks; the full server suite in
  eight shards, where one installer timing test failed under load and passed
  alone; the desktop unit suite, whose two scheduled-job card tests fail
  since the running-run-as-turn change and are corrected on a separate
  branch; the Android contract tests, the touched Android source tests and
  the version pins. Not exercised: installing on a phone or Mac.
  Availability: local package and APK.

## 2026-10-11 — Browser tabs load large pages through port tunnels in full (server and desktop source)

- A dashboard in a browser tab on a hub-proxied remote showed "Could not
  load …: -354" (ERR_CONTENT_LENGTH_MISMATCH) and never finished loading:
  each load ended 100-300 KB short of its Content-Length. Three causes, each
  measured:
  - uvicorn 0.51 closes the TCP connection immediately after the server's
    WebSocket close frame, and Node's WebSocket, which the desktop's port
    tunnels use, then drops the messages it has not processed yet. In a
    minimal uvicorn app sending 5 MB, 0 of 20 transfers arrived whole (close
    code 1006). From uvicorn 0.52.1 a server close waits for the client's
    close frame (at most 10 s), and the server now runs uvicorn 0.54. That
    release also changed send(): it waits while the write buffer is full,
    and it raises once the client has left. The server's event and terminal
    code assumes neither (2 s send timeouts, viewers served one after
    another, closes in cleanup paths after the client left), so send()
    keeps its 0.51 behavior. The close wait applies to every server
    WebSocket.
  - On the remote's normal close the desktop destroyed the local connection,
    which dropped bytes still queued for a slow reader. It now ends the
    connection after them; an ended connection still closes when its reader
    closes, and stopping the tunnel closes it if the reader never does.
  - The desktop closed a port tunnel once 4 MB waited for a slow local
    reader. A browser tab stops reading while it renders, and a second
    dashboard tab's loads failed on that bound. The WebSocket cannot pause the
    remote, so the bound for that direction is now 128 MB.
- Verified with new tests, each of which fails with its change reverted:
  the server keeps the connection open until the client's close frame
  (fails on uvicorn 0.51); a send does not wait for a client that stops
  reading, and a close after the client left returns (both fail with
  uvicorn 0.54's own protocol); a port tunnel delivers an 8 MB response that
  the remote closes right after the last byte to a slow reader, directly and
  through the browser proxy; a tunnel whose reader never reads or closes
  still stops; a connection whose uploads the bridge had paused frees its
  bridge once the reader closes. Desktop type check and the port tunnel,
  proxy, service, server-client, IPC and preload tests pass. Through an
  isolated hub on the same remote, Node's WebSocket received the 5.4 MB page
  whole in 6 of 6 fetches (unpatched hub: 1 of 3). A desktop build from this
  source with an isolated profile against that hub opened the dashboard tab
  and reloaded it three times: every load received exactly its
  Content-Length and finished without the -354 error, and the second
  dashboard tab finished loading. Source: 037ee919 (server) and the desktop
  commit after it.
- Limit: the 10 s wait starts when the close frame is queued. A client on a
  slow direct link that is still receiving more than 10 s of queued data
  then can lose the tail as before; a local hub's clients should not be
  affected, since they are on loopback.
- Not exercised: an installed desktop package, and the user's own hub and
  remotes (not restarted or redeployed).
- Availability: source. The hub and each remote need their server
  environment synced (`uv sync --frozen`) and a restart; the desktop changes
  ship with the next desktop package.

## 2026-10-11 — Import Chat works on a server whose home directory it does not own (server source)

- On OSMO-hosted remotes the server runs as root with its home directory on
  a shared filesystem owned by another user and writable by all. There,
  Import Chat showed "Cannot verify chats already used by other local server
  instances" instead of the local history list. Resume by session ID failed
  with "Local history import is busy or unavailable". Before listing or
  importing, the server reads the session indexes of other server instances
  installed under the same home. Its path check rejects any directory under
  that home that another user owns or anyone can write, so it failed before
  it found that no such instance existed.
- When none of the paths that installed instances are discovered from exists
  (not even a dangling link), the server now has no other indexes to read. In
  that case it serializes imports within its own process and creates nothing
  under the home directory. When any installed instance exists, the existing
  checks apply unchanged, and an unsafe path still fails closed.
- Verified with the cross-instance import tests (new cases: a world-writable
  `.config` without instances lists, resumes and locks without creating files;
  with a registered instance or a planted link it still fails closed) and the
  related import and installer tests. Ran the changed modules against the
  real remote filesystem without touching the running server: empty
  ownership set, nested import rejected, nothing created. In the desktop app
  against two isolated servers sharing a home whose `.config` is mode 777:
  the main-branch server showed the reported error in Import Chat and
  refused Resume by session ID; the fixed server listed the chat, imported it
  through the dialog, and resumed a second one by ID.
- Availability: server source; a remote takes it after a redeploy.

## 2026-10-11 — Browser-tab port tunnels get their own hub connection to a remote (server source)

- A hub reaches each remote over separate ssh connections: main (API),
  stream (live events), bulk (file bodies) and, when configured, inference.
  Port tunnels for browser tabs (dashboards and web apps on the remote) rode
  on main. A dashboard page pulls megabytes at once, and ssh lets up to 2 MB
  per channel queue ahead of everything else on its connection, so the chats'
  requests waited behind each page load. On an OSMO-hosted remote reached
  through `osmo workflow exec --raw`, the OSMO router also closes a websocket
  whose keepalive pong waits 20 s, which ended the whole main tunnel
  ("client_loop: send disconnect: Broken pipe"). Port tunnels now take a
  fourth connection per remote ("surface", compressed like main and stream).
  A burst can still close that connection on a slow link; the hub reconnects
  it and only the browser tabs reload. Terminals stay on main.
- Measured on an OSMO-hosted remote through an isolated hub: ten rounds of
  four abrupt 5 MB dashboard loads while `/api/health` went through the main
  tunnel every 2 s. Main-branch hub: 21 polls, median 0.70 s, max 12.91 s.
  With the split: 26 polls, median 0.77 s, max 1.01 s. No tunnel restarted
  in either run. With two independent ssh connections under the same load,
  the loaded connection's websocket ping round trip reached 23.7 s while the
  other stayed at 1.1 s, so the queue belongs to the connection, not the link.
- Verified with the remote server tests (new routing case: port tunnels take
  the surface tunnel, terminals and event streams do not; tunnel creation,
  ports, compression and removal include it) and in the installed desktop
  app (build 118) with an isolated profile against an isolated hub running
  this source: opened a remote's dashboard tab with a mouse click and
  reloaded it; the page rendered, and per-tunnel byte counters put the
  reload's ~1.1 MB (compressed) on the surface tunnel and 91 KB of chat
  traffic on main. The dashboard tab's "Could not load …: -354" notice also
  appears with the main-branch hub; it is not caused by this change.
- Availability: server source; takes effect when the hub restarts. Remote
  servers need no redeploy.

## 2026-10-11 — Mobile edits a hub remote as the desktop does: SSH host and install directory (mobile source)

- On Android and iOS, Edit on a server the hub proxies offered only the name,
  the hub's proxy address (`…/api/remote/<id>`) and an access token, so a
  remote could not be pointed at a new host. The editor for such a server now
  has the desktop's fields: name, SSH host and install directory. Saving a new
  SSH host or install directory asks the hub to move the remote under the same
  id (`PATCH /api/admin/remote-servers/<id>`, only the changed fields) and
  shows the hub's deploy log; Cancel stops the hub's job, as in Add server.
  The profile keeps its id, and the new install's identity is adopted as after
  any change behind the hub. A failed deploy reports that the hub already
  points the server at the new place, as on the desktop. The hub's own
  profile, and a remote whose hub is not saved on the device, keep the address
  and token fields.
- Server rows and the server picker show a remote's SSH host instead of the
  proxy address. The app keeps each remote's SSH host from the hub's
  registry. While a remote is the active server, the background probe of the
  inactive hub now reads the registry once after launch and whenever its
  remote ids change, as the desktop does, so remotes added or removed
  elsewhere also appear without first switching to the hub. A failed read
  shows no error banner and is retried by the next probe. The active profile
  is never removed by this; a list the hub sent before a move is discarded.
- Verified with the server-profile tests (registry diff with SSH host
  updates; picker subtitle), the hub store harness over HTTP (a failed
  background read raises no banner and is retried; a move sends the PATCH,
  follows the job and keeps the same profile; a list from before the move is
  discarded; a failed deploy still moves the profile; Cancel reaches the hub
  job; an active remote the hub dropped is kept), a rendered editor test (no
  address, token or Test connection for a remote; a new host moves it; an
  install directory alone does not resend the host; a drag-reorder is not
  taken for a move; a blank name keeps the name; an unknown host does not
  block a rename; a remote without its hub keeps the address form) and the
  mobile type check. On the Android emulator with a sideload build against an
  isolated hub: the remote row and editor showed the SSH host; a rename sent
  no PATCH; Save with a new host sent the PATCH, the deploy log appeared, the
  hub's real deploy error for the unreachable test host was shown, and the
  row followed the hub to the new host under the same id; Cancel during the
  next deploy reached the hub's cancel route and showed "Deployment
  cancelled.". Not exercised: a move that completes a deploy (no reachable
  test SSH host) and iOS.

## 2026-10-11 — Stop keeps the answer to a queued Claude message; a history import no longer dates an active chat back (server source)

- A message sent while Claude writes its answer waits in Claude's queue. Stop
  interrupted that answer, and Claude then answered the queued message at
  once, as its own Esc does (CLI 2.1.296: the aborted result, then the message
  about 2 s later). AgentsDock had already ended the run, so the answer and its
  tool calls ran unseen: the chat looked idle, and the answer's text reached
  the timeline only when a later history catch-up imported it at the bottom,
  under its old time. When such a message is queued, Stop now ends only the
  answer in progress: the run stays open, Claude's answer streams into it, and
  Stop replies `stopped: false` with a notice, so clients keep showing the
  chat as working. Stop again, once Claude is answering or before it starts,
  ends the run. If Claude does not take the message within 30 s, the run ends.
  Other interrupts (timeouts, deletion, Force Send) are unchanged.
- A provider-history import appends messages with their original timestamps,
  and those set the chat's recency fields: a chat whose last turn ended at
  03:51 was listed at 03:22. In a chat with activity of its own, an import no
  longer moves `updated_at`, `latest_event_at` or `latest_agent_event_at`
  back; a newer message continued in Claude's own CLI still moves them
  forward, and a new chat's first import is still dated by its history.
- Verified with SDK client tests (the run stays open through the aborted
  result; Stop again before or during the answer ends it; a message taken
  before the interrupt landed ends with it; the 30 s bound), Stop tests through
  the explicit Stop entry (no fence, revocation or eviction; a message already
  taken falls back to an ordinary Stop) and import recency tests; with the real
  Claude CLI (Haiku) on an isolated server (the reply arrives in the same run,
  which finishes normally; a second Stop during the reply's 60 s Bash ends the
  run with no process left; the chat keeps its latest time; a first import is
  dated by its history; in an SDK probe, a second interrupt 0.5 s after the
  first ends the reply before it starts); and in the desktop app built from
  source on that server (notice shown, chat stays "Running", reply rendered).
  Not exercised: Android, which shows the notice in its error banner. Known
  issue, not introduced by this change: when Stop ends a turn that had already
  taken a queued message, the next history catch-up imports that message again
  as a user bubble.

## 2026-10-11 — Chat mail reaches chats on the hub's other servers; fuzzy @ picker; mail no longer waits behind a background task (desktop, Android and server source)

- The `@` picker lists chats on every live server under the active server's
  hub, each tagged with its server name (hub chats carry no tag), and matches
  fuzzily: every term must match the title, folder or server name, as a
  substring or as characters in order, so `launch 负载` finds "Launch agent
  team 负载均衡检查". Title matches still rank first and everything the
  sidebar search covers still matches. Picking a chat on another server pairs
  the two chats through the hub when the message is sent; they then exchange
  mail with the existing `chats` helper, and the user's own turn naming the
  chat delegates as a local `@Chat` does. The hub alone creates pairs and
  relays mail, and only between the exact chats it paired. Design:
  `docs/CROSS_SERVER_MAIL.md`.
- Mail that arrived while a Claude run only waited for its background tasks
  was read when those tasks ended (a reply waited 6 minutes behind a `git
  clone`). Such a run now ends with the model's answer, its tasks keep
  running, and the mailbox wake starts at once. Same-server A/B on one Mac,
  Sonnet 5, a 150 s background shell: reply stored → read 144.0 s on main,
  6.0 s on this change.
- Verified on two isolated servers (a hub and a remote registered with it)
  with real Claude runs: hub → remote and remote → hub mail, wake, read
  receipts, `--reply-to` and the user's delegation; and in the built desktop
  app through a hub-proxied remote profile: the tagged list, the fuzzy query,
  keyboard selection, pairing on send and the mail cards. The hub reached the
  remote over a local port instead of an SSH tunnel. Not exercised: the
  Android app on a device or emulator, and deployed remotes.

## 2026-10-11 — Side chat keeps its history across server switches; older history pages are kept in memory (desktop source)

- On a hub-proxied remote behind a slow, flapping link the side chat looked
  frozen after every server switch: each switch starts a new connection
  generation, and the side chat controller dropped its snapshot on each one,
  so coming back showed "Loading side chat…" with the composer disabled until
  a round trip to the remote finished. The timeline, by contrast, paints from
  its disk cache at once. The controller now keeps the history and draft of
  the same verified server (its owner key carries the server identity) and
  refreshes behind them. The server keeps one side conversation per
  credential, so the new connection's first read is applied whatever it
  holds; a read the server refuses (401/403) clears the panel; a plain failure
  keeps what was shown and offers Retry. A changed server identity still
  clears it through profile reconciliation.
- Returning to a chat whose saved reading position lies outside the cached
  live tail reloads a 1,200-item window around that position from the
  server; with a tool-heavy history the older half alone was about 1 MB, and
  every visit fetched the same page again. History older than the live tail
  only changes through a rewind, so the main process now keeps such pages in
  memory (24 pages; the least recently used is dropped first): the
  saved-position restore, search and landmark landings and scrolling back
  over a window just read cost no request the second time. Pages that still
  grow are read every time: the forward half of a window that reached the
  live tail, and any page holding a run that has not ended, since the server
  collects a selected turn to its current end. A history revision bump
  (rewind) keys the pages read under the old one out.
- Verified with the side chat controller tests (new cases: history and draft
  kept across a generation, a plain failure keeps them behind Retry, the
  first read applied at a lower revision, a refused read clears) and the
  existing panel tests, the service timeline tests (same around-window read
  once with its live-tail half re-read, a deeper window read once, older-page
  scroll served from memory, rewind re-reads, a page with an unfinished run
  re-read) and the Electron type check. Not
  exercised: the packaged app against the slow remote itself. Still fetched on
  every visit: the delta since the cached tail, the timeline index when the
  chat advanced, the subagent snapshot and the history bootstrap's first older
  page.

## 2026-10-10 — Desktop package 118 and Android build 63 (local package and APK)

- Package the entries recorded since package 117 and Android build 62. The
  APK carries Android's "Update & redeploy all"; its button needs a hub
  running the new server, which the pkg does not bundle. The pkg has no
  desktop source change since 117 (the Canvas Markdown component is served
  by the server); it is built so the two numbers stay paired.
- The pkg is unsigned like every local package, built with the fuses
  re-signing flag and reports CFBundleVersion 118; the APK is signed with the
  project debug keystore (SHA-256 fac61745…) and reports versionCode 63.
  Checks run before packaging: both type checks, the server, Canvas and
  remote-server tests named in those entries and the version pins. Not
  exercised: installing on a phone or Mac. Availability: local package and APK.

## 2026-10-10 — Android gets "Update & redeploy all"; the hub runs it as one job (server and Android source)

- The desktop's Settings → Server "Update & redeploy all" restarts the local
  server through launchd on the same Mac, redeploys every remote from it and
  updates Claude Code and Codex everywhere. A phone cannot run launchctl, so
  Android had only per-server Redeploy and Update CLI.
- The hub now offers the whole sequence as one job at
  `POST /api/admin/remote-servers/update-all`: it redeploys each of its
  remotes (attached ones are not redeployed, as before, but still get the CLI
  updates), runs `claude update` and `codex update` on each remote through its
  tunnel and on the hub itself, and restarts the hub last, since the job runs
  inside it. The restart asks
  launchd to kickstart the job that owns the server process: launchd names
  that job in the process environment (`XPC_SERVICE_NAME`) and `launchctl
  print` confirms the pid, so a hub run by any LaunchAgent, not only the
  installer's service, can restart itself; a server not run by launchd ends
  the job with "cannot restart itself; restart it by hand" after the other
  steps. Without `force` the route returns the servers with running chats (the
  hub by its own count, a redeployed remote by its health, probed at once, an
  unreachable remote as unknown; attached remotes are left out since only
  their tunnel blinks) and runs nothing. The job view gains `restarting`,
  which tells a client to wait for a new server instance. One job at a time,
  like deploys.
- Android Settings → Servers shows the button under the heading when a hub is
  saved, whichever server is active. Without force it asks "Running chats will
  stop on: …" with "Update anyway", then follows the job's log in place, and
  when the hub restarts it waits up to two minutes for a new server instance
  id before reporting "Updated and restarted." or the steps that failed; a
  poll lost to the restart itself is treated the same way. The desktop keeps
  its own flow, which restarts the local server first.
- Verified with the remote-server tests (blocked response and its counts, the
  step order across two remotes and an attached one, a failing remote
  reported while the hub still restarts, the one-job rule, a hub that cannot
  restart, the real CLI update request against a fake remote), an isolated
  test of the launchd ownership proof and the detached kickstart, the Android
  type check, the Servers screen contract test and the hub store test (blocked
  list with the hub's name, job followed, the stopping process's stale answer
  skipped, new instance awaited). On this Mac's hub the process carries `XPC_SERVICE_NAME` and
  `launchctl print` lists its pid, so the proof holds there; the restart
  itself was not run. Not exercised: the button on a phone. Availability:
  source only; needs a redeployed hub and the next Android build.

## 2026-10-10 — Canvas reads as an interactive technical report; Markdown component (server source)

- A Canvas asked to hold a tutorial came out as a poster: four short entries
  behind a dropdown, Stat tiles and tables, while the 42,000-character text
  went to a separate `.md` file the Canvas only linked. The authoring guide
  described dashboards (Stat, Pill, Callout, "clear primary finding"), and the
  SDK had no component for prose, so long text could only be hand-built from
  `Text` elements.
- The runtime gains a `Markdown` component (headings, paragraphs, nested
  lists, fenced code, GFM tables, quotes, rules, inline code, emphasis, links
  and bare URLs; `$…$` and `$$…$$` are shown as TeX source, no math renderer
  is bundled) in the SDK's typography, implemented as plain JavaScript
  appended to the served `vendor.js`, so the desktop and Android page assembly
  and caches are unchanged. The authoring guide and the Canvas system prompt
  now describe an interactive technical report: the complete text at report
  granularity, prose in `Markdown`, the key numbers in one summary table with
  value, unit and source, charts where a trend is the finding, no oversized
  standalone numbers, Callout only for a caveat, Pill only for a status word,
  Stat only for a requested dashboard, and no splitting the text into a
  separate file with the Canvas as its index. The Canvas runtime version is
  now a digest of the runtime files instead of a hand-set file, so a changed
  bundle is refetched and cached builds recompile; the runtime asset route no
  longer allows an hour of HTTP caching, since `vendor.js` changes with the
  component.
- Verified with the Canvas tests (a report importing `Markdown` type-checks
  and compiles; the served bundle runs as one script and installs the
  component and contains no lookbehind, which WebKit before 16.4 rejects; the
  parser and renderer produce the expected blocks and element tree under node
  with the bundle's React, including loose lists, fence info strings, nested
  fences and prose dollar signs; the version follows the files) and by
  rendering a report through the real page assembly in a headless Electron
  window. Not exercised: a Canvas in the apps on a device. Availability:
  source only; takes effect once a server is redeployed; an existing chat gets
  the new guide and SDK types when its next turn builds the system prompt.

## 2026-10-10 — Desktop package 117 and Android build 62 (local package and APK)

- Package the entry above recorded since package 116 and Android build 61:
  folder headers show their chats' status dots. Nothing server-side.
- The pkg is unsigned like every local package, built with the fuses
  re-signing flag and reports CFBundleVersion 117; the APK is signed with the
  project debug keystore (SHA-256 fac61745…) and reports versionCode 62.
  Checks run before packaging: both type checks, the sidebar tests named in
  that entry and the version pins. Not exercised: installing on a phone or
  Mac. Availability: local package and APK.

## 2026-10-10 — Folder headers show their chats' status dots (desktop and Android source)

- A chat's status dot (unread, running, waiting for you, emergency) sat only
  on the chat row, so with folders collapsed the server selector's unread
  badge gave no hint which folder to open.
- Each folder header now shows one dot per status kind present among its
  chats, between the folder name and the chat count, in the row colours
  (green for running, which the desktop row shows as a spinner), highest
  priority first: emergency, waiting for you, running, unread on the desktop;
  waiting for you, running, unread on Android (the kinds its rows show).
  Pinned and Archived follow the same rule; headers of a search do not. The
  Android header's accessibility label names the kinds.
- Verified with a desktop sidebar test (helper and rendered header dots), the
  Android sidebar contract test and both type checks. Not exercised: the
  apps on a device. Availability: source only; next desktop package and
  Android build.

## 2026-10-10 — Desktop package 116 and Android build 61 (local package and APK)

- Package the entries above recorded since package 115 and Android build 60:
  the Add server password field; a message that joins a scheduled-job run
  turns it into an ordinary turn; a running scheduled run shows as a turn
  and folds when it ends; the side chat keeps a question pending when only
  its acknowledgement was lost (desktop). The server sides of those entries,
  the goal bar fix, the mid-turn API error fix and the Stop hold take effect
  once a server is redeployed.
- The pkg is unsigned like every local package, built with the fuses
  re-signing flag and reports CFBundleVersion 116; the APK is signed with the
  project debug keystore (SHA-256 fac61745…) and reports versionCode 61.
  Checks run before packaging: the desktop and Android type checks, the
  timeline, side-chat and component tests named in those entries, and the
  version pins. Not exercised: installing on a phone or Mac.
  Availability: local package and APK.

## 2026-10-10 — Stop holds a chat's scheduled jobs; a running scheduled run shows as a turn (server, desktop and Android source)

- Stop ended the run, and a chat-hosted scheduled job restarted the same
  work seconds later (measured 7 s and 32 s after two Stops in one chat), so
  Stop looked broken. A user's Stop, or Clear & stop, now holds the scheduled
  jobs hosted in that chat: the scheduler defers them with "you stopped this
  chat; the job resumes after your next message or when you edit a job here"
  (one `job_deferred` row on the card) until the user sends a message or
  edits any job in the chat. Manual runs and standalone-chat jobs are not
  held. The hold lives in memory; a server restart lifts it.
- A scheduled run that is still running renders as an ordinary turn in both
  apps (prompt row labelled "Scheduled Job", then tools, subagents and the
  model's text), so its progress is visible instead of folded under "Show
  details", where the model's replies were counted among the thinking
  updates. It folds into the job card when it ends unjoined; a run a user
  message joined stays a turn. On reload the server now delivers a running
  run's start and its latest reasoning and tool anchors with the card, so the
  client can show it as a live turn and stream into it. The timeline index
  keeps a joined run's content from the user's message on as an ordinary
  turn; the card keeps the events before the message, still counts the run,
  and its status follows the run's end.
- Verified with the scheduler admission tests (hold, manual bypass,
  standalone bypass), the index and semantic-page tests (joined run on
  reload, live run start, existing job segmentation), the projection tests
  of both apps (running run as a turn, fold on completion, joined run) and
  the type checks. Not exercised: a live chat through the apps against a
  redeployed server. Availability: source only.

## 2026-10-10 — Side chat keeps a question pending when only its acknowledgement was lost (desktop source)

- On a slow or flapping proxied link the server could accept a side question
  and start answering while the desktop's 30-second request timed out. The
  panel then showed "The side question timed out before an answer arrived"
  until the next reconcile read, although the answer arrived seconds later
  (seen on a Sky-proxied remote: accepted 04:47:41, answered 04:48:01).
- The question now stays pending and one reconcile read decides: a question
  the server has stays pending until its answer arrives; a question the server
  never received returns to the draft with the error. When that read fails too,
  the server's state is unknown and the question returns to the draft as well.
  Nothing is resent.
- Verified with the side-chat controller tests (new cases: lost acknowledgement
  with the question running on the server; submit and reconcile both failing;
  the unaccepted case is unchanged).

## 2026-10-10 — A message that joins a scheduled-job run turns it into an ordinary turn (desktop and Android source)

- Both timelines fold every event of a scheduled-job run into the job card
  by run ownership. A user message steered into such a run (Enter while the
  run works) was folded into the card's details together with the model's
  reply, and so was the rest of the run; in a chat whose job prompt made
  every run hours long, most messages landed there.
- From the moment a user message joins a job run, that run renders as an
  ordinary turn from its start: the job prompt as a row labelled "Scheduled
  Job", the message as a user row, tools, subagents and replies as usual.
  The job_* lifecycle events stay on the card, and the run's end still
  settles the card's status. On the desktop a run already folded into a card
  is rebuilt once; a message arriving with the run's own events is
  incremental.
- Verified with the projection tests of both apps (joined run, card status,
  live append parity) and the type checks. The server's reload path was added
  the same day; see the entry above, which also supersedes the rebuild note:
  a running run is already a turn, so a message joins it incrementally.

## 2026-10-10 — The Claude goal bar follows Claude's own answer to a clear (server source)

- The goal bar is AgentsDock's view of Claude Code's native `/goal`: a Stop
  hook that keeps the model from ending a turn until an evaluator accepts
  the condition. AgentsServer read the goal only from the transcript's
  `goal_status` records. Two things made that stale: a fresh CLI process
  answered `/goal clear` with "No goal set" because it had not restored the
  goal (measured on a 218 MB, compacted transcript: fresh processes restored
  it in 1 of 10 tries), and a live clear's record can be lost when the
  process ends right after answering. The bar stayed active for hours and
  the goal was re-set by hand ten times over two days, while the chat's clear
  button left the bar unchanged.
- Claude's answer to a clear now updates the projected goal at once: "No goal
  set" or "Goal cleared" marks it cleared, whether it came from the live
  clear receipt or from a clear command turn, and the answer is kept even
  while the transcript scan is still catching up. Records older than that
  answer cannot revive it (rewrites and re-reads stay cleared); a newer
  evaluator record does, because it proves a process enforces the goal
  again; a newer native set or clear record takes over.
- Verified with the projection unit tests and the isolated goal route tests
  (answer folds the goal, other answers leave it alone). Not changed: the CLI
  restore itself. Availability: source only; takes effect once a server is
  redeployed.

## 2026-10-09 — A Claude API error mid-turn no longer marks the chat as failed (server source)

- While a Claude turn runs, the CLI can report an API error frame ("API Error:
  The response stopped arriving. The response above may be incomplete.", with
  `error` set to `server_error`) and then carry on with the turn, as Claude Code
  does.
  AgentsServer recorded every such frame as a run `error` event and remembered
  the run as failed: the desktop composer showed "Latest chat error · Claude
  assistant error: server_error" for the rest of the turn (seen on a turn that
  then ran for six more hours), the turn would have finished with exit code 1,
  and the provider health would have recorded a failure for a turn that
  succeeded.
- The frame's text still appears in the chat as the model's own line; the
  `error` event and the failed-run bookkeeping are gone. A turn that really
  fails still says so through its Result (`is_error`, the "API Error …" result
  text) or through a stream failure, which produce the error row and the
  health failure as before.
- Verified with a new unit test (an API error frame projects only its text),
  the isolated shutdown-status test, and the Claude SDK runner and compaction
  tests. Not exercised: a live API error during a turn. Availability: source
  only; takes effect once a server is redeployed. A banner already shown for a
  running turn stays until that chat's next turn, because the event is durable.

## 2026-10-09 — Add server takes a password for hosts without the hub's SSH key (server, desktop and Android source)

- Deploying or attaching a server needed a host that `ssh <host>` reached
  with a key; a host that only knew a password failed at the probe with
  "Permission denied (publickey,password)", and the form had no way to supply
  one.
- The Add server form on the desktop and on Android has an optional password
  field. The hub uses it once, before the probe, to append its own public key
  (the first identity `ssh -G <host>` resolves that has a public key, else a
  new ed25519 key) to the host's `authorized_keys`; the password reaches ssh
  through an `SSH_ASKPASS` helper reading a 0600 file in a private temporary
  directory, never argv, the job log or the registry, and is dropped when the
  step ends. Everything after that, and every later tunnel, keeps using the
  key, appended on its own line. A wrong password fails that step with "did
  not accept the password"; a host that takes no passwords is reported as such.
  Cluster targets (`oci@…`, `osmo@…`) reject a password.
- Verified with the remote-server tests (the password step runs first and
  only there, the request's repr hides it, a cluster target refuses it, key
  reuse and generation), the desktop form test and type check, and the
  Android type check; on this Mac, ssh with a deliberately wrong password
  through the askpass helper reached the host's password prompt and was
  refused there, so the mechanism is exercised end to end short of a correct
  password. Not exercised: a real deploy with a correct password.
  Availability: source only; takes effect in the next desktop package and
  Android build, and when the hub is redeployed.

## 2026-10-09 — Desktop package 115 (local package)

- Packages the desktop entry recorded since package 114: the background-activity
  chip lists a Claude chat's shells only, under "Background shells". The
  server entries since then (a message sent while Claude works joins the
  turn, shells are not subagent rows) take effect once a server is
  redeployed. No Android build: build 60 already carries the chip change.
- The pkg's app passes `codesign --verify --deep --strict` (ad-hoc signature,
  CFBundleVersion 115). Checks run before packaging: the desktop type check
  and the chip and locale catalog tests recorded in that entry. Not
  exercised: installing the package.
  Availability: local package.

## 2026-10-09 — Background shells are no longer listed as subagents (server, source)

- The subagent rows under a Claude chat's activity strip showed "Claude
  background task · local_bash" entries: the subagent snapshot folded every
  task in a background-task reconciliation receipt into a row, shells
  included, although the task frames for shells are skipped. A shell is not a
  subagent; the chat header's background-activity chip lists it.
- The snapshot now skips shell receipts; agent receipts are folded as before.
  Rows already persisted in a chat's history keep showing.
- Verified with the subagent snapshot tests. Not exercised in a built app.
  Availability: source only; takes effect when a server is redeployed.

## 2026-10-09 — A message sent while Claude works joins the turn, as in Claude Code (server, source)

- Sending while a Claude turn ran queued the message until the whole turn
  ended. Send now also refused to inject when the chat's cross-chat routes
  differed from the running turn's (a chat-hosted job turn holds none), so
  during a job turn in a chat with a durable route it was deferred although
  the model could have taken the message. Claude Code has no such wait: a
  message typed while it works is queued into the session and read when the
  running tool returns (Enter), or at once after the tool is moved to the
  background (Ctrl+Enter).
- A plain message (text or attachments, same model, effort and runtime, no
  provider command, no new chat or team access) sent while a Claude turn
  works now joins that turn as a queued frame: the model reads it when the
  running tool returns, or immediately while it only waits for background
  tasks, and nothing is interrupted. Send now keeps injecting with the running
  tool moved to the background. Neither needs the message's routes to equal
  the running turn's; the plainness rule already excludes new grants, and the
  turn keeps its own authority (the message's routes are not applied to it).
  Messages join in order: only the head of the queue may join, so one that
  could not join keeps its place ahead of later ones. A message that cannot
  join stays queued for the next turn, and a Claude run that only background
  tasks keep open is released for it as before. A message joining such a
  waiting run that the CLI never takes ends the run with the model's stored
  reply after the replay grace, as a Send now does. Codex turns are
  unchanged.
- Verified with the SDK client, runner and Send now admission tests, the
  steering, queue and route suites, and a real-CLI run on an isolated server:
  a message sent 4 s into a 40 s foreground Bash call was steered within a
  second, the call ran to completion unmoved, the reply quoted the message,
  and the chat had one run. Not exercised: a chat with a durable route (unit
  tests only) and the Codex lane.
  Availability: source only; takes effect when a server is redeployed.

## 2026-10-09 — Android build 60 (local APK)

- Packages the entries above recorded since build 59: the background-activity
  chip lists a Claude chat's shells only, and a subagent that outlives its
  turn stays in the activity strip while it runs. The server side of the chip
  entry takes effect once a server is redeployed. No desktop package.
- The APK is signed with the project debug keystore (SHA-256 fac61745…) and
  reports versionCode 60. Checks run before packaging: the Android type
  check, the component, contract and parser tests named in those entries,
  and the mobile version pins. Not exercised: installing on a phone.
  Availability: local APK.

## 2026-10-09 — Android keeps showing a subagent that outlives its turn (Android source)

- On Android, the activity strip under the timeline listed only the latest
  turn's subagents, and the 5 s subagent poll ran only while the chat's turn
  was active. A Claude background agent or a Codex collaborator that was
  still running after its turn ended (after Stop, or after a later message
  started a new turn) therefore vanished from the strip, although it kept
  running; the desktop keeps such rows under the turn that spawned them.
- The strip now lists the latest turn's subagents plus any earlier turn's
  subagent that is still running, and the poll continues while one runs, so
  its completion is seen and the rows fold at the right time.
- Verified with the Android contract tests and type check. Not exercised in
  a built app.
  Availability: source only; takes effect in the next Android build.

## 2026-10-09 — The background-activity chip lists a Claude chat's shells only (server, desktop and Android source)

- The chip added on 2026-10-08 listed a Claude chat's background agents as
  well as its shells. Agents already have their own rows under the activity
  strip, as in a Codex chat, so the chip now lists background shells only,
  under "Background shells"; agents and workflows are left to those rows.
- Verified with the server endpoint and SDK client tests, the desktop and
  Android component tests, and type checks on both apps. Not exercised in a
  built app.
  Availability: source only; takes effect in the next desktop package and
  Android build, and when a server is redeployed.

## 2026-10-09 — Android build 59 (local APK)

- Packages the entry above recorded since build 58: browser tabs load every
  page through the selected server's network. The server side of that entry
  takes effect once a server is redeployed; against a server without it the
  tab keeps the previous localhost-only routing. No desktop package: the
  desktop app is unchanged since package 114.
- The APK is signed with the project debug keystore (SHA-256 fac61745…) and
  reports versionCode 59. Checks run before packaging: the Android type
  check, the browser routing acceptance on an emulator recorded in the entry
  above, and the mobile version pins. Not exercised: installing on a phone.
  Availability: local APK.

## 2026-10-09 — Android browser tabs load every page through the selected server's network (server and Android source)

- An Android browser tab loaded pages from the phone's own network; only
  localhost went through the tab's port tunnel to the server. A page on a
  host that only the server's network can resolve or reach (an intranet name
  behind a VPN the Mac is on and the phone is not) failed on the phone while
  it opened on the desktop.
- The tab's tunnel now carries every page: the server's port tunnel accepts a
  `host` query parameter for browser tabs (a DNS name or IP literal, which the
  server resolves and dials; a chat's tunnel still reaches the server's
  loopback only), and the Android module points the app's web views at its
  SOCKS5 listener for all hosts, so host names reach the server unresolved.
  The server's own address stays direct, since the app's other web views talk
  to it, unless that address is itself a loopback literal (adb reverse), so a
  page's localhost is the server's as on the desktop. On a WebView without
  proxy override, every page loads from the phone, as before. The server
  advertises the host-naming tunnel as `browser_tunnel_hosts_v1`; against a
  server without it the tab keeps the previous behaviour, localhost through
  the tunnel and every other page from the phone, instead of having the old
  server dial its own loopback for a page meant for another host.
- Exposure: the listener on the phone's 127.0.0.1 has no authentication, so
  while a browser tab is on screen another app on the same phone that finds
  its port can reach any host the server's network reaches, not only the
  server's loopback ports as before. The tunnel itself still requires the
  server token.
- Verified with the server tunnel tests, the Android type check, and the
  rebuilt APK on an emulator against an isolated server with the server
  token: an intranet HTTP page, an HTTPS page and the server's own localhost
  each opened through tunnels the server logged with the named host. Against
  a server without the capability, the same build loaded an external page
  from the phone and still tunnelled localhost. Not exercised: a phone off the
  server's network (the emulator shares the Mac's), and iOS, which has no
  native module.
  Availability: source only; takes effect in the next Android build and when
  a server is redeployed.

## 2026-10-09 — Desktop package 114 and Android build 58 (local package and APK)

- Packages the entry above recorded since package 113 and build 57: the
  background-activity chip for a Claude chat's agents and shells (desktop and
  Android), and the zh-CN wording of the Resume already-open notice (desktop).
  The server side of that entry takes effect once a server is redeployed.
- The pkg's app passes `codesign --verify --deep --strict` (ad-hoc signature,
  CFBundleVersion 114); the APK is signed with the project debug keystore
  (SHA-256 fac61745…) and reports versionCode 58. Checks run before
  packaging: both type checks, the desktop chip and locale catalog tests, the
  Android chip component test, and the mobile version pins. Not exercised:
  installing either package on a device.
  Availability: local package and APK.

## 2026-10-08 — The background-activity chip lists a Claude chat's agents and shells (server, desktop and Android source)

- While a Claude chat's background agents or shells kept running after the
  model had answered, the app showed only the ordinary "running" state, and
  nothing once the run was released: the header chip rendered for Codex
  chats only, and the background-activity endpoint listed nothing for a
  Claude chat.
- The endpoint now returns, for a Claude chat, the agents and shells the
  chat's Claude process still tracks, each under the description the CLI
  reported when it started. The desktop and Android chip shows them as
  "Background tasks" (Codex chats keep "Background terminals"), without a
  per-item Stop: the SDK has no call that ends one task. A Claude task starts
  mid-turn and keeps the turn open, so the chip re-checks every 15 s while a
  Claude turn runs, as it already did while anything was listed; Codex chats
  are polled as before.
- Verified with the server endpoint and SDK client tests, the desktop and
  Android component tests, type checks on both apps, and a real-CLI run on an
  isolated server: a 40 s background shell was listed under its description
  from the moment it started until its completion woke the model and the
  run ended, after which the list was empty; a second shell stayed listed
  after Stop released the run that waited for it, and left the list when it
  ended on its own. Not exercised in the built desktop or Android app.
  Availability: source only; takes effect in the next desktop package and
  Android build, and when a server is redeployed.

## 2026-10-08 — Desktop package 113 and Android build 57 (local package and APK)

- Packages the entries above recorded since package 112 and build 56: the
  local server's Restart row in Settings → Server (desktop) and the sidebar
  long-press fix (Android; the APK now carries the pnpm patch for
  react-native-draggable-flatlist). The server entries since then (a message
  never ends Claude's background agents, the Claude permission policy,
  chat-hosted jobs on the chat's SDK process) take effect once a server is
  redeployed.
- The pkg's app passes `codesign --verify --deep --strict` (ad-hoc signature,
  CFBundleVersion 113); the APK is signed with the project debug keystore
  (SHA-256 fac61745…) and reports versionCode 57. Checks run before
  packaging: Electron type check; the service, ServerManagement and IPC
  tests; the mobile version and sidebar pins. Not exercised: installing
  either package on a device, and the Restart row's "Restart anyway" against
  a live server (see its entry).
  Availability: local package and APK.

## 2026-10-08 — Restart the local server from its row in Settings → Server (desktop source)

- The local server's row gets a Restart icon unless the row shows the server
  offline; Start still replaces it then. Restart asks launchd to restart the
  server's LaunchAgent and waits until a new server instance answers. This is
  the restart step of "Update & redeploy all", without its redeploys and CLI
  updates. If chats are running, the row shows how many will stop, or that
  they could not be counted, and offers "Restart anyway". While a restart
  runs, the other server actions are disabled, and the app refuses a second
  restart or "Update & redeploy all" until it ends.
- The existing "Restart server" in the connection panel is unchanged. It needs
  a server installed as a managed user service, so it is unavailable for a
  LaunchAgent that runs a source checkout.
- Source: uncommitted tree on 5b9b30b3. Server: AgentsServer 1.0.7-beta.11;
  no server update is required.
- Checks run: Electron type check; `service`, `ServerManagement`, `ipc`,
  `ipc-channels`, `local-hub`, preload and i18n tests. The new tests fail when
  any one of these is removed: the running-chat check for an unreadable count,
  the refusal of a second restart or of "Update & redeploy all" during one,
  the disabled server actions during a restart, the hidden Start while the
  restarting server is down, and the disabled "Restart anyway" while a remote
  redeploys. Production build.
- Isolated native app (built app, isolated user data, window on the real
  display) against the live local server, in English and Chinese: the button
  appears on the local row only, a click shows the running-chat count the
  server reports, Cancel clears it, a second click asks again, and the server
  kept its instance id and process throughout.
- Acceptance of the restart itself is pending: "Restart anyway" was not
  clicked against the live local server, because it would stop its running
  chats. Not observed in the app: the row while the server is down, the
  "Restarted." result, and the reconnection afterwards. Availability: source
  only.
## 2026-10-08 — A long press on a sidebar row at the list edge opens its menu instead of drifting, and every release in place opens the menu (mobile, source)

- Reported: on Android, after expanding a folder, a long press on a tab row
  made the row drift away and never opened its menu.
- Cause, reproduced on an emulator against an isolated server: three
  behaviours of react-native-draggable-flatlist 4.0.3 around a row that is
  lifted but not yet moved. A row lifted within 30 dp of the list's top or
  bottom edge auto-scrolled the list at once: the row drifted while the
  finger stayed still, its placeholder index changed, which cancels the menu,
  and a release dropped it elsewhere; in the reproduction a tab at the end of
  one folder landed in the next folder. A row lifted while cut off by the list
  edge was pulled into view at once, so its placeholder moved one slot up and
  a release in place dropped it there. A release in place changes no data, so
  the library never reset its drag state: the next lift of another row
  reported the previous row's placeholder index as a change and lost its
  menu, and the list kept the previous drag's scroll target, so a later drag
  to the edge did not auto-scroll. Expanding a folder puts its last rows at
  the edge, which is why the failure looked tied to expanding.
- Fix: a pnpm patch for react-native-draggable-flatlist 4.0.3
  (`mobile-react/patches/`). The list's own auto-scroll and the pull into
  view wait for an active pan gesture, i.e. the finger has moved the row, and
  a release in place resets the drag state. Two side effects: a row cut off
  by the edge is pulled into view at the first movement instead of at the
  lift, and the list no longer scrolls while a dropped row springs into its
  slot. The outer scroll of a nested list is unchanged. Sidebar code is
  unchanged; a source pin in `mobile-react/tests/sidebar-selection.test.mjs`
  fails if the patch or its registration is removed.
- Verified on a Pixel Fold emulator (Android 15, sideload build 56 with the
  worktree's Hermes bundle swapped in) against an isolated server holding
  three folders of six chats and two tabs each. Before the patch a long press
  on the last visible tab scrolled the list, moved the tab into the next
  folder and opened no menu. After it, with the folder collapsed and expanded
  again, long presses on an edge row, a tab, a row cut off by the edge, a
  middle row and a second press on the same row each opened their menu with
  no row movement, and a long press followed by a drag to the bottom edge
  still auto-scrolled and dropped. Mobile type check and the sidebar pin
  tests pass. Not exercised on a physical device or on iOS; no Android build
  was produced. Availability: source only, no server update is required;
  takes effect in the next Android build.
## 2026-10-08 — A message never ends Claude's background agents: Send now, model changes, jobs, housekeeping (server, source)

- Cause: a chat held a permanent route pair, so every Send now failed the
  native-steer route check and interrupted the turn instead. That interrupt
  reached a run a queued message had released 0.4 s earlier, waited 5 s for a
  transition that run could no longer signal, and evicted the chat's Claude
  process. The CLI then rejected every tool call of the two running agents,
  which ended with "I stopped as asked", and the next process reported the
  chat's background shells as lost.
- Paths that interrupt, evict or replace a chat's Claude process fall into
  two groups: explicit user actions (Stop on a working model, Delete, Rewind,
  Reload, server shutdown) and everything else. The second group now checks
  the process's live agents and shells first:
  - Native steer also accepts a message whose durable route snapshot equals
    the running turn's (same route ids, revisions, targets and actions); its
    authority is projected to live routes like a fresh run's. Route-free and
    ambient-only steers are unchanged; any other difference still requires a
    fresh run.
  - A Send now that cannot steer (a changed model or effort, a slash command,
    chat or team references) no longer interrupts a turn whose process runs
    agents or shells. The message stays queued, the deferral says how many
    background tasks are running, and Stop remains the way to end them.
  - An aborted Result that arrives while an injected follow-up is unconfirmed,
    and that this server did not request, is held like the ordinary
    pre-replay Result. The CLI aborts its own turn to deliver a "now" message
    when a running tool cannot be moved (a subagent's Bash), then replays and
    answers the follow-up in the same run. Ending the run on that Result
    disconnected the client and orphaned the agents, whose next tool call was
    denied.
  - Stop or Send now on a run already released to a queued message returns
    pending instead of interrupting and evicting the process; an explicit
    Stop still pauses the queue.
  - A model, effort or runtime change while the process still runs tasks is
    reported instead of silently replacing the process. Idle-TTL and LRU
    eviction skip such a process, the idle and absolute turn timeouts wait
    while it runs tasks, and a compatibility print turn refuses to evict it.
  - A Claude job hosted by its chat (context mode "chat") requests the
    interactive SDK transport, so its turn runs on the chat's process with
    tracked background Bash and the Agent tool available, like a message the
    user sends there. The one-shot print process told the model never to use
    `run_in_background` and, with a runtime environment, disabled the Agent
    tool. Standalone runs and Codex jobs are unchanged.
- Claude permission policy: tool approvals never wait for the user. Every
  request other than a question is allowed in every chat, in job turns too;
  the chat's permission mode still reaches the CLI (plan mode, acceptEdits),
  only the approval card is gone, and the mode frozen at turn start is no
  longer consulted. Questions (AskUserQuestion) still reach the desktop and
  mobile cards, which now show a countdown; a question nobody answers within
  10 minutes (`CLAUDE_QUESTION_UNANSWERED_FALLBACK_SECONDS`) is answered
  with the option labelled "(Recommended)", or the first option, and the
  card resolves as "auto_resolved". Codex approvals are unchanged.
- Verified with unit tests for each guard, the isolated Send now suites, the
  runner, client, jobs, routes and handoff modules, and the server test
  shards (remaining failures are the documented pre-existing ones).
- Real-CLI A/B on an isolated authenticated server with the incident's route
  shape (a pair created by an @ grant), three scenarios: a mid-tool Send now,
  a Send now 0.3 s after a queued message released the run, and a Send now
  with a model change. Unmodified server: each started a new CLI process and
  the agent stopped with a rejected tool call. This change: no new process,
  the agent completed, and the message was steered, deferred to the queue, or
  deferred with the live-task notice respectively. A manually run job used
  the SDK transport and its background Bash completed inside the run (print
  before).
- The permission policy was exercised on a real CLI in a default-mode chat
  with the fallback set to 20 s: a Bash call ran without an approval card,
  the question card appeared with the countdown, resolved as "auto_resolved"
  after 20 s, and the model continued with the recommended option.
- Not exercised on a real CLI: Stop inside a released run's closing window
  and the model-change refusal (unit tests only). A deferred message whose model differs from the running process
  starts only after the background tasks end, and fails with that reason if
  they are still running. A task the CLI drops without a terminal frame keeps
  counting as live until the next message's task snapshot or an explicit
  Stop. Why the remote run took 7 s to close after its release is not
  explained. Not deployed to any remote.
  Availability: source only; takes effect when a server is redeployed.

## 2026-10-08 — Desktop package 112 and Android build 56 (local package and APK)

- Packages the client parts of the entries below recorded since package 111
  and build 55: Resume by session ID opens the chat that owns the
  conversation (desktop and Android) and, on Android, the goal card's
  buttons are hidden until it is expanded. The server entries since then
  (a message reaches Claude while it waits in a command, remote tunnel
  changes, the Resume ownership check, rewind keeps Claude's process, slash
  commands after a background task) take effect once a server is redeployed.
  Availability: local package and APK.

## 2026-10-08 — Goal buttons are hidden until the card is expanded (mobile, source)

- The Codex goal card now hides Pause/Resume, Edit and Clear by default.
  Its existing header disclosure shows the details and the buttons together;
  closing it hides both. The objective summary, elapsed time and token usage
  remain visible when collapsed.
- Verified the 15 goal component checks and 18 mobile Codex contract checks,
  the TypeScript check, Android production JavaScript export and native debug
  build. The default-hidden regression fails with the previous condition.
- Exercised Android 0.1.1 build 55 in an isolated headless emulator against
  AgentsServer 1.0.7-beta.11 with a stored paused-goal fixture: initial collapse,
  repeated expansion/collapse, opening and closing Edit, cancelling Clear,
  both themes and phone width. These used real app/server requests; provider
  goal mutations and the native iOS UI were not exercised. The native build
  used the working tree based on `3daeab5f`.
  Availability: source only; no server update is required.

## 2026-10-08 — A slash command sent while Claude answers a finished background task gets its own result, and Send now records why it did not steer (server, source only)

- When a background task ended while no run was open, Claude started a turn
  of its own (a woken turn). A slash command sent during the woken turn
  counted as started at once, so the woken turn's reply and result were shown
  as the command's, and the command's own output was lost. Claude takes such
  a command only after the woken turn (measured with Claude Code 2.1.293).
- The server now notes when Claude is in a woken turn, from the task's
  notification until that turn's result. A command sent then collects
  Claude's output only after that result, or from its own echo or
  local-command output if Claude takes it before the woken turn starts.
- When Send now cannot steer a message into a running Claude turn, it
  interrupts the turn and the command it is running. The server now logs
  which input ruled out steering. On 2026-10-08 a follow-up in a remote chat
  interrupted a running Bash command this way; attempts to reproduce it on
  the same code all steered without interrupting, so its cause is still
  open.
- Verified with the Claude, rewind and queue suites and new unit tests: a
  command sent during a woken turn, or after its notification, ends with its
  own result and keeps the frames it emits before its echo; the next command
  after a woken turn starts at once; a command Claude takes first keeps its
  local result; a fallback logs one line that names the missing steer
  channel. Through the HTTP API of isolated servers with the real Claude CLI:
  a project command that replies ECHOED, sent while the woken turn ran a
  foreground command, ended with the woken turn's reply before and with
  ECHOED now; a steer that carried another model logged `same_runtime=False`.
  Not exercised with the real CLI: /compact during a woken turn, a command
  Claude takes before the woken turn; also not exercised: the desktop and
  Android apps and a hub-proxied remote server.
  Availability: source; servers need a redeploy.

## 2026-10-08 — After a rewind, a new message keeps Claude's process, its session and its background agents (server, source only)

- In a Claude chat rewound while background-task receipts were still to be
  reported to the model, the second message after the rewind replaced the
  chat's Claude process. Background agents of the old process kept running
  without a way to ask for permission, so their tool calls were rejected and
  they stopped; their results never reached the chat. The new process
  resumed from the rewind point again, under a new session ID, so the model
  no longer had the turn it had just answered. Found on 2026-10-08 in a
  remote chat whose two agents disappeared when the user sent a follow-up.
- Cause: the first turn after a rewind runs in a fork, which Claude answers
  under a new session ID. The server's background-task reconciliation hook
  expected the ID the process resumed from, never matched, and stayed bound;
  the next message then replaced the process to clear it, and the new
  process started with the options of the fork turn.
- The reconciliation hook and the pending-mail hint hook now expect the
  session ID Claude reports for the process, so both also work in a forked
  chat. A binding left unused no longer replaces the process: Claude runs
  that hook before it echoes the prompt (measured with Claude Code 2.1.293),
  so a prompt it has already echoed cannot call it later. A replacement
  process starts from the chat's current resume target. A rewind also
  removes, from the pending reconciliation, tasks that only the removed
  turns started, and reports the kept ones that were running as no longer
  tracked, since the rewind ends the process that ran them. The rewind now
  ends that process even when a side question or a usage read still holds it
  (that read then fails); before, the rewind left such a process connected.
- Verified with the Claude, rewind and queue suites and new unit tests, each
  failing on the previous build: an unmatched hook keeps the process and its
  agent; a forked process matches both hooks under the ID Claude reports; a
  new process starts with the latest options, its permission callbacks bound
  to the chat; a rewind drops only the removed turns' tasks and ends a
  process a read still holds (unit test only). Through the
  HTTP API of isolated servers with the real Claude CLI, the same script
  against the previous build and this one: rewind, a fork turn that starts a
  background agent, then a new message. Before: a second Claude process
  started, the session ID changed, the new session lacked the fork turn, the
  agent's tool call was rejected and its completion never reached the chat.
  After: one process, one session that contains the fork turn, the agent
  finished inside the new turn and the model reported its result. A rewind
  past a turn that started a background task kept that task in the pending
  reconciliation before and drops it now. Not exercised: the desktop and
  Android apps and a hub-proxied remote server.
  Availability: source; servers need a redeploy.

## 2026-10-08 — Resume by session ID says so when the chat that owns it is already open, and the server refuses a second chat on one conversation (server, desktop, Android)

- Typing the ID of a Codex thread (or Claude session) that an existing chat
  already owns into Resume closed the dialog and showed nothing when that
  owner was the chat already open: both clients "opened" the owner, which was
  already on screen. When the client did not recognise the owner, the server
  created a second chat bound to the same conversation (two chats driving one
  Codex thread); only another AgentsServer instance's ownership was refused.
  Found on 2026-10-08 with an oci_dev thread that belonged to the open chat.
- Desktop and Android now keep the dialog open with "This session already
  belongs to the chat that is open now, “title”." when the owner is the open
  chat, and switch to the owner when it is another chat. The desktop dialog
  matched owners only among the rows it had on hand, and the sidebar's summary
  rows carry no provider IDs, so an owner that was not the open chat was never
  found and the ID went to the create step; it now reads the full rows (as
  Android already did) before deciding. The server answers `POST /api/sessions`
  with 409 and the owner's title (and whether it is archived) when a provider
  conversation is already bound to a chat on the same server; the dialogs show
  that text inline.
- Verified with new server tests (sibling owner refused and named, archived
  owner named, unowned ID still creates), new desktop and Android dialog
  tests (owner open → notice and no request; owner elsewhere, known only
  from the full rows → switch without a create step; unowned ID → the agent
  and directory fields after the full rows were read), the existing dialog
  suites and type checks. Reproduced beforehand against an isolated server
  with the built desktop app: the dialog closed and nothing changed, and with
  another chat open the ID went to the create step. After the change, in the
  built desktop app on that server: from another chat one submit switched to
  the owner chat and closed the dialog with no new chat on the server; from
  the owner chat the dialog stayed with the notice; a direct second binding
  of the thread was refused with 409 naming the owner. Android not re-run in
  the built app.
  Availability: source; servers need a redeploy, the client change ships with
  the next package and APK.

## 2026-10-07 — Remote tunnels compress, keep a separate connection for the live event streams, and notice a dead hop in 30 s (server, source only)

- The hub's ssh tunnels to a remote server now ask ssh to compress the main
  connection and a new third connection that carries only the live event
  streams (a chat's timeline, the sidebar summaries, emergency alerts). The
  file-body tunnel stays uncompressed, since attachments rarely compress. A
  large JSON page or a burst of requests queued on the main connection no
  longer holds up the timeline stream. Keepalive probes run every 10 s
  instead of 30 s, so a hop that stops answering is replaced after 30 s
  rather than 90 s.
- Measured on a Sky-proxied remote with a private tunnel beside the hub's
  own, three rounds: an 800 KB JSON page moved at 98–133 KiB/s plain and
  351–410 KiB/s compressed; a health request took 1.5 s plain and 1.0 s
  compressed; 512 KB of random bytes gained nothing. Verified with unit tests
  (argv with and without compression, stream sockets routed to the stream
  tunnel while port tunnels stay on the main one, three tunnels per remote
  with the stream port kept out of the registry) and the existing tunnel
  supervision tests. Takes effect on a hub once it is restarted.

## 2026-10-07 — A message sent while Claude waits in a command reaches the model at once (server, source only)

- A message sent into a running Claude turn used to reach the model only when
  its current tool call returned; an `until … sleep` wait in Bash held one for
  nine minutes while the chat showed only "Working". The server now marks the
  injected frame for immediate delivery (`priority: "now"` with a human
  origin) while a top-level tool call is in flight. Claude Code 2.1.292 then
  moves the running command to a background task without interrupting it,
  tells the model so, and the message is answered right away; the command's
  own result still arrives when it finishes. A message sent while the model is
  generating text is delivered as before, since "now" would cut that response
  short.
- Verified with unit tests (the frame during and after a tool call, a
  subagent's calls ignored) and against an isolated server with the real CLI:
  run-now on the queued message produced the background move in 0.6 s, the
  tool result in 1.1 s and the reply in 3.4 s, while the same message without
  the marker stayed queued for the whole command. Takes effect on a server
  once it is redeployed.

## 2026-10-07 — Desktop package 111 and Android build 55 (local package and APK)

- Packages the entries below recorded since package 110 and build 54:
  Settings → Server gets "Update & redeploy all"; the local server is named
  "local"; Stop leaves background Claude agents running when the model is
  idle and a failed health probe is named; the Canvas table of contents rests
  at the right edge and slides out on hover. Each entry records its own
  verification. The server-side parts (Stop by release, the stuck-run audit
  bounds) take effect on a server once it is redeployed.
  Availability: local package and APK.

## 2026-10-07 — The Canvas table of contents rests at the right edge and slides out when the pointer reaches it (desktop, source only)

- With a mouse, the floating table of contents now rests off the right edge
  of the preview, leaving a 6px strip that still shows the current section's
  accent bar. Moving the pointer to the right edge level with the strip
  (within 16px of the edge) slides the panel out to where it sat before. It
  slides back 300ms after the pointer moves above or below the panel, more
  than 10px to its left, or off the Canvas page; coming back within those
  300ms keeps it out. Tabbing onto an entry also slides it out until focus
  leaves. Clicking an entry with the mouse leaves no focus on it, so later
  key presses do not hold the panel out. The header button still turns it
  off entirely.
- The Android app shares the page script. The resting position applies only
  where the primary pointer can hover, so touch screens keep the panel open
  as before.
- Verified with a DOM test of the page script (the edge beside the strip, the
  edge above it, a pointer that stops ahead of the sliding panel, a brief
  stray, the close delay, leaving the page, a hidden panel), which fails on
  the previous script; the Android page and contract tests (both apps still
  carry the same script); and the desktop type check. Accepted in the built
  desktop app against an isolated server (20 checks): the resting strip and
  its accent bar, sliding out at the edge and on the strip, clicking an entry
  and pressing keys afterwards, closing once the pointer is over the report,
  no change at the edge above or below the strip, a pointer stopping ahead of
  the slide, wheel scrolling at rest, Tab focus, the element picker, and both
  themes. Pointer input was dispatched through CDP. A window-level CDP move
  into the chat gives the canvas page no leave event, so leaving the page
  straight from the open panel was checked with a move dispatched on the
  canvas frame outside its bounds. A real-cursor attempt at that path was
  disturbed by other pointer input on the test machine, so it remains
  unverified with a real cursor. Not exercised in the Android app.
  Availability: source only.

## 2026-10-07 — Stop leaves background Claude agents running when the model is idle; a failed health probe is named (desktop and server source)

- Server: Stop on a Claude chat whose model has already answered and is only
  waiting for its background agents or shells no longer interrupts the CLI.
  The run ends with the model's answer, the tasks keep running on the chat's
  connection, their records stay "running", and the next message adopts them
  (the same release a queued message already used). The Claude CLI kills a
  turn's background agents when that turn is interrupted; a Stop while the
  model is still working interrupts the CLI as before, and that still ends
  the turn's background agents. Stop still cancels a pending permission
  prompt, including one raised by an agent that keeps running.
- Desktop: when a request such as Stop has to re-validate the server and the
  health probe it waits on fails, the error names the server and the probe
  failure ("Health check for “X” failed, so the request was not sent: …")
  instead of "The server profile has not passed its identity check."
- Verified with server unit tests (release versus interrupt in Stop, kept task
  records), the Electron service test and type check, and an isolated server
  over HTTP: a background agent is launched, Stop arrives while the model is
  idle, the run ends with the answer, the agent is still running and listed as
  running, and the next turn adopts it and reports its result. The new
  desktop error text was not exercised in the built app: it needs a server
  whose health probe fails during a request. Known limit: an agent that
  finishes while no run is open keeps its "running" card until a later
  snapshot; the model's own reply to that completion is imported from the
  transcript. Availability: source only.

## 2026-10-07 — The local server is named "local" on the desktop and Android (desktop and Android source)

- The desktop named its local server profile after its address
  ("127.0.0.1"); Android named the hub after its Tailscale host name or its
  server identity. Both now call it "local". On the desktop that is the
  profile at 127.0.0.1:7850; on Android it is the profile the other servers
  are proxied through. Saved profiles still carrying one of the generated
  names are renamed when settings load; a name set by hand is kept.
- Verified with settings tests on both clients (generated names become
  "local", a hand-set name and other servers' names stay) and the built
  desktop app, whose Server settings list the seeded "127.0.0.1" profile as
  "local". Not yet checked in the Android app. Availability: source only.

## 2026-10-07 — Android build 54 (local APK)

- Packages the Android part of the stuck-run audit entry below: the running
  dot is no longer cleared when a run starts. No desktop change since
  package 110, so no new package.
  Availability: local APK.

## 2026-10-07 — Settings → Server gets "Update & redeploy all" (desktop source)

- One button in the Servers heading restarts the local server through its
  LaunchAgent and waits until a new server instance answers. It then
  redeploys each remote server from it, one at a time, and runs
  `claude update` and `codex update` on the local server and on each remote
  right after that remote's redeploy, also when the redeploy failed. Each row
  shows its own step and ends with the CLI versions or the errors.
- Restarts stop running chats, so the button first lists the servers that
  have running chats or could not be checked, and asks "Update anyway" before
  changing anything.
- Verified with service and component tests, which fail when the wait for the
  new instance is removed, when the old instance is accepted, or when a failed
  redeploy skips the CLI updates; with a real launchd restart of an idle,
  isolated AgentsServer under a temporary LaunchAgent (new process and
  instance id within 7 s); and with the built desktop app against the live
  hub in English and Chinese up to the confirmation, with no restart,
  redeploy or CLI update reaching the hub. The forced path was not run
  against the live hub and remotes. Availability: source only.

## 2026-10-07 — Stuck-run audit: every wait a Claude or Codex run can enter is now bounded (server, Android)

- After the dropped-background-task incident, five parallel reviews (hub
  event logs since 2026-10-04, the Claude SDK client, the Claude run loop,
  the Codex app-server channel, the queue and client state machines) looked
  for other states in which a run keeps showing "working" with nothing left
  to end it. The log review found no further real stall in four days: apart
  from the fixed ledger case (three stalls, about three hours), the long
  silences were the agent's own waits on background shells, slow starts on
  two chats with 20–28 MB event logs, and hub restarts. The code reviews found
  the following latent waits, each bounded only by the six-hour idle kill or
  by nothing at all; all are closed here.
- Claude (Agent SDK transport):
  - A task completion that reached the server between two runs, or before the
    next run's acknowledgment, was dropped before it could leave the in-flight
    ledger, so the next run's answer was held back as if the task were still
    running. Removals now apply to every frame; additions still require an
    acknowledged run (a resumed session replays old task starts).
  - A run whose tasks had all ended without the CLI waking the model (the
    task was dropped) now ends with the answer the model had sent after a
    120-second grace, instead of waiting for the idle kill. A fresh CLI
    process starts with an empty ledger.
  - A follow-up injected into a working turn whose Result arrived first was
    held back until the CLI replayed the follow-up; if the CLI never does,
    the held Result is delivered after 30 seconds, and Stop delivers it at
    once.
  - When the idle kill fires on a run that only a still-running background
    task kept open (a dev server, a tail), the run now ends cleanly with the
    model's answer and the task stays on the chat's connection, instead of
    ending as a stream failure that kills the task.
- Claude (`claude -p` transport, used by jobs and clients without the
  interactive capability): the CLI's stderr was read only after the process
  ended. MCP servers inherit that pipe, so a chatty one could fill it and
  block its own tool call until the idle kill, and a daemonised grandchild
  holding the pipe open made the post-exit read wait forever. stderr is now
  drained while the CLI runs, keeping a bounded tail for the error message.
- Codex: a parent turn that waits for its subagents to end had no bound at
  all (a child terminal the observer missed held the chat busy until Stop);
  the wait now re-reads the spawn tree every 60 seconds, prunes children the
  app-server lists as ended, and ends as completed at the idle limit. A turn
  waiting for the user's approval or answer no longer counts as idle (it was
  killed after six hours and, from the thirtieth minute, appended an
  idle-warning row every five seconds); the warning is now appended once per
  silent stretch on every Codex turn.
- Android: the running dot was cleared at the start of every run because the
  pushed summary's agent-visible event type still named the previous turn's
  end; it now reads the event type that includes turn starts.
- Reviewed and left as they are, each with a user action that ends it: a run
  waiting on a permission or question card (the card is visible and durable);
  queued messages held after an explicit Stop (they show as paused with Send
  now); a Force Send whose five-second stop times out leaves the predecessor
  without a terminal row until the successor starts; a chat whose Claude Stop
  recovery cannot commit rejects new messages with an error until the server
  restarts. These are recorded for a later pass.
- Verified with new tests: the ledger gap between runs, the awaiting-wake and
  follow-up-replay graces, the Codex approval pause, the Codex child probe,
  plus the client, runner, print, Codex runner and isolated Codex suites and
  the mobile type check. Not exercised in a real app: the Codex child probe
  and the print-transport stderr pressure (reproduced in reasoning only).
  Availability: source; the hub and remotes need a restart, the Android
  change ships with the next APK.

## 2026-10-07 — A background task the CLI dropped no longer keeps every later Claude run open (server)

- A Claude chat on the Agent SDK transport showed its final answer but stayed
  "working" for a long time, and each earlier run of that chat had ended only
  when the next message arrived. Cause: a background shell started at the end
  of one turn was dropped by the CLI when the next message arrived; the CLI's
  next task snapshot no longer listed it, but it never sent a completion
  notification, and the server's in-flight task ledger removed a task only on
  such a notification. The stale entry made the server treat every later
  Result on that connection as intermediate, so runs waited for a task that
  no longer existed (bounded only by the six-hour idle limit).
- The server now reconciles its ledger with each task snapshot the CLI sends:
  a task the snapshot no longer lists, or lists as finished, no longer holds
  the run open. Tasks that are still listed behave as before.
- Verified with a new SDK client test (a dropped task followed by a Result
  ends the run) and the client and background-release test modules. Found on
  the local hub with the chat's event log: one task of seventy never reported
  completion and vanished from the snapshot taken thirty seconds later.
  Availability: source; the hub and remotes pick it up on their next restart.

## 2026-10-07 — Desktop package 110 and Android build 53 (local package and APK)

- Packages the five entries below, recorded since package 109 and build 52:
  a message sent while Claude works no longer stops its command; a remote
  server's SSH host and install directory can be edited; editing a message
  after stopping Claude rewinds to that message; Canvas previews get a
  floating table of contents; the mobile app can resume a provider session or
  import CLI chats. Each entry records its own verification. The server-side
  parts take effect on a server once it is redeployed.
- Not yet exercised in the built apps: pressing Send now on a queued message
  while Claude runs a command (accepted against the server with the real
  Claude CLI only).
  Availability: local package and APK.

## 2026-10-07 — The mobile app can resume a provider session or import CLI chats from the server (Android and iOS source)

- The desktop sidebar's Resume button opens Import Chat: resume one Claude,
  Codex or Cursor session by its ID, or pick chats from the CLI history on the
  server host. The mobile app had no entry point for either; its client could
  already send a provider session ID, but no screen used it.
- The mobile sidebar now has a Resume chat button between New folder and New
  chat. It opens the same flow as desktop: a session-ID field that opens the
  chat already using that ID, imports a matching session from server history,
  or asks for the agent and working directory before creating the chat; and
  the server history grouped by working directory, with search, multi-select
  and import in the server's batch size. Servers without history import still
  resume by ID.
- A typed ID that a chat already uses opens that chat. The app's chat list
  holds summary rows without provider IDs, and the server accepts a second
  chat on a provider session that another chat uses, so the app reads the
  server's full chat rows before it creates a chat.
- Closing the sheet during an import does not stop it: the remaining batches
  are sent and the chat list is refreshed, as on desktop. On a phone the
  resumed chat opens before its timeline finishes syncing.
- A manual Cursor resume by ID no longer requests a history import, as on
  desktop.
- Verified with 13 rendered dialog tests, parser tests ported from desktop,
  the mobile type check and the mobile test suites. The dialog tests cover
  batching, partial failure, every ID path, old servers, a server switch or
  a close and reopen during a request, and a submit during the history scan.
- Accepted on an Android emulator with sideload build 51 from this source,
  against an isolated AgentsServer from the same source (API contract 28),
  with disposable Claude and Codex sessions. Two chats were imported from
  history. One session resumed by ID opened with its history, and a
  follow-up in it was answered from the original Claude session's context.
  The ID of an imported chat opened that chat with no import or create
  request. An unknown ID created a chat after the agent and directory step.
  Close sent no request. The five sidebar buttons keep full 44 dp targets in
  the narrowest two-pane rail. At phone width the resumed chat opened full
  screen. Dark and light themes were checked.
- Changes made after review are covered by the tests above but were not run
  on the emulator: the guard against submitting during the scan, imports that
  continue after Close, opening the chat before its sync, a second list
  refresh when a refresh already in flight predates the new chat, and the
  failed-batch message. Not exercised on iPhone or iPad.
- The server's history scan took 10–32 s on a host with more than 500
  transcripts. Desktop and mobile both give that request 30 s.
  Availability: source only.

## 2026-10-07 — The mobile test suites pass again (mobile tests)

- The mobile suites had 7 failing tests on main. Six had not followed
  intended source changes: the Claude `/goal` refactor, ready-backend
  filtering for a new chat in build 51, the link long-press menu in build 45,
  file links outside the working directory in build 49, the per-send
  idempotency key, and two Markdown dependencies and a `linkify` option
  missing from a test mock. Their assertions now check the current behavior.
- The seventh found that the waiting-for-you banner bypassed the app
  text-size setting. The banner now uses the app's text component; this was
  not exercised on a device.
- The type check and every mobile suite pass: 398 contract tests with one
  skipped where no iOS project is generated, 116 unit test modules, and the
  component and file-transfer tests.

## 2026-10-07 — Canvas previews get a floating table of contents that can be turned off (desktop and Android, source only)

- A long Canvas report had no way to see its sections or jump between them.
  The preview now shows a translucent, blurred-backdrop table of contents
  floating at its right edge, listing the report's h1–h3 headings, which
  include the SDK's H1/H2/H3 and Card titles. It marks the section in view
  as the report scrolls, and clicking or tapping an entry scrolls to that
  heading. It appears only when a report has two or more headings. It hides
  while you pick an element to comment on, and in-page find does not match
  its text.
- A new header button (desktop, beside Find) and top-bar button (Android)
  turns it on or off. It is on by default; the choice is remembered on the
  device and kept across reloads and other Canvases. The button is disabled
  when the report has fewer than two headings. The desktop header's wrap
  points moved by the new button's width, so its controls stay on one row
  down to 480px (700px with the Canvas picker).
- One page script draws it on both platforms. It lives in a shadow root under
  an unstyled custom element, so a report's own element styles, such as `nav`
  or `button` rules, do not change it.
- Verified with a DOM test of the page script (headings, indentation,
  current section including headings inside hidden subtrees, click-to-scroll,
  live updates, find excluding it, fewer than two headings), pane tests for
  the toggle, its persistence and its reset on a new page, the Android page
  and contract tests (including a check that both apps carry the same
  script), and both type checks. Accepted in the built desktop app against an
  isolated server (25 checks): it opened from Outputs, then clicks, wheel
  scrolling, find, collapsing a section, turning it off and reloading,
  element picking, its translucency in both themes, the narrowest pane, both header wrap
  points, and a report that styles its own `nav` elements. Not exercised in
  the Android app: no package was built for this change, so the Android
  screen layout on a phone is unverified. Availability: source only.

## 2026-10-07 — Editing a message after stopping Claude rewinds to that message, not to an older completed reply (server)

- Rewinding a Claude chat (editing an earlier message) forked the native
  session at the last completed reply before that message. A turn ended by
  Stop, or by a Send now that replaced it, has no completed reply. In a chat
  whose recent turns were all stopped, the fork point therefore moved back to
  an older turn: Claude forgot the stopped turns that stayed in the timeline.
  When Claude had also auto-compacted the session since that older reply, the
  rewind was refused with "Claude compacted this session's context after its
  last completed reply" although the edited message came after the
  compaction. Observed on a remote chat where four rewinds in a row were
  refused this way; its last completed reply was an hour and one compaction
  behind the edited message.
- The rewind now forks at the transcript row the edited message continued
  from. Claude Code links every transcript row to its parent, so that row is
  the session exactly as it was before the message, stopped turns included.
  When the message's own row cannot be found (for example a provider command
  such as /compact), the rewind forks at the last completed reply as before.
  A message sent at or before a compaction is still refused, now worded
  "Claude compacted this session's context after the point it would resume
  from"; the fork action shares this wording. One case that previously reset
  the chat to a fresh Claude session because no completed reply survived is
  now refused like any other rewind: the message's fork point sits behind a
  compaction. No desktop or mobile change.
- Verified with the rewind, fork and compaction test modules, including new
  tests: a message after stopped turns forks at its own row although the last
  completed reply sits behind a compaction; a message sent before a compaction
  is still refused, also when no completed reply survives; the row lookup
  skips an earlier identical prompt and sidechain, compact-summary and
  tool-result rows, and a later message with the same prefix does not stand
  in for a row that was not found. Accepted against an
  isolated server with the real Claude CLI: a completed turn, a turn stopped
  during a 120-second command, a third message, a rewind to the third message
  and a follow-up that listed the codewords from both the completed and the
  stopped turn; the forked transcript continues from the interrupted row. The
  same steps against the previous server listed only the completed turn's
  codeword. The rewind was driven over the server's HTTP API; the desktop and
  Android edit actions, which call the same endpoint, were not exercised, nor
  was a fork point that a server crash left at an unanswered tool call.
  Availability: source; servers need a redeploy.

## 2026-10-07 — A message sent while Claude works no longer stops its command (server, desktop, Android)

- Sending a message with Send now while a Claude chat ran a command stopped
  the run: the command was killed, the chat showed "You stopped", and the
  message started a new run. Every Claude run carries its chat-scoped
  provider authority, and Send now reused a running Claude turn only for runs
  without one, so in practice every follow-up stopped the run.
- The server now injects such a message into the working turn, as Claude
  Code's own composer does: the running tool and any background tasks finish,
  the model reads the message at its next step, and the run keeps its id,
  owner and authority. If the turn ends before the CLI has taken the message,
  the run stays open and the CLI answers it in the same run. The timeline
  shows the message inline on that run and the queue
  row is removed; queue recovery after a restart, rewind, history search,
  summaries, forks, exports and the shared-chat transcript treat it as a
  delivered user message, as they treat a Codex goal follow-up. A message that
  needs a new run (a provider command, a purpose, new chat or team references,
  another model or effort) still stops the run as before, and a run that
  started without provider authority still falls back to stopping and
  restarting. If the CLI cannot take the message because the run is already
  stopping, the message returns to the queue and Send now reports the
  deferral; if delivery cannot be confirmed, the message is not sent again and
  the chat's CLI process is retired when the run ends.
- Desktop and Android treat a Claude follow-up accepted this way like a Codex
  native steer: drawn inline on the running turn, removed from the queue and
  its caches.
- Verified with the SDK client tests (injection into an acknowledged run, a
  turn that ends before the CLI takes the message, waking a run kept open only
  by background tasks), the runner tests (an injected follow-up finishes in the
  same run without an interrupt; a follow-up the CLI cannot take returns to
  the queue on an authority-bearing run; an unconfirmed delivery is not
  requeued and retires the CLI process; the existing logical-run replacement
  for runs without authority), the queue recovery, projection, transcript and
  admission tests, the desktop and mobile timeline and queue tests and both
  type checks. Accepted against an isolated server with the
  real Claude CLI: while a 55-second foreground command ran, Send now returned
  without an interrupt, the command process survived and finished, one run
  ended with both answers, and the queue was empty.
  Availability: source; servers need a redeploy, and the desktop and Android
  timeline change ships with their next package and APK.

## 2026-10-07 — A remote server's SSH host and install directory can be edited (desktop)

- The Edit form of a server in Settings → Server offered only the local name.
  For servers the local hub deploys over SSH it now also shows the SSH host,
  prefilled, and the install directory. An empty install directory keeps the
  current one; with a new host it uses that host's default. Saving a new host
  or directory asks the hub to move the server: the hub deploys AgentsServer
  at the new location, this server connects to the new install, and the form
  shows the deploy log. Chats stay with the previous install, which keeps
  running. If the deploy fails, the hub already points the server at the new
  location, and the error says that Redeploy retries there. The local
  server's own address is not editable.
- The hub already supported this move (`PATCH /api/admin/remote-servers/{id}`);
  the desktop client now calls it. No server change.
- Verified with new desktop tests: the client's request, a move through the
  service whose deploy fails, the edit form, and Save after an add whose
  switch failed, which no longer starts a move. The type check passes.
  Accepted against an isolated hub: the desktop client's PATCH was accepted,
  an unchanged host returned no job, and a move to an unresolvable host
  updated the hub's registry and returned the deploy log and the SSH error.
  In the built app with an isolated profile on the local hub, the form showed
  the SSH host and install directory for remotes and only the name for the
  local server, and the new IPC call returned the service's rejection for the
  local server. Not exercised: a completed move to a reachable host, and
  Cancel during a move. Availability: not yet packaged.

## 2026-10-07 — A standalone job's run chat stays out of the sidebar until it is opened or archived (desktop package 109, Android build 52)

- When a standalone scheduled job fired while its chat was busy, the run chat
  it opened appeared in the sidebar as an ordinary chat for the minutes it
  ran, then moved to Archived. The chat's job card already said the run was in
  a new chat, on desktop with an "Open run chat" link; Android had no link.
- Both sidebars now list such a run chat only while it is the open chat or
  once it is archived; the folder counts follow. The job card is its door: on
  desktop and Android it reads "Running in its own chat · Open" while the run
  is running and "Open run chat" afterwards, and opening it shows the chat
  with its sidebar row. Nothing changes server-side: the run still executes in
  its own chat and is archived when it ends.
- Verified with the desktop sidebar test (a live run chat is listed only while
  selected, an archived one under Archived, search follows the same rule), the
  timeline row and localization tests, the mobile session-order test (new
  case), the sidebar, scheduled-job and Android contract tests, and both type
  checks. Accepted against an isolated server with real Codex: while the
  parent ran a long command and the job's run chat ran, the built desktop app
  and the Android emulator showed no row for the run chat, the parent's card
  showed "Running in its own chat · Open", opening it showed the chat and its
  row, and after the run ended the chat appeared under Archived.
  Availability: local package and APK.

## 2026-10-07 — A server keeps answering while its secure-peer database waits on a stalled disk (server)

- Two remotes stopped answering every request when the network filesystem
  holding their state lost two of its storage targets. A stack dump of each
  showed the same chain: one worker thread waited in the kernel on a SQLite
  file on those targets; a second, expiring pending pairings, held the
  secure-peer runtime's lock while it waited inside `sqlite3.connect`; and
  `/api/health` took that same lock on the event loop to report the Team Mail
  hint capabilities, so the event loop stopped and nothing else was served.
- Health now computes both Team Mail hint descriptors in one background
  probe, bounded like the Team Hub capability (0.25 s by default). If the
  probe has not finished, health answers with both descriptors in their
  documented disabled shape; later polls reuse the probe still waiting
  instead of starting another. The descriptors are unchanged when the probe
  finishes in time.
- Verified with a new test that holds the secure-peer lock for 2 s from
  another thread: health answered in under 1 s with both descriptors
  disabled (before the change it waited the full 2.03 s), and with the
  health, Team Hub and Team Mail test modules (410 pass). Accepted against
  isolated servers built from main and from this change while another
  process held an exclusive lock on the secure-peer client database: on main
  neither `/api/health` nor an `/api/jobs` request sent 0.3 s later answered
  within 30 s; with the change health answered in 0.51–0.55 s and
  `/api/jobs` in 0.05 s. Not exercised against a real stalled filesystem.
  Only the health path from the stack dump changed; other requests that
  take the secure-peer lock on the event loop were not audited. Server only;
  not deployed. Remotes need a redeploy, and the hub a restart, to pick it up.

## 2026-10-07 — The hub no longer runs out of file descriptors when a remote stops answering (server)

- When a remote AgentsServer stopped answering while its ssh forward still
  accepted connections, every request the hub proxied to it waited for a
  response with no read deadline, and kept waiting after the client gave up.
  The clients' periodic polls pinned about nine more upstream sockets a
  minute; after 23 minutes the hub reached its 256-descriptor limit, stopped
  accepting connections and could not open its databases, so local chats and
  the other remotes became unreachable as well.
- A proxied request now lives only as long as its client. Once the request
  body has been forwarded, the hub watches for the client's disconnect; if it
  comes before the remote answers, the hub cancels the upstream request, which
  closes its connection. Responses that have started streaming are unchanged.
- Verified with a new regression test (an upstream that accepts and never
  answers: after the client leaves, a GET and a POST with a body each close
  their upstream connection; on main the connection stays open) and the
  remote proxy test modules (45 and 77 pass). Accepted against isolated
  servers built from main and from this change, with a remote whose port
  accepts and never answers: 30 requests abandoned after 0.3 s left 30 open
  upstream connections on main and none with the change, and main's shutdown
  then had to cancel 30 hung handlers. Through the changed server, ordinary
  traffic to an answering remote (GET with a query, a 70 KB upload, a JSON
  POST, a streamed response, HEAD) returned the expected statuses and bodies.
  The desktop app was not driven; its requests reach the hub the same way and
  close their connection at the client deadline. Server only; not deployed.
  The hub needs a restart to pick it up.

## 2026-10-07 — Android offers "New Cursor chat" only on a host whose Cursor CLI is ready (Android build 51)

- A folder's menu on Android listed "New Cursor chat" on every server, because
  the list came from the server's `cursor_backend` capability, which says the
  server software supports Cursor, not that the host has the Cursor CLI. The
  runtime catalog's Cursor diagnostic on the hub and the remotes says
  "missing". The desktop's folder menu already consulted that diagnostic.
- The Android folder menu now lists a backend only when a chat can start on
  it: Claude and Codex always, Cursor only while the host's Cursor CLI is
  ready. A quick new chat falls back the same way instead of inheriting a
  Cursor default the host cannot run. The settings and job pickers keep
  showing Cursor disabled with the reason, as the desktop does.
- Verified with the runtime catalog unit tests (new ready-backends case), the
  sidebar and Android contract tests, the mobile type check, and on the
  emulator against the hub, whose Cursor CLI is missing: the General folder's
  menu shows New Claude chat and New Codex chat only. Availability: local APK.

## 2026-10-07 — A background Claude agent shows as running, and a message sent while agents run no longer kills them (server, desktop package 108, Android build 50)

- A Claude subagent started with `run_in_background` showed "completed" the
  moment it was launched, on desktop and Android: the Agent tool returns a
  launch receipt at once, and both clients treated that tool result as the
  agent's completion. The server's own snapshot already knew better. Both
  clients now keep an agent launched in the background, or reported by the CLI
  as a background task, running until its task frame or a snapshot ends it;
  the receipt is logged as "Running in the background".
- While background agents ran, the chat stayed "Working" and a new message
  waited in the queue until they finished, so the way to talk to the chat was
  Stop, and Stop kills the agents: the CLI's interrupt stops every background
  task, agents and shells alike (measured through the Agent SDK while the
  model was idle and while it was in a tool). A message queued while a Claude
  run is waiting only for background tasks now ends that run with the model's
  own reply and starts immediately; the agents keep running on the chat's CLI
  connection, the model answers the message, and the agents' completion wakes
  it inside the new run. Stop keeps its meaning: it interrupts the CLI and
  therefore ends the agents too.
- Verified with the SDK client tests (88 pass, including the release of a
  waiting run to a queued message, with the agent's own frames leaving the
  parent idle), a new server test for the queue hook, the desktop and Android
  subagent parsers (new background-launch cases), and the mobile Android
  contract tests. Accepted against an isolated server with real Claude agents
  over the interactive transport: a background agent kept its run open until
  it finished and the parent reacted; a follow-up sent while a second agent
  ran ended the waiting run within a second with the parent's reply, started
  as its own run, was answered while the agent's shell was still running, and
  that run then waited for the agent and ended with the parent reacting to it,
  with no killed-task frame. The built desktop app and the Android emulator
  showed the background agent as running after its launch receipt. Server
  part not deployed; the hub needs a restart and remotes a redeploy.

## 2026-10-07 — Claude chats may run Bash in the background; the chat waits for it and the shell's completion wakes the model (server)

- A Claude chat's PreToolUse hook denied every background Bash call, with the
  reason that AgentsDock could not keep the shell attached or wake the chat
  when it finished. That was true of the one-shot `claude -p` transport, whose
  CLI closes its input with the reply and kills background shells five seconds
  later. The interactive Agent SDK transport the desktop and Android apps use
  keeps one CLI process per chat with its input open, and already kept a run
  open for background subagents: a Result that arrives while one runs ends
  only that model turn, and the subagent's completion wakes the model for a
  later Result.
- Background Bash now joins that path. `run_in_background` is admitted; the
  server treats the CLI's `local_bash` task like a background subagent, so the
  run stays open after the model's turn ends, the task's completion wakes the
  model inside the same run, and the run ends with the model's final reply.
  Stop interrupts the run and kills the shell with the chat's CLI process; a
  killed task reaches the next turn as a tracking-lost receipt as before.
  Shells detached with `nohup`, `disown`, `setsid` or `&` are still refused,
  and the refusal now names `run_in_background` as the tracked alternative.
  The Claude prelude says the same, except on `claude -p` turns (clients
  without the interactive capability, scheduled standalone runs), which keep
  the foreground-only rule because that CLI exits with its shells.
- Verified with the SDK client tests (84 pass, including a new test that a
  Result with a running `local_bash` task does not end the run), the
  background reconciliation, subagent snapshot and admission modules, and
  the system prompt rendered for both transports. Accepted against an isolated
  server with a real Claude chat over the interactive transport: a 40-second
  background command was admitted, the model replied "started" and ended its
  turn, the run stayed open for 48 seconds, the task's completion woke the
  model, which read the file the command wrote and replied "finished", with
  exactly one `turn_finished`; a second run with a 600-second command was
  stopped 3 seconds after the model went idle: the run ended as stopped nine
  seconds later, the shell was gone and the chat was idle. The same script
  over the print transport showed the CLI killing the shell five seconds after
  the reply, which is why that transport keeps the old rule. Server only; not
  deployed. The hub needs a restart and remotes a redeploy to pick it up.

## 2026-10-07 — A chat link to a file outside the working directory opens on Android (server + Android build 49)

- Tapping a Markdown link such as `../../tmp/inv_kazheng/media/clip.mp4` in a
  chat on the phone showed "Mobile can open files and folders only inside this
  chat's working directory". The desktop has opened such links since package
  104; the phone resolved them only to "outside".
- The phone now resolves a link the way the desktop does: a path inside the
  working directory opens in the workspace browser as before; a relative link
  that climbs out of it is resolved against the working directory, and that
  file, an absolute path, or a `~/` path opens in a new read-only file viewer.
  Text and Markdown load through the server's existing absolute-file route;
  images and PDFs preview, and any file downloads or shares, through two new
  server routes, absolute-preview and absolute-download, which apply the same
  canonical-path, no-follow, size and media-type rules as the workspace routes
  and never list a directory. Videos show the same download-or-share notice
  as workspace videos. Only a link that climbs above the filesystem root, or
  out of a chat without a working directory, is still refused, with a message
  that says the link names no file. The workspace info and the health
  capability advertise `absolute_file_transfers`; on an older server the viewer
  still opens text and reports that downloads need a server update.
- Verified with the server workspace tests (55 pass, including a new test that
  previews and downloads files outside the workspace and rejects relative,
  traversing, symlinked and directory paths), the mobile type check, and the
  mobile test suite (390 pass; the four failures are pre-existing and in files
  this change does not touch). Accepted on the Android emulator with build 49
  against an isolated server running this source and a real Claude reply:
  tapping the note link opened the Markdown read-only with its path in the
  header, the chart link showed the image preview, the clip link showed the
  download-or-share notice, and Share produced the system share sheet with
  the file; the server log shows one absolute-file, one absolute-preview and
  one absolute-download request, all 200. iOS not exercised. The server part
  is not deployed; the hub and the remotes still refuse the preview and
  download routes until they run this source. Availability: local APK.

## 2026-10-07 — A standalone scheduled job opens a run chat only while its chat is busy, and that chat is archived when the run ends (server + desktop package 107)

- Since package 105 every run of an independent (standalone) job started a
  new chat, whether or not the job's chat was busy, and the run chats stayed
  in the chat list as ordinary chats: a job that runs every 30 minutes added
  a chat per run. The change had announced the new chat for a busy parent only.
- An independent run now opens its own chat only while the job's chat is
  busy (a running turn, Stop cleanup or provider maintenance). An idle chat
  hosts the run itself with a fresh provider context, as before package 105.
  When a run that opened its own chat ends, the server archives that chat
  unless a follow-up is already queued there, so finished runs leave the chat
  list; the parent's job card keeps the result and its "Open run chat" link,
  which opens the archived chat. Restart recovery looks for the admitted
  occurrence in the parent chat first and in the newest run chat otherwise.
  The capability is now `standalone_runs_open_new_chat_when_busy`; the job
  dialog describes the behaviour from it, and older desktops fall back to
  the generic independent-runs text.
- Verified with the updated server regressions (idle parent hosts the run,
  busy parent opens the run chat, archive on finish and on stop, no archive
  with a queued follow-up, an archive failure keeps the report, two-pass
  restart recovery; the standalone-chat, job schedule and update endpoint
  modules pass except one endpoint test that reads the real host's free
  memory and fails on this machine below 4 GiB free), the desktop type check,
  and the job dialog and localization tests (89 pass with a longer per-test
  timeout on this loaded machine). Accepted against an isolated server with
  the real Codex provider: a manual run on an idle parent was admitted in the
  parent and created no chat; while the parent ran a 90-second command, the
  next manual run opened a run chat with the job marker, folder and
  directory, the parent card closed with the result, and the run chat was
  archived within a second, with the parent left unarchived. Package 107
  carries the desktop part; the server part was deployed to the user's remote
  server on request.

## 2026-10-06 — A terminal tab shown while it is still connecting gets its visible size (desktop package 106)

- A terminal tab could run its shell at 80 columns inside a much wider view.
  fish's right prompt stopped near column 80, and each redraw of a long
  command line overwrote the one before it. Every tab stays mounted. A hidden
  tab cannot be measured, so it connects at the terminal's default 80×24, and
  the server sizes the shell's pty from that connect request. If the tab was
  shown before the connection finished, the resize was dropped because no
  socket was open yet. On a remote reached through the hub, that window lasts
  seconds. After connecting, the terminal never sent the size again.
- After the shell attaches, the tab now sends its current grid size.
  Re-sending an unchanged size does not signal the shell.
- Verified with a new TerminalSurface test that fails without the change, the
  type check, and the built desktop app against an isolated server behind a
  proxy that delays only the terminal WebSocket handshake by 4 s. Before the
  change, `stty size` in the tab reported 24 80 while the tab showed 148
  columns. After it, the report was 57 148, the same as without the delay.
  Output already recorded at the wrong width is replayed unchanged on
  reconnect. Package 106 (`AgentsDock-0.2.0-106-mac-arm64.pkg`) was attached
  to the working chat. Availability: local package.

## 2026-10-06 — A Claude goal can be started or replaced while Claude is working (desktop package 105 + server)

- The Claude goal dialog refused to start a goal while a turn was running
  ("Wait for current work to finish") and to replace an active goal without
  Clear & stop first. Claude Code 2.1.288 accepts `/goal` at any time: the
  terminal client runs it as an immediate command, while its SDK input, which
  AgentsServer drives, queues a slash command until the current turn ends
  (verified with a stream-json session: the command is enqueued during the
  tool call and runs after the turn's result).
- Start goal and Replace goal now stay enabled while Claude works. The server
  queues the native `/goal <condition>` command and Force Sends it: the
  current turn is interrupted and the command runs next with its exact text,
  so the new goal takes over at once; the dialog explains this while Claude
  is busy. A Force Send that cannot interrupt yet (provider still starting)
  leaves the command queued for the next turn. Clear & stop is unchanged.
- Verified with the goal route tests (two new cases), the goal dialog tests
  (one new case), the type check and production build, and an isolated
  server plus the built desktop app (offscreen profile) against the real
  Claude CLI: a goal started during a running Bash call interrupted it and
  became active, then a replacement during the goal's own Bash call
  interrupted that turn and the new goal was achieved; click to active goal
  took about 9 s, most of it the existing Stop confirmation. Android already
  offered Stop & set goal (it clears the goal, waits for idle, then sets it)
  and is unchanged. Package 105 (`AgentsDock-0.2.0-105-mac-arm64.pkg`) was
  attached to the working chat; the server part is not deployed.
  Availability: local package.

## 2026-10-06 — A standalone scheduled job runs in its own chat while the parent chat is busy (server + desktop package 105)

- A scheduled job set to run independently never ran while its chat held a
  long Codex goal: the scheduler deferred any job whose chat had a running
  turn, without checking the run context, and posted a DEFERRED card every
  few minutes. The job's own Codex thread shared nothing with the goal; only
  the server's one-run-per-chat slot blocked it.
- Scheduled jobs now follow Codex automations. A standalone job (Codex's
  cron automation) starts a new chat for every run, titled after the job,
  with the parent chat's folder, working directory and settings, so it runs
  whether or not the parent is busy. The run is that chat's first turn, so
  the user can continue it there. The parent chat's job card shows the run's
  result when it ends and links to the run chat ("Open run chat"). A
  chat-context job (Codex's heartbeat automation) still waits for its chat
  to be idle, but the wait is now silent: no DEFERRED card is posted while
  the chat runs a turn. The job dialog explains that each independent run
  starts a new chat when the server supports it.
- Verified with new server regressions (scheduler with a busy parent, run
  chat creation, admission ownership, result report on finish and stop,
  restart recovery; all fail on the previous server), the updated job tests,
  the eight server test shards (the remaining failures also occur on the
  previous server or come from the longer worktree path), and the desktop
  type check and job card, dialog and localization tests.
  Accepted against an isolated server with a real Codex provider and the
  built desktop app: while the parent ran a 100-second turn, the standalone
  job created its chat, which appeared in the sidebar live, and finished;
  the parent card showed the result and opened the run chat; the
  chat-context job posted no card and ran after the parent became idle; a
  follow-up in the run chat kept the run's context. Mobile still shows the
  parent card without the run chat link. Package 105 carries the desktop
  part; the server part is not deployed. Availability: local package.

## 2026-10-05 — A chat link that climbs out of the working directory opens its file (desktop package 104)

- A relative link such as `../sibling-worktree/REVIEW.md` in a reply was
  refused with "That file is outside this chat’s working directory", although
  the same file written as an absolute path already opened read-only through
  the server's absolute-file route. The editor now resolves a relative
  reference with dot segments against the chat's working directory: a result
  inside it opens as a workspace file, one outside it opens through the
  absolute route, and only a path that climbs above the root is still
  refused. Absolute paths and `~/` references keep their existing rules.
- Verified with the workspace editor tests (138, four new cases) and the type
  check. Package 104 (`AgentsDock-0.2.0-104-mac-arm64.pkg`) was attached to
  the working chat. Android still opens only files inside the working
  directory. Availability: local package.

## 2026-10-05 — Open in Zed reaches a Sky cluster from the Dock-launched Zed (desktop package 103)

- Opening a remote chat's directory in Zed failed with "Connection failed,
  retrying" for the OCI clusters. Zed connects with the Sky-generated ssh
  entry, whose proxy verifies the SkyPilot API server's certificate against
  the bundle `sky` points at through SSL_CERT_FILE and REQUESTS_CA_BUNDLE in
  a shell; Zed, launched from the Dock, inherits no such environment, so the
  proxy was refused before the SSH banner (`ssh` from a clean environment
  reproduced it; the same command with the two variables connected).
- The Forward SSH alias AgentsDock writes now carries those two variables
  inline in its ProxyCommand whenever the resolved command is Sky's
  websocket proxy and the bundle is installed, and Open in Zed always names
  a remote through that alias (written right before Zed connects) rather
  than the raw cluster entry, so it works whether or not Forward SSH is
  switched on for the server.
- Verified with the ssh-hosts, Open in Zed and chat header tests and the type
  check, and by connecting through an alias with the inline variables from a
  process with an empty environment. Package 103
  (`AgentsDock-0.2.0-103-mac-arm64.pkg`) was attached to the working chat.
  Availability: local package.

## 2026-10-05 — Forward SSH names a remote server for `ssh` and Zed, and every chat header opens its directory in Zed (desktop package 102)

- Settings → Server gains a Forward SSH control on every hub-registered
  remote. Turning it on keeps a local SSH host alias named after the server
  (`oci_dev`, `nv_l40`, …) the way SkyPilot keeps its cluster aliases: one
  file under `~/.agentsdock/ssh/`, included first from `~/.ssh/config`
  (the Include is added once, the file is created 0600 if missing). The
  alias block holds the options `ssh -G` resolves for the server's host, so
  a hub notation such as `oci@<cluster>` becomes a plain `ssh oci_dev`. The
  file is rewritten when the server is opened in Zed or the hub changes its
  host, renamed when the server is renamed, and removed when forwarding is
  turned off or the server is removed. A server whose name cannot be a host
  alias (spaces, odd characters) is refused with the reason.
- Every chat header now has an Open in Zed button next to the chat list
  toggle: a chat on this Mac opens its directory directly; a chat on a remote
  opens `ssh://<alias or host>/<directory>` in Zed, using the Forward SSH
  alias when the server has one. The working-directory popover's button uses
  the same rule. Zed is a desktop editor, so Android has no counterpart.
- Verified with the new alias-file tests (block contents, 0600 modes, Include
  placement and idempotence, removal), the Open in Zed target tests, the
  settings and server-list tests, the chat header test, and the whole desktop
  suite (3973 tests). On this Mac the alias generated for `oci_dev` from the
  real Sky cluster resolves to the same host-specific options as Sky's own
  alias (the differences are the user's global `Host *` settings, which apply
  once the Include lives in `~/.ssh/config`). A live `ssh oci_dev` could not
  be exercised: the Sky cluster refused new SSH connections at the time
  through Sky's own alias too. Package 102
  (`AgentsDock-0.2.0-102-mac-arm64.pkg`) was attached to the working chat.
  Availability: local package.

## 2026-10-05 — The Changes tab compares any two points of the repository (desktop package 102, server)

- The Changes tab only showed the working tree against HEAD, with staging
  controls. A new Compare mode, modelled on GitLens Inspect, lets the base
  and the newer side each be chosen from the working tree, the staged index,
  HEAD, a branch, a tag or one of the recent commits, or typed as any
  revision (`HEAD~3`, a hash). The file list and the per-file diff follow the
  chosen pair; swapping sides is one click; leaving Compare returns to the
  working-tree view with its staging controls. Staging, discarding and
  committing stay out of Compare mode: a historical pair has nothing to
  stage.
- The server gained three read-only Git routes for it: the recent commits,
  branches and tags; the files differing between two points (untracked files
  included when the newer side is the working tree); and one file's unified
  diff between two points. Revision names are validated (no options, no
  ranges) and resolved before any `git diff`, and the desktop's privileged
  route allowlist admits exactly these three reads.
- Verified with the server's workspace Git tests (real repositories), the
  desktop Changes and editor component tests, and a real-transport run: an
  isolated authenticated server over a repository with two commits and
  uncommitted work, the built app driven over CDP through HEAD against the
  working tree, the first commit against the working tree (three files, the
  untracked one included), the first commit against HEAD (two files, the
  diff rendered), and back to the working-tree view. Package 102
  (`AgentsDock-0.2.0-102-mac-arm64.pkg`) was attached to the working chat.
  The server part is committed but not deployed; Compare on a remote reports
  the update until that server runs it. Availability: local package.

## 2026-10-05 — Terminal tabs on remote servers open at the account's home with the shell's rc files applied (desktop package 101, Android build 48, server)

- A terminal tab on a hub-proxied remote used to open wherever the folder's
  newest chat worked, a workspace path the remote host often lacks, and
  then fell back to the agents' default directory. On the OCI containers
  the login profile also re-exports PWD, so the prompt claimed
  `/workspace/groot` while the shell actually sat elsewhere.
- Desktop and Android now create a terminal tab on a hub-proxied remote
  without a directory; the server starts such a shell in its account's
  home (its own HOME, on the lustre home directory for the OCI remotes),
  and uses home as well whenever a tab's directory does not exist on that
  host. Local servers keep opening terminals in the folder's directory.
- Terminal shells on every server now launch as a login shell that enters
  its directory itself and then execs the interactive shell with the server
  account's HOME (bash, zsh, sh, dash, fish; others keep the plain login
  launch). The login profiles still run, but a container profile that
  rewrites PWD and HOME (the OCI images set HOME back to `/root`) can no
  longer leave the prompt lying or point `~` and `~/.bashrc` at the image's
  home instead of the one the server was installed with. On the OCI remotes
  the lustre home's `.bashrc` now applies, which hands the terminal to fish
  with its configuration.
- Verified with the server terminal tests, the desktop and Android surface
  tests and type checks, the desktop terminal acceptance (typing before and
  after a server restart) against an isolated server, and on the redeployed
  oci_dev and oci_herorun: a tab with no or a missing directory now reports
  the lustre home as both its prompt and its real directory with the
  `.bashrc` aliases present, and `/tmp` is honoured. Package 101
  (`AgentsDock-0.2.0-101-mac-arm64.pkg`) and build 48
  (`AgentsDock-0.1.1-48-sideload.apk`) were attached to the working chat;
  the four remotes run the new server, the hub awaits its next restart.
  Availability: local package.

## 2026-10-05 — Terminal tabs accept typing again (desktop package 100)

- Since terminal and browser tabs replaced the docked chat terminal on
  2026-10-04 (packages 94 to 99), nothing typed into a desktop terminal tab
  reached the shell: output and the replayed scrollback showed, pasting
  worked, keystrokes vanished. The terminal library's custom key handler
  treats a true return as "handled, drop the key", the reverse of the
  xterm.js contract the handler was written against, and it returned true
  for every ordinary key. It now returns true only for the shortcuts it
  claims (copy, select all, clear, rename) and false for everything else.
- Found by reproducing against an isolated server with the built app
  driven over CDP: a second viewer attached to the same shell showed that
  key events never arrived while inserted text did. Verified the same way
  after the fix: typed lines reach the shell before and after the server
  restarts underneath the running app, and the component test now pins the
  handler contract. Package 100 (`AgentsDock-0.2.0-100-mac-arm64.pkg`) was
  attached to the working chat. Availability: local package.

## 2026-10-05 — One event path per client, and a server history revision that proves a cache saw every rewind (desktop package 99, Android build 47, server)

- The two fixes in package 98 (ghost rows after a rewind done while the chat
  was closed; a queued message resurrected by a late send receipt) were both
  instances of one weakness: each client applied events through several paths
  (socket batch, catch-up page, HTTP receipt, local rewind result, older page),
  each with its own bookkeeping, so a mutation handled on one path could be
  missed on another. This change removes the per-path bookkeeping.
- Desktop renderer: every path now feeds one reducer. Rows merge by id; no row
  or file survives inside a tombstone range either side knows; the queue folds
  only rows newer than the sequence it is current for (a page's queue is
  current as of the page's latest sequence, so a receipt the socket already
  passed cannot re-add a consumed queued turn); a row contributes its file only
  when it is newer than the shown tail; the projection generations advance
  only when retained rows change. Desktop main process: one cache ingestion
  for streamed batches, receipts, catch-up, first-open and refresh windows and
  older pages. Rows persist, a tombstone prunes its range even when the row
  write failed, derived caches take only rows newer than the tail, and a
  rewind arriving on the socket reaches the cache at once. Android: the same
  reducer for its snapshot; bookkeeping packets fold into the queue without
  touching a long chat's snapshot unless they changed it.
- The server now keeps a history revision per chat, raised by every rewind and
  history reload and stamped on each tombstone; detail sessions report it.
  Clients record the revision their cache has reached. On reopen, a server
  revision beyond what the catch-up page's tombstones reach means a deletion
  the cache never saw: the window is rebuilt from the server and older paged
  rows are dropped (the desktop logs "cached history revision behind the
  server"). A one-time desktop cache migration settles tombstones older builds
  stored without applying them.
- Verified with the desktop suite (5215 tests; the two files that cannot bundle
  node:sqlite still fail as before), the Android store and contract suites
  (five pre-existing failures unchanged), the server rewind and reload tests,
  and two review passes. Real transport, desktop: an isolated AgentsServer and
  the built app driven over CDP. Three Claude turns were cached, the app was
  quit, the third turn rewound and a fourth added on the server; the relaunch
  showed the first two turns, "Rewound to here" and the fourth, with no trace
  of the removed one and no safety-net replacement. The SQLite cache was then
  forged (removed rows re-inserted, revision reset): the next launch logged the
  revision gap, replaced the window, and left zero forged rows. Real transport,
  Android: build 47 on the emulator against the same kind of server; the chat
  was opened, the app sent to the background, a rewind and a new turn made on
  the server; the foregrounded chat showed "Rewound To Here" and the new turn
  and not the removed one (screenshots; the timeline text is not in the
  accessibility tree, so that check is visual). The remotes nv_l40, oci_dev,
  oci_herorun and nv_gb300 run the new server; the hub still needs its restart,
  which ends the chat run that issues it and was left to the operator.
  Package 99 (`AgentsDock-0.2.0-99-mac-arm64.pkg`) and build 47
  (`AgentsDock-0.1.1-47-sideload.apk`) were attached to the working chat.
  Availability: local package.

## 2026-10-05 — A rewind done elsewhere no longer leaves ghost turns, and a send receipt no longer resurrects a queued message (desktop package 98, Android build 46)

- A turn rewound from another device while a chat was closed here came
  back as ghost rows when the chat reopened: a broken image in the timeline
  and in Files & media on the Mac, and a toast saying the turn is no longer
  in the chat when it was clicked. The catch-up page carries the server's
  `history_rewound` tombstone, and both apps stored the tombstone but kept
  the cached rows it named. Live rewinds were already pruned; only the
  not-streaming path missed it.
- The desktop main process now deletes the tombstoned range from the
  SQLite cache when the tombstone arrives in a catch-up page, and the
  renderer prunes its whole retained window (rows older than the cache
  window included) and the file list from the same tombstone when it
  merges the delta. A one-time cache migration settles the tombstones
  earlier builds stored without applying them. Android prunes events,
  files and the known total the same way, and a pruned range no longer
  counts as tail eviction, which used to set "more history" spuriously.
- A message queued while a turn was running sometimes stayed as a queued
  row that Remove rejected with "queued turn not found". The send receipt
  (`turn_queued`) arrived after the live stream had already delivered that
  event and the `turn_started` that consumed it, and re-applying the stale
  receipt re-added the row. The desktop now ignores a receipt the stream
  has already passed; Android already did. Reloading the chat cleared the
  row in earlier builds.
- A review pass moved the desktop fix from a cache-window replacement
  (which missed rows outside the window) to the renderer's merge path, and
  added the cache migration and the reconcile-level test. Verified with the
  desktop service, persistence and store tests, the Android store rewind
  test and contract tests, and both type checks; build 46 launches on the
  emulator. Not exercised in the running desktop app against a live remote
  rewind. Package 98 (`AgentsDock-0.2.0-98-mac-arm64.pkg`) and build 46
  (`AgentsDock-0.1.1-46-sideload.apk`) were attached to the working chat.
  Availability: local package.

## 2026-10-05 — Web links in a chat open in the app's browser tab (desktop package 97, Android build 45)

- A web link in a reply used to leave the app for the system browser. Now
  it opens in the app's browser tab: the tab already showing that page
  (addresses compared without a trailing slash or fragment) is selected,
  else a new tab opens in the chat's folder. On Android a bare URL in prose
  is now a link too, like the desktop's autolinks; only addresses with a
  scheme qualify, so `setup.py` in a sentence stays text.
- The system browser and Copy link stay one gesture away: the desktop's
  right-click menu on a link (unchanged) and a new long-press menu on
  Android, which shares the Outputs panel's action-menu helper. Text shown
  in a sheet over the tab area (side chats, team messages) keeps sending web
  links to the system browser.
- When the tab cannot be created (offline, stale profile, server refusal)
  the link falls back to the system browser; the desktop closes the
  teamspace only once a tab is there to show; on a phone a tab selected
  from a link comes forward like one tapped in the sidebar.
- Two review passes drove the fallbacks, the address comparison and a test
  mock gap. Verified with desktop store and Markdown tests, Android store
  and contract tests, both type checks, and on the emulator against a live
  remote chat: a bare URL opened an in-app tab showing the page, and a long
  press showed Copy link and Open in browser. Not exercised in the running
  desktop app. Package 97 (`AgentsDock-0.2.0-97-mac-arm64.pkg`) and build 45
  (`AgentsDock-0.1.1-45-sideload.apk`) were attached to the working chat.
  Availability: local package.

## 2026-10-04 — Browser and terminal tabs lose their header close button (desktop and Android, build 44)

- The tab header's X sat next to the rename title and was easy to hit by
  accident; both sidebars already close a tab from the row's menu. The
  desktop header keeps the sidebar toggle and the inline rename; the Android
  header keeps back/sidebar and rename. Closing is now the sidebar row's
  right-click "Close tab" on the desktop (and ⌘W, unchanged) and the row's
  long-press "Close Tab" on Android.
- Verified with the desktop sidebar and surface pane tests, the Android
  button-wiring and build contracts, and both type checks; build 44 launches
  on the emulator. Android build 44 (`AgentsDock-0.1.1-44-sideload.apk`) was
  attached to the working chat. Not exercised in the running desktop app.
  Local macOS package 96 (`AgentsDock-0.2.0-96-mac-arm64.pkg`, unsigned)
  carries every desktop change of this day up to here and was attached to
  the working chat; package 95 predates the banner and the chat-row stream.
  Availability: local package.

## 2026-10-04 — Android edits a running Claude goal in place (build 43)

- Replacing a Claude goal starts a new `/goal` turn, which the server
  refuses while a turn is running. The desktop still opens its goal dialog
  and says "Clear & stop before replacing this goal"; Android disabled the
  pencil with no feedback, so it looked broken for the hours a goal ran.
- The pencil now always opens the editor, prefilled with the current
  condition (the desktop dialog already prefilled it; the phone's prompt
  started empty). While Claude is working the editor says that saving stops
  the current work first, and its button reads "Stop & set goal": the app
  clears the goal (the same interrupt as Clear & stop), waits until the server
  reports the chat idle, then starts the edited condition as the new goal.
  If the chat is still stopping after fifteen seconds it says so instead of
  failing silently. Build 42, an intermediate step that only explained the
  refusal, is superseded.
- Verified with the goal-bar component test, a new contract test for the
  editor flow, the build contracts and the type check; build 43 launches on
  the emulator. Not exercised against a live running goal. Android build 43
  (`AgentsDock-0.1.1-43-sideload.apk`) was attached to the working chat.
  Availability: local package.

## 2026-10-04 — Android live agent updates render in full (build 41)

- While a turn ran, Android showed each live "agent update" (the model's
  commentary between tool calls) through a preview clipper: eight lines or
  1,200 characters, then "…", with the complete text available only later
  in the collapsed reasoning trace. The desktop renders live commentary in
  full. A reader following a long update on the phone saw it cut mid-list.
- The clipper is gone: live updates render the complete Markdown, as on the
  desktop. The twenty-update window for the live edge is unchanged.
- Verified with the timeline projection tests, the interaction contract
  test and the type check, and on the emulator against a live remote turn:
  a twelve-bullet update of about 1,800 characters stayed complete while
  the turn kept running. Android build 41
  (`AgentsDock-0.1.1-41-sideload.apk`) was attached to the working chat.
  Availability: local package.

## 2026-10-04 — Background chats notify within a second: a live chat-row stream (desktop and Android, build 40)

- Both apps streamed events only for the chat on screen, so another chat's
  turn end, Claude question or Codex approval reached the sidebar, the
  waiting banner and the notifications with the list poll: up to 60 s on
  Android, 30 s on the desktop.
- The server gained `/api/session-summaries/events` (protocol
  `agentsdock-session-summaries-v1`, advertised as
  `session_summary_events_v1`): one chat list row is pushed when a turn
  starts, finishes or is stopped, and when a provider starts or stops
  waiting for the user. No snapshot; a client refreshes its list when the
  socket opens and merges each row exactly as it merges a polled row. Hub
  proxies forward it like the other sockets.
- Desktop: the main process keeps one such stream per active profile next
  to the emergency-alert stream; a pushed row runs the same turn-end
  notification decision as a polled list, and the renderer's "agent is
  waiting" notice and the banner follow the emitted list. Android: the
  store opens the stream while the app is in the foreground and connected,
  merges rows, keeps the running set in step so the health poll cannot
  notify the same turn end twice, and posts "Response finished" for a
  background chat from the pushed row. The poll remains the fallback for
  servers without the capability.
- Verified with four server tests (route, protocol rejection, pushes on
  turn boundaries and on question changes), desktop main-process and client
  tests, the Android contract test, and all three type checks. Android build
  40 (`AgentsDock-0.1.1-40-sideload.apk`) was attached to the working chat;
  build 39 crashed at start because the shell's new effect sat after an early
  return, and AppShell now also publishes the one "chat on screen" value the
  banner and both notifications share. Emulator check against a live remote
  chat while a different chat was open: the question notification arrived
  1.7 s after the prompt was sent and the "Response finished" notification
  1.1 s after a short turn was sent, each matching the server's event time
  to within clock skew; the banner and the sidebar row updated with them.
  Not exercised in the running desktop app. Background delivery on Android
  still depends on the app being in the foreground. Availability: local
  package and the hub's remote installs.

## 2026-10-04 — A banner names the chats whose agent is waiting for you (desktop and Android, build 38)

- Until now a Claude question or permission request, or a Codex approval,
  showed only inside that chat (the interaction shelf) and in its sidebar
  row; the desktop also posted one native notification, the phone none. A
  chat you were not looking at could wait unnoticed.
- Both apps now show one line at the top, "Claude is waiting for you in
  “Title”" or "3 chats are waiting for you: …", for every chat with a
  pending request except the one on screen. Tapping it opens the first
  such chat; Hide keeps it away until a different set of chats is waiting.
- Android posts a local notification when a chat's agent starts waiting,
  unless that chat is open in the foreground; tapping it opens the chat, as
  the "Response finished" notification does.
- Both apps stream live events only for the open chat, so another chat's
  request reaches the banner and the notification with the session-list
  poll: within 60 s on Android and 30 s on the desktop. A server-pushed
  attention signal would close that gap and is not part of this change.
- Verified with three desktop banner tests, the Android contract test and
  both type checks. On the emulator, against a live remote chat whose Claude
  called AskUserQuestion while another chat was open: the banner named the
  chat and opened it, the sidebar row switched to "waiting for you", and
  the notification arrived with the next poll. Not exercised in the running
  desktop app. Android build 38 (`AgentsDock-0.1.1-38-sideload.apk`, project
  debug key) was attached to the working chat. Availability: local package.

## 2026-10-04 — A Claude rewind no longer strands the chat behind a compaction, nor revives consumed queued messages

- Rewinding a Claude chat forks its native session at the last completed
  reply. When Claude had auto-compacted the session after that reply (which
  happens during a long turn that was later stopped), the CLI could not find
  the fork point: it resumes a session as the parent chain from the newest
  row, and the compaction boundary has no parent, so every row before it is
  unreachable. The next turn then failed with "Claude SDK could not connect
  ... exit code 1", and so did every turn after it, while the rewind itself
  had reported success and truncated the local history.
- The rewind now reads the transcript past the matched reply and refuses with
  "Claude compacted this session's context after its last completed reply"
  when a compaction boundary follows it; the chat is left unchanged. A chat
  that already carries such a fork point drops the cutoff when its next turn
  starts and forks the full session instead, with a warning in the server
  log; the model then still remembers the turns the rewind removed from the
  timeline.
- A rewind also removed the rows saying a queued message had been consumed
  (the turn it became) or deleted, while its `turn_queued` row before the
  rewind point stayed. The next server restart rebuilt such messages as
  pending, auto-ran one of them and let a deleted one block further rewinds
  with "Remove queued turns before rewinding". The rewind now records a
  `turn_unqueued` row for each of them after the tombstone.
- Two more guards for causes not yet seen: the compaction check also covers
  chats resumed from imported Claude history, and when Claude's CLI itself
  rejects a bound resume point at start ("No message found with
  message.uuid"), the turn drops that cutoff, forks the full history and
  retries once instead of failing, so no chat can keep failing every turn
  over a fork point the CLI will not load.
- Verified with four new tests and the existing rewind, fork, queue
  recovery and Claude runner suites. Reproduced on a remote chat whose auto-compaction sat
  between the last completed reply and the rewind; not exercised against a
  live rewind after the fix. Availability: local package and the hub's remote
  installs.

## 2026-10-04 — Android terminal tabs connect; the key row stays above the keyboard and gains Enter (builds 35–37)

- Builds 33 and 34 still showed "Connecting" on every Android terminal tab,
  with or without the id repair below it. The cause was in the generated
  terminal page, not the connection: the page's script is built from a
  TypeScript template string, and the control sequences written as `'\x1b'`
  and `'\x00'` were resolved by TypeScript into raw bytes before reaching the
  web view. The raw NUL cut the HTML short, the script never ran, and the
  socket was never opened. The sequences are now escaped once more so the
  page receives the literal text; a layout test fails on any single-backslash
  escape inside the inline script.
- The key row was hidden under the soft keyboard: the terminal opens in a
  full-screen modal that Android's pan adjustment does not resize. The view
  now measures its own bottom edge against the keyboard's top edge on each
  show event and pads itself by the overlap, so the row sits directly above
  the keyboard. Enter joins the row after Tab, sending a carriage return.
- Verified on the local emulator against a live remote shell: the tab
  reaches "Connected" within a second, typed text echoes back, and the
  on-screen Enter runs the line. Also the terminal layout tests, the Android
  contract pins, type checks and the native project check. Android build 37
  (`AgentsDock-0.1.1-37-sideload.apk`, project debug key) was attached to the
  working chat and supersedes builds 32 through 36. Not exercised on a
  physical device. Availability: local package.

## 2026-10-04 — Android tabs drag like chats; a hub deploy keeps a remote's id (build 34)

- Terminal and browser tab rows in the Android sidebar can be dragged: a
  long press lifts a tab as it lifts a chat (letting go in place opens its
  menu), a drop reorders it among the tabs and moves it to the folder whose
  header is above the drop. The server gained `PUT /api/surfaces/order`; the
  listed tabs take their current slots in the requested order, so one folder's
  reorder cannot disturb another's, and the surfaces revision advances only
  when the order changed. Chat and tab rows also show a grip at their
  trailing edge that lifts the row immediately, for phones where the
  350 ms long press was hard to turn into a drag.
- A hub deploy that names a host and directory the hub already manages now
  updates that entry. It used to register a second entry with a new id and
  token and retire the first, which stranded every saved profile on the old
  `/api/remote/<id>` path; this happened to three remotes earlier today and
  showed on the phone as a terminal tab that never left "Connecting". The
  hub registry is being restored to the original ids with its restart.
- Verified with the new server route tests, the surfaces store test
  (optimistic reorder, server copy wins, unknown id ignored), the sidebar
  contract pins, type checks and the native project check. Android build 34
  (`AgentsDock-0.1.1-34-sideload.apk`, project debug key) was attached to the
  working chat and installs over the previous builds; dragging was not
  exercised on a device. Availability: local package.

## 2026-10-04 — Android terminal tabs accept typing again and gain a key row (build 33)

- Typing into an Android terminal tab reached nothing: the web view terminal
  sent keystrokes as WebSocket text frames, and the server reads input only
  from binary frames (text frames are JSON control messages, anything else is
  dropped). xterm's answer to the shell's Primary Device Attributes query was
  lost the same way, which is why fish printed its 10-second warning on every
  tab. Input now travels as binary frames, as on the desktop.
- A key row under the terminal offers Esc, Tab, Ctrl, Alt, the arrows,
  Home/End, PgUp/PgDn and -, /, |, ~. Ctrl and Alt stay pressed for the next
  key and show as selected until used; arrows follow application cursor mode
  and send the modified CSI forms while a modifier is held. iOS keeps its
  native terminal without the row for now.
- Verified with the terminal layout tests (now pinning the binary input
  path and the key row), the Android contract tests, type checks and the
  native project check. Android build 33 (`AgentsDock-0.1.1-33-sideload.apk`,
  debug-signed) was attached to the working chat; it was installed and
  launched on the local emulator but typing into a live terminal was not
  exercised on a device. Availability: local package.

## 2026-10-04 — Outputs panel row actions; stale tests follow the source; local package 94 and Android build 32

- The chat Outputs panel's artifact rows now offer Copy path, Download and Show
  in Folder from a context menu, and canvas rows offer Copy path. Dismissing
  the menu or picking an item no longer closes the panel, and Escape closes
  only the open menu. On Android a long press on an artifact row offers Copy
  path and Download, on a canvas row Copy path; the panel stays open and shows
  the download progress. Verified with the panel's component tests and the
  file-transfer behavioural tests on both clients plus type checks; not yet
  exercised in the running desktop app or on a device.
- Test suite repairs, none of them product changes: `SERVER_SHUTDOWN_PHASE_COUNT`
  counts the terminal-shells phase (20) and the installer's launchctl stop
  budget covers it; two name-extracting server tests declare the symbols the
  source gained (`compaction_state`, `schedule_model_capacity_resend`);
  `server/NOTICE` carries the desktop colour-theme attribution paragraph from
  the checkout root; `provider_host_boot_identity` finds `sysctl` off a
  service's PATH; four Android contract pins and the upload test follow the
  current source. The electron workspace pins Node 24 (`.nvmrc`): under Node
  22 vitest cannot bundle `node:sqlite` for two persistence round-trip tests.
- Server suite: all eight shards pass on the merged tree except the
  pre-existing `test_npm_release_package` legal-document check. Desktop:
  typecheck, full vitest (Node 24) and production build pass. Android: type
  check, every CI-listed script and the full `tests/` run pass.
- Local desktop package 94 (`AgentsDock-0.2.0-94-mac-arm64.pkg`, unsigned,
  not notarized) and Android build 32 (`AgentsDock-0.1.1-32-sideload.apk`,
  debug-signed sideload flavour) were packaged from commit `ed1fb30c` and
  attached to the working chat. Neither was installed or exercised on a
  device; the hub and remote servers are being restarted onto the same
  commit separately. Availability: local package.

## 2026-10-04 — Load-balance and code-quality pass across server, desktop and Android

- A code audit looked for traffic funnelled through one connection or one lock,
  for logic duplicated across modules, and for abstractions that hide two
  behaviours behind one switch. The fixes below landed as separate branches,
  each with a regression test that failed before the change.

### Server

- Chat metadata writes no longer wait on disk while holding the global session
  lock: create, reorder, backend-lock, provider-session binding and ordinary
  PATCHes mark the store dirty under the lock and wait for the sessions.json
  write after releasing it; read markers and usage checkpoints only mark dirty
  and let the 0.25 s writer coalesce them. Authorization-bearing patches
  (`provider_jobs_access`, `codex_provider`, `subagent_limit`) keep the write
  under the lock because their failure path restores a snapshot. The
  provider-session binding also releases the active-turn lock before waiting
  for disk. In-process measurement with a 50 ms-per-write slow disk: a second
  chat's title PATCH p99 dropped from 139 ms to under 1 ms, its read-marker
  POST p99 from 265 ms to under 1 ms, and 200 writes coalesced into 100.
- Each timeline event's JSONL append and the 1 s update-status poll run off the
  event loop (`asyncio.to_thread`), so a slow or network state directory no
  longer stalls every chat on one chat's write.
- A hub remote now holds three ssh connections instead of one: the chat tunnel,
  a bulk-transfer tunnel that carries uploads and every file-body download
  (attachments, diffs, workspace previews/downloads, exports), and an
  inference-proxy connection that carries only the `-R` reverse forward when
  `AGENTSDOCK_INFERENCE_PROXY_PORT` is set. The chat event stream no longer
  queues behind a large download or an LLM token stream on a ~27 KiB/s proxied
  link. Requires a hub restart so the old chat tunnel releases the proxy port.
- The six agent helper CLIs (`agentsdock_chats/jobs/team/publish/emergency/mail`)
  share one `agentsdock_cli_common.py` for authority-file parsing, origin
  validation, loopback checks and the no-redirect HTTP opener; the
  `AGENTSDOCK_CHAT_ID` consistency check now has one implementation and one
  message. `local_session_ownership.py` reuses `server_instances.py` primitives
  instead of a 146-line backported copy.
- The public and interactive chat-share stores open SQLite through one
  `private_sqlite.py` (symlink/owner/mode checks, also used by the secure-peer
  delivery ledger); the interactive store no longer inherits from the public
  store to reach private methods. Both share routers use `share_route_helpers.py`
  for bounded JSON bodies and admission slots; the `public=`/`create=` boolean
  switches became separate functions.
- `claude_model_catalog.py` and `codex_model_catalog.py` share
  `native_model_store.py` (LRU plus file persistence); cached rows are now
  deep-copied on both providers. `claude_history_repair.py` and
  `codex_history_repair.py` read pinned JSONL through `pinned_jsonl.py`; a
  path swapped for a FIFO after the lstat now fails closed instead of blocking.
- Ten literal duplicates inside `agent_server.py` are single helpers now
  (provider history cursor commit, `parse_ps_rows` reuse, bounded JSON POST
  framing, the shielded cross-chat acceptance tail, `queue_insert_index`,
  abandoned-update finalization, the Team Hub role-change guard, the hub
  capability expansion, `switch_logical_run`'s two except branches, the
  Claude/Codex steer-fence failure). A `require_session()` guard helper was
  tried and reverted: tests that extract handlers by name into fixed
  namespaces broke, and 65 two-line guards were not worth that surface.
- `side_questions.py` drops its never-configured `answer` path and the
  `claude -p` fallback (about 130 lines); the isolated-subprocess helpers used by
  title generation and the Codex provider move to `isolated_process.py`.
  `execution_ownership.py` loses its test-only release hook.
- The `team-hub/` package no longer carries a second, stale copy of the hub
  source (10 of 23 migrations, 90 diverged functions):
  `team-hub/src/agentsdock_team_hub` is a symbolic link to
  `server/agentsdock_team_hub`, `uv build --project team-hub` produces a wheel
  with all 12 modules and 23 migrations, and the duplicated or outdated
  `team-hub/tests` are gone. The self-pinning sha256 parity test was removed;
  `test_release_file_manifest_isolated` still pins the release file set.
- Verified with the server suite in eight shards on the merged tree (all
  remaining failures pre-exist on main: `SERVER_SHUTDOWN_PHASE_COUNT` 19 vs 20,
  `test_claude_shutdown_status_isolated`, `test_execution_ownership` ×2,
  `test_npm_release_package`), plus focused regressions for every change above.
  Not verified against a live remote host or a network state directory.

### Desktop

- Background polling: jobs are fetched with the 30 s health/session refresh
  instead of on a third timer, and the inactive-profile health sweep runs half a
  period out of phase, so a proxied remote no longer sees health, sessions, jobs
  and probes in one burst. Inactive hub remotes get a 20 s probe budget instead
  of 5 s (one request measured 3-8 s on a Sky-proxied link).
- Port forwards are keyed by chat and remote port: two chats forwarding the same
  port get separate listeners, and archiving one chat no longer closes the
  other's tunnel. `ports:open`/`ports:stop` IPC now carry the chat id.
- `collapsedFolders` keeps its reference when a session poll removes nothing, so
  the sidebar does not re-render on every poll.
- The four WebSocket loops (terminal, events, emergency, mail hints) share one
  `reconnectingSocket()` with the same backoff, jitter and watchdog; the four
  HTTP error mappings share `throwServerError()`. Pinned by sixteen new
  reconnect tests. No visible behaviour change.
- Shared renderer pieces: `ProviderInteractionShelf`, `ContextUsageRing` /
  `ContextUsageMeter` and `lib/provider-runtime.ts` replace copies kept
  separately for Claude and Codex; `DialogShell` leaves `Dialogs.tsx`; chat and
  Team reference chips share `reconcileReferenceSpans`; the composer's
  atomic-reference key handling is one pure function used by the composer, the
  queue editor and the job prompt editor. Dead code removed:
  `atomicChatReference*`, the `localizeChrome` dialog prop, the
  `connection_tested` analytics event (desktop never sent it).
- Pure-forward service methods use `withScope` / `withWorkspaceScope`
  (38 methods); diff parsing moved from `lib/timeline.ts` to
  `lib/unified-diff.ts`; an IPC test asserts the main and preload channel sets
  match (320 invoke channels).
- Verified with `pnpm typecheck`, the full vitest suite (the two
  `node:sqlite` bundling failures pre-exist) and a production build. Not
  exercised in the running app.

### Android

- The chat list is fetched with `?summary=true`; selected-chat detail fields
  still arrive with its timeline page. After `turn_finished`, artifact,
  upload and interaction events the app re-reads only that chat's row, once per
  500 ms burst, instead of the whole list plus health; job events re-read jobs
  once per burst.
- Every component that holds a connection for a request now uses one exported
  fence, `capturedConnectionIsCurrent`, instead of seventeen hand-written
  variants (extra per-call conditions stay at the call sites).
- Cross-chat exchange cards subscribe to participant titles only, not the whole
  chat list. The events WebSocket sends the token as a subprotocol when the
  server advertises `websocket_auth_v1`, matching the desktop; older servers
  keep the query form. The unused client terminal transport and duplicated
  helpers were removed; `stream()` takes a handlers object.
- Verified with `tsc`, the CI-listed mobile test scripts and the full `tests/`
  run (four pre-existing failures). Not verified on a device or emulator; no
  Android build was produced.

## 2026-10-04 — Android shows tabs opened elsewhere, and its browser tabs reach the server's localhost

- The Android app now lists terminal and browser tabs opened on another
  device. It re-read the tab list only when a chat-list poll saw the server's
  tab revision differ from the last stored health, but connecting and the
  runtime refresh also store health, so a change they saw first was never
  read and a fresh connection never loaded tabs. The app now keeps the
  revision its tab list was read at, reads tabs when it connects, and re-reads
  them whenever the server's revision differs from that.
- Android browser tabs send requests for localhost and loopback addresses
  through the tab's authenticated port tunnel on the selected server, as the
  desktop does. A native module (`agentsdock-browser-loopback`) runs a SOCKS
  listener on the phone's 127.0.0.1 and points the app's web views at it for
  loopback hosts only (WebView proxy override with reverse bypass); every
  other page loads from the phone. Other destinations are refused, never
  dialed. The listener runs while a browser tab is on screen. On a WebView
  without proxy override, localhost stays the phone and the tab says so.
- Build 31 also removed Chromium's implicit loopback bypass (`<-loopback>`)
  from that override. Chromium evaluates bypass rules last-added first, that
  rule reports "exclude" for loopback URLs, and in reverse-bypass mode an
  exclude means a direct connection, so a localhost page on the phone reached
  the phone itself (`ERR_CONNECTION_REFUSED`) while the tab believed routing
  was in place. The rule is gone; the explicit loopback rules alone select
  what is proxied, and explicit matches are checked before the implicit ones.
  The module compiles; the corrected override has not yet been exercised on a
  device.
  While a browser tab is open, another app on the same phone that finds the
  listener's port can reach the same server loopback ports through it.
- In the wide layout, terminal and browser tab screens carry the same hide
  and show chat list button as a chat header.
- A browser tab takes its title from the page after a successful load and
  when the page retitles itself, so the web view's own error page
  ("网页无法打开") no longer names the tab on every device.
- Verified by running the listener on the JVM against nv_l40 through the hub
  (SOCKS5, SOCKS4/4a, IPv4 and IPv6 loopback, eight parallel requests, an
  804 KB response, a 6 MB upload; non-loopback destinations refused), store
  regression tests for the revision cases, type checks, and Android build 31.
  The WebView proxy override itself has not been exercised on a device.

## 2026-10-03 — Browser tabs reach the selected server's localhost

- Desktop browser tabs now send loopback requests through the selected
  AgentsServer's authenticated TCP tunnel. Pages retain their original URLs,
  origins and cookies; cross-port fetches and WebSockets use the same route.
  Ordinary network requests still connect from the desktop.
- Each tab has a browser partition scoped to its server profile. Closing a
  tab, deleting it from another client, switching profiles or quitting retires
  its proxy connections. A failed preparation can be retried with Reload.
- Chromium implicitly bypasses loopback when using PAC. The browser uses a
  fixed SOCKS proxy with the bypass explicitly removed, and routes loopback
  versus ordinary destinations inside that proxy.
- Browser tab IDs are admitted by the existing authenticated tunnel endpoint;
  missing or deleted tabs are rejected. Browser HTTP/HTTPS ports are supported
  while the existing chat port restrictions remain in place. This change
  requires updated desktop and server code; it does not update Android.
- Verified in an isolated offscreen Electron app with the production renderer,
  preload and IPC, against real AgentsServer authorization and disposable web
  services. A resolver-separated loopback fixture reproduced connection refusal
  before proxy setup; address entry, page load, cross-port fetch, WebSocket,
  reload, preserved origin, sandboxing and tab deletion then passed. Server
  profile isolation and late setup rejection have regression coverage. Type
  checks, focused regressions and production compilation passed. Source and
  local build only; no installed-app replacement or remote server deployment.

## 2026-10-03 — Terminal and browser tabs replace the docked chat terminal

- A folder's context menu lists New … Chat only for backends whose CLI is
  ready on the connected server; Cursor and OpenCode disappear from it while
  they are not installed there (the New Chat dialog still shows them disabled
  with the reason).
- A folder's context menu now offers New Terminal and New Browser next to the
  New … Chat entries. Both open as sidebar tabs under that folder and stay
  mounted while other tabs or chats are shown, so a shell keeps running and a
  page keeps its state until the tab is closed (⌘W, the header button, or the
  tab's context menu).
- Tabs live on the AgentsServer (`/api/surfaces`, persisted in the state
  directory), so the desktop and the Android app show the same tabs; a health
  revision tells clients when another device changed them. A tab can be
  renamed from its header, its context menu, or ⌘R while it is in front (the
  shortcut renames the chat only when no tab is shown); without a rename a
  browser tab shows its page title and a terminal tab says Terminal, and an
  emptied name returns to that default.
- A terminal tab's shell is owned by the server, started in the folder's
  newest chat directory, with no tmux behind it. Viewers attach and detach
  freely and a late viewer gets the scrollback replayed, so a shell opened on
  the Mac can be followed on the phone. The shell ends when it exits
  (viewers are told, and "New shell" starts another), when the tab is closed,
  or when the server stops. The server gives the shell a UTF-8 locale when the
  service environment lacks one. The desktop renders it with Ghostty's
  terminal core (ghostty-web), which handles wide characters, IME composition,
  and native paste; Android keeps its xterm web view.
- A browser tab is a sandboxed web view with back, forward, reload, an address
  bar that also searches, and "Open in default browser". Popups load in the
  same tab; pages get no preload or Node access. Android shows the same tabs
  in its chat list and opens them with a web view and address bar.
- The chat header's terminal panel, its tmux window tabs, the Ports tab, and
  the Control-backtick toggle are gone. Chats keep their persistent tmux
  session for agents; the desktop no longer shows it.
- The desktop terminal answers the shell's Primary Device Attributes query
  itself: ghostty-web's core answers DSR only, and fish 4.1+ waits up to 10 s
  for that answer before its first prompt, which showed as an empty black tab
  on every account whose login shell hands off to fish. The tab list is also
  read from the cached health at launch, so tabs no longer wait for the next
  connection report before they appear in the sidebar.
- ⌘B (Ctrl+/ elsewhere) hides and shows the sidebar from a terminal or
  browser tab as it does from a chat. Keys typed into a browser tab's page
  never reach the app, so the main process relays that chord to the renderer
  as a menu command. Exercised in the isolated Electron app with real key
  presses: ⌘B hid and showed the sidebar from a focused shell and from inside
  a browser tab's page.
- Validated with server tests for the standalone shell route (UTF-8 round
  trip, resize, unknown chat ids still rejected), main-process tests for the
  non-reconnecting shell connection, renderer tests for the store, sidebar,
  terminal and browser tabs, type checking, and a production build. The fish
  fix was exercised in an isolated offscreen Electron app against a real
  AgentsServer: the tab showed the fish greeting and prompt instead of an
  empty screen.

## 2026-10-03 — The installer reads `export`-prefixed lines in the config env file

- The server writes `export CLAUDE_CODE_OAUTH_TOKEN=…` into its config env
  file, and the server's own parser accepts an `export ` prefix on any line.
  The installer read only bare `KEY=value` lines. On a file whose lines carry
  the prefix, `install.sh --show-token` reported that no access token exists,
  and a reinstall or update generated a new access token, which disconnected
  every client configured with the old one. The installer now reads both
  forms, and when it rewrites the keys it manages it also removes their
  `export` lines, so the file keeps one line per key.
- Verified with a `--show-token` test and a reinstall test on `export`-prefixed
  files, the installer test modules, and `--show-token` on a real installation
  whose file uses the prefix.

## 2026-10-03 — NV Inference Hub settings page and proxy port forwarding

- Settings gains an **NV Inference Hub** section beside Server. It manages the
  inference proxy on this machine: the service that holds the upstream API
  keys and answers OpenAI-style requests on `127.0.0.1:<port>` (default
  20001) for a per-machine proxy token. The page shows whether the proxy's
  LaunchAgent (`com.agentsdock.inference-proxy`) is running and answering
  `/healthz`, starts and stops it, edits the port, adds, disables and removes
  upstream keys, and copies the endpoint URL and the proxy token. Keys stay in
  the proxy's own private config file; the renderer only ever sees a key's
  name and its last four characters, and the token is copied inside the main
  process. Every change restarts a running proxy, which reads its config only
  at start.
- Saving the port also writes `AGENTSDOCK_INFERENCE_PROXY_PORT` into the local
  hub's env file. AgentsServer adds `-R <port>:127.0.0.1:<port>` to the
  long-lived tunnel of every remote server, not only `oci@` hosts and never
  the upload tunnel, so chats on each remote host reach the proxy at the same
  loopback address as chats on the hub. The hub applies the variable on its
  next restart; the page says so after a save and shows whether the hub's
  configured port matches.
- Checks run: Electron type check and production build; new main-process,
  component and settings-dialog tests, including a regression test for
  StrictMode, whose double mount had dropped the loaded state because the
  mount flag was not reset; the server tunnel test for the new forward
  alongside the existing `oci@` site-forward test; the full Vitest suite,
  where the only failures are the two pre-existing `node:sqlite` bundling
  errors also seen on main. Exercised in an isolated dev instance of the
  desktop app against the real local hub, driven through Electron's remote
  debugging port: saved the port; started the LaunchAgent, with the service
  running and `/healthz` answering 200; added and removed a scratch key, with
  the proxy restarting each time and the raw key absent from the DOM; and saw
  the hub env line written. Not exercised: a remote server reaching the
  forward after a hub restart, light theme and narrow widths.

## 2026-10-03 — Chats resend "go on" after a model capacity error

- When a Codex or Claude turn fails with a model capacity error ("Selected
  model is at capacity", "overloaded", the body of an HTTP 529), the server
  immediately sends the user message "go on" to that chat with the same
  interactive transport the app uses, as a user would by hand. The message
  goes through normal turn admission, so it appears in the timeline like any
  typed message and may briefly show as queued.
- At most five consecutive resends per chat. Any turn in that chat that ends
  without a capacity error, or any message sent by the user, starts the count
  over. Stopped turns, chats that already have a queued or just-admitted
  message, and turns the server starts on its own (scheduled jobs, cross-chat
  deliveries, provider controls) are left alone.
- Verified with server tests for the error classifier, the resend and its
  transport capability, the limit, the reset paths, the skip cases, and the
  error-event marking. Not exercised against a live capacity error in the
  app, since the provider outage cannot be triggered on demand.

## 2026-10-03 — A Claude slash command no longer appears as raw XML in the chat

- When Claude Code runs a slash command such as `/compact` or `/model`, its
  transcript stores the command as a user row holding a `<command-name>`
  wrapper and the command's local output as a second user row holding
  `<local-command-stdout>`. History sync imported both verbatim, so after a
  compaction the desktop and Android timelines showed two "You" bubbles of raw
  XML. The import now reads the wrapper as the command Claude Code itself
  displays (`/compact`) and omits the output row when its parent is that
  wrapper, as every `system` row of the transcript already was. A command
  this chat ran itself therefore matches its own
  turn and is not imported a second time; a command typed in the Claude CLI
  shows as `/compact` after a Resume. Pasted copies that lack this structure
  stay as submitted. Rows imported before this change are corrected when the
  chat is read through the existing source-proven repair, which covers chats
  whose event log is under 32 MiB; a larger chat keeps them until its history
  is reloaded. Codex chats were not affected: Codex records a compaction
  summary as a typed provider notice, which was already hidden.
- `/goal` is handled by the same rule; it no longer has a rule of its own.
- Verified with the isolated parser and repair tests, and on an isolated
  server importing a transcript that holds the real rows of a compaction.

## 2026-10-03 — The provider prompt no longer forbids Slack file tools

- Every provider prompt said "never use Slack file helpers". The line meant
  that files for the user go through the AgentsDock provider tool rather than
  Slack sharing, but agents read it as a ban on a configured Slack MCP
  server's file search and listing tools, so Slack tasks about files were
  refused. The line now says the delivery rule and that Slack MCP tools,
  file tools included, remain available for Slack tasks.
- Verified with the prompt tests; the running servers pick it up at their
  next restart.

## 2026-10-03 — Editing or restoring a message keeps its attachments

- Editing an earlier message seeded the composer with its text only, so the
  resent message lost the files that were attached to it, and the rewind had
  removed the original; restoring a checkpoint removed the message and its
  attachments with it. On both desktop and Android the edited message's
  attachments now return to the composer's attachment shelf with its text
  (cancelling the edit restores whatever was on the shelf before), and a
  checkpoint restore leaves the removed message's attachments on the shelf
  for the next message. The server keeps uploads across a rewind and checks a
  reused file id against its stored owner, so resending needs no new upload.
- Verified with both stores' edit, cancel and restore tests and type checks;
  local desktop package 99 and Android build 28 carry the change and were not
  exercised on a device.

## 2026-10-03 — Editing a turn on a slow remote chat no longer ends in "no longer in history"

- Editing an earlier message rewinds the chat first. For a Codex chat that
  forks the provider thread, and on a remote server reached through the hub's
  SSH tunnel the fork outlasted the clients' 30 s request timeout: the server
  finished the rewind, the client reported a failure and kept the edit open,
  and the user's retry named a turn the first rewind had already removed,
  which the server refused with "That turn is no longer in this chat's
  history." Both clients now allow a rewind two minutes, and the server
  answers a repeated rewind for the turn its latest rewind removed, while no
  turn has run since, with that rewind's result, so the retry proceeds to send
  the edited message. A rewind to a different message, or after a later turn,
  is still refused as before.
- Android also kept showing the removed turn: only the live stream applied a
  `history_rewound` tombstone to the retained rows, while a page fetched after
  a disconnect, a reconnect replay or a restored cached snapshot merged rows by
  id and so held both the tombstone and the rows it removed. Every timeline
  window now drops the rows a tombstone covers, so the chat matches the server
  as soon as it is opened.
- Verified with the server rewind tests, the Android timeline window test and
  both clients' type checks; local desktop package 98 and Android build 27
  carry the client parts and were not exercised on a device.

## 2026-10-03 — A file attached from the desktop or Android keeps its non-ASCII name

- The desktop app sent a non-ASCII upload name only as RFC 5987
  `filename*=UTF-8''…` beside an ASCII fallback of underscores, and the
  server's multipart parser reads the fallback, so a file named in Chinese
  arrived as `__.jpg`. Android and browsers put the UTF-8 name straight into
  `filename="…"`, which the server already kept. The server now prefers
  `filename*` when a client sends it, and the desktop app also writes the
  UTF-8 name into `filename="…"` with the same escaping browsers use, so an
  older server stores the real name too.
- Android had the opposite problem: React Native's FormData percent-encodes
  the whole name into `filename="…"` (its own encodeURIComponent), so the
  server stored 截图.jpg as `_E6_88_AA….jpg`. The server now decodes a
  percent-encoded name when no `filename*` is present, and the Android app
  sends the UTF-8 name in the quoted form with `filename*` beside it, the
  same shape the desktop now uses, so an older server stores the real name.
- Verified with server tests posting every form through the upload route, the
  desktop and Android header tests and type checks. Local desktop package 97
  and Android build 25 carry the client parts; neither was exercised on a
  device.

## 2026-10-03 — Tool results in the timeline read as text, not as JSON

- A Codex chat stores an MCP tool call's result as the protocol object
  `{content: [{type: "text", text}], structuredContent, _meta}`. The server's
  egress flattener recognised text blocks only in a bare list, so this object
  reached the desktop and Android timelines as one compact JSON string with
  the tool's own output escaped inside it. The flattener now reads the
  `content` list of such an object the same way it already read a list, so
  the tool's text appears directly. Several text blocks are joined by line
  breaks and an image block shows `[image result]`, as before. When the result
  also carries `structuredContent` that the text does not already serialise,
  the payload follows the text as indented JSON: Codex connector apps answer
  "Action completed." in the text block and put the data only there.
- Two other Codex results were stored as structures and shown as compact
  JSON. A `WebSearch` action now reads as a sentence ("Searched the web for:
  …", "Opened page: …", "Searched page … for: …"), as Codex's own UI puts it.
  An `apply_patch` result lists each change as `*** Update File: path`
  (`Add`, `Delete`, and `*** Move to:` where it applies) followed by its
  patch, the same heading the Review fallback already uses.
- The flattening happens when a page is served, so previously recorded chats
  are corrected when they are read again. A result that had already been
  truncated at write time before this change keeps its stored text.
- Structured data is never shown as JSON any more. The server writes a
  result's `structuredContent` and any other object as indented `key: value`
  lines, with lists as `- ` items and multi-line text as an indented block.
  Desktop and Android render a tool result whose text is one JSON object or
  array the same way, such as a Bash command printing JSON or an MCP tool
  answering with JSON text; any other text is shown as the tool wrote it.
- Tool inputs read the same way on both clients, for Claude and Codex rows
  alike: Bash shows its description and `$ command`, Read its path and line
  range, Edit the file with removed (`- `) and added (`+ `) lines, Write the
  path followed by the content, Codex `apply_patch` each change under its
  `*** Update File:` heading, and every other tool its fields one per line.
- Verified with unit tests on the server egress path and both clients'
  formatters and trace rows, and by serving a copy of real Codex chats from
  an isolated server through the semantic page route: every MCP tool result
  in the pages was plain text. Android build 24 and local desktop package 96
  carry the client part; both were packaged from this working tree and not
  exercised on a device.

## 2026-10-03 — Context compaction works the same way for Claude and Codex

- Claude chats can now compact their context from the provider panel and from
  the `/compact` slash command, as Codex chats already could. The server runs
  Claude's native `/compact` as one validated command turn and records
  `claude_compaction_started` and `claude_compaction_completed` rows, so the
  timeline shows "Compacting context…" while Claude works and "Context
  compacted" with the measured token counts afterwards (for example 29,643 to
  5,404 tokens). Automatic compactions inside a normal Claude turn produce the
  same rows. A `/compact` that Claude declines ("Not enough messages to
  compact.") is recorded as a failed compaction with that reason instead of
  the earlier "Claude returned no response" error.
- Both provider panels show the live compaction state on their Compact row and
  keep the button disabled until the compaction settles; the Claude runtime
  snapshot advertises the new route so older servers keep their previous
  behavior. The desktop command palette gains an AgentsDock `/compact`
  command for both providers; Android already had it and now uses the server
  route for Claude when the server offers it.
- Verified on an isolated server with real Claude and Codex: the API flow for
  both providers, and the built desktop app driven through its real IPC and
  HTTP transport for the panel button and the slash command. Android changes
  pass type checks and unit tests; the Android app itself was not exercised.
  Android build 22 carries the Android part.

## 2026-10-02 — Android build 21: a large upload is given up only when it stalls

- Android gave an upload a deadline derived from its size, assuming at least
  1 MiB/s, so a large file sent to a remote behind a slow relay was cut off
  after five minutes and reported as failed, while the server went on to store
  it. The app now watches the upload's progress and gives it up only when the
  connection stops taking data for two minutes, when the server has not
  answered five minutes after the last byte, or after eight hours in any case,
  as on the desktop. On Android the file is streamed from storage instead of
  being read into memory first.

## 2026-10-02 — Uploading a large file to a remote chat no longer freezes that remote

- A remote reached through the hub shared one ssh connection between every
  request, the event stream and any file being uploaded. Over a relay measured
  at 27 KiB/s, an upload kept that connection full for minutes;
  each ordinary request queued behind megabytes of file data, passed the
  desktop's 30-second deadline, and the chat sat on "Loading latest messages"
  until the upload ended or was abandoned. The hub now opens a second ssh
  connection per remote and sends chat uploads through it; everything else
  keeps the first one, so the chat stays usable while a file is on its way.
  Measured on the same relay: with the upload on its own connection, requests
  on the shared one took 1–8 s instead of timing out. The upload itself is as
  slow as the relay, about an hour for 84 MB at that speed.
- The desktop gave an upload a deadline derived from its size, assuming at
  least 1 MiB/s, so that 84 MB file was cut off after five minutes and
  reported as failed. An upload is now given up only when the connection
  stops taking its data for two minutes, when the server has not answered
  five minutes after the desktop handed over its last byte, or after eight
  hours in any case.
  Android still uses the size-based deadline.
- The hub no longer logs a full traceback each time the desktop abandons an
  upload part-way through.

## 2026-10-02 — Renaming, moving, or pinning a chat no longer waits on the server's disk

- Renaming a chat on a remote server whose state directory sits on a network
  filesystem could end with "sessions:update: TimeoutError" even though the
  new name was applied: the server answered a rename only after it had
  rewritten its sessions file on disk, and one such rewrite took longer than
  the app waits for a reply. Renames, folder moves, and pins now apply in
  memory and answer at once; the sessions file is rewritten by the existing
  coalescing writer within about two seconds, as it already was for every
  message's metadata. Every other edit (working directory, model,
  permissions, sub-agent limit, archive) still waits for the write, as before.

## 2026-10-02 — A rewound Claude chat keeps its title

- After editing or rewinding a Claude chat, its title gained a "Fork: " prefix,
  and another "Fork: " on each further edit. The rewind starts a new Claude
  session named after the chat with that prefix, and a chat's title follows its
  Claude session's name. The new session is now named after the chat as it is.
  A chat whose title already carries the prefix can be renamed back.

## 2026-10-02 — Editing an earlier message in a resumed Codex chat no longer fails

- In a Codex chat that had been resumed (its earlier turns re-imported from
  Codex's own history), editing an earlier message reported "The last completed
  Codex turn before that point has no verifiable native snapshot" and left the
  chat unchanged. Editing forks the Codex thread at the last completed turn
  before the edit; the server read the native turn id only from a turn's own
  completion row, but a re-imported turn keeps that id on its message instead,
  and the import batch's end marker carries none. When the edited message is
  the first turn after the re-import, that end marker was the newest completed
  turn before it, so the fork was refused. The server now takes the native turn
  id from the last re-imported turn as well, so the edit forks correctly. Chats
  whose history predates recorded turn ids still report the same message, which
  is correct: they have no snapshot to fork.

## 2026-10-02 — Editing or rewinding a Claude chat now really forks the Claude session

- Rewinding a Claude chat (or editing an earlier message) removed the later
  messages from the timeline, but Claude itself kept them: the next turn
  resumed the same Claude session with the removed messages still in view, and
  a later history sync copied them back onto the end of the timeline, out of
  order and with an interruption card. The rewind records which Claude session
  to fork and where. That record is meant to be dropped only if the old session
  runs another turn after the rewind, but the check also counted the session's
  turns from before the rewind, so it dropped the record every time. It now
  counts only turns after the rewind. The next turn after a rewind forks into a
  new Claude session at the edited message, as intended since 2026-10-01. A
  chat that already shows copied-back messages loses them on Reload history.

## 2026-10-02 — A Codex skill's instructions no longer appear as a message of yours

- Typing a `$skill` mention in a Codex chat made the full SKILL.md text show up
  as a second message from you, on the desktop and on Android. Codex adds that
  text to the thread itself when it activates the skill, marked as runtime
  input; Codex's own UI never shows it. History sync now treats it like the
  other runtime inputs Codex adds (environment context, AGENTS.md
  instructions), so it stays off the timeline. A chat that already shows one
  for a skill used while the chat was open loses it on Reload history; one that
  arrived with a resumed thread's first import stays until that chat is resumed
  again. Claude chats were not affected: Claude marks its skill text as hidden
  and it was already skipped.

## 2026-10-02 — Android shows a Claude chat's goal above the composer

- On Android a Claude goal could only be set from the composer's goal
  command; nothing showed it afterwards, so it looked lost as soon as the
  dialog closed or a turn was stopped. Claude itself keeps the goal across
  stopped turns, and the server reports it. The composer now shows the active
  goal above the message box, as the desktop does: its condition, iterations
  and elapsed time, with Edit and Clear (Clear & stop while Claude is
  working). It disappears once the goal is achieved or cleared.

## 2026-10-02 — Android build 19 returns to the pinned keyboard library

- Android builds 14 to 18 were packaged from a working copy whose installed
  copy of the keyboard-handling library had been upgraded for an experiment
  that was never adopted, so they shipped a newer version than the project
  pins and reviews. Build 19 is packaged from the pinned version again. No
  other change.

## 2026-10-02 — Attaching a photo on Android over a slow connection no longer fails

- Attaching a photo on Android over a slow connection showed "Upload failed"
  although the server had received and stored it: the app gave up after the
  30 seconds it allows an ordinary request, so the message went out without
  the attachment and "Tap to retry" stored a second copy. Uploads now get the
  same allowance as on the desktop, at least five minutes and longer for big
  files. While a large upload is in flight the chat header may show "Retrying"
  for its live connection; it returns to "Live" on its own once the upload
  finishes.

## 2026-10-02 — Editing a turn after a scheduled job's run no longer fails

- In a chat with a scheduled job, editing a message sent after one of the
  job's runs was refused with "The last completed Codex turn before that
  point has no verifiable native snapshot" (Claude: "belongs to a different
  provider session"). The job's runs complete on their own provider thread,
  and the edit took the latest of them as the point to rewind the chat's
  thread to. Those runs are now skipped: the chat rewinds to its own last
  completed turn before the edit, and removing only a job's runs leaves the
  thread as it is. Forking a chat while it is running skips them the same way.

## 2026-10-01 — Opening a large chat no longer slows the other chats

- Several server reads walked a chat's whole event log to answer: the subagent
  list the desktop fetches on every chat open, the newest-events pages older
  clients open with, trace detail reads, and internal tail reads for terminal
  targets and handoff digests. On a 36 MB chat with 28,000 events each read
  took 90 to 170 ms, and ten of them at once held the event loop for up to
  1.8 s, which delayed every other chat's tool calls and event delivery.
- The subagent list and the newest-events page totals now resume from where
  the previous read stopped and re-read only what was appended since, forward
  reads start at the sparse index checkpoint below `after` and stop at
  `before`, and tail reads walk the file backwards. On the same chat, over
  HTTP: subagents 177 ms to 2 ms, newest-events page 174 ms to 2 ms, trace
  detail 108 ms to 4 ms. Responses are identical to before. The first read of
  a chat after a server start still walks the whole log once.
- Whole-transcript scans started by HTTP handlers now run on their own small
  thread pool instead of the shared one. Under the GIL it has one worker: a
  second scan running at the same time did not finish sooner and delayed
  everything else the server was doing. With twenty concurrent opens of the
  36 MB chat, health answered in 30 to 40 ms instead of 3.5 s. On a
  free-threaded Python build the pool has up to four workers and the scans
  run in parallel on separate cores; ten concurrent opens of that chat's
  semantic page then finish in 80 to 113 ms with health at 5 to 35 ms.
- Unchanged: the semantic page the desktop and mobile apps open with still
  reads every event of the turns it shows (96 ms for the newest 48 turns of
  that chat), because the rows it returns are chosen after seeing them all.

## 2026-10-01 — "Kill Codex writers" ends whatever holds the thread, on Android too

- When a Codex chat reports that another process holds its thread, the
  composer notice offers "Kill Codex writers". It now also ends a `codex
  resume` left open on the server for that thread, not only stale Codex
  app-servers, leaves processes that merely read the file alone, and is
  offered when the server itself reports the conflict, not only when Codex
  does. Android gets the same button in its chat notice. After it, send the
  message again.

## 2026-10-01 — Sending to a Codex thread held by another process names that process; editing a failed turn needs no fork

- Sending to a Codex chat whose thread another Codex process still holds,
  typically a `codex resume` left open on the server for the same session,
  failed with "Codex is still releasing this chat's thread from its previous
  app-server process". The error now names the other process and what to do.
- Editing a turn that never reached Codex (its send failed) in a chat resumed
  from Codex's own history was refused with "no verifiable native snapshot".
  Removing turns that never reached the thread leaves the thread as it is, so
  the edit goes through.

## 2026-10-01 — Server order is shared across devices

- Dragging servers into a new order on the Mac did not change their order on
  Android, and the other way round: each device kept its own list. The hub
  now stores the order of its remote servers. Reordering on any device writes
  it there, and every device connected to the hub lists the remotes in that
  order.

## 2026-10-01 — Android adds servers the way the desktop does

- The Servers screen on Android offered only "Deploy over SSH". Its button is
  now "Add server" and opens the same two choices as the desktop: deploy a new
  AgentsServer over SSH, or attach a server another computer already deployed
  to the install directory you enter. Attaching uploads nothing and does not
  restart the server; the hub registers it and the phone switches to it.

## 2026-10-01 — Resuming a stopped transcript no longer shows a "Claude interruption" card

- Resuming a Claude session in the app right after stopping it elsewhere, for
  example in another server's chat on the same shared home, showed a "Claude
  interruption" card whose cause was "not confirmed", and the first history
  sync added the same card a second time. The interruption belonged to the
  client that ran the transcript before this chat existed. Resume now imports
  none of a transcript's interruptions, and history sync ignores interruptions
  older than the chat, so the only "Claude interruption" card left is one for
  an interruption that happened elsewhere while the chat was open. Reload
  history removes the cards an earlier Resume imported.

## 2026-10-01 — A turn's subagents are listed once

- When a Codex or Claude turn answered in the middle of its work, the desktop
  showed the turn's subagent list twice: under the activity before the answer
  and again under the activity after it. Each subagent is now listed only
  under the stretch of activity it was spawned in.

## 2026-10-01 — Servers are reordered by dragging

- In Settings → Servers on the desktop, the up and down arrows are gone; drag
  a server by its grip to reorder the list. The local server stays first and
  has no grip. On Android, the row menu's Move Up and Move Down are gone too;
  long-press a server's grip to drag it. The hub stays first.

## 2026-10-01 — Codex starts on a shared-home remote without rebuilding its thread index

- On a remote whose Codex state moved into the install directory, Codex chats
  showed "Loading" for good: Codex was rebuilding its thread index from every
  rollout file on the shared mount, the server gave up after its 30 s start
  timeout, and the interrupted rebuild left a "running" marker that made every
  later start wait and fail. The deploy now starts that state as a copy of the
  shared home's databases, so nothing is rebuilt. A start timeout now quotes
  what Codex last wrote on stderr.

## 2026-10-01 — Reload history removes what history sync added to a chat and syncs again

- Right-click a chat, or open the chat menu, and choose Reload history…
  (desktop). The rows history sync appended after the chat's first turn are
  removed, then the chat syncs again from the Claude or Codex transcript and
  adds only what follows its newest message. Turns run in the chat itself
  stay. Use it on a chat that an older sync filled with duplicated or
  misplaced messages or "Claude interruption" cards. Other open clients drop
  the same rows live. On Android, long-press the chat for the same action.

## 2026-10-01 — History sync no longer re-imports a chat's own messages

- Opening a Claude chat could append a copy of its recent messages at the end
  of the timeline, together with "Claude interruption" cards for stops, denied
  tool uses and steering messages the chat had already recorded. The sync
  matches the transcript against the timeline in order, and one timeline row
  with no transcript counterpart (a subagent's progress text) blocked every
  comparison after it. Such rows are now skipped, and an interruption that
  falls inside one of the chat's own turns is not imported at all. Cards
  already in a chat stay as they are.

## 2026-10-01 — Repeating a message after a lost reply sends it again

- A message whose send timed out is resent with the same request id so the
  server runs it once. When the server had in fact run it and its turn is
  visible in the chat, typing the same text again is a new message; it is no
  longer swallowed as a duplicate.

## 2026-10-01 — Small image thumbnails open the full image

- Clicking the thumbnail of a queued message's image, or of an image attached
  in the composer before sending, opens the image in the media preview
  (desktop). On mobile, tapping a queued message's image thumbnail opens the
  full-screen image preview the composer attachments already use.
- Verified on desktop in the built app against the local server: a queued
  image and a dropped composer attachment each open the 2240x202 source image;
  Escape closes the preview and a second click reopens it. The mobile change is
  covered by component and contract tests only.

## 2026-10-01 — Editing a message after stopping Claude now really rewinds

- Edit a message in a Claude chat whose previous turn was stopped, and the
  edited message was appended after the stopped turn instead of replacing it:
  Claude still answered with the stopped turn in view, and a later history
  sync copied that turn back into the timeline out of order. The stopped
  Claude process was still connected and kept the options it had started
  with, so the rewind's fork point never reached it. A rewind now ends the
  chat's Claude process; the next turn starts one that resumes at the edited
  message. A rewind whose fork point was never taken is dropped once a later
  turn has finished, instead of applying to a much later message.

## 2026-10-01 — Editing an imported message keeps the imported history before it

- After Resume brought a Codex or Claude session into a chat, editing any of
  its messages removed the whole imported history and reset the provider
  thread. Imported turns share one run id, so the edit rewound to the first
  imported message. The apps now name the edited message's own row, and the
  server rewinds to exactly that message.

## 2026-09-30 — Codex works on a second machine that shares a home directory

- On a remote whose home directory is shared with another machine (a
  persistent home on a network filesystem), Codex chats failed with "codex
  app-server exited with code 1": Codex keeps its SQLite state in that home in
  WAL mode, which two machines cannot open at once. Each remote install now
  keeps its own copy of that state under its install directory; chat rollouts
  stay in the shared home. Existing remotes get this on their next Redeploy.

## 2026-09-30 — Add a server from any server

- Add server (desktop) and Deploy over SSH (mobile) work whichever server is
  active; they no longer ask to switch to the local server first. The local
  server still keeps the connection to every remote, so without one the
  button stays off.

## 2026-09-30 — Deploying to an OSMO workflow no longer reports a false timeout

- Adding a remote on an `osmo@<workflow>` host could end with "The remote
  server did not answer through the tunnel: ReadTimeout" although the server
  was running and was added. Through the osmo exec relay each request took 3–8
  seconds and a new ssh session 20–40 seconds, while the hub waited 3 seconds
  per request and 30 seconds in total. It now waits up to 20 seconds per
  request and 120 seconds for the deployment.

## 2026-09-30 — Adding an oci@ cluster no longer needs a manual `sky status`

- Deploying to or reconnecting an `oci@<cluster>` remote failed with "Sky has
  no ssh entry … refresh it with `sky status -r`" when the cluster was
  launched after Sky last listed clusters on this machine. The hub now runs
  `sky status -u <cluster>` itself, which writes the entry without needing the
  cluster's workspace, and continues. The `sky` CLI must be on the hub's PATH
  or in /usr/local/bin, /opt/homebrew/bin or ~/.local/bin.

## 2026-09-30 — Color themes from Zed and VS Code

- Settings → General has a Light theme and a Dark theme choice next to Theme,
  as in Zed: One Light / One Dark plus 29 themes collected from Zed and VS Code
  (Ayu, Gruvbox, Dracula, Nord, Tokyo Night, Catppuccin, GitHub, Solarized,
  Rosé Pine, Everforest, Kanagawa, Night Owl, Monokai, VS Code Modern). The app
  chrome, terminal, code editor (when it follows the app), Changes diff view
  and Canvas follow the chosen theme. Each palette records its upstream source
  and license.

## 2026-09-30 — Resending a message after a failed send no longer runs it twice

- A send can reach the server after the app gave up waiting for it, for
  example when a remote's ssh forward stalls. Resending the same message then
  ran it a second time. Desktop and mobile now send a request id with each
  message and reuse it when the same message is resent after a failure; the
  server answers a repeated id with the first result instead of running it
  again.

## 2026-09-30 — Codex chats with large tool outputs sync their history again

- A Codex transcript line over 4 MiB (for example a tool output with an
  inline image) made history sync fail for the whole chat, every time the
  chat was opened. Such lines are now skipped like unreadable ones, and the
  sync reads long lines without holding them in memory.
- A chat's event stream no longer writes a whole page of events to a
  connection that has already closed.

## 2026-09-30 — Editing a message or forking a Claude chat no longer fails at random

- Editing an earlier message or forking a running Claude chat could fail with
  "The last completed Claude turn could not be matched to an exact provider
  snapshot". The turn's end time is stored in whole seconds and Claude's
  transcript in milliseconds, so when Claude's final reply was written in the
  same second the turn finished, the one correct reply was rejected as later
  than the turn. The two times are now compared in whole seconds.

## 2026-09-30 — Remote chats no longer fail with "Server disconnected" on a slow tunnel

- A message sent to a chat on a hub remote could fail with "Server
  disconnected without sending a response" when the ssh forward was slow. The
  remote closed idle connections after 5 seconds, counted from when it sent a
  response; the hub reuses a connection for 2 seconds counted from when the
  response arrives, which can be seconds later. AgentsServer now keeps idle
  connections open for 75 seconds. Remotes need a Redeploy to get the fix.

## 2026-09-30 — Discard changes in the Changes tab

- Each unstaged or untracked file in the Changes tab has a Discard button, and
  Discard all covers every unstaged and untracked file, on desktop and mobile.
  After a confirmation, tracked files return to their staged version (the last
  commit when nothing is staged) and untracked files are deleted; staged
  changes are kept. The server refuses the request if the repository changed
  after the list was loaded, and for files that use a custom Git filter. Needs
  the updated AgentsServer.

## 2026-09-30 — Codex chats show background terminals in the header

- A Codex chat's header shows a "N running" chip while background terminals
  (processes Codex left running after a command returned) are still alive,
  including after the turn has ended. Opening it lists each command with a
  Stop button, on desktop and mobile. The list is read only for a chat whose
  Codex thread is already loaded, so it never starts Codex. Another open device
  shows a stop within 15 seconds. Claude chats show no chip: with the apps'
  Claude connection, AgentsDock refuses background shells, and a Claude run
  without it ends its shells when the turn ends.

## 2026-09-30 — Side chat shows what a Codex answer is doing

- A Codex side question can run commands and other tools before it answers,
  which could take minutes with only "Answering…" on screen. Side chat now
  lists each command, tool call, file change and interim message as it happens,
  on desktop and mobile. After the answer, they fold into "Steps (N)"; a
  command's output opens from its row. Claude side questions run without tools,
  so they have no steps.

## 2026-09-30 — Update CLI moves back to the server list

- Claude Code and Codex are updated from the server list's Update CLI menu
  (desktop Settings → Server, mobile Servers), which works on any saved server
  whichever one is active. The Update CLI buttons in runtime settings
  (Runtimes & prerequisites on desktop, Agent runtimes on mobile) are removed.

## 2026-09-30 — Server list no longer has Update CLI

- The server list's Update CLI menu is removed on desktop and mobile. Claude
  Code and Codex are still updated from the active server's runtime settings
  (Runtimes & prerequisites on desktop, Agent runtimes on mobile).

## 2026-09-30 — Window layout and chat font are the same on every server

- On the desktop, whether the chat list and right panel are shown, the widths
  of the chat list, right panel, review and Canvas panels, the terminal
  height, the split between two side-by-side chats, and the chat font were
  saved separately for each server, so switching servers changed them. They
  are now one setting for the app. Chats, drafts, files, folders and which
  chats are open side by side stay per server. Values saved per server before
  this change are not carried over.

## 2026-09-30 — Terminal shows non-ASCII characters on servers without a UTF-8 locale

- On a server whose environment sets `LC_ALL=C` or another non-UTF-8 locale,
  the in-app terminal showed `_` in place of every non-ASCII character, such as
  the `❮` prompt symbol, because tmux decides from the locale whether its client
  can display UTF-8. The same setting broke the server's own tmux queries: the
  terminal's window list came back empty, and a new window or split could open
  in the wrong directory when the path had non-ASCII characters. The server now
  always runs tmux with UTF-8 output.

## 2026-09-30 — Menus opened inside dialogs are visible

- Menus opened from inside a dialog were drawn behind it, so they seemed not
  to open. The server list's Update CLI menu in Settings was one of them. Menus
  now draw above all dialogs.

## 2026-09-30 — Remove a remote server from any server; copy a file's path

- A remote server managed by the hub can now be removed while another server
  is active; before, Remove was disabled unless the hub itself was active. The
  active remote can be removed too: the app switches to the hub first.
- A removed remote no longer reappears when a server-list refresh that started
  before the removal finishes after it. In the mobile app, a remote whose hub
  is no longer saved on the device can be removed; before, removal failed.
- The desktop Remove button no longer says cached chats are kept; removing a
  server deletes its cached chats on the Mac.
- File and media tiles have a Copy path button that copies the file's absolute
  path on its server: where the agent wrote it, or the server's stored copy for
  uploads. In the mobile app, media tiles show it in place of the Preview
  button; tapping the tile still opens the preview.

## 2026-09-30 — Remote servers keep working after the hub's token changes; ⌘B toggles the chat list

- A remote server listed through the hub uses a copy of the hub's access
  token. When the hub's token changed (re-read from the local install on the
  desktop, or edited on either app), the copies kept the old token and every
  remote connection failed with 401. A new hub token now reaches all of the
  hub's remote servers, and the active one reconnects with it.
- On macOS, ⌘B shows or hides the chat list (was ⌘/). Ctrl+B is left to the
  terminal, where it is tmux's prefix; other platforms keep Ctrl+/.

## 2026-09-30 — Redeploy and Update CLI from the server list

- Every server in the server list (desktop Settings → Server, mobile Servers)
  has an Update CLI menu (Claude Code or Codex), and every remote in the hub's
  list has a Redeploy button. Both work whichever server is active: Update CLI
  is sent to that server, Redeploy to the hub. If the remote has running chats,
  Redeploy asks for confirmation first, because the restart stops them.
- The hub refuses to redeploy a remote that was attached from another hub's
  install; that hub owns its updates.

## 2026-09-30 — Side chat on Android; server switching no longer fails on a full cache

- Android has Side chat: the question button at the end of the composer's
  folder row opens the server-synced side conversation the desktop shows, for
  Codex and Claude chats on servers that support it.
- Switching servers on Android no longer fails with "database or disk is full
  (code 13)". The app's storage database was capped at 6 MB, which the chat
  snapshot cache outgrew; the cap is now 64 MB, and a full database drops the
  cached snapshots (they are downloaded again) instead of failing the write.
- The chat list and header show the server's default model by name (for
  example "Codex · GPT-6-Sol · Low") instead of "Server model", as on the
  desktop. A model list that failed to load when connecting is loaded again on
  the next refresh instead of leaving the model picker disabled.
- Cancelling a Resume goal request while it releases the Codex thread no
  longer leaves the chat busy.

## 2026-09-30 — Resume goal keeps its tools; more reload and Android fixes

- A goal started with Resume goal gets its own provider authority for the whole
  operation (publish, jobs subject to the chat's jobs access, emergency, Team
  read) and loses it when the operation ends, however it ends. Publishing from any goal
  continuation no longer fails with "no active agent turn can receive artifacts".
- Goal replies imported from Codex history show after a reload too, one item per
  native turn.
- Android: the ⋯ menu of each server in Servers works (it did nothing; on iOS it
  has a Cancel button), and inactive servers get a live status dot from a
  background check instead of staying "Cached". A server whose identity changed
  stays "Cached" until it is selected.
- Chat Markdown shows an image it cannot load as a link that opens it, labelled
  by its alt text, instead of a broken picture on desktop or an
  `https://`-prefixed path on mobile. Mobile still shows `https` and `data:`
  images. Inside a link, the image is that link's text.
- Renaming a remote while it redeploys keeps the new name, and a remote removed
  during its own redeploy is not written back.

## 2026-09-30 — Goal turns can use AgentsDock tools; fixes found while debugging a missing chart

- When a chat turn continues as a Codex goal, the continuation turns Codex
  starts itself can call the AgentsDock tools again (publish, jobs, chats).
  Every such call used to fail with "Incomplete turn metadata" because those
  turns carry no AgentsDock run proof; a call is now bound to the one busy goal
  operation whose live turn it is. A goal started with Resume goal still has no
  provider authority for these tools.
- Every reply of a long Codex goal shows after a reload. A goal's native turns
  were one history item, so only its latest reply survived a reload (earlier
  ones were only seen live); each native turn is now its own item. Goal turns
  imported from Codex history are not covered yet.
- Agents are told that chat Markdown cannot show a local image and to publish
  images instead; on a publish error they report it instead of claiming the file
  was attached, and use the manifest fallback only when the tool is absent.
- Opening a linked file whose path names a folder no longer falls back to any
  published file with the same name (which could open a different file, or fail
  as ambiguous); an unmatched path now opens as a path.
- Desktop Settings → Servers lists every server; the list no longer scrolls
  inside a 230px box that hid the fourth server.
- Remote deploys install tmux with the system package manager when it is missing
  and the deploying user is root or has passwordless sudo, so chat terminals work.

## 2026-09-30 — Move a hub remote to another host in place

- `PATCH /api/admin/remote-servers/{id}` changes a registered remote's name,
  SSH host or install directory without changing its id, so desktop and
  Android keep the same server entry. A new host or directory redeploys there.
  Chats belong to their machine: a new host gets its own fresh install (on
  cluster storage, `.agentsdock-server-<target>`) unless an install directory is
  given; the previous server and its chats are left as they were.
- Desktop and Android accept a hub remote's new server identity without asking:
  the hub vouches for the move, so the app resets the pinned identity (clearing
  the old server's cached chats) and reconnects, active profile included. A
  server added directly by URL still asks before trusting a new identity.

## 2026-09-29 — Update Claude Code and Codex from the app

- Server settings (desktop) and Agent runtimes (Android) have an Update CLI
  button for Claude Code and Codex. It runs `claude update` / `codex update` on
  that server, hub remotes included, with the same binary and PATH its chats
  use, then shows the CLI's result and the new version. New Codex turns move to
  the updated binary once running ones finish; a running Claude chat keeps its
  current process. The button appears only on servers that advertise
  `runtime_cli_update_v1`.

## 2026-09-29 — Files open beside the chat; Canvas header wraps

- Opening a file on the desktop now shows it to the right of the chat instead of
  full screen. Full screen stays one click away and lasts until the last file
  closes; a chat left with a file open comes back the way it was left.
- The Canvas header shortens its title first and wraps onto a second line only
  when the pane is too narrow for its controls, so Comment on an element,
  Comments, Reload, Export and Close stay reachable. Before, a chat with several
  Canvases pushed them off the pane.

## 2026-09-29 — Download a chat as HTML

- Chats can also be downloaded as a standalone HTML page: the same content as the
  Markdown download, with messages rendered (tables, code, links) and light and
  dark styles. Raw HTML inside messages is shown as text, and the page loads
  nothing from the network when opened. Desktop has "Download as HTML" in both
  chat menus; on Android, Download conversation offers the three formats (tap
  outside to cancel). The server renders the page (`format=html`) off its event
  loop with the new dependency markdown-it-py; the desktop tells you when a
  server is too old for HTML.

## 2026-09-29 — Canvas HTML export, one output row per path, review fixes

- A Canvas can be exported as a standalone HTML page from its toolbar. The page
  inlines its runtime, data and state, so charts and controls keep working in a
  browser; it carries the runtime's license notices. A Canvas that does not
  compile fails the export instead of saving its error page.
- Outputs & sources shows one row per published path, the newest version; files
  with the same name in different folders stay separate.
- Agents are told to name a Canvas and its link after what it shows, and to give
  published files self-explanatory names, so outputs are recognizable.
- Chat downloads apply the same filtering and redaction as every other client
  read, and the Markdown matches what the timeline shows.
- Codex import follows the segment chain Codex records, so turns Codex dropped
  (for example after editing an earlier message) are not imported.
- Loading an iframe (Canvas, preview) no longer revokes the window's file access
  or aborts an upload; only a new main document does.
- Session index backups are ordered by time and skip unchanged copies.

## 2026-09-29 — Download a chat, ⌘R rename, Codex segments, safer session index

- Desktop and Android can download a chat as Markdown (each message, tool calls
  as one line, reasoning left out) or as its event log (JSONL):
  desktop from the chat's ⋯ menu or the sidebar menu with a save dialog, Android
  from Chat details through the share sheet. The server serves both from
  `GET /api/sessions/{id}/export?format=markdown|jsonl`, for hub and remote chats.
- ⌘R (Ctrl+R) opens Rename chat for the current chat. Development builds move
  Reload to ⌥⌘R.
- Newer Codex versions split one thread into several rollout files. Import now
  reads the whole thread, and history sync continues across a new segment
  instead of stopping; before, an import could come out empty or partial.
- The desktop completion banner's Open works again after the window has loaded
  any iframe (canvas, preview). An iframe load was treated as a page reload, so
  Open only raised the window; secure-peer invite links had the same problem.
- The server keeps a copy of its session index from each of the last ten starts.
  Server tests now always run against a temporary state directory; before, some
  tests could overwrite a local server's real session index.

## 2026-09-29 — Claude authenticates only with CLAUDE_CODE_OAUTH_TOKEN

- AgentsServer no longer lets Claude fall back to `/login` credentials. Without
  `CLAUDE_CODE_OAUTH_TOKEN` it sends no Claude request (chats, model
  discovery, handoff digests) and reports Claude as not authenticated, with
  `oauth_token_configured: false` in the runtime diagnostic.
- The desktop and Android apps show a token field above the message box of a
  Claude chat when the server has no token or the chat's last run failed
  authentication. Saving calls `PUT /api/admin/claude/token`, which writes the
  token to the server's config env file and applies it to the next Claude
  process without a restart; a chat's next turn replaces an idle Claude
  process that still holds the old token.
- Remote installs point `AGENTS_SERVER_CONFIG_DIR` at their own `env`, so a
  token saved from the app on a remote survives restarts; the bootstrap removes
  group/other write access from the install directory, which the save requires.

## 2026-09-29 — One Claude token for the hub and its remotes

- The hub now reads the `claude setup-token` value from `CLAUDE_CODE_OAUTH_TOKEN`
  (was `AGENTSDOCK_REMOTE_CLAUDE_CODE_OAUTH_TOKEN`). The same variable
  authenticates the hub's local Claude chats, which inherit it, so local chats
  no longer depend on the `/login` credentials that concurrent Claude processes
  refresh and invalidate.

## 2026-09-29 — Remote servers: one install per cluster, site tunnel options, shared Claude token

- With `AGENTSDOCK_OCI_HOME` or `AGENTSDOCK_OSMO_HOME` set, a deploy that keeps
  the default install directory now installs to
  `<home>/.agentsdock-server-<cluster or workflow>`. Before, every cluster on
  that shared home used one install, so chats from an earlier cluster
  reappeared on the next one and two servers could write one state directory.
- `AGENTSDOCK_OCI_TUNNEL_SSH_ARGS` adds ssh arguments to the tunnel of `oci@`
  servers, for example a `-R` reverse forward to a git server that only the
  hub's machine can reach. On every connect the tunnel adds the matching
  `url.<forward>.insteadOf` rule to the host's global git config, so
  repository URLs stay unchanged.
- A long-lived Claude token (`claude setup-token`) in the hub's
  `AGENTSDOCK_REMOTE_CLAUDE_CODE_OAUTH_TOKEN` is written into each remote
  install's env on deploy and attach. It is sent on ssh stdin, not in argv or
  logs; a new or changed token restarts that server. This avoids the logouts
  that OAuth refresh rotation causes when several hosts share one home.
- The bootstrap installs Node.js 22 (checksum-verified) into the server's home
  when `node` is missing, so Canvas works on remote hosts. When Canvas is still
  unavailable, the agent prompt states the reason and tells the agent to report
  it before offering another format.
- After a hub restart, a remote whose local port is taken moves to a port no
  other registered remote uses; before, two remotes could end up on one port.
- Exercised through the real hub: a Claude turn on a remote with the injected
  token (the token appears in neither the job log nor the hub log), a GitLab
  merge-request ref fetched over the reverse forward, and an existing remote
  moved to its per-cluster install with its chats; Canvas reports available
  there. Server remote-server and Canvas tests pass (47).

## 2026-09-29 — Cluster notations for remote servers

- A remote server's SSH host may be written `oci@<sky-cluster>` (a SkyPilot
  cluster alias; both SSH hops are isolated and Sky's CA bundle is supplied) or
  `osmo@<workflow>` (sshd in the workflow's lead task, reached as root through
  `osmo workflow exec --raw`). Deploy, attach, the tunnel and start.sh revival
  resolve the notation on every connection; an ended workflow shows as such in
  the tunnel status. Optional hub settings `AGENTSDOCK_OCI_HOME` and
  `AGENTSDOCK_OSMO_HOME` move a default install into the cluster's persistent
  home. Open in Zed opens an `oci@` server through its Sky alias.
- Exercised on an isolated hub: attached an existing install through `oci@`,
  deployed to a running OSMO workflow through `osmo@`, answered a Claude turn
  there, and reconnected both tunnels after a hub restart. Server tests cover
  routes, deploy/upload/revive argv, CA environment and ended workflows.

## 2026-09-29 — Queued slash commands survive unrelated command changes

- A queued message that used a provider command (for example a skill) was
  discarded when any other command appeared or disappeared before it ran, such
  as after a plugin was uninstalled. Selections are now matched by their command
  id alone; a command that is really gone is still rejected.
- Reproduced on an isolated server (rejected before, queued and ran after);
  provider-command and queue tests pass.

## 2026-09-29 — Drag to reorder chats and folders on mobile

- On mobile, long press lifts a chat or folder header; dragging reorders chats
  within or across folders and reorders folders, and letting go in place still
  opens the actions menu. Moves into Pinned or Archived are refused and drawn
  back. On desktop, a dragged chat can now reach the first and last slot of a
  folder.
- Exercised on an Android emulator and in the desktop app against an isolated
  server; iOS was not tested.

## 2026-09-29 — Canvas comments and source editing

- Canvases on desktop and mobile take comments on an element. Ask sends a
  question the agent answers in the chat; Edit asks the agent to change the
  canvas. Threads persist with the canvas and follow rewinds. The canvas source
  can also be edited directly, with conflict detection.
- Exercised on desktop and Android against an isolated server; server, desktop
  and mobile tests pass.

## 2026-09-29 — Chat rendering and composer details on both clients

- Codex file citations and follow-up suggestions render as links (a follow-up
  fills the composer, it never sends). Code blocks and tool input/output have
  copy buttons. Queued messages show thumbnails of attached images.
- Mobile: PDF preview on Android with an offline pdf.js page; code
  highlighting; a working-directory picker; Changes in the workspace browser;
  inline math aligned on Android. Team Network stays hidden unless enabled at
  build time.
- Exercised on an Android emulator and in the desktop app.

## 2026-09-29 — Diff gutter markers render again in Changes

- In the Changes diff, the +/- markers beside line numbers rendered as boxes.
  The Monaco entry point the app loads (`editor/editor.api`) does not include
  `codicon.css`, so the codicon classes shipped without their font and fell
  back to the monospace font. The app now also imports Monaco's
  `features/codicon/register`. `verify_electron_compile_output.mjs` now fails
  the build when no built stylesheet declares the codicon font, or when the
  font file it references is missing.
- Observed in an isolated native instance of the production build, on a
  throwaway chat over a scratch repository. Before the fix, the marker elements
  resolved to the monospace font and no codicon font face existed. After it,
  they resolve to `codicon` and the font loads; the screenshot shows + and −.
  Monaco-related tests pass, as do the verifier tests, including a case for
  the missing font. The verifier rejected the pre-fix build and accepts the
  fixed one.

## 2026-09-29 — Start the local server from Server settings

- When the local hub is offline or retrying, its row in Settings → Server shows
  a Start button. It asks launchd to start the local server's LaunchAgent
  (install.sh's `com.agentsdock.server`, else `com.agentsdock.local-server`),
  loading the plist first if launchd has not yet, e.g. right after login. It
  waits up to 20 s for 127.0.0.1:7850 to accept connections, then re-checks the
  active and inactive profiles immediately. `kickstart` runs without `-k`, so a
  server that is already running is left alone. Failures show on the row.
- Checks run: Electron type check; `ServerManagement`, `local-hub`, `service`,
  `ipc`, preload and `Dialogs` tests, including a new regression that fails
  without the button; production build. The launchd path was run against a
  scratch LaunchAgent: not loaded, already running, loaded but stopped, missing
  plist, and a program that exits (timeout error). In an isolated native dev
  instance whose hub row was offline, clicking Start went through IPC to a real
  `kickstart` of the running local service, which kept its PID.
- Not exercised: starting a stopped local hub from the installed app, with the
  rows turning green afterwards. The full Vitest suite passed in the local
  package build. Available as a local package; not installed.

## 2026-09-29 — AgentsDock-managed local SSH forwards

- Add a private SSH-forward registry and a separate user-service entry point. Reuse the server's SSH retry owner while preserving loopback bind modes, SSH proxy isolation, per-forward CA trust, and SSH-client ControlMaster access. This does not add an admin API or desktop UI.
- Pass the focused server suite and live forward checks, including SSH-client access and a remote Dashboard response. The local service cutover is complete; no public release was made.

## 2026-09-29 — Open file and folder path links from chat

- Chat links to a path that is not an attached file used to do nothing. This
  covers absolute, `~/`, `file://`, and working-directory-relative paths.
  For chats on the local hub, the desktop app now opens the path natively:
  a folder opens in Finder and a file in its default app; apps and scripts
  are revealed in Finder rather than launched. If the path does not exist,
  the app shows an error. The new `files:open-local-path` IPC refuses paths
  from any server other than the local hub. A file the agent published
  elsewhere in the chat still opens through the server's artifact lookup
  first; only a 404 from that lookup makes the link a plain path.
- Chats on remote servers open the path in the workspace editor. A folder
  inside the working directory is revealed and expanded in the explorer,
  even when no file is open. For a folder outside it, AgentsServer's
  absolute-file read now reports that the path is a folder. It previously
  returned "Not a regular file".
- Mobile opens chat path links in the workspace file viewer: a folder opens as
  that folder and a file is selected for preview. For a path outside the working
  directory, it shows an explanation instead of failing silently.
- Pass Electron type checks and the full Vitest suite, mobile type checks with
  contract and rendered viewer tests, and the server workspace-file tests. Not
  yet exercised in the installed desktop or mobile app or against a live
  server.

## 2026-09-28 — Side chat button seated inside the folder row

- Seat the Side chat button fully inside the folder row above the message
  composer instead of straddling the timeline divider. The row grows to the
  button height so the composer below keeps its spacing. Lifting the button
  above the divider is not an option: it would cover the timeline's
  jump-to-latest arrow and the Emergency dock action.
- Pass the composer layout and Side chat component checks and the production
  compilation. Not yet exercised in the installed desktop app. No server
  change is required.

## 2026-09-27 — Run-bound Cursor chat tools under native permissions

- Replace Shell-based helper instructions for Cursor with a private per-run
  MCP plugin. Preserve native CLI session IDs, login, working directories,
  stream output, and history. Keep explicit denies and other tool permissions.
- Reuse server capability checks and idempotent tool execution. Stop and exit
  revoke the endpoint; temporary permission/configuration files are removed.
  Clarify that accepted delivery does not imply reading or replying and must
  not trigger another send.
- Verify real Cursor Default-mode MCP calls and same-ID continuation, native
  Shell rejection, explicit MCP denial, and unchanged global configuration.
  These native probes use a synthetic inbox. Server integration tests cover
  the real IPC and live-run fence with a fixture provider process.
- Pass 256 focused Cursor, authorization and mailbox tests, plus targeted
  packaging/configuration checks and Python/shell compilation. Additional
  lifecycle coverage rejects non-regular configuration files without hanging.
- Activate the patched local beta candidate through the normal authenticated
  restart path. Preserve server identity and existing chat/native session
  associations; leave other running server instances untouched. The user
  subsequently accepted local App testing and requested source integration.
  Individual manual checklist results were not separately recorded; this does
  not replace independent full App round-trip or release acceptance evidence.
- Availability: locally tested server fix submitted for main integration; no
  public package or release publication. See
  `server/docs/CURSOR_PROVIDER_MCP.md` for the contract and limitations.

## 2026-09-27 — Keep Claude model discovery passive

- Remove disposable authenticated model-discovery processes and their forced
  teardown. Reuse bounded model metadata from real SDK initialization, with
  configuration-scoped expiry and invalidation after native auth failures.
- Preserve passive readiness, native alias labels, explicit empty pickers and
  fallback discovery. Do not promote project-specific model settings into the
  global catalog or retain private initialization/account fields.
- Pass 272 focused server tests covering catalog behavior, readiness, SDK
  lifecycle and runner integration; compile changed runtime modules and check
  the diff. Regression tests use synthetic credentials and isolated state.
- Exercise the beta candidate's compiled app in an isolated native offscreen
  Electron window through real IPC/HTTP and the native Claude SDK. Four real
  requests pass, covering server restart/resume, selecting Haiku, repeated CLI
  rechecks and app close/reopen with retained native session/context. The
  picker displays twelve sanitized native options; credentials stay unchanged.
- A before/after regression observes one disposable metadata-process attempt
  in the old path and none in the corrected path. Actual app testing also
  caught and fixed cache invalidation caused by Claude's startup counters.
- Availability: locally tested source submitted for main integration and an
  isolated patched beta server; no public release. Natural OAuth renewal and coexistence with
  older servers sharing native login remain unverified; immediate successful
  requests do not establish that repeated-login incidents are resolved.

## 2026-09-26 — Reauthorize fresh file selections across chats

- Let a fresh native drop, paste, or file-picker selection grant an idle file
  to another chat. Keep selection batches atomic, reject replay of old gestures,
  and prevent delayed upload requests from consuming a newer selection. Active
  uploads and managed attachment grants remain protected.
- Preserve the shared browser's existing upload bridge when the desktop uses
  native batch staging. Its real bridge regression caught an incompatible
  optional-method probe during integration; the corrected tests pass.
- Validate source `b3a3fad1` with TypeScript, 4,927 desktop tests (five skipped),
  eight packaging/license tests, production compilation, bundle audit and local
  ad-hoc signature verification. Use a native temporary filesystem for tests
  requiring POSIX permissions and for signing the local package.
- Launch an isolated native desktop build `0.2.0` / `85` against an existing
  test server `1.0.7-beta.11`; application startup and authenticated health,
  session and job refreshes succeed. The local candidate was subsequently
  manually tested and accepted. Computer-use permissions prevented independent
  agent-operated drag/drop and paste verification; individual manual test-case
  results were not recorded.
- Availability: source and manually accepted local test package. No server
  update is required for this fix; no server restart or release publication.

## 2026-09-26 — Restore ordinary steering during active Codex goals

- Send goal follow-ups to the existing native turn even when the model/effort
  picker has changed for future turns. Preserve the running goal, provider
  settings, original references, command and authority without Stop/restart.
- Remove the obsolete client-capability requirement for plain queued input.
  Keep the goal steering lane available for turns started from a skill.
  Report unsupported new actions separately from a turn that is not ready.
- Reproduce the reported rejection through signed desktop `1.0.7-beta.14`,
  build `1216`: start a real Codex goal at Low effort, change the picker to
  Medium, queue a plain message, and click Send now. The original server
  responds with the reported 409; corrected server source `810d89f` accepts it.
- Exercise two follow-ups on the original running goal, then explicitly Stop,
  Resume goal, change effort again, and steer the completion marker. All three
  requests receive 200, native acknowledgements appear once, the first two
  retain the original run, and the third retains the resumed run. The goal
  completes with no queued messages or renderer exceptions. This uses native
  app input, production IPC/HTTP and the actual provider against isolated state.
- Pass 211 targeted server regressions covering admission, delivery, original
  command/reference ownership, legacy queue records, transport races, queue
  recovery and goal resume; eight focused app goal tests also pass. Regression
  provider fakes are supplemented by the separate live acceptance above.
- Server-source fix only. Existing desktop builds can use it after server
  deployment; no production server deployment or public release in this pass.

## 2026-09-25 — Keep passive Claude login status out of the composer

- Do not show an upfront Claude authentication warning or Recheck button just
  because login has not been checked, or another chat has a cached login failure.
  Remove the composer's stale-auth send gate so retrying after external login
  reaches the native Claude request instead of failing solely on cached status.
- Keep actual errors from the selected chat's latest run visible, clear the
  notice after a successful retry, and preserve missing/broken CLI guidance.
  Full runtime diagnostics and manual rechecks remain available in Settings.
- Regression coverage reproduces the original unknown-state banner, verifies
  send admission without an auth probe, and covers failures, retry recovery,
  stale readiness and Settings. Pass 4,912 desktop tests (five skipped), eight
  packaging/license checks and 30 isolated server authentication/probe tests.
  Type checking and production compilation pass. The new send regression first
  exposed the stale-auth gate and passes after the correction.
- Availability: desktop source and compiled output only; no installation or
  server restart. Live desktop interaction remains unverified because computer
  accessibility permissions are unavailable. This UI correction requires an
  updated desktop app; restarting the server alone does not change it.

## 2026-09-25 — Hand off Codex work after a native re-login

- Detect conservative native file-login revisions on demand and let Recheck
  CLIs explicitly request a normal-Codex process handoff. Token renewal and file
  timestamp changes alone do not count as a new login.
- Preserve active native work, custom endpoints and stored thread identities.
  Release idle ownership before the next turn; keep goals, approvals, side
  chats and background-terminal controls usable while migration waits.
- Check pending requests and caller leases again after waiting for the process
  start lock. Inconclusive release stays retryable; accepted turns are not replayed.
- Pass 621 focused server tests and 43 desktop runtime/health tests. Verify
  isolated lifecycle regressions and a real HTTP/native CLI metadata
  fixture without real credentials or a server restart. Live OAuth renewal,
  model/history continuity and graphical client acceptance remain unverified.
  See [the handoff contract](../server/docs/CODEX_LOGIN_HANDOFF.md).

## 2026-09-25 — Remove standalone Claude auth-status checks

- Remove standalone Claude authentication-status subprocesses from startup,
  catalog refreshes, manual CLI rechecks and turn admission. Installation and
  capability checks do not claim that the user is authenticated.
- Preserve the last actual Claude authentication result and its observation
  time through installation refreshes. Allow a native retry after external
  login, while still rejecting missing or broken executables.
- Keep the existing desktop contract: unknown Claude authentication allows a
  request, whose native result updates readiness. This change requires a server
  update; it does not change the client runtime or publish a release.
- Validate 218 focused server tests, 31 desktop contract tests and TypeScript.
  An isolated HTTP server with a recording CLI fixture exercises startup and
  repeated catalog refreshes with zero auth-status invocations. Successful
  renewal using a real signed-in account is not established by these checks.
- Preserve native model discovery merged in parallel. Its disposable SDK
  initialization processes still use the native authentication environment;
  their renewal/termination behavior needs separate validation. Removing
  auth-status probes does not establish that all catalog work is passive.

## 2026-09-25 — Keep the Side chat button beside the composer

- Align the Side chat launcher with the composer's right edge, including its
  maximum width and narrow-window gutters. Preserve its existing vertical
  position and popover behavior as the draft grows or panes resize.
- Verify signed local desktop `1.0.7-beta.14`, build `1216`, from committed
  source `acdad85`. Reproduce the previous 282.5-pixel gap in the prior build;
  measure zero gap in the corrected native app at wide and narrow widths,
  horizontal and stacked split views, and with a multiline draft. Open and
  resize the popover against an isolated real server using native app input.
- Pass 4,898 desktop tests, type checking, production compilation, package audit
  and signature checks. No renderer exceptions during acceptance. This is an
  app-only local build; no server deployment or public release.

## 2026-09-25 — Repair shared-chat files and live recovery

- Restore the combined link-and-token copy action alongside individual copy
  buttons. Shared-browser attachments support downloads, image previews, and
  ordinary uploads through the existing session-owned file pipeline.
- Remove browser-only attachment count, upload-size and lifetime quotas, and
  transcript/snapshot size rejection. Keep complete messages in paginated
  snapshots; migrate existing size constraints atomically without changing
  stored links, tokens or the database version.
- Drag-and-drop and paste use the same upload path as the chooser, without the
  leftover four-file/eight-MiB restriction. Match browser submissions to their
  existing request receipts so signed attachment IDs do not leave a duplicate
  Submitted bubble after acceptance.
- A temporary live-stream error now permits the browser's existing reconnect
  behavior instead of falsely declaring the share unavailable. Actual
  revocation still ends access.
- Pass 216 affected server tests, including migration rollback, attachment
  ownership, downloads and transient live-stream recovery. Verify real HTTP
  sharing of a complete 3.64 MB message while excluding a 2.66 MB private tool
  record. Preserve an existing share byte-for-byte through database migration.
- In an isolated Chromium browser against the actual server and Codex provider,
  drop six files including 9 MiB text, an empty file and an image; preview, send,
  read them with the provider, and download unchanged bytes. Publish and download
  a new output through its Markdown link. Repeat a single-file drop onto the
  conversation, complete a tool-backed follow-up, and observe one accepted
  message without a lingering Submitted bubble. Running, completion and server
  reconnect states work. No provider or server mock is used for these checks.
- Verify the combined copy action through signed local desktop
  `1.0.7-beta.13`, build `1215`, from source `4caf335`, including native
  IPC/HTTP and exact clipboard contents. Its 4,894 desktop tests, type checking, production compilation,
  package audit and signature checks pass. Follow-up drop/submission fixes pass
  28 shared-chat and 23 desktop send tests plus type checking. The server-hosted
  browser bundle is rebuilt. No deployment or public release.
- Integrate browser follow-up `4f95a99` with current main at `8430ba6`; pass 273
  affected server, catalog and packaging tests. Stop isolated services, revoke
  test shares, remove temporary credentials, and verify the original provider
  credentials remain unchanged.

## 2026-09-25 — Carry forward the provider Delete/release checklist

- Port the documentation-only acceptance criterion from AgentsServer PR #117
  into the canonical server checklist. Require confirmed runtime release,
  preserved native history, native resume, failure handling and chat isolation.
- Verification: documentation diff reviewed; no runtime behavior or deployment
  changes. This is an acceptance checklist, not a claim that every provider has
  already passed those checks.

## 2026-09-25 — Preserve Claude input and repair imported wrappers

- Send ordinary slash-prefixed Claude messages byte-for-byte as written, using
  the provider's native per-message transport flag. Remove the injected literal
  message instruction. Deliberately selected provider commands keep working.
- Reconcile older injected copies and native command XML with their original
  messages using provider message IDs and transcript ancestry. Preserve original
  user text, quoted examples and raw transcripts. Imported-only records without
  matching original-message evidence are left unchanged.
- Carry existing same-ID history corrections in semantic pages even when the
  duplicate's old timeline entry has disappeared. Refresh provider history can
  replace a previously cached duplicate instead of simply omitting it.
- Verify the signed local desktop `1.0.7-beta.12`, build `1214`, with the real
  Claude provider: an absolute path with spaces reaches the provider unchanged,
  a native Read retrieves a new file, ordinary slash text reaches the model,
  and selecting `/context` executes the native command. Refresh provider history
  removes a cached XML duplicate while retaining the original command, result
  and file-read response. Pass 83 transport, 98 history/paging and 109 runner,
  command and goal tests.
- Server-source correction only; no production deployment or public release.

## 2026-09-25 — Restore running forks after hidden history repair

- Keep the last completed native turn as the fork point when later history
  repair adds an imported, metadata-only terminal event. That bookkeeping
  event no longer causes a running Codex or Claude fork to lose its boundary.
- Pass 69 fork tests, including a completed turn followed by mailbox work,
  hidden replay metadata, stopped turns and a currently running turn.
- Verify through the signed local desktop `1.0.7-beta.12`, build `1214`, against
  the corrected isolated server: click Fork while Codex executes a command,
  receive a native child before the parent completes, and let the parent finish
  normally. The child excludes the active turn and recalls inherited file-tool
  output without reading the file again. No renderer exceptions occur.
- This is a server-source correction. It is not deployed or publicly released;
  no desktop rebuild is required for this correction.

## 2026-09-25 — Integrate recovered features with current main

- Preserve synchronized side conversations, goal controls, upgraded Codex CLI
  detection and Python installation fixes alongside the restored provider,
  installer, history-import and named-instance features.
- Include both sets of runtime modules in installation, deployment and archive
  manifests. Keep API details in the server reference and the README concise.
- Move newly added main-branch tests into the recovered test package and align
  isolated fixtures with bounded provider discovery, import filtering and
  recipient-bound user delegation. Unattested legacy provenance stays private;
  oversized attested migration remains recoverable.
- Pass 96 focused installation tests, 40 previously failing CI-related checks,
  500 affected desktop tests and desktop type checking. Complete source CI is
  recorded on the recovery pull request. This integration does not deploy or
  publish a server, desktop application or npm package.

## 2026-09-24 — Accept local beta.12 goal shortcut correction

- Accept local arm64 desktop `1.0.7-beta.12`, build `1214`, from committed source
  `90beac268bda148cbf205a5cf38500feae41f1f7`. Pass all 4,849 active desktop tests,
  TypeScript, production compilation, compiled-package audit, Developer ID
  signature and entitlement checks.
- In the signed package, click Codex's composer goal shortcut, submit a disposable
  goal through native IPC/HTTP, observe native completion, and clear it. Open
  the same dialog again from the Add menu. The unsent main draft survives all
  actions and never becomes a submitted message.
- Verify Claude's goal shortcut still opens its dialog, both composers omit
  account usage, and the corrected controls fit a narrow window. The isolated
  packaged app reports no renderer exceptions. Production credentials remain
  unchanged and temporary credential copies are removed after acceptance.
- This local app is signed, not notarized or publicly published, with automatic
  updates disabled. The correction requires no additional server change.

## 2026-09-24 — Remove account usage preview and align goal shortcuts

- Remove the account usage indicator from the composer while provider reporting
  receives further testing. The context usage meter remains available.
- Give Codex the same goal shortcut beside the context meter and in the Add menu
  as Claude. Both entry points open the existing provider goal dialog directly,
  without sending a chat message or changing its draft.
- Keep public desktop publication on hold. Record local package acceptance
  separately after testing the corrected build through native controls.

## 2026-09-24 — Publish the signed beta.11 server

- Publish server `1.0.7-beta.11` from canonical source
  `9b04f852c5c6e698edbf47f9e64d9eb9b65a81be` and standalone export
  `278f88d1d4110b23b1cab3d30013116b7021214d` after all eight release test
  shards pass: 5,163 cases, including six skipped.
- Verify the Ed25519 signature and all 109 packaged runtime files against
  committed source. Anonymous downloads match all three signed assets.
  Archive SHA256:
  `f4e84a2cb93ba4ebcf30f9db2ab77ada4eac496bd06ce85fb4001d2a0cb17a08`.
- Both managed deployment targets accept the exact version and finish preparing
  it. Activation is scheduled for idle; both still report beta.10 at handoff.
  No running agents are interrupted. This publication changes neither desktop
  releases nor npm tags.

## 2026-09-24 — Accept local beta.11 desktop

- Accept local arm64 desktop `1.0.7-beta.11`, build `1213`, from committed source
  `9b04f852c5c6e698edbf47f9e64d9eb9b65a81be`, paired with the same server source.
  Pass all 4,843 active desktop tests, TypeScript, production compilation,
  compiled-package audit, Developer ID signature and entitlement checks.
- Personally exercise the isolated native app and signed package through actual
  IPC/HTTP with Codex and Claude: inherited tool-result context, follow-ups,
  shared history in two clients, cross-client cancellation and Clear, app closure
  while an answer continues, and native side-context retention after a server
  restart. Verify both providers' goal completion, Codex Clear, Claude Clear &
  stop, and the new Claude header panel. No provider mock is used in these checks.
- Read real account observations from both providers through the packaged UI.
  The test account reports Codex credit availability and Claude reset times;
  neither supplies a percentage. Percentage rendering and rejected-window
  precedence are covered by component/native-event regressions.
- The local package is signed but not notarized or publicly published, and its
  automatic updater is disabled. Public server-candidate validation and deployment
  are recorded separately; a built candidate is not an installed server.

## 2026-09-24 — Shared provider controls, side-chat sync and account usage

- Use the same goal summary, progress and editing layout for Codex and Claude.
  Add Claude's clickable header status panel, with its native context, pending
  interactions and goal entry point. Preserve each provider's supported actions.
- Persist side conversations on the connected server and reconcile them across
  native clients using socket notifications. Accepted answers survive app closure;
  Stop and Clear apply across clients. Codex resumes the saved native side thread;
  Claude restores its native side history. Side content remains outside the main
  transcript, and private Codex forks stay out of main-chat import discovery.
- Show provider-reported account allowance, reset times and credits when supplied.
  Missing percentages remain unknown; API and custom endpoints do not inherit
  ChatGPT allowance. Account changes invalidate observations, and usage updates
  do not become transcript events or trigger model requests.
- Respect Claude's configured data directory when locating native session history
  and goals. Preserve newly typed drafts during Clear and reject late results from
  a previous connection. Refresh side history on reconnect transitions and changes,
  without treating repeated timeline liveness notices as polling triggers.
- Source verification includes the desktop suite, provider transport/authentication,
  persistence and cancellation regressions, installation/package checks, TypeScript
  and production compilation. Native acceptance uses two isolated desktop clients
  and real providers through production IPC/HTTP; release-package acceptance is
  recorded separately after packaging. Both app and server updates are required
  for synchronized side conversations and the account usage indicator.

## 2026-09-24 — Publish the signed beta.10 server correction

- Publish server `1.0.7-beta.10` from canonical source
  `240e29414a8cc843d593d699d7252e0b7df0c401` and standalone export
  `2d84e17f8dc7d23f6ef2da8ecc8f0faeb8be6ba0` after all eight release test
  shards and the paired local app acceptance pass.
- Independently verify the Ed25519 signature and all 108 packaged runtime
  files against committed source. Anonymous downloads match all three signed
  candidate assets byte-for-byte. Archive SHA256:
  `ef5f0418ab6e0890c87b346653fcb570256e1f9bb17d0da0afd292650dfec608`.
- Managed updates prepare while agents keep working and activate when idle.
  An accepted update request does not establish completed installation.
  This publication changes neither desktop releases nor npm tags.

## 2026-09-24 — Remove side-chat answer deadlines

- Remove the 150-second answer cutoff from the shared side-chat runtime and
  Claude's native control path, and the desktop's 210-second HTTP deadline.
  Long answers retain their native conversation and follow-up context.
  Codex side chats inherit ordinary Codex transport settings.
- Preserve Stop, Clear, request-owner cancellation, disconnection and shutdown
  cleanup. Remove timeout copy that promised a retry would work on an older
  server after its native side conversation had already closed.
- Regressions fail before the correction and pass after advancing beyond the
  former deadlines. Exercise a real local HTTP connection, native conversation
  retention, the full Claude manager/control path and cancellation without
  stopping the parent. Pass 282 affected desktop and 238 server checks and
  desktop TypeScript.
- Personally reproduce the old cutoff through an isolated native offscreen
  app and real Codex. With the correction, a 225-second tool completes and the
  app receives its answer after 234 seconds. The main chat answers concurrently;
  a side follow-up retains inherited tool-result context. Stop acknowledges in
  100 ms and its owned tool exits.
- Close a private Codex process promptly when Stop arrives during stalled
  startup or fork creation. Retain ownership of delayed spawns and avoid
  restarting a closed transport after a late fork reply. All 172 affected
  adapter/transport checks pass, including unchanged durable-fork cleanup.
- Accept local desktop `1.0.7-beta.10` build `1212`, arm64, from app source
  `183083a5`, paired with server source `240e2941`. The actual signed package
  completes native Codex and Claude first questions, contextual follow-ups,
  Stop and Clear followed by another answer through production IPC/HTTP.
  The isolated packaged window reports no renderer exceptions. Claude's
  beyond-deadline control behavior is covered deterministically; the actual
  225-second tool check uses Codex. No mocked provider is used for these app
  acceptance checks.
- Pass all 4,804 active desktop tests, TypeScript, production compilation and
  compiled-package audit, plus all eight server release test shards. Verify
  the local app's Developer ID signature. This local app is not notarized or
  publicly published, and its automatic updater is disabled. Both app and
  server corrections are required to remove both answer deadlines.

## 2026-09-24 — Publish the signed beta.9 server correction

- Publish server `1.0.7-beta.9` from canonical source
  `40902a58873b6a9e298a4c9a24f55b80ebe21b4a` and exact standalone export
  `ae9d4373eaeeaf6555eefeb6c3b0243329b4f44d`. All eight release test shards
  and the canonical server, Electron and mobile-source CI checks pass.
- Correct incomplete provider-manager test fixtures exposed by the first
  release validation attempt, then rerun the full suite before signing and
  publication. No failing candidate is published.
- Verify the Ed25519 signature, all 108 packaged runtime files and executable
  modes against committed source. Anonymous downloads match all three signed
  candidate assets byte-for-byte. Archive SHA256:
  `cb442218c9e524bad126190ee1ceb89c28356f41c3d1e91a200c857d75970548`.
- Deployment uses the existing managed updater with fresh preparation and
  when-idle activation. A queued request is not completed installation;
  running agents retain their current worker until its work finishes.
  This release changes neither desktop builds nor npm tags.

## 2026-09-24 — Refresh an upgraded Codex CLI without stopping running chats

- Recheck CLI and subsequent provider operations detect a replaced CLI.
  New chats use a new process while existing turns, goals, approvals and
  background work retain their original owner. Idle chats resume their native
  thread history on the current process. Rechecking the same version does not
  restart it, and read-only inspection cannot retain an old process forever.
- Keep late notifications and approval requests tied to their emitting
  process. Include manager identity in goal reconciliation and close every
  retained process during provider shutdown.
- Pass 376 affected checks, then 67 targeted checks after the final inspection
  correction. The new regression cases cover concurrent routing, idle resume,
  pending work, delayed callbacks, shutdown and inspection-task lifetime.
- Exercise Settings > Server > Recheck CLIs in an isolated native offscreen
  app through real IPC/HTTP. A fresh GPT-6 Sol chat using ChatGPT authentication
  completes while the older process continues its existing turn. That turn
  finishes normally; its old process exits and a contextual follow-up returns
  the remembered phrase using the same native thread ID on the new process.
  A repeated same-version recheck creates no additional process. No renderer
  exceptions or changes to the production authentication file are observed.
- The live test changes a wrapper's reported version while both processes use
  the installed native CLI. It validates handoff and continuity, not historical
  compatibility between two different CLI executables. The final read-only
  inspection correction is covered by its focused lifetime regression.
- Prepare server `1.0.7-beta.9`; public signing, publication and installed
  activation are separate checks. No desktop or npm release is included.

## 2026-09-24 — Preserve existing Python permissions during server updates

- Accept same-user external Python interpreters and bounded uv runtime trees
  with group-write permissions during preparation and activation. Record the
  interpreter's bytes and mode without altering a shared installation.
- Reproduce the preparation and durability failures before the correction.
  Verify candidate and retained releases sharing a `0775` uv prefix with
  `0664` library files and internal links. Changed interpreter bytes or modes
  still invalidate the preparation receipt.
- Pass 81 focused macOS checks (one Linux-only check skipped) and 61 Linux
  checks, including real isolated worker/gateway startup and native systemd
  unit parsing. The corrected scanner also accepts an existing uv runtime
  and retained release without changing their permissions or service process.
  Complete installed-service activation remains a separate deployment check.

## 2026-09-24 — Discover current and older Claude model choices

- Resolve versioned Claude labels from native SDK initialization while retaining
  alias values and existing chat selections. Restore selectable older versions
  through a disposable native picker, not an unfiltered union of static IDs.
- Preserve native restrictions, custom gateways and curated picker settings.
  Metadata probes send no user prompt, disable tools/hooks/MCP, use bounded
  process lifetimes and output, and never return account metadata.
- Include the new runtime module in npm packages and legacy signed-package
  inputs, installer validation and direct-deploy validation.
- Verification: 189 focused server regressions pass. A real Claude Code
  2.1.281 metadata probe through the isolated server catalog returns current and
  older choices without duplicate IDs in 1.78 seconds; user settings are
  unchanged. A full local npm package contains the exact module bytes and all
  78 packaged Python sources compile.
- Boundaries: metadata-only native verification, not billed inference or
  Electron UI acceptance of this monorepo build. This is a source PR; no npm
  publication, release or service restart is part of this change.
- Integration recheck (2026-09-25): retain restored runtime modules and the
  shared catalog deadline when merging current main; move the added tests into
  `server/tests/`. All 214 focused tests pass, including three new deadline
  regressions. A fresh metadata-only native probe returns 15 unique choices in
  0.94 seconds. The local npm archive preserves the exact catalog module and
  all 83 packaged Python sources compile. No archive was published.

## 2026-09-23 — Publish the signed beta.8 server update

- Publish the legacy signed server beta `1.0.7-beta.8` from canonical source
  `8ee941e0d5469a939ffd453acbb42d8e8cfe6132` and exact standalone export
  `2bdc10afcf3e203e8d56ecf2f8d5dbc2b1a9d4d9`. Preserve the separate OpenCode
  release branch and existing stable release.
- All eight server release test shards pass. Verify the Ed25519 signature,
  all 108 packaged runtime files and the packaging policy's executable bits.
  Anonymous downloads of the three published assets match the accepted
  candidate byte-for-byte. Archive SHA256:
  `e951e8782ec948fae8562be9980d777b1918c152094464e4fbaa776413f80333`.
- The merged canonical source also passes Electron type checking, 4,803 active
  tests, production compilation, mobile-source checks and all eight server CI
  shards. This publication changes neither npm tags nor desktop releases.
- Server installation uses the existing managed updater's durable when-idle
  request. Publication and an accepted reservation do not establish completed
  activation; observe each installation's status and authenticated health.

## 2026-09-23 — Integrate accepted desktop and server work into main

- Merge the accepted release-line changes, including native Codex Side chat
  inspection and latest-message navigation, while preserving main's removal
  of the Usage analytics screen and clearer saved-server update settings.
- Resolve update-control conflicts by retaining cancellation behavior, channel
  selection state, saved-server inventory and setup only when unconfigured.
- Pass 268 focused Settings, restart, coordinated-update and timeline tests,
  TypeScript, production compilation and the compile-output audit. Personally
  open General and Updates with native input in an isolated offscreen app;
  confirm analytics removal, saved server/version display and channel state.
  This merge check does not exercise an actual update installation.

## 2026-09-23 — Clarify update settings on the main desktop line

- List saved servers and their known versions beneath the server update
  controls. Retain the server heading when a saved server is offline.
- Offer setup only before any server is configured, including when an inactive
  saved server is offline. Selected update channels expose their pressed state,
  and app update actions wait for a pending channel change.
- Adapt the Settings change to this line's existing manual server updater;
  no server update or backend contract change is required.
- Focused Settings component checks, TypeScript and production compilation
  pass. These checks use component fixtures; native click-through and real
  update transport acceptance remain pending. Availability: source/local
  compilation only, with no release or server deployment.

## 2026-09-23 — Validate local beta.8, build 1211

- Build local macOS arm64 `1.0.7-beta.8` from committed source
  `8a9605aaa4c036061a4912cf5b9ef883d45e5b3a`. Package checks, bundle audit
  and deep Developer ID signature verification pass. This local build has
  automatic updates disabled and is not a notarized public release.
- Personally exercise the exact packaged app with native input, isolated
  profiles and real IPC/HTTP. Codex Side chat reads a newly created workspace
  file, recalls its unpredictable value on follow-up, and clears successfully.
  The parent gains no conversation turns; normal provider-load metadata is
  permitted. The provider runs against the corrected isolated server.
- On a 600-turn synthetic conversation, scroll upward and use the floating
  bottom button; navigate into older history and return to the latest message;
  fork through the real HTTP memory-fork route and verify the child opens at
  the bottom. Each bottom check measures zero remaining scroll distance.
  No renderer exceptions occur. Stop all owned test apps and servers.
- Packaged archive SHA256:
  `8b94bf826ed2e3d848f83650f1b8e79c836419b4218ee51af79a6463640ca7fe`.
  Production server activation and public distribution are separate from this
  local acceptance; Side chat tool access requires the corrected server.

## 2026-09-23 — Restore side-chat inspection and reliable latest navigation

- Match native Codex Side chat: retain the parent workspace and permission
  settings, allow file inspection and ordinary tools, and keep side questions
  separate from inherited tasks. Route side approvals through the existing
  controls without borrowing the main run's helper authority. Stopping the main
  turn leaves side approvals intact; closing Side chat cleans up its own work.
- Verify real Codex reads a file created after the parent turn, remembers the
  result on follow-up, and performs a separately requested local write. Parent
  provider history, settings, goals and queues remain unchanged. Personally
  exercise the app's Side chat with native input through production IPC and
  HTTP: read another new file, verify its unpredictable value, follow up, and
  Clear. The native test window is isolated and offscreen.
- Keep the floating Jump to latest action visible in older-history windows.
  Reproduce the missing control in the actual app with a 600-turn fixture, then
  verify the corrected button reaches the latest message. Verify a new fork
  opens at the end and ordinary saved reading positions remain intact. These
  timeline checks use synthetic history and the real HTTP memory-fork path.
- Reapply the existing bounded initial bottom alignment when virtualized row
  heights settle. A focused regression covers a delayed height change and user
  scrolling cancellation; ordinary fork landing already worked in the baseline
  native fixture, so it does not establish the intermittent failure's frequency.
- Validation: 4,804 active Electron tests, eight stock Node checks, TypeScript,
  production compilation, and focused server adapter/provider/approval checks
  pass. Package acceptance is recorded separately. Side-chat tool access needs
  the server change; the scrolling corrections are app-only.

## 2026-09-23 — Publish the fresh-install npm beta

- Publish `@agentsdock/server@1.0.7-beta.5` publicly from committed source
  `5486cbcb096026e798f6b0bc20743b71d7b4a9c1`, available on
  `release/npm-1.0.7-beta.5`. This is an opt-in fresh-install server beta;
  no desktop release, existing-installation migration or server deployment.
- Download the public tarball anonymously and verify it matches the tested
  candidate byte-for-byte: SHA256
  `9d9c6b3e69bdb56cae24c38fceb86ed5074d8b576ffbe4dcff384abd6c4a9f88`.
  With Node 22.18.0 and npm 10.9.3, empty cache and no registry credentials,
  execute the public beta CLI and confirm `1.0.7-beta.5`; independently pack
  the public beta and verify its archive hash and bundled version.
- Prior isolated runtime acceptance covers authenticated health and session
  endpoints. Full managed-service installation and migration acceptance remain
  unperformed; public CLI verification does not establish either boundary.
- Publish explicitly with `--tag beta`. The registry also assigns `latest` to
  this version; two authenticated removal attempts return HTTP 400. Both tags
  still point to the beta. Use explicit `@beta` testing instructions and do not
  describe this publication as a stable release or claim tag cleanup succeeded.

## 2026-09-23 — Unify goal editors and validate local beta.7, build 1210

- Give Codex and Claude the same dedicated goal dialog, completion-condition
  field, progress styling and footer. Open Codex goals directly from the slash
  command and Edit action; keep other thread controls separate. Preserve native
  provider behavior and Codex status, token budget and time limit.
- Commit app source `c0b233346e513c436ce98967789abf09b2b13320` before building
  local 1.0.7-beta.7, build 1210. TypeScript, all 4,801 active app tests,
  production compilation, bundle audit and Developer ID signing pass; five
  existing tests remain skipped.
- Exercise the source UI with native input, production IPC, authenticated HTTP
  and actual providers. Codex retains paused status and both budgets through
  edit/save/reopen, then clears. Claude achieves a short goal and clears/stops
  a second goal. The shared layout fits a narrow light viewport. An initial
  offscreen renderer loss is not reproduced by the successful sequential retry.
- Reject the first local candidate, build 1209, after the actual packaged app
  exposes a keyboard-focus error when opening Goal from thread controls.
  Add a regression that fails before the correction, then personally verify
  build 1210: immediate typing targets the goal field, Escape restores the
  trigger, both providers open the shared dialog, and switching chats does not
  preserve an abandoned Codex draft. No renderer exceptions occur in the final
  packaged check. Close the test app and remove its temporary credential.
- Availability is a local Apple silicon app, signed but not notarized, with
  automatic updates disabled. No upload, installed-app replacement or server
  deployment. This UI correction requires no server update. Keep public build
  reservation 1208 separate from these local candidates; builds 1209 and 1210
  are consumed locally.

## 2026-09-22 — Keep interrupted mail checks out of user history

- Correct Claude mailbox-input ownership proof for stopped and failed runs.
  A recorded interruption does not change a generated instruction into user
  input. Keep the exact input hash, provider identity, source checkpoint,
  unique occurrence and time bounds; assistant replay checks are unchanged.
- Cover existing sanitized imports and first imports, stopped and failed
  terminals, and genuine human quotations. Focused server checks pass.
- Reproduce the leak through authenticated HTTP on an isolated server with a
  persisted provider-transcript fixture. Personally open it in the signed
  desktop package, update only the isolated server to a new advertised version,
  and reopen the already-cached chat. The generated input disappears while the
  identical human quotation and both assistant replies remain. Repeated chat
  switching stays correct; persisted source and event files are unchanged.
- Test transport and history repair are real; the disposable provider transcript
  is synthetic and no provider inference runs. Missing-terminal or unowned
  history is outside this correction. A server update with a new version is
  required to refresh existing desktop caches. No production deployment.

## 2026-09-22 — Validate local desktop beta.5, build 1207

- Build committed app source `92ab2320c1b6b0e41d9cb59fc3887cb3ff90e3ba` as
  1.0.7-beta.5, build 1207. TypeScript, all 4,798 active app tests, production
  compilation, bundle audit and Developer ID signing pass; five tests are
  skipped by the existing suite. Retain the compact Claude thinking correction.
- Personally exercise the exact signed app with native mouse input, production
  IPC and authenticated HTTP/WebSocket transport. With a real history response
  held for eight seconds, a cached chat reaches live 30 milliseconds after the
  click. A new streamed reply arrives before that stale response, remains
  exactly once afterward, and remains after switching away and back.
- No renderer exceptions occur. Close the isolated app and remove its temporary
  credential. Synthetic persisted messages exercise transport and reconciliation,
  not provider inference. The separate server history-repair acceptance above
  uses this unchanged app package.
- Availability is a local Apple silicon app, signed but not notarized, with
  automatic updates disabled. No publication, installed-app replacement or
  production server deployment. The syncing and thinking corrections are
  app-only; the mailbox-input correction requires the server change above.

## 2026-09-22 — Reconnect cached chats without waiting for history

- Open the live connection immediately when switching to a cached chat, while
  the existing history refresh checks imports, metadata, queues and repairs in
  the background. First opens still load their authoritative history page.
- Preserve newer live messages and queue changes when a delayed history reply
  arrives. Reset the stream cursor when server history is replaced, and prevent
  buffered events from the previous log from returning afterward.
- Reproduce the delay in an isolated native desktop app through authenticated
  HTTP and WebSocket transport: an eight-second history response kept the old
  app syncing for eight seconds. With the correction, the cached switch reaches
  live in 28 milliseconds while that response is still pending. A new message
  arrives before the response and remains visible exactly once after refresh
  and switching away and back. No renderer exceptions occur.
- Focused service, transport and store checks, TypeScript and production
  compilation pass. The controlled test uses persisted synthetic messages,
  not provider inference. Package acceptance is recorded separately.
- This correction is app-only and requires no server update.

## 2026-09-22 — Validate local desktop beta.4, build 1206

- Build committed source `230f946912c0cdf4f05da0c87e0f106973c0e5b5` as
  1.0.7-beta.4, build 1206. TypeScript, all 4,794 active app tests, production
  compilation, bundle audit and Developer ID signing pass. The first packaging
  attempt omitted the beta-track environment; correcting that local build
  configuration passes the unchanged suite. Five tests are skipped by the suite.
- Personally exercise a real Claude turn through the isolated native app,
  production IPC and authenticated server: compact thinking, live setting on/off,
  completion collapse with the setting enabled, and retained manual history.
  A 7,206-character received thinking event remains available. Verify long-text
  fixtures and bounded dark/light rendering, including a narrow viewport.
- Open the exact signed package and verify the compact disclosure, full-text
  expansion, native wheel scrolling and settings behavior on completed history.
  The panel is capped at 320 pixels, or 40 percent of the viewport height.
  No renderer exceptions occur; close the isolated test app and remove its
  temporary credential afterward.
- Availability is a local Apple silicon `.app` only, signed but not notarized,
  with automatic updates disabled by the local-build workflow. No publication,
  installed-app replacement or server deployment. This correction needs no
  server update.

## 2026-09-22 — Make Claude thinking compact and optional

- Keep Claude thinking in a single-line disclosure by default. Apply the
  existing thinking visibility setting to active Claude turns as well as Codex;
  completed and stopped turns collapse while retaining manually readable text.
- Bound expanded Claude thinking to a scrollable panel, preserve the user's
  chat font size, and replace the large colored card with subdued styling.
  Update the setting's English and Chinese descriptions.
- Targeted timeline checks, TypeScript and production compilation pass.
  Reproduce the oversized panel in an isolated native app and verify the
  corrected long-text display through production IPC and authenticated HTTP.
  Local package and live-provider acceptance are recorded separately.
- This is an app-only correction. No server update is required.

## 2026-09-22 — Validate unpublished desktop beta.3, build 1205

- Build committed source `4c87d87f28735adedd20295fbb4db4f328c794b1` as
  1.0.7-beta.3, build 1205. All 4,792 app tests, TypeScript and production
  compilation pass. The universal macOS app and installer pass signing,
  notarization, Gatekeeper, package parity, updater checksum and clean-launch
  verification. Both Linux architectures and Windows pass their release
  jobs. Windows first encounters a timeout in an unchanged history-cache
  test; the single retry passes with the same source and unchanged limits.
  All 14 assets and updater checksums are verified. Windows remains unsigned.
- Personally exercise the actual signed app through native mouse and wheel
  input, production IPC and authenticated HTTP against isolated synthetic
  histories. First visits open at latest; returning to an older message in a
  600-turn chat preserves its offset within one pixel. Repeated rapid chat
  switches and scrolling immediately before switching preserve the same row
  and offset. No renderer exceptions occur; the isolated app is closed and
  its temporary credential is removed afterward.
- The server tree is unchanged from the accepted 1.0.7-beta.2 server candidate.
  Scrolling needs no server update. Claude Goals and the history/lifecycle
  changes still require that server candidate; this entry does not record a
  production deployment.
- Keep the desktop candidate local and unpublished, with app updates
  independent of server updates and no automatic npm migration.

## 2026-09-22 — Preserve chat reading positions

- Restore the saved message and pixel offset when returning to a chat. First
  visits and readers already at the bottom still open at the latest message.
- Save the message sequence alongside the existing position. If that message
  has left the in-memory cache, use the existing history-window request to
  reload it before displaying the conversation. Do not save the interim tail.
- Keep user scrolling and explicit navigation in control of delayed restores.
  Empty or failed history requests leave the current history usable; saved
  positions from older apps remain compatible.
- Reproduce the old jump in an isolated native desktop app. Verify rapid chat
  switching and restore the exact message and offset in a 600-turn history
  beyond the cache limit through production IPC and authenticated HTTP.
  Delayed history replies do not override a newer chat selection or wheel
  input. All 4,792 app tests, TypeScript and production compilation pass.
- This is an app-only correction for desktop 1.0.7-beta.3; the prepared server
  remains 1.0.7-beta.2. Package acceptance and availability are recorded
  separately.

## 2026-09-22 — Validate unpublished desktop beta.2, build 1204

- Build committed source `5fb88e8a09e013eff13f37a706de020aa74ca0d9` as
  1.0.7-beta.2, build 1204. All 4,789 app tests pass. Universal macOS signing,
  notarization, clean launch and the stock artifact verifier pass. Windows
  and both Linux architectures pass their release jobs; all 14 assets and
  updater checksums are verified. Windows remains unsigned.
- In the actual signed macOS app, complete a native Claude goal, observe
  Start goal automatically become available without reopening the dialog,
  and send a normal follow-up that appears exactly once. The isolated server
  runs 1.0.7-beta.2; no runtime refresh or renderer reload is used.
- Prepare the signed 1.0.7-beta.2 server package from source `9ae743b`; its
  server tree exactly matches the desktop source. All eight test shards,
  signatures and archive checks pass, with identical runtime files in the npm
  and legacy packages.
- Keep these candidates unpublished while correcting chat-switch reading
  positions in the next desktop beta. No npm publication or production server
  deployment is part of this acceptance.

## 2026-09-22 — Correct goal completion refresh and compaction history

- Keep Claude runtime subscriptions stable when timeline updates replace the
  selected chat's session snapshot. A queued completion refresh now survives,
  so Start goal becomes available when the turn returns to idle. Reproduced
  the failure in packaged build 1202 and verified the correction through the
  real desktop IPC, isolated server and native Claude provider.
  Coalesce immediate shared-chat refreshes with queued event refreshes.
- Recognize Codex compaction output using its native response receipt and
  typed replacement history. Omit the proven summary during the existing
  parsing pass and repair affected imported rows on read. Ordinary assistant
  imports do not gain an additional source-prefix scan, and genuine replies
  with the same text remain visible.
- Verify the affected history through the production HTTP and semantic APIs
  and an isolated native desktop app. The compaction handoff disappears and
  the surrounding genuine replies retain their text and order.
- Preserve beta.1 artifacts as an unpublished candidate. The corrected
  candidate is 1.0.7-beta.2; package acceptance and availability are recorded
  separately.

## 2026-09-22 — Integrate native Claude Goals and repair turn transitions

- Add desktop Claude Goal controls using the installed provider's native
  `/goal` command. Read native goal-status records for active, achieved and
  cleared state; retain completed details without inventing iteration counts.
  Older servers continue normal chat without the new controls.
- Clear a running goal through Claude's native priority command, which also
  stops that turn. Keep the command receipt separate from the interrupted
  result, and retire the exact connection if confirmation times out so a later
  message can start normally.
- Preserve interruption provenance across parallel tool-result branches, so
  native interruption markers do not become ordinary user messages.
- Normalize source-proven native goal commands when reopening history and
  omit native synthetic placeholders and duplicate imported command rows.
- Do not promote a queued message to Starting when Stop is still pending.
  Preserve the queued message and use bounded, exact-run Stop for Claude's
  Send now path.
- Focused provider, runner, queue, transcript and desktop checks pass. The real
  desktop app, production IPC and isolated server complete a native goal,
  clear one during a long-running tool, and complete a normal follow-up. Live
  Send now also completes the replacement turn with an empty queue. Release
  artifacts are recorded separately; this entry does not claim a deployment.

## 2026-09-22 — Publish desktop 1.0.6, build 1201

- Publish the accepted desktop package as stable 1.0.6 in the public source
  repository and desktop release mirror, with the same 14 verified assets.
- Verify public download links, checksum manifests, Stable updater metadata
  and Beta discovery of the stable release. Authenticated release metadata
  checks confirm the source pin after anonymous API requests hit GitHub's
  rate limit. Withdrawn 1.0.4 and 1.0.5 releases remain absent.
- Keep server/npm publication unchanged; stable AgentsServer remains 1.0.3.
  Stop the owned acceptance VMs and forwards after preserving their evidence.

## 2026-09-22 — Validate desktop 1.0.6, build 1201

- Build committed source `564f38a64a9e748f810de64668e860a4c7badcca` as
  desktop 1.0.6, build 1201. macOS signing, notarization, clean launch and the
  stock release verifier pass. Windows and both Linux architectures pass
  their complete release jobs; all 14 release assets and updater checksums
  are verified. Windows remains unsigned.
- In an isolated macOS VM, the unchanged published 1.0.3 and 1.0.6-beta.1
  apps each update through the native updater and automatically relaunch the
  exact accepted package. Saved connections and the respective Stable/Beta
  preferences survive. The original authenticated 0.1.25 server keeps its
  process, identity, credentials, chats and runtime files, with no mutation
  requests during either app replacement.
- The signed package passes native Cancel during checking, download,
  pre-install refresh and the restart delay; Discard, explicit retry and
  channel switching also pass. The app process stays alive and late results
  do not restore the canceled update. These cancellation checks use isolated
  future-version metadata pointing at the accepted ZIP, without handing that
  substituted version to the native installer.
- Native connection recovery retains the authenticated chat socket during an
  injected health failure and restores Online before delayed metadata, even
  during continuous native typing and scrolling. A separate real Claude
  round trip succeeds. The original intermittent socket trigger remains
  unconfirmed. Native send-failure checks also preserve drafts and accepted
  turns without resending, including the Send now queue action.
- Finally, the accepted signed app's restored Install button upgrades the
  isolated original 0.1.25 server to the public, production-signed 1.0.3
  archive through one authenticated update request. All 82 runtime files
  match; the original identity, token, chat and event bytes survive. The app
  reconnects and shows the retained chat and installed/healthy status.
- These are desktop-only artifacts. No npm/server publication or production
  server restart is part of this release acceptance.

## 2026-09-22 — Cancel desktop updates and recover live chat promptly

- Add Cancel during app update preparation/download and Discard after download.
  Discarded updates no longer lock channel selection. Cancellation stops the
  download when supported, invalidates late callbacks and prevents a pending
  restart; native installation handoff remains the final boundary. Normal quit
  does not install a downloaded update. Focused updater and Settings checks
  pass; signed-package cancellation acceptance is recorded separately.
- Keep existing authenticated chat sockets through transient health failures,
  while retaining fresh validation for reconnecting sockets and privileged
  requests. Process health before slow session/job metadata, and allow the
  existing recovery poll during typing or scrolling without adding a poll loop.
- In an isolated native Electron app using real authenticated HTTP/WebSockets,
  an injected health rejection leaves chat sockets open. Successful health
  restores Online before an eight-second delayed chat-list response. Focused
  service/client checks, TypeScript and production compilation pass.
- Prevent failed sends from duplicating text already retyped in the composer,
  preserving current references and attachments. An authoritative live event
  can confirm acceptance when the HTTP reply is lost; the existing success and
  steering behavior then runs without resending the prompt. Focused store and
  Composer checks include lost replies and profile changes. Native UI checks
  use an authenticated protocol fixture with controlled HTTP/WebSocket faults,
  not provider inference.
- These changes address app recovery and draft handling. The original cause of
  the intermittent socket failures remains unconfirmed; bounded native error
  diagnostics preserve evidence for a recurrence. No server deployment or
  desktop publication is recorded by this entry.

## 2026-09-22 — Preserve native connection failure diagnostics

- Record request duration and bounded native socket error codes when desktop
  server requests fail. Exclude credentials, request bodies, query strings and
  exception messages; retain the original error and do not retry mutations.
- Validate focused client tests, TypeScript and production compilation. In an
  isolated native Electron app, real server switching and a Claude send/reply
  succeed; an unavailable local endpoint records `ECONNREFUSED` and the app
  reconnects after switching back to the healthy server.
- This adds diagnostics for intermittent failures. It does not establish the
  cause of a past disconnect or claim that diagnostics alone fix recovery.

## 2026-09-22 — Bound Windows release test concurrency

- Run the Windows release tests with one worker after concurrent disk-heavy
  suites exceeded their existing deadlines on hosted Windows. Settings suites
  that previously completed in about one second took about one minute during
  the affected run.
- Retain every assertion and timeout. Product behavior and other platform
  jobs are unchanged; acceptance requires a fresh complete release build.

## 2026-09-22 — Accept native legacy server update recovery

- Exercise the corrected desktop Settings through real UI interaction, production
  IPC and authenticated HTTP against original 0.1.25 installations with 0755
  and 0750 installation roots. Both install the unchanged, publicly downloaded,
  production-signed 1.0.3 archive through the original server updater.
- “Install when idle” waits while a disposable chat runs, then submits exactly
  one request using the old server's supported fields. Server identity, access
  token and existing chats survive; all 82 shipped runtime files match the
  verified archive. A protocol fixture supplies the busy chat lifecycle; this
  verifies update behavior, not live model inference.
- The 0750 installation is an actual managed Team Hub host. Its original owner,
  team, membership, message, device session, refresh credential and managed host
  binding survive. The existing access token can read the old message and post
  a new one after migration, and the maintenance fence is cleared.
- An installer failure before takeover preserves the old server and Hub data,
  clears its exact maintenance fence, and leaves a usable retry path. The retry
  completes through the native app. A release-check rate limit also leaves the
  incumbent server healthy.
- These are isolated native source-app acceptance runs. Signed desktop package
  replacement and release verification remain separate, pending checks; this
  entry does not record publication or a production server deployment.

## 2026-09-22 — Restore updates for existing servers

- Restore manual server updates in Settings → Updates when the desktop release
  has no bundled server operation, including the app-only 1.0.6 beta.
- Allow older servers with an authenticated update API to update over remote
  connections. Their lack of newer request identity fields no longer removes
  the install action or causes the desktop backend to reject it.
- Preserve the app's existing idle-waiting flow for servers without native
  update scheduling. Send the request format supported by those servers and
  retain connection ownership, authentication and signed package verification.
- Focused settings tests pass, along with update service/client/coordinator
  checks and TypeScript. Native existing-installation acceptance and release
  package verification are recorded separately before publication.

## 2026-09-22 — Give the composer model picker available space

- Remove fixed model/effort chip width caps so the full selection can use the
  available toolbar width. Keep the dropdown arrow and send controls visible,
  and expose the full selection on hover when a narrow pane still truncates it.
- Shorten the custom-provider toolbar label to “Codex · Custom”; retain the
  complete provider name in the menu and accessible button label. English and
  Chinese are covered. No provider selection or server behavior changes.
- Reproduced the clipped model and effort in an isolated native Electron app,
  then verified the complete label at the same width after the change. Exercised
  the actual picker twice through production IPC and authenticated HTTP into an
  isolated 1.0.6-beta.1 server; both effort changes persisted. Checked dark/light,
  narrow layouts, keyboard focus return, and send control visibility.
- Validation: 4,736 desktop tests passed (five existing skips), followed by 221
  focused tests after the compact-label refinement; eight build/license checks,
  TypeScript, and production compilation pass. Synthetic endpoint metadata was
  used; model inference and a release package were not exercised. All isolated
  test processes exited. Availability: source only for a subsequent desktop beta.

## 2026-09-22 — Resolve guided server setup from signed release metadata

- Remove obsolete Stable/Beta installer pins. Local and SSH guided setup now
  discover the selected published channel and verify its immutable signed
  manifest before downloading the exact verified archive.
- Keep release discovery cancellable and report its failure before starting
  an installer. Preserve the existing server channel semantics and check an
  installed server's version before selecting an older Beta.
- Validate focused setup/resolver checks, TypeScript and the production desktop
  compilation. Live public metadata checks select the published releases;
  no server version is inferred from an app-only release.
- Native Electron guided SSH setup completes against a disposable macOS server:
  the production renderer selects published Stable 1.0.3, verifies and installs
  the real archive, reconnects, and displays both saved chats. Server identity,
  access token, saved histories, protected files and release trust key remain
  unchanged. This checks an existing 1.0.3 server with Team Network hosting
  disabled; it does not certify Team Network reactivation or the packaged
  application updater. This source change does not itself publish a release.

## 2026-09-22 — Publish app-only 1.0.6-beta.1 (1196)

- Publish the accepted artifacts unchanged to the [public beta release](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.6-beta.1)
  and [legacy desktop mirror](https://github.com/ZhengyiLuo/AgentsDock-Releases/releases/tag/v1.0.6-beta.1).
  Both are prereleases with exactly 14 desktop assets and no server descriptor.
- Independent anonymous readback verifies all eight beta platform feeds select
  1.0.6-beta.1, both direct macOS DMG links respond successfully, and both public
  checksum manifests match the accepted seal. All stable feeds and latest stable
  release APIs remain on 1.0.3.
- Server and npm publication remain held. Neither a 1.0.6-beta.1 standalone
  server release nor an npm version is published. Existing server installations
  are not updated by this desktop beta.
- Users on withdrawn app versions 1.0.4/1.0.5 should install the direct desktop
  download once to replace the old updater. The native 1.0.3 update journey and
  1.0.5 direct-install recovery are recorded in the acceptance entry below.

## 2026-09-22 — Accept app-only 1.0.6-beta.1 (1196)

- Accepted product source: `d36e1637e6fa6a7cec1b11cf7ffbaf70cff8e17e`.
  This desktop beta includes no server descriptor or enrollment and cannot
  resume an older app's saved server-update plan. Server publication remains
  held; this release does not install the server-side repairs below.
- Desktop validation passes 4,736 tests with five existing skips, TypeScript,
  production compilation and native platform package verification. The universal
  macOS ZIP and DMG pass Developer ID signing, notarization, Gatekeeper, updater
  metadata, checksum, package parity and clean-launch checks. Windows remains
  explicitly unsigned. The 14-file app-only checksum seal is
  `f7bdb3ebc6cb503839b69c5855b41812d1ce6b36b895e3115b1508db7a11e547`.
- The unchanged published 1.0.3 app opts into Beta, downloads the exact signed
  package, installs through its native updater and automatically relaunches as
  build 1196. Its existing server remains on 1.0.3 with the same process; a
  legacy 0755 root and retained rollback journal are unchanged.
- The unchanged 1.0.5 app reproduces its old pre-install failure because this
  app-only release has no server descriptor. Direct replacement with the same
  signed app then succeeds, preserving its profile and the old update-plan file
  byte for byte. Users on withdrawn 1.0.4/1.0.5 should use the direct installer.
  This is not a claim that their old in-app updater was retroactively repaired.
- Both native macOS journeys preserve server/runtime files, chats, provider and
  authority files, Hub records, bootstrap claims and existing mTLS access. No
  update, restart or stop request reaches either server. A real server-owned
  terminal worker keeps its process identity and advancing heartbeat through
  app replacement. This continuity test does not exercise model inference.
- Tests use disposable native machines and private feed routing of the exact
  production-signed bytes. Stable does not offer the beta without opt-in. This
  entry accepts the unchanged artifacts before upload; publication and public
  feed readback follow separately.

## 2026-09-22 — Prepare app-only 1.0.6-beta.1; hold the server release

- Prepare an opt-in desktop beta with independent app updates and clearer
  Settings. The server release is held; no npm or standalone server release is
  included. Previously prepared paired desktop artifacts are superseded.
- An app without a bundled server target does not resume a saved server-update
  plan, contact the update endpoint, or change that saved plan. App updates can
  proceed independently of existing servers; server repairs below remain
  unreleased and are not claimed as installed by this app-only beta.
- Preserve stable 1.0.3 availability. Verify unchanged 1.0.3 and withdrawn 1.0.5
  clients against the signed app-only beta, retaining server processes, versions,
  chats and Hub data. Verify direct desktop replacement for any old updater
  whose installed gate prevents self-update.
- The app-only behavior passes 316 focused desktop tests and TypeScript checks,
  including pending, failed, newer and unreadable saved update plans. This entry
  records preparation only; native package acceptance is pending.

## 2026-09-22 — Repair update blocking after withdrawing 1.0.4 and 1.0.5

- Post-withdrawal checks found both public desktop repositories and the
  standalone server's stable feed back on 1.0.3. The 1.0.4/1.0.5 release pages
  and checked assets were unavailable, as were the public npm package metadata
  and tarballs. Withdrawal does not repair already installed apps or servers.
  Publication entries below describe the earlier state, not a current upgrade
  recommendation.
- Remove the desktop installation gate entirely: a saved server's release
  channel, API version, connectivity or failed update cannot prevent an app
  update. After relaunch, the installed app's signed bundle selects the server
  target. Ignore stale pre-install plans and an older target's failed operation
  receipt; keep already newer servers unchanged.
  Old apps that still contain the gate may need the corrected direct desktop
  installer once. Publishing npm alone cannot change their updater code.
- Remove the artificial Stable/Beta server-channel veto. For older servers that
  return that exact rejection, use their existing authenticated update route
  with the bundled target. Other authentication and update failures retain their
  own handling. Avoid a redundant latest-release lookup for a known target.
- Fix the Team Hub operation collision: a new update's maintenance fence could
  be confused with an older retained rollback journal. Recover the old terminal
  operation, then continue the same new request automatically. Clean up only
  the unstarted request when recovery cannot proceed. An already-absent restore
  receipt no longer requires stopping the live Hub to acquire its runtime lease.
- Stop the release-check request burst. Share simultaneous checks, cache recent
  results, respect GitHub's retry interval and remove the multi-page HTML
  fallback after HTTP 429. Show the cause and retry delay. Opening Settings no
  longer triggers app release discovery or unrelated server release checks.
- Simplify paired Updates to one app update control, per-server progress and a
  Retry action. Show concrete causes and keep protocol diagnostics expandable.
  Remove duplicate server-channel/recovery controls from paired releases. A
  downloaded withdrawn app is no longer offered when a fresh feed response
  confirms a different release.
- Validation: 196 focused server tests and 103 Hub/activation tests pass, along
  with installer succession and rollback regressions. The collision regression
  fails against the withdrawn source. A real native macOS 1.0.3 update API run
  starts with a 0755 installation root, retained terminal rollback journal and
  newly admitted Hub operation; it completes both services without a remaining
  journal or fence. All 107 candidate runtime files match; existing Codex/Claude
  histories, authority files, synthetic credentials, Hub records and bootstrap
  claims survive. An existing mTLS peer reads old data and writes/reads new data.
- The native migration uses a private QA feed/signing key and a captured source
  candidate retaining its 1.0.5 test label. The later retry-delay wording change
  passes nine targeted request tests separately. The 266 focused desktop tests,
  TypeScript and production compilation cover the installation gate removal.
  Native desktop UI checks exercise production IPC and authenticated HTTP, scoped Retry and
  readable dark/narrow layouts with no implicit release checks; that fixture
  deliberately rejects its test signing key and does not claim an app binary
  replacement or successful server migration. A subsequent change preserves
  the server's concrete failure text in two coordinator branches; all 55
  coordinator tests, TypeScript and production compilation pass afterward.
- This records source repair, not a new release. No live service was restarted
  or redeployed. A corrected signed desktop package still needs its complete
  update/relaunch and publication validation before shipping.

## 2026-09-22 — Publish coordinated AgentsDock 1.0.5 (1194)

- Publish the accepted build unchanged to the [public desktop release](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.5)
  and legacy desktop mirror. Both stable update feeds now offer 1.0.5.
- Publish `@agentsdock/server@1.0.5` through trusted npm publishing and verify
  that `latest` resolves to 1.0.5 and the public tarball matches the signed
  descriptor. Publish the [standalone server bridge](https://github.com/ZhengyiLuo/AgentsServer/releases/tag/v1.0.5)
  and verify its production signature, archive and 107-file runtime parity.
- Independently read both public desktop feeds without credentials. All four
  platform feeds, checksums and signed server descriptors match the accepted
  seal; all 16 uploaded asset digests match. The public release page and macOS
  ZIP/DMG download links respond successfully.
- Native acceptance covers the unchanged stable 1.0.3 app's single-update
  migration and recovery from a genuine failed 1.0.4 migration. Already
  stranded servers require `npx @agentsdock/server@1.0.5 recover` on the server
  computer, followed by Settings → Updates → Retry server update.
- The 1.0.4 desktop release remains withdrawn. npm 1.0.4 still exists as an
  immutable version, but is no longer `latest`; no npm deprecation is claimed.

## 2026-09-22 — Accept direct AgentsDock 1.0.5 (1194)

- Accepted product source: `321448f7ac5f7ae393a61660ec6168eedc9791b0`.
  The paired standalone server is `144d2eaf1690185d6fae1386f793ced32ce18e3f`;
  its runtime matches the signed npm package byte for byte across 107 files.
- Desktop validation passes 4,699 tests with five existing skips. All eight
  server test shards pass (5,031 cases), together with focused CLI, packaging
  and publication checks. Windows and Linux x64/ARM64 builds pass their native
  verification jobs. The universal macOS app and DMG pass Developer ID,
  notarization, Gatekeeper, exact updater metadata, checksums and launch checks.
  Windows installers remain unsigned.
- The unchanged published 1.0.3 app updates to signed 1.0.5/build 1194 through
  the real updater, automatically relaunches, and migrates an existing 1.0.3
  server with a `0755` installation root. One app-update click completes both;
  no separate server-update action is used.
- The unchanged published 1.0.4 app updates and automatically relaunches into
  the same accepted package with a genuinely stranded 1.0.4 server migration.
  Settings displays the pinned recovery command and copies it correctly. The
  exact npm package recovers the missing-stage transaction without restarting
  the incumbent. One native Retry click then completes the paired update, and
  reopening Settings shows both components current with no recovery prompt.
- Both paths retain server identity, Codex and Claude histories, authority and
  credential files, Hub data and bootstrap claims. An existing mutual-TLS peer
  can read retained data and exchange a new message. Both use original
  production signatures and the unchanged trust key. Private feed routing
  supplies the exact signed bytes; public registry/feed verification follows
  publication. An interrupted VM/VNC harness attempt is retained separately
  and is not used as upgrade evidence.
- Sixteen verified release assets are sealed with matching platform feeds and
  the same signed server descriptor. This entry accepts build 1194 before
  upload; publication is performed separately using these exact bytes.

## 2026-09-22 — Prepare coordinated 1.0.5 correction

- Remove the withdrawn 1.0.4 legacy desktop mirror after preserving and
  checksum-verifying its artifacts. Both public stable feeds remain on 1.0.3
  until replacement validation finishes. npm 1.0.4 remains published.
- Include the dismissible error notification, isolated concurrent downloads,
  consumed follow-up recovery and merged sidebar version-label removal.
- Reproduce the exact published installer failure against an existing 1.0.3
  server with a `0755` installation root. The old API stays in `installing`
  and rejects a new update before downloading its installer. Add an explicit
  `npx @agentsdock/server@1.0.5 recover` command for this stranded state;
  conditional Settings guidance names the server computer and copies the
  pinned command. Retry remains scoped to that server profile.
- Verify the packaged recovery command on the untouched failed installation:
  retire only its exact unfinished transaction, preserving the running process,
  server identity, trust key and Hub database inode. Recovery cannot start a
  native recovery owner or restart a service, including a phase-change race.
  Then complete ordinary authenticated API migration to paired 1.0.5 services
  and verify all 107 installed runtime files, existing histories, credentials,
  authority and an existing mutual-TLS peer's new write/read. Candidate delivery
  uses an isolated QA signing key; final production artifacts remain a gate.
- Real Codex steering, test-server restart and a fresh desktop service/window
  retain an empty consumed queue, authenticated helper access and the visible
  final answer. Native download overlap and failure-isolation checks pass.
- Focused Settings/coordinator tests (88), native history tests (30), and
  TypeScript checks pass. Correct test-only stale mailbox-text assumptions,
  macOS temporary-path canonicalization and fixture garbage collection before
  timed websocket assertions, without changing production deadlines.
- This entry records source validation, not release acceptance. Final signed
  package and desktop update/relaunch checks are required before publication.

## 2026-09-21 — Withdraw 1.0.4 from stable feeds and repair migration and queue recovery

- Withdraw the canonical desktop and standalone server 1.0.4 releases to
  drafts. Return both stable desktop feeds to 1.0.3. The immutable legacy
  mirror is marked withdrawn and prerelease; its direct downloads remain
  available pending removal. The npm package remains published while registry
  authentication for the withdrawal warning is pending. These actions do not
  change already installed applications or servers.
- Correct the acceptance scope recorded below: the previous macOS 1.0.3
  migration fixture created its installation under umask `077`, so its root
  was already private. It missed the normal existing-installation case with a
  `0755` root. Release validation now explicitly requires legacy `0755` and
  `0750` permissions, early failure with a live incumbent, and recovery after
  an older failed installer has already deleted its candidate stage.
- Tighten a safely owned legacy installation root to `0700` under its exact
  installation lock. When activation fails before taking over services,
  preserve the running incumbent and Hub database, retire only the owned
  maintenance fence, and verify authenticated health before retiring recovery
  state. Keep the strict ownership, original-link, configuration and native
  recovery-service checks intact. Preserve the staged runtime while an
  activation journal remains unfinished, including the crash window before
  the installer receives its transaction ID; clean it only after settlement.
- Consume durably acknowledged native-goal follow-ups during server queue
  recovery and in the desktop's persisted queue cache. Retain uncertain
  deliveries as paused and preserve ordinary queued work. A consumed follow-up
  must not become a new request after a server restart or chat reopening.
- Reproduce the queue failure through an isolated native offscreen Electron
  app and real server transport, then verify no replay after the fix. A separate
  genuine Codex goal accepts a typed follow-up, survives server restart without
  replay, and resumes the same provider thread with a successful authenticated
  helper read and visible final answer. Recreate the desktop service and reopen
  the window to check persisted state. Controlled-provider and genuine-provider
  evidence remain separate.
- Verify the frozen installer source on disposable native macOS installations:
  reproduce the published failure, recover its stranded transaction without a
  retained candidate, inject a fresh failure before service takeover, and retry
  the same archive successfully. Preserve the incumbent PID and Hub database
  inode during rollback, then verify paired services, all 107 installed runtime
  files, existing identity/history/authority, and an existing mutual-TLS peer's
  new write and read. This lane uses authenticated server APIs and native
  services with a guest-only QA signing key; it does not establish final
  production-signature or app update UI acceptance. A subsequent stage-retention
  guard passes its focused cleanup regressions; its additional native failure
  window remains under validation.
- Availability: source corrections under validation. This entry does not
  accept a replacement release; final signed-package migration and desktop
  relaunch acceptance remain required before publication.

## 2026-09-21 — Keep download errors dismissible and isolate simultaneous saves

- Wrap long error paths within the window and reserve a fixed-size close
  button with a translated label and tooltip. Confirm native mouse, Tab/Enter
  and Tab/Space dismissal, including repeated errors, in dark and light themes
  at wide and narrow window sizes. The isolated offscreen app reproduces the
  previous offscreen close button and passes all six corrected layout cases.
- Give each download an exclusively created UUID temporary file. Concurrent
  saves to the same destination no longer share a partial file, and an
  interrupted save cannot remove another save's in-progress file. Real
  AppService/filesystem regressions fail with the previous implementation and
  pass with the correction, including failure isolation and complete output.
- Validation: 384 service/file-action tests, 49 app/design-system tests, and
  TypeScript checks pass. Production compilation and the toast's native
  offscreen interaction pass. Error text in the toast check is a fixture;
  separate native download/HTTP and final packaged acceptance remain pending.
- Availability: source only. The sidebar version-label removal from PR #34
  is included in the coordinated correction; no replacement is published yet.

## 2026-09-21 — Publish stable 1.0.4 build 1193

- Publish and verify `@agentsdock/server@1.0.4` on npm `latest`, retaining
  `1.0.4-beta.12` on `beta`. Verify the exact signed tarball's size, SHA-256 and
  SHA-512 integrity from the public registry. Publish and verify the matching
  signed standalone bridge, then the unchanged desktop build 1193 on both
  existing stable feeds. Keep accepted product source
  `b3bf411c8feea751285a7c9b4e397ec526a61e30`, standalone export
  `8664a9399f2c282aea7a113771506e2528e6d559`, descriptor and artifact seal unchanged.
- Preserve publication run `35681737578`, which stopped at private candidate
  draft lookup before npm preflight, OIDC authentication or publication. Correct
  only the publish job's draft-access permission and explicit workflow/source
  pins. The publishing revision is
  `52ff3e3a0ee33b1c7106d5924fcf31bfdb01debf`; the accepted product source remains
  b3bf411. No product rebuild or repacking accompanies this workflow correction.
- In corrected run `35682355490`, attempt 1 successfully publishes through npm
  OIDC, then fails immediate readback while npm processes the package. Preserve
  that result. Once independent exact-byte registry verification passes,
  attempt 2 completes with preflight `publish=false`, npm publication skipped,
  and the unchanged public verifier passing. The package is published once.
- Add a follow-up visibility wait for future runs: retry only the unchanged
  read-only registry verifier, at most 61 attempts with 10-second gaps and an
  11-minute step limit. Exhaustion still fails; signature, source, archive and
  channel requirements remain intact. This polling correction changes no
  accepted product artifact and was not used by the successful publication run.
  The follow-up workflow commits are `5f1b503` and `2281c02`.
- npm provenance identifies the publishing workflow revision. The original
  signed descriptor and unchanged tarball identify the accepted product source.
  Check the public attestation's subject digest and workflow/run identity;
  independent full Sigstore trust-chain verification is outside this receipt.
- Existing stable 1.0.3 users retain one app-update action, followed by automatic
  server migration. Initial migration and execution replacement wait for idle.
  macOS is signed and notarized; Windows installers remain unsigned.

## 2026-09-21 — Accept stable 1.0.4 build 1193

- Accept desktop build 1193 from source
  `b3bf411c8feea751285a7c9b4e397ec526a61e30`, paired with standalone export
  `8664a9399f2c282aea7a113771506e2528e6d559` and signed npm descriptor SHA-256
  `851055682343f7cd97cca1f0341f0b18ffb8ce841807bd0a18409c9300855618`.
  Verify both original signatures and all 107 runtime files and modes against
  the committed source and both server archives.
- Canonical and standalone server suites each pass 4,995 tests with six existing
  skips across all eight shards. Native workflow `35679650749` passes Linux x64
  and arm64 with 4,656 tests and five skips each, and Windows x64 with 4,620 tests
  and 11 skips; all stock package verifiers pass. Windows remains unsigned.
  The universal Mac release passes 4,656 tests with five skips on its first
  attempt using four workers and unchanged timeouts, then type checking,
  compilation, Developer ID signing, notarization and stapling, Gatekeeper,
  mounted-DMG/ZIP parity, updater metadata checks and isolated startup.
- Verify the exact signed candidate on native macOS and Linux, including a
  positively observed candidate worker, induced activation failure, automatic
  rollback and explicit retry of the same archive. Begin from a preserved dead
  candidate receipt, retain it through rollback, and verify retry without manual
  cleanup. Preserve identity, credentials, chats/events, synthetic provider and
  terminal credential/configuration files, Hub authority/messages and an existing
  mutual-TLS peer; authenticate preserved content and new peer reads/writes.
  Installed permissions follow the signed installer, including its Linux
  `agent_server.py` normalization from mode `0644` to `0755`.
- The macOS native server gate starts with the original signed
  `0.1.26-beta.29` runtime and explicitly selects Stable for this test. It accepts
  that native migration route, including rollback and retry; it does not promote
  beta users automatically or establish every historical desktop/feed path.
  The Linux gate starts with the original stable 1.0.3 managed server.
- Verify one actual Update action in the unchanged stable 1.0.3 desktop with
  its genuine 1.0.3 server. The signed app replaces and relaunches itself, then
  migrates the server automatically. Both components reach 1.0.4, admission is
  released, and populated data and the existing peer remain usable.
- Verify a separate archive-only HTTP 503 failure before the old server stops.
  Its PID and boot identity remain unchanged. Normal health callbacks observe
  the failed operation despite absent legacy health progress; opening and
  reopening recovery preserves the failure. One explicit coordinated Retry
  succeeds with Advanced recovery continuously open, updating both status rows
  without Check or reopening Settings.
- Deliver these exact signed packages through an isolated HTTPS discovery
  fixture. After native app relaunch drops process-only TLS overrides, a feed
  check exposes the fixture certificate boundary. These results do not establish
  public feed propagation, which remains a separate publication check.
- Retain earlier real Codex/Claude gateway-loss evidence separately: the eight
  tested execution/provider modules are byte-identical, but these migration
  checks make no new model calls. Earlier process-loss/reboot and fresh-install
  proofs retain their original source scope. Execution replacement waits for
  idle; simultaneous execution generations and live-turn survival through
  execution-process death or reboot are not claimed.
- Seal the 16 distribution assets with SHA256SUMS SHA-256
  `e945a6bf07d256e517291774188f282260ee4ce83c0c7c82371b86b118443b89`.
  Availability: published and verified, with the exact accepted artifacts
  unchanged. Verify npm `latest`, then the signed standalone bridge, before
  exposing both existing stable desktop feeds, as recorded above.

## 2026-09-21 — Correct retry after a failed split-runtime migration

- Classify the installed runtime before authorizing shutdown or seeding recovery.
  After a verified rollback to the original server, a candidate's leftover
  process receipt is accepted as stale only under its private worker lock,
  with a conclusively absent process and matching authenticated legacy health.
  Preserve the receipt and all existing native identity, idle and update-owner
  checks; never send credentials to the stale callback endpoint.
- Acquire the installer's authenticated legacy proof when no split execution
  layout is installed, including after rollback leaves a dead worker receipt.
  The native failure test exposed this separate shell-path omission before
  shutdown; retain the Python classifier and its ownership checks.
- Pass 62 focused activation, recovery-intent, transaction and management tests,
  including a real process lease followed by abrupt process death, rollback,
  and a new admitted retry. Exercise the actual installer shell function feeding
  both Python admission checks. Cover active or malformed receipts, held or unsafe
  locks, changed ownership and published-layout races.
- Correct an asynchronous Team Network test to await the recovered host-address
  control independently of bulletin loading. The 119 related renderer tests and
  type checking pass; product behavior is unchanged by this test correction.
- Availability: source corrections awaiting official signing and fresh native
  macOS/Linux rollback-retry acceptance. Build 1192 remains unpublished and is
  retained only as preparatory test evidence.

## 2026-09-21 — Correct stable migration recovery found by native testing

- Keep expanded server recovery in sync with the active server's coordinated
  update, boot and version changes. Refresh only authoritative status; preserve
  the original failure while a refresh is pending or unavailable, without
  implicitly checking for a new release.
- Accept the additional command-display quoting used by newer tmux versions
  when proving an older macOS updater's ownership. Decode at most one extra
  serialization layer, then retain exact kernel argument, executable, ancestry,
  operation and authenticated idle checks before stopping the old service.
- Five renderer regressions fail before the fix; 285 related tests and type
  checking pass afterward. The real private tmux launch regression reproduces
  the old proof failure on tmux 3.7 and passes with the correction. All 23 helper
  tests pass on the native framework-Python host; the release interpreter and
  separate native guest pass with one framework-specific skip.
- Availability: committed corrections awaiting a new signed candidate and its
  packaged migration, failure/retry and rollback acceptance. No stable 1.0.4
  release is published from the superseded candidate.

## 2026-09-21 — Prepare the stable coordinated-update bridge

- Target the existing stable 1.0.3 app and managed server. The user keeps one
  app-update action; the updated app requests the matching server automatically,
  with npm handled by the managed updater. Retain both old stable download
  channels and the actual app version in About.
- Reproduce an older macOS migration rejection through the unchanged published
  app and an original signed beta.29 server. Verify that its original process,
  runtime, identity, chats, credentials, Hub data and peer connection survive.
  Add a read-only native ownership proof for old updaters without a recorded
  process ID, including the exact Homebrew Python framework launcher mapping.
  Retain all existing authenticated identity, idle and service ownership checks.
- Fix the reproduced stale Updating row for legacy servers that omit update
  progress from health. Observe an owned active operation through existing
  health callbacks, and stop when it pauses. Preserve a failed status when
  opening recovery; checking again remains an explicit action.
- Validate the focused coordinator and renderer regressions, TypeScript and
  production compilation. Native process/tmux proof tests cover ordinary and
  framework Python. Isolate inherited Hub configuration in four installer test
  fixtures after reproducing their failures on unchanged published source.
- Availability: source candidate. Exact signed stable package, native stable
  1.0.3 upgrade, failure/rollback, and public distribution acceptance remain
  required before release. Beta.12 publication is not stable rollout acceptance.

## 2026-09-21 — Clarify the bridge to npm updates

- Document the first coordinated release as a bridge delivered through the
  existing desktop feeds and signed standalone server updater. Existing managed
  users update the app; they do not run the fresh npm installer over their data.
- Separate the accepted beta.8-app/beta.9-server journey from older unsupported
  installations, pre-1.0 feed migrations and custom-path macOS prerequisites.
  Preserve stable/beta channels and retain legacy downloads during transition.
- Correct the migration guide and beta.12 release notes to reflect publication.
  Check the instructions against the shipped coordinator, updater, original
  one-click acceptance and public-distribution verification. No runtime or
  released artifact changes accompany this documentation update.
- Replay the released beta.29 updater contract in an isolated fixture. Its
  macOS runner lacks the new installer's admitted ownership proof, and its
  latest-only selection prevents using the old API to pin an intermediate
  release. The Linux managed-update environment passes this admission check;
  neither result establishes a complete native beta.29 migration. Keep that
  older starting point outside the accepted automatic-migration claim.

## 2026-09-21 — Publish coordinated desktop/server beta.12

- Publish direct desktop `1.0.4-beta.12` build `1189` on the public AgentsDock
  repository and its compatibility release mirror, with the accepted artifacts
  from source `2741c05a0772849f6da82f944789060b77ecb91d` unchanged.
- Publish `@agentsdock/server@1.0.4-beta.12` to the npm beta channel and the
  signed standalone migration bridge to AgentsServer. Verify the public npm
  archive against its signed size, SHA-256 and SHA-512 integrity, then verify
  all 106 runtime files and modes against the public legacy archive before
  exposing either desktop release. Both desktop mirrors retain the accepted
  checksum manifest and signed paired-server descriptor.
- Configure npm trusted publishing for the public repository's protected
  `server-npm-publish.yml` workflow and `npm-release` environment. Existing
  installations retain the signed legacy migration path; the packaged app
  requests its matching server automatically after updating.
- macOS is signed and notarized; Windows remains unsigned. Initial migration
  and execution-runtime replacement wait for idle. Running native goals on old
  servers can retain execution ownership between replies, so a final reply
  alone does not guarantee an idle migration window.

## 2026-09-21 — Accepted desktop beta.12 build 1189 candidate

- Accept the direct desktop 1.0.4-beta.12 build 1189 from committed source
  `2741c05a0772849f6da82f944789060b77ecb91d`. Native workflow
  `35661716190` passes Linux x64, Linux arm64 and Windows x64 build and package
  verification. Windows remains unsigned. The local universal Mac release
  passes 4,646 tests, type checking, compilation, Developer ID signing, Apple
  notarization and stapling, Gatekeeper, mounted-DMG/ZIP parity, updater metadata
  and blockmap checks, and an isolated startup. Five existing tests are skipped.
- Retain all release checks. Fix two asynchronous UI tests to wait for their
  rendered result or effect callback, compare signing keys independently of
  checkout line endings, and cap release test concurrency at four workers.
- Bind the app to signed npm descriptor SHA-256
  `18a4bc7c54dc749b93235bda4e0c3247123e03d85d7b2e2dc525087b7014b5b5`.
  The npm archive is byte-identical to the server candidate that passed all
  eight CI shards (4,971 cases), real Codex and Claude foreground/subagent
  gateway-loss checks, and native Linux/macOS migration and recovery checks.
  Both signed distributions contain the same 106 runtime files and modes.
- Verify the production-signed legacy archive with the original trust key on
  native Linux and macOS. Preserve identity, credentials and saved state through
  forward migration, updater/installer loss and automatic rollback. An abrupt
  macOS VM power loss at the durable activation boundary recovers automatically
  after reboot without an HTTP recovery trigger or manual repair.
- Verify one real update click in the unchanged published beta.8 app: Squirrel
  replaces it with the exact build 1189 ZIP and relaunches it automatically.
  The new packaged coordinator migrates the genuine beta.9 server to beta.12
  without a separate server-update click. Check the installed signature,
  executable, application archive and descriptor against the accepted package;
  retain the same saved profile, server identity and credential, with both
  components current and execution admission released. Discovery uses a private
  HTTPS fixture; public release propagation remains a separate publication check.
- Close the populated-data acceptance gap before publication. A genuine Linux
  beta.9 Hub host survives an interrupted signed upgrade, automatic rollback and
  retry with its saved chat/events, Hub records, approved peer, keys, provider
  paths and credential files preserved. A separate joined-server migration keeps
  its active mutual-TLS connection and content access without pairing again.
  The Mac host migration preserves both Codex and Claude histories, Hub messages,
  board content and peer authority; existing peer credentials authenticate saved
  reads and new writes. Provider credential contents are synthetic preservation
  fixtures, while Hub/peer authentication runs against the actual native services.
  Verify retired bootstrap authority remains retired; a revoked proof file is
  not required to survive snapshot recovery. These checks need no product edits.
- This records accepted build artifacts before desktop upload. Public publication
  and the live Studio upgrade are still pending. Execution-runtime replacement
  waits for idle; simultaneous execution generations are not claimed.

## 2026-09-21 — Prepare updates during work and recover interrupted activation

- Stage and verify server dependencies while agents continue working. Preserve
  the existing pending-update protocol for older clients, then acquire the exact
  idle execution hold before activating the prepared candidate.
- Extend the existing installer transaction to both native services, retaining
  configuration, previous runtime and state recovery. Bind automatic recovery
  to the admitted candidate and journal. Register an independent native recovery
  job before stopping the main services, so recovery also runs while the app
  cannot connect. Join that owner through the existing update action. Keep
  incomplete recovery fenced and distinguish verified rollback from successful
  installation.
- Require both component versions and released execution admission before
  reporting completion. Exercise the coordinator and existing updater endpoints,
  exact transaction recovery, failed launch, stale ownership and rollback results.
- Verify one real Codex turn and one real Claude turn while actual dependency
  preparation and receipt validation run. Each original foreground command and
  provider stays alive and completes exactly once, with ordered event delivery;
  execution admission remains open. These isolated tests do not activate an
  installed release or establish signed delivery acceptance.
- Real fresh installations and migration from the released legacy updater have
  passed on disposable Linux systemd and macOS launchd hosts. A Linux fault test
  kills the updater and installer after service shutdown, then verifies that the
  independent native owner restores the previous installation and reports a
  failed, retryable update without an HTTP trigger. Native testing exposed and
  fixed directory permissions, generated-cache validation and recovery ownership.
- Repeat native acceptance with credentials pinned to the connected process
  before transmission and runtime durability checked before service shutdown.
  An abrupt macOS VM shutdown during activation restores the previous release
  automatically after reboot, retaining identity, credentials and saved state.
  Correct enablement parsing for both launchd output formats found during testing.
- Exercise the production renderer, preload, native transport and coordinator in
  an isolated offscreen Electron app against an installed Linux server. Add and
  authenticate it through the UI, request the signed npm candidate, and verify
  automatic reconnection, both updated components, released admission and the
  Up to date result. Registry, signing key, version enrollment and credential
  storage are controlled QA boundaries; no app binary replacement is asserted.
- Repeat a genuine beta.9 migration after a prior rollback, then abruptly stop
  the Linux VM after the old service is disabled. After reboot, the independent
  systemd owner automatically restores beta.9, retains identity, credentials and
  saved state, and retires its recovery job without an HTTP recovery trigger.
  Cover carried-over legacy intent and pre-arm retry failures with regressions.
- Fix the Linux lock-inode reuse and closed-transport races exposed by the full
  CI suite; rerun their regressions on both Linux and macOS. Final signed-package
  acceptance remains pending. These results do not establish simultaneous
  execution generations. No release has been published or deployed by this entry.

## 2026-09-21 — Verify both server components before update completion

- Keep a coordinated update incomplete until both the gateway and execution
  runtime report the paired release. Reject inconsistent component health,
  retain failed-operation recovery, and observe gateway changes independently
  of the execution process's boot identity. Existing single-process servers
  retain their compatibility path.
- Pass focused coordinator, update and restart settings regressions, TypeScript
  checking and production compilation. Exercise the current production renderer,
  preload, service, native transport and coordinator in an isolated offscreen
  Electron window against real worker and gateway processes from the committed
  execution foundation, with controlled release version files and a QA signing
  key. Add and authenticate the isolated server through the UI, open Updates,
  verify the incomplete result, replace only the gateway, and explicitly refresh.
  Verify the same worker and server boot, both current component versions and
  the resulting Up to date row. All owned processes exit and no model turn runs.
- The QA harness substitutes credential storage and release enrollment. This
  establishes component-status handling, not installed migration, app binary
  replacement, automatic reconnect-only behavior or production signing. The
  installer and runtime migration integration remains in development; this
  change is source only and no release has been accepted or deployed.

## 2026-09-21 — Persistent execution foundation (source only)

- Separate the public gateway from the process owning chats, provider transports,
  pending approvals and tool execution. Preserve authenticated request semantics,
  event ordering and private provider callbacks during gateway replacement.
- Give gateway and execution independent process/release identities. Keep the
  actual execution version visible while an older runtime remains active.
  Retirement requires an idle worker and a durable admission hold; an API
  restart does not close provider managers or cancel accepted commands.
- Complete one disposable real turn each with Codex and Claude. Their foreground
  tools survive both graceful and forced gateway termination, then the original
  turns complete without duplicate execution. Reconnected WebSockets receive
  the complete ordered event sequence. Check both CLI logins remain valid.
- Verify separate native subagent runs for both providers: one child continues
  through both gateway replacement modes and completes its tool once. Claude's
  unanswered tool approval retains its request identity through another restart
  and resolves once after reconnect.
- Lock chat state before loading it or sweeping provider children, across both
  maintained entry points. Test both startup orders with actual processes: a
  competing server is refused while the incumbent and its registered controlled
  child remain intact. Retain ownership through shutdown stragglers.
- Start a copied production runtime through a real pending activation journal.
  Verify recovered queued turns and due jobs reach their admission checks and
  remain deferred, with no provider launch. Reject an incorrect release of the
  admission hold; permit a normal zero-turn mutation after the exact release.
- Add transport, admission, recovery, controlled subprocess and production
  application regressions. Verify existing managed-service proof and pending
  update admission behavior in isolated state. Package the seven execution modules
  in both server distributions and retain explicit single-service installer
  protection for experimental split installations.
- Exercise real launchd and user systemd replacement with controlled application
  and child-process fixtures: gateway upgrade, failed gateway rollback, busy
  worker refusal and exactly one approved side effect. Retain the worker and
  chat identities. Fix systemd working-directory rendering and exact file-mode
  restoration exposed by these native tests; restore the disposable baseline.
- Exercise the existing built desktop through an isolated offscreen Electron
  window with production renderer, preload, IPC and server transport. Connect a
  server, create a Claude chat without a turn, navigate owned history and use
  explicit reconnect after both gateway replacements. Keep selected chat and
  final text. Credential storage is substituted in this QA harness; this does
  not establish automatic reconnect-only or packaged-feature-build acceptance.
- These changes do not yet enable rolling execution generations or the normal
  npm/app migration path. The application routes still live in the retained
  execution process. Native service fixtures and desktop checks do not establish
  production state/Team Hub migration. No release build is accepted, published
  or deployed by this entry.
  See [the implementation boundary](PERSISTENT_EXECUTION.md).

## 2026-09-21 — Integrate completed desktop work into main

- Merge the completed desktop branch through `8d7745d` with main `33f9355`,
  including the Side chat popup, copy and scroll behavior, provider settings,
  reasoning controls, Claude subagent visibility and live synchronization fix.
- Retain newer main changes for analytics privacy, optimistic send feedback,
  shared-chat recovery, artifact-open errors, media layout and release workflows.
  Combine live reasoning overlays with pending-send presentation.
- Pass all 4,634 desktop tests (five intentional skips) with four workers,
  TypeScript validation, eight compile/license checks, production compilation
  and the compiled-entry guard.
- Re-exercise the merged production renderer/preload in native offscreen Electron
  with production IPC/service/native HTTP: Side chat opening and sizing, native
  copy/paste, scroll restoration, independent chat positions, pending close/reopen,
  cancellation and a subsequent question. Check light/dark and narrow layout;
  restore the clipboard. These requests use a controlled loopback response
  server; live model execution is covered by earlier feature acceptance.
- Exercise the merged desktop and isolated real server together with synthetic
  histories and controlled health failures: live updates recover in 727 ms
  during continuous native typing, including an injected 700 ms server delay.
  Preserve all 48 draft characters and retain deferred metadata application.
- Availability: source integration. This does not create a new app package or
  update a running server; paired server changes are integrated separately.

## 2026-09-21 — Resume live chat updates during input — source acceptance

- Resume requested chat subscriptions immediately after the server is healthy,
  before waiting for the foreground input pause used by background session/job
  metadata. Preserve scope and subscription ownership; hidden chats stay closed.
- Pass six focused service checks, TypeScript validation, production compilation
  and compiled-entry verification. The regression fails on the old ordering.
- Exercise actual offscreen Electron with production service, packaged renderer
  and preload, native sidebar clicks and typing, and an isolated real server.
  Synthetic histories contain 5,000 and 300 events; normal cached switches are
  already fast and are not reported as a reproduced stall.
- Inject one HTTP health failure and a 700 ms healthy response delay. On the
  old service, selected-chat recovery waits 8.93 seconds, including three seconds
  after typing stops. The correction recovers in 732 ms during continuous input;
  an independent repeat records 729 ms, preserves all 49 typed characters, and
  leaves background metadata deferred. No provider turn is part of this check.
- Availability: accepted source correction for the coordinated desktop release.
  A separate compatible server optimization avoids redundant full-history fork
  scans on timeline refreshes. Production apps and servers remain unchanged.

## 2026-09-20 — Revised beta.12 package and public release validation

- Build the revised server package from clean committed source `751c1e0`.
  Its SHA-256 is
  `bc69cb8817d3f085330306a463f61b0353186193b2357600f1613f56288995ea`.
  The standalone export preserves upstream history and all 88 runtime files;
  packaging that export through npm produces the identical archive.
- Pass native macOS fresh-install retry over the exact failed candidate's empty
  folders without cleanup. Refuse another install without changing the running
  process, identity, token or synthetic provider files. Pass candidate activation
  and forced incompatible-API rollback with the exact prior runtime and plist.
- Pass the app-driven Linux update and rollback through the production renderer,
  preload, IPC, coordinator, systemd service and detached installer. Verify all
  88 installed runtime files, identity, token and six synthetic state/history
  files. The failed update remains paused after repeated health refreshes, and
  the isolated HTTPS registry records only the two intended package downloads.
  Inspect dark and light layouts, including the minimum supported window width.
- These results cover disposable native services and controlled app-replacement,
  signing-key and distribution endpoints. Production-signed app replacement,
  public registry transport and live provider work are not established by them.
- Exercise the complete legacy bridge route from an old managed server without
  npm update support. The production app checks and starts a signed legacy
  update; the old detached updater installs the paired runtime and reconnects
  with npm update capability. The app marks the equal-version bridge current
  without a redundant npm download. Discovery and signing endpoints are controlled
  within the disposable guest; no public legacy release was published.
- Correct source CI to use runner paths in step environment variables and run
  for maintained release branches. All eight public server test shards pass.
  Update legacy release assertions for protected public workflows and reviewed
  source-branch ancestry; retain release identity and mirroring checks.
- Correct settings test fixtures to provide the required typed app-update status,
  settle initial loading and distinguish app controls from server controls.
  Pass 4,630 Electron tests with five existing skips, eight script tests and type
  checking. Retain all server operation and recovery assertions.
- Reproduce delayed app-update status dismissing an already open server restart
  confirmation or clearing a restart error. Reset these controls when Settings
  opens, preserving user actions while status finishes loading. Keep server
  polling and profile/boot checks unchanged; add regressions for both cases.
- No released app build or public npm version is accepted by this entry.
  Native signing credentials still need to be supplied to the public release
  environment, and signed publication checks remain pending.

## 2026-09-20 — Current server integration and transition signing — candidate follow-up

- Merge the six newer commits from the maintained standalone release branch,
  preserving automatic Codex/Cursor chat titles and the shared-chat Cursor fix.
  Preserve the updated shared-browser bundle. The earlier `8a52b14` archives
  below are historical QA artifacts and are superseded for release preparation.
- Include automatic title requests in update and restart blockers. Prevent new
  optional title requests after update admission closes, and allow unstarted
  queued requests to retry on a later turn. Verify an actual disposable provider
  subprocess delays update advancement and that shutdown reaps its process group.
- Pass 291 targeted title, provider-background, update and restart tests. Pass
  another 189 focused provider-isolation, storage, shared-chat, terminal and
  packaging checks, plus 33 Node publication/staging/CLI checks. Reproduce the
  terminal cancellation regression with a single-worker executor.
- Make npm packaging work in both the combined repository and standalone
  compatibility export. Select legal notices from the checkout boundary, reject
  unrelated parent files and retain exact canonical license copies in the export.
  Nine packaging tests include real offline npm archives in both layouts.
- Include the license and notice in both published server distributions and
  installed runtimes. Pass 16 focused packaging/manifest tests, including actual
  npm and legacy archive comparison of the legal files and their permissions.
- Reproduce macOS device-number changes across reboot breaking interrupted
  activation recovery. New journals bind their filesystem coordinates to a
  persistent volume UUID while retaining inode, ownership, content and live race
  checks. Negotiate the new guard-path option with older recovery helpers.
  Pass 75 activation/UUID tests and 17 installer recovery tests. In a disposable
  macOS VM, interrupt the real installer, reboot across an actual device-number
  change and verify unchanged installer retry restores the previous runtime,
  exact service plist, identity, token and six synthetic state/history files.
  A second orderly reboot retains that rollback and starts the restored service.
  Legacy journals without saved volume proof still require manual recovery if
  their device numbers changed; specialized interrupted Hub reactivation after
  remount remains unsupported. Do not describe those boundaries as accepted.
- Prepare transitional signing through the standalone repository's existing
  release secret. Its prepare-only workflow can produce both signed server
  distributions after all server test shards pass, without publishing them or
  moving the private key. Publication and native acceptance remain separate.
- Move desktop signing and publication automation into public AgentsDock.
  Keep signing credentials in the branch-restricted `direct-production`
  environment and npm OIDC in `npm-release`; ordinary CI and fork pull requests
  receive neither. Rebase the public workflow's native build counter above 1185
  and retain exact source, signature, immutable-asset and server-runtime checks.
  Preserve the private repository's history and retire its release workflows
  when the public pipeline becomes the active publisher. Secret values must be
  supplied again from their original source; they have not been copied or logged.
- Pass 60 release-orchestration tests, parse both public native workflows and
  check all 50 shell steps. Verify manual/canonical/trusted-branch guards on all
  13 jobs and the release environment on all seven jobs that use secrets.
- Reject the packaged `d9c1f50` candidate after a pristine macOS install exposes
  a missing LaunchAgents parent during volume binding. Bind a safe existing
  ancestor until publication creates and verifies the destination directory.
  Pass 77 activation tests, including missing-parent recovery checks.
- Allow retry after that failure without deleting the empty configuration and
  state/admin directories it leaves behind. Both launcher and locked installer
  reject existing data, credentials, links, locks and registered services;
  fresh installation creates no legacy migration alias. Pass 12 CLI tests,
  14 installer admission tests and two actual installer regressions from a
  clean source snapshot. Exact-package macOS retry acceptance remains pending.
- Availability: committed source candidate. Updated packaged migration and
  recovery verification are in progress; no public release or production service
  has changed.

## 2026-09-20 — npm publication and native migration validation — beta.12 candidate

- Reserve `1.0.4-beta.12` for the coordinated candidate. Do not publish the
  earlier beta.9 QA package under an already-used server release version.
- Add manual unsigned preparation and protected OIDC publication of an exact
  signed npm candidate. Verify reviewed source, accepted descriptor hash,
  signature, package identity, immutable version, channel and registry bytes.
  Keep private signing separate; inspecting or signing a candidate does not
  establish native acceptance or publish a desktop release.
- Reproduce a failed fresh installation leaving only empty runtime folders.
  Allow the npm launcher to retry only safely owned empty scaffolding, while
  retaining rejection of state, configuration, files, links, releases, locks
  and registered services. Delete no existing data and retain the installer's
  repeated admission check under its lock.
- Exercise Update through the actual production renderer, preload, IPC,
  service, coordinator and native HTTP in isolated offscreen Electron against
  a disposable Linux systemd service. Verify the detached updater downloads a
  signed HTTPS archive, validates it, activates the candidate and reconnects
  with the same identity and token. Preserve six synthetic state/history files.
- Send an intentionally incompatible signed API contract through the same
  desktop path. Observe candidate activation, rejection and real rollback to
  the prior runtime. Verify the UI pauses with an explicit retry action and
  repeated health refreshes do not download or install it again. Preserve an
  independent offline profile and inspect light/dark minimum-width layouts.
- Separately exercise real macOS launchd in disposable virtual machines:
  legacy installer to candidate, wrong-API health rejection and restoration of
  the previous runtime and exact service plist. Verify identity, token and
  six synthetic provider/configuration/history files remain unchanged. Fresh
  installation through actual offline npx succeeds; a second installation is
  refused without changing the running service.
- Test boundaries: ephemeral signing key and guest-only HTTPS registry for
  Linux; controlled app download/replacement; synthetic provider data rather
  than live model work. macOS dependency caches are preloaded after guest
  outbound network failure. These tests do not establish public npm transport,
  production-signed packaged-app acceptance or actual app replacement.
- Pass 33 focused Node tests covering publication, packaged metadata and the
  npm CLI, plus five actual npm packaging tests and nine installer admission
  tests. Preserve explicit unsupported-boundary notes instead of treating
  a dry run or simulated app replacement as an accepted public release.
- Prepare the exact beta.12 npm archive from committed source `8a52b14` in a
  clean detached checkout. Its SHA-256 is
  `ce392cf842774eb55fcd889a36e5c875d18e7a70551a77163744413fd9252241`.
  On a third pristine macOS VM, reproduce the actual failed first install and
  retry with this unchanged archive through npx, without removing the leftover
  folders. Verify beta.12/API 28 activation, then refuse repeated installation
  while preserving the running process, identity, token and provider sentinels.
- Keep native build/draft staging possible before registry publication.
  Final release verification requires both the signed npm package and matching
  legacy bridge to be public, with identical runtime files and executable bits.
- Verify the compatibility export preserves the standalone repository's ancestry
  and exact server tree. Build the beta.12 legacy archive from that export and
  compare it with the committed npm archive: all 85 runtime files and their
  executable permissions match. Both manifests remain unsigned until production
  signing; these local archives have not been made available to installed users.
- Availability: committed source candidate after focused validation. Registry
  publication, trusted-publisher execution and the complete signed native
  release remain pending. Production services and CLI credentials are untouched.

## 2026-09-20 — Coordinated npm updates — source candidate

- Import the maintained server under `server/` with its complete history.
  Retire the frozen snapshot and its legacy Swift server-text assertions.
  Verify that the initial subtree export reproduces the original standalone
  commit; require subsequent compatibility exports to preserve ancestry and
  exact contents. Keep legacy signed downloads available during migration.
- Prepare `@agentsdock/server` from the exact runtime allowlist, with no npm
  installation hooks. Stage a separate signed descriptor tying the app's
  public version to an immutable npm archive, integrity hashes and API contract.
  Keep source package metadata private and publication disabled in preparation.
- Add authenticated, identity-bound reconciliation through the existing managed
  updater. Persist signed bytes across queued work and restart, queue while busy,
  and validate candidate identity, version and API before activation commits.
  Fresh npm installation refuses existing state and services, including a
  repeated check under the installer lock.
- Add desktop coordination with durable per-server receipts, independent offline
  recovery, explicit enrollment, exact downloaded app version pinning and a
  compatibility gate before restart. Ordinary unenrolled builds keep the existing
  update behavior. The app and server retain their native packaging formats.
  Failed or canceled owned attempts stay paused until an explicit scoped retry;
  enrolled releases keep legacy controls under Advanced server recovery.
- Pass 233 focused server checks, including real HTTP authentication and
  identity guards, signed metadata, queued-work recovery, installer protection
  and candidate health rejection. Verify actual offline npm packing, CLI native
  transport, exact payload bytes and executable permissions, paired artifact
  staging and Git export rejection on divergent history.
- Pass 722 affected desktop tests, TypeScript validation and production
  compilation. Exercise the production renderer, preload, IPC, profile service,
  updater, coordinator and native HTTP against an isolated production FastAPI
  server in native offscreen Electron. Click Update, reopen a second process,
  preserve the queued receipt, display an independent offline profile, pause on
  failure/cancellation and retry explicitly. Verify dark/light minimum-width
  layouts and no automatic legacy release lookup. Feed/download, signing key,
  provider work, server activation and app quit are controlled test boundaries;
  simulated completion is not recorded as a real managed update.
- Separately exercise the real installer in a disposable Ubuntu systemd VM:
  legacy beta.9 to guest-stamped beta.12, then a deliberately incompatible
  beta.13 candidate rolls back to beta.12. Authenticated health verifies exact
  version and API, stable identity and preserved token. Six synthetic provider,
  configuration and history/state files remain byte-identical. This validates
  Linux service activation and rollback, not real provider sessions or the full
  registry-to-app update journey.
- Install the committed local npm tarball through actual offline `npx` in a
  second disposable Linux user account. Verify its independent real systemd
  service, identity and token; a second fresh-install attempt is refused and
  both services remain unchanged. Package retrieval from the public registry
  and same-user multiple-server installation are not claimed by this test.
- Compile the legacy Swift guardrail executable successfully. Its unchanged
  React mobile source-text assertion still fails before later checks; this is
  not recorded as a passing full Swift guardrail run.
- Availability: source candidate only. macOS launchd migration and rollback,
  active real-provider work and retained live chat data, registry publication,
  the complete coordinated upgrade and packaged native acceptance remain
  required before a coordinated release. No production service or published
  release is changed by this source work.

## 2026-09-20 — Side chat scroll memory — 1.0.4-beta.16 local acceptance

- Accept signed local Apple silicon macOS app **1.0.4-beta.16 / 1190** from
  `9451baae691a2f9ad93bbef8e05b60c3e1a38a12`. Verify bundle audit, Developer ID
  signature, runtime entitlements, exact version/build and isolated startup.
  All 88 compiled files in the package match the tested production output.
- Exercise the exact packaged renderer/preload with native offscreen mouse
  input. Verify exact scroll restoration after reopening, stable reading
  position when replies arrive, bottom following after a reply arrives while
  closed, Jump to latest and independent positions across two chats. The
  controlled server and unchanged provider boundary are described below.
- Availability: signed local `.app` with automatic updates disabled, not a
  notarized public release. This scroll correction needs no server update.

## 2026-09-20 — Remember Side chat reading position — source acceptance

- Restore each Side chat's reading position across closing/reopening and chat
  switches. Keep positions scoped to their server and parent chat, and reset
  them when the side conversation is cleared or its server is removed.
- Open new conversations at the bottom. Follow replies while already at the
  bottom; preserve the reading position while scrolled up and offer a compact
  Jump to latest control. Restore after the popup measures its available space.
- Pass 38 focused component/controller/layout checks, TypeScript validation
  and production compilation. In native offscreen Electron, exercise actual
  scrolling, close/reopen, delayed replies while reading older text, replies
  arriving while closed, Jump to latest and independent positions in two chats.
  The controlled server exercises production preload/IPC/native HTTP. Provider
  execution and server-picker transitions are outside this acceptance; a
  focused ownership check covers server identity changes and revisits.
- Availability: source correction. No server change is needed for scroll state.

## 2026-09-20 — Side chat button spacing — 1.0.4-beta.15 local acceptance

- Accept signed local Apple silicon macOS app **1.0.4-beta.15 / 1189** from
  `d3e4877a6b83eae994e4ee910d0e998808465850`. Verify bundle audit, Developer ID
  signature, runtime entitlements, version/build and isolated startup. All 88
  compiled files in the package match the tested production output.
- Reproduce overlapping controls in beta.14, then exercise native offscreen
  scrolling and clicks in the corrected source and exact packaged renderer.
  At normal and narrow widths, Side chat sits 30 pixels lower with a clear gap
  beneath Jump to latest. Both controls work, and the popup opens above the
  unobscured composer. The controlled timeline uses production preload/IPC and
  native HTTP; provider execution is outside this layout-only acceptance.
- Availability: signed local `.app` with automatic updates disabled, not a
  notarized public release. No server update is required.

## 2026-09-20 — Side chat button spacing — source correction

- Lower the Side chat button into the folder row above the message composer,
  separating it from the timeline's jump-to-latest arrow. Reserve room beside
  the folder control and keep the button clickable above the composer layer.
- Pass 30 existing component/layout checks, TypeScript validation and
  production compilation. No server change is required.

## 2026-09-20 — Side chat copying — 1.0.4-beta.14 local acceptance

- Accept signed local Apple silicon macOS app **1.0.4-beta.14 / 1188** from
  `3a6905319b229aaa08f1e3012af09c2d08756ef3`. Verify bundle audit, Developer ID
  signature, runtime entitlements, version/build and isolated startup. All 88
  packaged compiled files match the tested production output.
- Reproduce disabled selection in beta.13. In the corrected source and exact
  beta.14 packaged renderer/preload, use native offscreen mouse dragging to
  select user messages, assistant prose and inline code. Native copy commands
  produce the exact selected text; paste inserts it into the composer while
  the popup remains open. Restore the original clipboard after verification.
- Keyboard verification uses Meta+C/Meta+V with Chromium native edit commands;
  the hidden window does not exercise macOS global menu accelerators. The
  production menu retains its standard copy/paste roles. The controlled server
  exercises production native transport; no model-provider execution changes.
- Availability: signed local `.app` with automatic updates disabled, not a
  notarized public release. No server update is required.

## 2026-09-20 — Side chat text selection — source correction

- Restore normal text selection in Side chat history so user messages,
  assistant replies and inline code can be copied with the native shortcut.
  The popup no longer inherits the app chrome's selection-disabled style.
- Pass 27 existing component/theme checks, TypeScript validation and production
  compilation. Native clipboard and packaged-app acceptance are recorded
  above. No server change is required.

## 2026-09-20 — Compact popup — 1.0.4-beta.13 local acceptance

- Accept the signed local Apple silicon macOS app **1.0.4-beta.13 / 1187** from
  `c3aab200f66c5b36526b899b8e087658c543711a`. Verify bundle audit, Developer ID
  signature, runtime entitlements, version/build and clean isolated startup.
  All 88 packaged compiled files match the tested production output.
- Exercise the exact packaged renderer, preload and CSS in native offscreen
  Electron with keyboard focus enabled. Verify compact empty presentation,
  growing drafts, long-answer scrolling, Clear, help, close/reopen and Escape
  in dark/light themes and a narrow window. The controlled server and service
  harness preserve the boundary described below; no model provider runs.
- Availability: signed local `.app` with automatic updates disabled, not a
  notarized public release. No server update is required for this layout change.

## 2026-09-20 — Compact Side chat popup — source acceptance

- Size the popup to its content instead of reserving a full-height empty panel.
  Start with a single-line composer and grow it with the draft. Keep long
  conversations scrollable within the existing maximum popup height.
- Remove the duplicate input focus outline, manual resize grip and repeated
  explanatory text. Keep one subtle composer focus treatment, a circular Send
  button and direct Clear/Close icons. Expand context help inline when requested.
- Pass 27 existing component/theme checks and TypeScript validation. Exercise
  native offscreen Electron with production CSS ordering and keyboard focus:
  empty and long drafts, long-answer wheel scrolling, Clear shrinking the popup,
  context help, close/reopen and Escape, dark/light themes and a narrow window.
  Requests use production preload, IPC and native HTTP into a controlled local
  server; provider execution is unchanged and outside this visual acceptance.
- Availability: source correction; no server change is required.

## 2026-09-20 — Side chat popup and Claude agents — 1.0.4-beta.12 local acceptance

- Accept the local Apple silicon macOS app **1.0.4-beta.12 / 1186** from
  `a83a18e85e0b6207f5583e317dc00f902076912b`, including the popup and Claude
  subagent corrections described below. Pass 381 service/projector checks,
  100 focused popup checks, TypeScript validation and production compilation.
- Verify Developer ID signing, bundle audit, hardened-runtime entitlements,
  exact version/build and clean startup with isolated user data. All 88
  packaged compiled files are identical to the accepted production output.
- Exercise the exact packaged renderer and preload in native offscreen
  Electron through production bootstrap, store, IPC and read-only HTTP:
  opening/reopening Claude agents, opening the popup, retained drafts, direct
  Clear and Escape. The harness compiles the service from the same committed
  source and suppresses read receipts. The signed main binary is checked
  separately at startup. Real Claude side-question acceptance precedes packaging.
- Availability: signed local `.app` with automatic updates disabled. This is
  not a notarized public release, cross-platform acceptance or server deployment.
  Claude subagent visibility works with the existing server; the separate side
  question configuration correction still requires a server update.

## 2026-09-20 — Claude subagent refresh — source acceptance

- Fetch authoritative subagent state when opening Claude chats, as already
  done for Codex. Seed live tracking from that state and retain progress and
  completion in the local cache, including native `task_updated` messages.
- Exclude explicitly identified background shell and workflow tasks from the
  agent list. Reject older snapshots and replayed events after newer activity
  so reopening cannot roll an agent's status backward.
- Reproduce the missing snapshot request in isolated native offscreen Electron.
  Verify the corrected full app through production preload, IPC and native
  read-only HTTP: cold-open a real Claude chat, inspect its active and historical
  agents, open details, navigate away and reopen. The authoritative state and
  agent activity persist; background shell tasks do not flood the list.
- This read-only check does not launch a new provider agent. Focused service
  checks cover progress, both completion formats and stale-event races.
- Availability: source correction using the existing server API. No server
  update is required for this subagent visibility fix.

## 2026-09-20 — Side chat popup — source candidate

- Move Side chat to a single button beside the composer. Open the conversation
  in a floating popup without changing the main chat width, including split
  chat panes. Keep Clear and Close directly accessible in its header.
- Preserve side conversations, pending answers and drafts when the popup is
  dismissed. Retain the existing per-chat and per-server ownership rules.
- Pass 100 focused checks, TypeScript validation and production compilation.
  Exercise the full app in isolated native offscreen Electron: popup placement,
  input focus, Escape and outside-click dismissal, reopening drafts and answers,
  direct Clear, pending request retention and cancellation, split-pane isolation,
  dark/light themes, narrow layout and Chinese text. Requests cross production
  preload, IPC and native HTTP. Also exercise real native Claude through an
  isolated production server: ask about a fact present only in a completed tool
  result, ask a contextual follow-up, close/reopen and clear the popup. The
  running parent stays active, and side requests do not alter its transcript.
  The test bootstrap uses a seeded native profile; full server-picker setup is
  outside this check.
- The paired server correction preserves the connected Claude parent when
  saved effort settings change for a future turn. Existing servers require
  that correction to avoid the related side-question configuration conflict.
- Availability: source candidate. No published build or live production server
  is changed by this acceptance.

## 2026-09-20 — Compact running command blocks — 1.0.4-beta.11 local acceptance

- Keep the active Codex tool inside its compact command group. Update the
  group's single row to the latest running call and retain previous calls
  behind its disclosure. Preserve commentary boundaries and visible reasoning
  chronology. Only the current activity pulses.
- Hide extra trace-history controls in compact live Codex turns. Keep manual
  pagination in expanded live traces and explicitly opened completed history.
- Retain live-only reasoning display and identical collapsed completed/stopped
  history. This supersedes the undelivered beta.10 candidate, whose running
  call could still appear beside a separate completed-command group.
- Pass 4,598 source tests (10 skipped), 164 focused timeline checks, TypeScript
  validation and production compilation. Verify real native Codex commands
  separated by reasoning within one commentary block, including a delayed
  second call: one compact pulsing row retains both calls. Confirm a later
  commentary creates its own chronological block. Exercise the actual Settings
  entry and switch, completion, stop, unchanged completed history, reduced
  motion, both themes and no automatic trace requests in isolated native
  Electron through the production server and authenticated transport.
  Provider Responses are controlled fixtures; this is transport and display
  acceptance against the supplied visual reference, not external-model output
  or native GUI pixel parity.
- Accept signed, notarized universal macOS **1.0.4-beta.11 / 1185** from
  `494c91fd7236a430d498cb90481fc06697b5a500`. All 88 compiled files match the
  frozen source, and the final ZIP's ASAR matches the exact packaged full-app
  completion and interruption replays. Verify actual Sidebar → Settings
  interaction, compact command blocks, no extra default live controls,
  identical terminal history, reload, reduced motion and supported minimum
  width. The packaged replay uses captured native events and offline IPC;
  production transport was exercised separately in the source acceptance.
- Pass Developer ID signature, Gatekeeper, stapling, universal architecture,
  version/build, ZIP updater hashes and feed checks. The actual signed app
  launches cleanly for ten seconds with isolated user data and is then closed.
  Matching ZIP SHA-256:
  `60792d4c880914d9c05c7769289532b6d9ffe93d972fce94071d2325e923f3e9`.
- Availability: accepted local `.app` and matching ZIP. Public desktop
  publication remains blocked by the private Actions budget. Local app
  acceptance does not imply cross-platform or DMG installer acceptance.

## 2026-09-19 — Live-only reasoning display — 1.0.4-beta.10 candidate

- Apply the reasoning display preference only during an active Codex turn.
  Collapse finished and stopped turns under both settings; changing Settings
  leaves completed history unchanged. Explicit history expansion retains all
  available text in chronological order, independently of the preference.
- Group adjacent commands across hidden reasoning entries. Retain visible
  commentary and reasoning boundaries instead of moving or dropping content.
  Update the English and Chinese setting descriptions.
- Exercise completion and interruption through actual sandboxed Codex, an
  isolated production server, authenticated WebSocket, desktop service,
  preload and timeline in native offscreen Electron. Click the real Settings
  switch while running and after completion; verify both settings converge
  to collapsed history, manual expansion retains text, and hidden reasoning
  produces one command group. Check dark/light narrow layouts and no automatic
  history requests. Responses are controlled fixtures; this validates native
  transport and presentation, not external-model output or native GUI parity.
- Pass 4,594 tests (10 skipped), eight build/license guard checks, TypeScript
  validation and production compilation. Keep release verification temporary
  extraction under the configured temporary directory, with a writable-path
  check. This presentation change requires no server contract update.
- Availability: source candidate; signed local package acceptance is pending.

## 2026-09-19 — Codex activity and per-chat limits — 1.0.4-beta.9

- Present Codex commentary and command rows inline, with one muted pulsing
  current activity. Stop animation on completion or interruption and honor
  reduced motion. Preserve earlier summaries under a compact disclosure.
- Add a persistent **Show reasoning traces** switch in Settings → General.
  Keep compact presentation by default; optionally expand summaries and
  separately labeled plaintext supplied by Codex. Do not decode encrypted
  content or imply that unavailable reasoning can be recovered.
- Carry the distinct plaintext event through live transport, timeline
  projection, completion, interruption and history. Keep transient updates
  outside durable cache/cursors and distinguish summaries sharing an item ID.
  Verify the previous desktop renderer ignores the new plaintext event even
  when its trace is expanded, while continuing to display ordinary summaries.
- Add optional Codex and Claude sub-agent limits in the chat Inspector.
  Fence saves to the original server identity and generation, reject old
  servers before mutation, and retain drafts after failure. Saving during
  active work is allowed; explain each provider's application boundary.
- Verify the actual Settings entry and toggle, native Chromium animation,
  reduced motion, complete text expansion, persistence, and light/narrow
  layouts in isolated offscreen Electron. Exercise limit saves and clearing
  through production preload, IPC, HTTP authorization and server persistence;
  preserve a sibling chat and active-work status and reject unauthenticated
  writes. Provider execution is verified separately in the paired server.
- Pass 4,585 source tests (10 skipped), eight build/license guard checks and
  TypeScript validation, including scoped and unscoped preload compatibility.
- Accept local universal macOS **1.0.4-beta.9 / 1182** from
  `1641cb97dfba17b6c3b3807c79c0f63e4a36cca3`. Developer ID signatures,
  notarization, Gatekeeper, DMG/ZIP parity and updater checks pass. The signed
  executable passes its clean CI launch; all 88 packaged compiled files match
  the frozen source. Replay the native capture through the exact packaged
  renderer and preload, including Settings, persistence, reduced motion and
  completion. This packaged replay uses offline fixture transport; native
  provider and authenticated transport checks are recorded separately.
- Verify the copied app on a second Mac: matching archive SHA-256, version,
  build, deep signature and Gatekeeper acceptance. Preserve its existing app.
- Correct a Linux arm64 test that checked an unread callback before its React
  effect committed. Pass all 111 affected module tests and TypeScript checks.
  Follow-up source `5ff80a385957722c99026084036750934fcc564f` changes only
  test synchronization and type declarations; its 88 compiled files are
  byte-identical to accepted build 1182.
- Desktop publication remains blocked: the replacement prepare for build
  1183 could not start because of the GitHub Actions budget. No desktop
  beta.9 release was published. The local Mac acceptance does not certify
  the incomplete cross-platform release.
- The paired [AgentsServer beta.9](https://github.com/ZhengyiLuo/AgentsServer/releases/tag/v1.0.4-beta.9)
  is published and independently verified. Managed updates are queued to
  apply when active work finishes; scheduling is not deployment acceptance.

## 2026-09-19 — Live thinking summaries — 1.0.4-beta.8

- Display thinking summaries directly and retain expansion through completion.
  Opening historical traces loads one bounded activity page automatically;
  additional pages remain available without loading all history in the background.
- Carry live summary snapshots through the native WebSocket, profile-scoped
  service and renderer state. Keep them outside SQLite and durable read cursors,
  replace them with authoritative completed items, and restore current snapshots
  on reconnect. Retain interrupted summary text with a partial marker.
- Show custom-model summary support separately from basic tool compatibility.
- Pass 822 transport, service, state, locale and custom-provider checks, plus
  173 timeline and projection checks and TypeScript validation.
- Native acceptance follows controlled Responses through the real Codex
  app-server, production server, authenticated WebSocket, desktop service,
  preload, state and timeline. Compare rendered text and completed sections
  exactly with native public-summary notifications. Verify live visibility,
  summary/tool/summary order, reconnect, authoritative replacement and retention
  after completion without persisting transient rows.
- Stop an actual native turn that omits item completion; retain its received
  text as a partial summary. Reopen SQLite in a fresh desktop process and
  expand its historical trace to verify the partial marker and bounded load.
  Inspect light/dark layouts at narrow width. Retain finite Chromium
  ResizeObserver notifications in the evidence; geometry and warning counts
  settle, with no application errors. This is public-summary validation,
  not native GUI pixel parity or a claim about unavailable internal reasoning.
- Accept desktop **1.0.4-beta.8 / 1181** from
  `3bb296e1ea076f76f235905d3d2deb965b28e08b`. All 88 packaged compiled files
  match the source fingerprints frozen before artifact download. Replay the
  accepted native capture through the exact packaged full-app renderer,
  preload and state; live/final text and chronological tool placement match.
  This packaged replay uses offline fixture transport.
- Universal Developer ID signatures, notarization, Gatekeeper, mounted
  DMG/ZIP parity and updater checks pass locally; the signed executable passes
  its clean CI launch. Preserve the previous accepted app separately.
- Pass all four platform builds and package checks, then all four publication
  replay checks. macOS and both Linux suites pass 4,564 tests (10 skipped);
  Windows passes 4,528 (16 skipped). Publish the Windows installer under the
  documented unsigned beta policy.
- Publish after the matching signed AgentsServer **1.0.4-beta.8** is publicly
  accepted. Verify 14 exact assets and authored notes on both desktop feeds,
  every public asset digest and size against independently hashed held files,
  the exact source tag, anonymous asset availability, and downloaded checksum
  manifests/updater metadata. Release/tag metadata uses authenticated API reads.
- Releases: [desktop beta.8](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.4-beta.8),
  [legacy Beta feed](https://github.com/ZhengyiLuo/AgentsDock-Releases/releases/tag/v1.0.4-beta.8).

## 2026-09-19 — Custom endpoint model compatibility — 1.0.4-beta.7

- Separate optional saved-model compatibility checks from endpoint saving.
  Display unverified, unsupported and basic-check-passed states without
  treating model discovery as proof of native Codex compatibility.
- Respect explicit per-model effort capabilities, including empty effort
  lists, and retain manual entry for unfamiliar model IDs. Fence saved-model
  checks to the selected server and credential revision.
- Pair this client candidate with AgentsServer 1.0.4-beta.7. Its 72 focused
  provider and side-chat checks pass, including stale effort cleanup and
  retained credential ownership. Native loopback capture confirms the
  production override helper clears inherited effort while preserving
  thread instructions and unrelated thread settings.
- Exercise Settings, New chat and Composer in native offscreen Electron
  through production preload, service, native HTTP, server middleware and
  provider routes. Save without a model or test, and while a connection or
  compatibility check is pending; verify late results cannot relabel saved
  settings. Complete repeated checks through isolated native Codex against a
  controlled streaming endpoint. Filter an embedding model, clamp advertised
  efforts, and clear effort for unfamiliar/manual models. Inspect light/dark
  narrow layouts, with no overflow or typing/idle requests. Ordinary account
  status and full profile bootstrap are fixtures; chat-turn execution is
  covered separately by server regression and native request capture.
- Pass focused app, service and transport regressions, TypeScript, production
  compilation and output verification. Also complete a basic check against a
  configured external provider while preserving its saved credentials and
  ordinary account configuration. This does not certify every model or tool.
- Accept desktop **1.0.4-beta.7 / 1180** from
  `26d6e4586e077997b7a5de203fa3b0d41e876699`. All 88 packaged compiled files
  match the reviewed source and the fingerprints recorded before download.
  Inspect the exact packaged renderer/preload in isolated offscreen Electron.
  Universal Developer ID signatures, notarization, Gatekeeper, mounted
  DMG/ZIP parity and updater checks pass locally; the signed executable passes
  a clean CI launch. Recheck the native endpoint workflow against the final
  paired server code, using isolated native Codex and a controlled provider.
- Pass all four platform build and package checks, followed by all four
  publication replay checks. macOS and both Linux release suites pass 4,550
  tests (10 skipped); Windows passes 4,514 (16 skipped). Publish the Windows
  installer under the documented unsigned distribution policy.
- Publish matching sets of 14 assets and authored notes to both Beta feeds.
  Match every public asset digest and size against independently hashed held
  files, verify the exact source tag, and anonymously check all public asset
  URLs. Download both checksum manifests and all updater metadata anonymously
  and verify byte parity. Release/tag metadata uses authenticated public API
  reads after the shared anonymous API rate limit is reached.
- Releases: [desktop beta.7](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.4-beta.7),
  [legacy Beta feed](https://github.com/ZhengyiLuo/AgentsDock-Releases/releases/tag/v1.0.4-beta.7).

## 2026-09-19 — Center the Team Network mail reader — 1.0.4-beta.6

- Center mail threads in a wider reading column instead of pushing sent
  messages against the far-right edge. Align incoming and sent messages,
  increase message spacing, and soften the sent-message background.
- Reproduce the previous layout at 2,000 pixels and 70% zoom in native
  offscreen Electron using the production mail and Markdown components.
  Inspect the corrected reader at 2,000, 1,200 and 600 pixels in light and
  dark themes, including long text, code blocks and attachments. Verify no
  page overflow, native navigation and scrolling, code copy and attachment
  preview. The fixture uses synthetic read-only mail and an isolated
  clipboard; delivery and production server data are outside this check.
- Pass all 114 existing mail/style tests, TypeScript, production compilation
  and the compiled-output verifier. This layout change needs no server update.
- Accept desktop **1.0.4-beta.6 / 1178** from
  `7e9ec89e007bc32e1f7889c4f558160385773ba9`. All 88 packaged compiled files
  match the reviewed source. Inspect the packaged renderer/preload in isolated
  offscreen Electron. Universal signing, notarization, Gatekeeper, mounted
  DMG/ZIP parity and updater checks pass locally; the signed executable passes
  a clean CI launch. All four native platform builds and package checks pass,
  and the release test suite passes 4,547 tests (10 skipped).
- Publish matching sets of 14 reviewed assets and authored notes to both Beta
  feeds after all four platform replay checks pass. Verify public asset
  digests, updater metadata, exact source tag and canonical/legacy parity.
- Release: [desktop beta.6](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.4-beta.6).

## 2026-09-19 — Preserve side chats across servers — 1.0.4-beta.5

- Keep side-chat state and its native conversation owned by the saved server
  identity and chat, across connection generations. Preserve drafts, replies,
  pending work and follow-up context when switching away and back. Retain
  dispatch checks and explicit cancellation, removal and shutdown cleanup.
- Reproduce lost history/drafts and a switch-triggered close request in native
  offscreen Electron. Exercise the production panel/controller/lifecycle,
  preload, AppService switching, isolated settings/cache and native HTTP to two
  controlled servers with matching chat IDs. Verify background completion,
  follow-up continuity, server separation and cancellation after returning.
  Inspect dark and narrow/light views. The picker and store hydration are
  outside this focused fixture; provider responses are explicitly controlled.
- Also exercise a real Codex side chat against an existing authenticated
  server, using one disposable main chat with a random verification fact.
  Switch servers while its side question runs, restore its answer and draft,
  and complete a contextual follow-up in the same native side conversation.
  Verify both answers, then remove the disposable chat. Existing conversations
  and login settings remain untouched.
- Remove Electron's internal fork-error prefix. Exercise the production chat
  menu through HTTP and native Codex: reproduce a valid symlink-workspace fork
  rejection, then verify repeated forks and a child continuation with the
  corrected standalone server while the parent continues running.
- Pass 111 focused side-chat checks, four fork-error checks, TypeScript and
  production compilation with output verification. The side-chat navigation
  fix needs no server contract change; the fork workspace correction is in
  AgentsServer 1.0.4-beta.5. Include authored notes for both releases.
- Accept desktop **1.0.4-beta.5 / 1177** from
  `56f268292b889f173f7d1e0a10bdc43796545575`. All 88 packaged compiled files
  match the reviewed source. Inspect the packaged renderer/preload in isolated
  offscreen Electron. Local universal signing, notarization, Gatekeeper,
  mounted DMG/ZIP payload parity, checksums and updater metadata pass; the
  signed executable passes a clean CI launch. The macOS release suite passes
  4,547 tests (10 skipped).
- Publish matching sets of 14 reviewed assets and authored notes to both Beta
  feeds after all four native platform checks pass. Verify public asset
  digests, updater metadata, source tag and canonical/legacy parity.
- Publish the signed standalone server 1.0.4-beta.5 and submit its managed
  update for idle installation. The running service remains on beta.4 while
  active work continues; its pending update has no error.
- Releases: [desktop beta.5](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.4-beta.5)
  and [server beta.5](https://github.com/ZhengyiLuo/AgentsServer/releases/tag/v1.0.4-beta.5).

## 2026-09-19 — Inter-chat chronology — 1.0.4-beta.4

- Accept desktop **1.0.4-beta.4 / 1176** from
  `d2b40e5b3e8f208d9b36f20be1efcb460ba821f4`.

- Keep inter-chat cards among the work that happened around them, ahead of a
  later final answer even when the turn has early-created files or media.
  Give the trailing media group a presentation anchor consistent with its
  displayed position, and refresh cached rows when that anchor advances.
  Preserve original message timestamps and attachment metadata.
- Reproduce the incorrect order with the production Timeline, virtualizer and
  row components in native offscreen Electron using synthetic event snapshots.
  Exercise native controls for live/completed work, late read receipts, cold
  reopen, a genuinely later send and card expansion. Inspect light/dark output.
  Provider execution and production chat data are outside this renderer check.
- Pass 229 focused timeline tests, TypeScript and production compilation with
  output verification. No server contract change or deployment is required.
- Pass 4,538 desktop tests (10 skipped) in release CI. Verify all 88 packaged
  compiled files against the committed source and inspect the packaged
  renderer/preload. Universal macOS signing, notarization, Gatekeeper,
  DMG/ZIP parity and clean executable launch pass. Linux x64/arm64 and Windows
  x64 package and launch checks also pass; Windows remains an unsigned preview.
- Publish identical sets of 14 assets, checksum manifests and authored
  version-specific notes to both desktop Beta feeds. Independent public
  download checks confirm the exact source tag, asset digests and all four
  updater metadata files after publication.
- Release: [desktop beta.4](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.4-beta.4).

## 2026-09-18 — Custom endpoint model controls — 1.0.4-beta.3

- Accept desktop **1.0.4-beta.3 / 1175** from
  `c1dc59c56a666fe881317ff36781f78fcde6decd`, with matching standalone
  AgentsServer **1.0.4-beta.4** from
  `b4b116d022ba9d73949e56476cbfc46fdba27160`.
- Configure a Codex endpoint with its URL and separate key. Saving no longer
  requires a successful test or a model ID, and a pending test does not block it.
- Discover the endpoint's models and choose a model and reasoning effort in
  the normal chat controls. Keep an explicit model entry for endpoints without
  discovery, and keep custom catalogs separate from ordinary Codex.
- Require the matching server capability before using the new controls.
  Existing custom chats retain their endpoint when the default is edited.
- Validate production compilation and focused renderer, service and transport
  regressions. Exercise native Electron input through the production service
  and HTTP boundary with disposable state and controlled provider endpoints.
- The matching server scopes messaging instructions to its helper contract;
  the harness enforces messaging access instead of broad prompt restrictions.
  Remove the blanket identifier prohibition without adding a special
  permission paragraph for local log diagnosis or changing messaging grants.
- Exercise simultaneous normal/custom native Codex threads against controlled
  endpoints. Save and reset during active turns and a pending test; retain the
  original endpoint through model/effort changes, follow-ups and native forks.
  Stop one custom turn without interrupting the normal turn. Verify zero
  account-login calls and unchanged normal runtime identity. Live external
  gateway credentials and production background startup remain outside these
  disposable acceptance fixtures.
- Pass 4,536 desktop tests (10 skipped), TypeScript and production compilation.
  Verify all packaged compiled files against the committed source and inspect
  the packaged renderer/preload. Universal macOS signing, notarization,
  Gatekeeper, DMG/ZIP parity and clean executable launch pass. Linux x64/arm64
  and Windows x64 package and launch checks also pass; Windows remains an
  explicitly approved unsigned preview.
- Publish identical sets of 14 assets and checksum manifests to both desktop
  Beta feeds. Independent publication checks revalidate every native platform
  and confirm public updater metadata and Beta discovery. The matching signed
  server release is published and its managed update is accepted for idle
  installation; it remains pending while active work continues.
- Releases: [desktop beta.3](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.4-beta.3)
  and [server beta.4](https://github.com/ZhengyiLuo/AgentsServer/releases/tag/v1.0.4-beta.4).

## 2026-09-18 — Codex credential isolation — 1.0.4-beta.2

- Accept published desktop **1.0.4-beta.2 / 1173** from
  `f87790cf69e66261a2271c2056bd5bcd06ff666a`, with matching standalone
  AgentsServer **1.0.4-beta.2** from
  `dfc05e997b7c97b366c87400f35e4c640f8f2f85`.
- Remove shared API-key sign-in from Settings and every desktop transport
  layer. Normal Codex account status is read-only. The matching server rejects
  the legacy login route before accessing the account manager, including
  requests from older clients. This prevents Settings from overwriting the
  credentials used by ordinary Codex chats and the CLI.
- Keep one explicit Custom endpoint flow: enter URL/model/key, Test, then
  Save. Explain that a new chat must select **Codex · Custom endpoint**.
  Normal account-status failures no longer block endpoint configuration.
- Reproduce the original shared-login call in a disposable native runtime.
  Exercise the corrected Settings with native mouse/keyboard input through
  the full production server module and actual Codex process against a
  controlled Responses service. Verify failed tests and retry, exact URL/model
  persistence, invalidated tests after edits, busy-save rejection, Remove,
  account-status failure recovery and legacy-route rejection. Confirm zero
  native login calls and unchanged ordinary account state.
- Verify simultaneous normal/custom native threads and follow-ups retain
  separate credentials and models. Inspect the packaged renderer/preload and
  all 88 compiled files; the removed shared-login paths are absent. UI fixtures
  use disposable profiles and controlled endpoints; production background
  lifecycle and a live external provider account are not claimed by these checks.
- Pass focused regressions, TypeScript and production compilation. The macOS
  release run passes 4,528 tests (10 skipped), universal signature/notarization,
  DMG/ZIP parity and clean executable launch. Linux x64/arm64 and Windows x64
  packaging and native launch checks also pass. Windows remains an explicitly
  approved unsigned preview.
- Publish the verified desktop packages to the canonical and legacy Beta
  feeds with identical assets and checksum manifests. Independent publication
  checks verify every platform again and confirm public Beta discovery.
  Matching signed server artifacts are published; the managed server update
  is queued for idle installation without interrupting active work.
- Releases: [desktop beta.2](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.4-beta.2)
  and [server beta.2](https://github.com/ZhengyiLuo/AgentsServer/releases/tag/v1.0.4-beta.2).

## 2026-09-17 — Per-chat native Codex endpoint selection (beta candidate)

- Accept local desktop **1.0.4-beta.1 / 1175** from `59451a6` and matching
  standalone server **1.0.4-beta.1** from `46d72a4a`. Stamp only the desktop
  package metadata in the clean build snapshot; verify all 88 compiled files
  byte-for-byte, ARM64 Developer ID signature and disabled local updater.
  The server archive matches all 85 allowlisted source files and its checksum.
- Add **Codex · Custom endpoint** beside ordinary Codex in the composer and
  New chat. Configure its base URL, exact model and separate masked key in
  Settings; test explicitly before saving. Ordinary Codex sign-in remains
  available and existing chats retain their original provider.
- Persist the choice per chat and reject unsupported older servers before
  they can silently ignore it or replace a global provider. Started chats
  cannot switch providers. Custom readiness does not require ordinary OpenAI
  sign-in; removing the endpoint leaves custom chats unavailable, not rerouted.
- Run a real native Codex manager with simultaneous normal/custom threads and
  repeated follow-ups against two controlled Responses endpoints. Verify
  separate credentials/models, unchanged process defaults and no tool calls,
  external requests or production account/history changes. The earlier real
  gateway probe verifies the configured native protocol separately.
- Add no polling, automatic model requests or per-keystroke network work.
  Focused transport, renderer, persistence and provider-isolation checks pass.
  Scheduled jobs use the same provider-specific readiness and label.
- Exercise native offscreen mouse/keyboard input through the production
  picker, New chat and Settings, real preload/main HTTP transport and extracted
  production session routes/store. Verify Save, default/custom switching,
  persisted selection, locked-thread rejection, older-server refusal and no
  typing/idle requests. Inspect light/dark narrow layouts. Full application
  bootstrap/cache/profile lifecycle remain fixture boundaries; packaged
  production-profile startup is not claimed.
- The clean-source package pass has 4,539 desktop tests passing (10 skipped),
  TypeScript and production compilation. The clean standalone snapshot passes
  175 focused tests and the real same-manager native provider check. These are
  local test candidates, not published/notarized releases; no installed app,
  production server or active chat was replaced or restarted.

## 2026-09-17 — Native Codex custom endpoint controls (source only)

- Add endpoint base URL, exact model ID and a masked provider key to Codex
  account settings, with explicit Test connection, Save and reset actions.
  Test uses native Codex Responses behavior rather than a replacement agent.
- Keep provider credentials separate from normal Codex sign-in. Require a
  successful test of the current form before saving; invalidate it on edits
  and fence late responses by server/profile generation. Never reuse a saved
  key for a newly entered endpoint or show raw provider errors.
- Add no polling, per-keystroke requests or automatic retries. Test does not
  save configuration; Save/reset reconcile runtime readiness once.
- Exercise native offscreen Electron Settings navigation and the real
  renderer/preload/service/HTTP/router/native Codex path against a controlled
  Responses endpoint. Verify failed tests and retries, unchanged unsaved
  configuration, stale-result invalidation, busy/authorization failures,
  save/reset, missing-credential recovery and narrow localized themes.
- Full profile bootstrap, account status and runtime refresh callbacks remain
  fixture boundaries in UI acceptance; isolated tests cover admission and
  readiness reconciliation. A separate authorized probe also completes a
  native Codex response against a real external Responses gateway with its
  exact model ID. That verifies a small model request, not every tool or
  billing capability. Requires matching standalone server endpoints. No
  release, production deployment or existing account change is included.
- Full desktop tests, TypeScript and production compilation pass after the
  recovery changes. The standalone server's selective source snapshot passes
  its focused authentication, provider, side-chat and manifest regressions.

## 2026-09-17 — Native Codex API-key authentication (source only)

- Add Settings → Codex account with masked API-key sign-in, account status and
  an explicit Recheck action. Explain server-wide account scope, native Codex
  credential storage and separate API billing. Support English and Chinese.
- Use the installed Codex app-server's native account API through the selected
  server's operator-only HTTP endpoint. Do not replace Codex with a model API
  client or put credentials into settings, histories, logs or command arguments.
- Clear credentials on submit, cancel, close and server switch. Fence requests
  by profile/generation, reject redirects and use fixed secret-free errors.
  Add no polling, automatic login retries or per-keystroke network activity.
- Preserve active/queued Codex work during authentication changes. Refresh
  runtime readiness once after a successful save, including same-timestamp
  health records and a pre-login probe that was already in flight.
- Exercise the real UI with native offscreen Electron keyboard/mouse input,
  production preload, scoped service methods, native HTTP, server authorization
  and the actual Codex process using synthetic credentials in an ephemeral
  store. Verify save/recheck/repeat, busy and permission failures, stale replies,
  clearing secrets, idle traffic and narrow light/dark localized layouts.
- Full Settings/profile bootstrap and runtime-catalog behavior remain isolated
  fixture boundaries in UI acceptance; focused service tests cover readiness
  reconciliation. TypeScript, production compilation and desktop regressions
  pass. Native credential acceptance alone is not a live model/billing test.
- Requires matching standalone server authentication endpoints. Availability
  is source only: no public release, production deployment or account switch.

## 2026-09-17 — Native provider side conversations (local build)

- Build **1.0.3-local.1174 / 1174** from `36ba482`. Verify all 88 compiled
  payload files, ARM64 Developer ID signature and local-only updater marker.
- Place Side chat below Media & files, after Subagents, within one inspector.
  Verify expanded/collapsed media and narrow/light/dark native Electron layouts.
- Replace visible-text snapshots with native context: a persistent ephemeral
  Codex fork, or Claude's native side-question control used by `/btw`. Include
  provider tool results without injecting a new message into the main chat.
- Keep follow-up identity and history on the server. Clear closes only the
  selected side conversation; late requests cannot recreate it. Profile/chat
  ownership, cancellation and provider-generation fences protect the main task.
  No polling or per-keystroke network work is added.
- Require the matching native-context server capability. Do not silently fall
  back to a copied transcript on an older server or incompatible provider.
- Real disposable-provider checks cover hidden tool-result recall, follow-ups,
  cancellation while the main request runs, unchanged parent history/goals and
  Claude cold resume without a main query. Focused transport and lifecycle
  regressions cover cancellation, duplicate requests, expiry and cleanup races.
- Exercise native offscreen Electron mouse/keyboard input through production
  preload, native HTTP authorization, router, provider binding and Claude SDK
  manager into a real authenticated Claude provider. Verify first answer,
  follow-up, cancellation, Clear/new conversation and continued main work.
  Both provider adapters also pass real disposable-provider checks; synthetic
  full-boundary UI fixtures cover both providers. Session store/SDK option
  construction and full app-profile bootstrap remain fixture boundaries.
- TypeScript, production compilation and the clean-source desktop suite pass
  (4,412 tests, 10 skipped). Matching standalone server source is `39e59aad`.
  Packaged startup is not exercised; payload/signature validation does not
  claim an installed production-profile test. No server deployment, publication
  or replacement of the running app is included.

## 2026-09-17 — Side chat in the shared inspector (local only)

- Build **1.0.3-local.1173 / 1173** from `85471ed`. Verify the ARM64
  Developer ID signature, local-only updater marker and exact compiled payload
  against the accepted source. Do not replace the installed app or publish.
- Place Side chat directly below Subagents in the existing inspector scroll;
  remove its separate tab and nested inspector landmark. Keep Review available.
- Preserve per-chat drafts, replies and pending requests across panel/review
  navigation. Only the explicit Side chat shortcut focuses the composer;
  merely opening the inspector cannot steal main-chat input focus.
- Validate focused component/App regressions and TypeScript. Exercise the
  production Inspector and Side chat with native offscreen Electron input in
  light/dark and narrow layouts, using synthetic sessions and provider replies.
  This is layout/interaction acceptance; transport and providers are unchanged.
- Catch and correct a narrow-window clipping case by revealing the complete
  composer rather than only its textarea. Verify long-history wheel scrolling,
  localization and no extra transport/global-store writes while typing.
- The final package pass has 4,387 tests passing, 10 skipped. One earlier run
  encountered an intermittent pre-existing Team Network address-label timing
  assertion; its focused rerun and final full run pass without changing that
  feature. Package startup and live-provider behavior are not retested here.
- Prepare a local desktop package only. No publication, server update or
  replacement of the running application is part of this change.

## 2026-09-17 — Desktop 1.0.3 stable accepted

- Publish [AgentsDock 1.0.3](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.3),
  build **1172**, from `fa5d815118c28a1c18fa6d9afc3cc77f7d089fff`.
  Include Workspace Changes, native Side chat transport correction and the
  small 9px sidebar app-version label. Matching AgentsServer 1.0.3 is published
  for Git controls and the Codex Side chat startup correction.
- Preparation `35277907016` and publication `35279799800` pass all four
  platform gates. macOS is Developer ID signed and notarized; Windows retains
  the approved unsigned policy. Verify the exact downloaded universal Mac
  package's 1.0.3/build 1172 metadata, signature, notarization, public Stable
  update feed, bundled feature code and version typography.
- Verify identical 14-asset public and legacy releases, the pinned source tag,
  sealed checksums and fresh public updater metadata for every platform.
  Checksum-manifest SHA-256:
  `6ede115f1bceb8acbfcb37cb951b3bc10753582051db378f57913a945b44f39a`.
- Native offscreen interaction covers Sidebar themes/widths, real-repository
  Changes workflows through the production client/server boundary, and real
  provider Side chat answers, follow-ups and cancellation. A disposable Codex
  overlap check confirms cancelling the side turn leaves its separate test
  main turn active through normal completion. Official package clean-start
  checks run on disposable CI machines; local native fixtures do not claim a
  full packaged production-profile Changes journey.
- Preserve concurrent uncommitted work. Publication does not replace the
  user's running app, install on another machine, or restart either server.

## 2026-09-17 — Quiet sidebar version label (unreleased)

- Keep the installed app version beside the brand at a small, muted 9px size;
  preserve the title and control layout and keep the full version in its tooltip.
- Check production Sidebar rendering in isolated offscreen Electron at narrow
  and normal sidebar widths, light and dark themes. Verify no title/control
  overlap, working keyboard navigation, one local metadata read and no network
  requests. This is renderer acceptance, not packaged-release acceptance.

## 2026-09-17 — Workspace Changes first cut (unreleased)

- Add a lazy Changes workspace tab for repository-wide staged, unstaged,
  untracked and conflicted files, on-demand diffs, whole-file staging,
  staged-set commit review, and text conflict resolution. Continue reports
  further conflicts honestly; abort requires explicit confirmation.
- Use native operator-only, profile-scoped requests and repository revisions.
  Preserve conflict drafts on stale writes, reject late responses from another
  workspace, and add no polling or per-keystroke Git requests.
- Exercise production workspace entry/renderer, preload, HTTP client, server
  Git router and native authorization with mouse/keyboard in isolated offscreen
  Electron against disposable real repositories. Verify actual commits/index,
  stale stage and resolution rejection, merge completion, confirmed abort,
  tab switching/closing, light/dark and narrow views, and zero idle requests.
  Session lookup and app-shell context are fixtures; full installed-app startup
  and production-profile acceptance are not claimed.
- Validate focused desktop regressions, TypeScript and production compilation.
  This feature needs the matching standalone server Git endpoints. PR/MR,
  push and branch creation remain outside this first cut. Not published,
  installed or deployed; existing applications and research jobs remain intact.

## 2026-09-17 — Desktop 1.0.3 acceptance checkpoint (not published)

- Validate clean source `f387a1ac874ab3e153a648bd53e42bf4347ae4e4` with TypeScript,
  production compilation, 4,369 passing desktop tests (10 skipped) and eight
  package/license guards. Keep unrelated working-tree changes out of the pin.
- Exercise Side chat with native Electron input, production preload IPC,
  request ownership and HTTP client, the unchanged server authorization/router,
  and a real Claude provider. First answer, contextual follow-up and cancellation
  pass; the old generic transport reproduces 403. Session context and the main
  task are synthetic: this does not validate a concurrent live main agent or
  full production profile bootstrap.
- The equivalent real Codex check uncovers a separate server adapter startup
  failure before a thread starts: fresh temporary state indexes existing
  provider history synchronously and initialization times out. Do not classify
  that as an app authentication failure or extend deadlines to hide the work.
- Hold publication pending the known Codex limitation and release decision.
  No installed app or production server was replaced or restarted.

## 2026-09-17 — Desktop 1.0.3 side-chat transport and visible versions

- Correct side-question POST and cancellation to use the existing native HTTP
  transport. Generic fetch added a browser-style header that the server's
  native-only authorization rejects. Preserve the authentication boundary,
  response ownership, follow-up history, cancellation and timeout behavior.
- Replace mock-only HTTP checks with loopback wire checks reproducing the 403
  and exercising the corrected requests, redirects and cancellation.
- Show the app version and selected server version in the sidebar using local
  app status and scoped server metadata, without polling. Validate light/dark,
  narrow layout and server switching in an isolated native Electron renderer.
- Add the app development operational manual to the repository rules, requiring
  hands-on workflows and explicit accounting for real versus mocked boundaries.
- These desktop changes do not require a matching server update. Source
  preparation and focused checks are not publication or live-provider acceptance;
  record those separately when completed.

## 2026-09-17 — Desktop 1.0.2 stable accepted

- Publish [AgentsDock 1.0.2](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.2),
  build **1170**, from `94659a201581a2adf1f0938f157e519a859e1459`.
  The public and legacy repositories carry identical sets of 14 release assets
  and Stable updater metadata. Preserve unrelated uncommitted work.
- Native release preparation `35195524801` and publication `35197194846` pass
  all platform gates. macOS universal is Developer ID signed and notarized;
  Linux x64/arm64 and the explicitly unsigned Windows x64 installer are verified.
- Validate the exact committed desktop source with TypeScript, production
  compilation, 4,360 desktop tests (10 skipped) and eight package/license guards.
  Deterministic regressions cover both first-click races found by the initial
  native release attempt; the failed candidate was never published.
- Inspect the actual isolated Electron recovery dialog and full Team Network
  surface in light/dark and wide/narrow layouts. Verify cancel/focus, wrong-host
  errors, offline-to-workspace recovery and no typing-triggered requests or
  global store writes. Synthetic endpoints never mutate live networks.
- Pair with the published standalone AgentsServer 1.0.2 recovery contract.
  Members must update their own server and explicitly change a moved host's
  saved address; publication does not migrate addresses or restart services.

## 2026-09-17 — Preserve the first recovery and attachment click

- Native release checks expose a commit/passive-effect ordering race: a late
  identity reset can close the freshly opened host-address dialog or invalidate
  the first explicit attachment preview request.
- Reset only these identity-bound local states in layout effects, before the
  controls can be used. Preserve the existing stale-request fences and exact
  dependencies; add no timers, polling or per-keystroke work.
- Add deterministic commit-phase click regressions. Both reproduce the old
  failure and pass after the correction; all 300 affected renderer tests and
  TypeScript checks pass. Rebuild the held desktop 1.0.2 source rather than
  publishing the failed candidate or weakening its tests.

## 2026-09-17 — Desktop 1.0.2 endpoint recovery prepared

- Add a single Change host address action for the current Team Network and
  saved approved connections, including offline members. Reuse one localized
  dialog with the previous address prefilled; preserve approval and routes.
- Require the additive member-side AgentsServer 1.0.2 capability. Verify the
  exact local server instance, saved connection and remote trust before a
  write; reject stale replies and leave inactive connections inactive.
- Retire old authenticated state only when a validated write begins, then
  revalidate the current connection once. A lost write response permits one
  status check, not a repeated mutation. Add no polling or per-keystroke work.
- Inspect the actual isolated Electron actions and dialog in light/dark,
  wide/narrow, error, pending and unsupported-server states. Exercise explicit
  save/cancel and confirm typing makes no global store writes. These UI checks
  use synthetic endpoints and cannot mutate real Team Networks.
- Prepare stable notes against desktop 1.0.1. The release also includes the
  committed independent Side chat, indexed Mail/Bulletin search, visible
  changed-file summaries and quiet syncing status. Unrelated unfinished
  changes remain excluded. Publication acceptance is recorded separately.

## 2026-09-16 — Local desktop 1.0.1 build 1170 accepted

- Package committed source `7f116b2` as an Apple Silicon local desktop build
  with the Details / Side chat inspector layout, independent follow-ups and
  retained drafts. Exclude unrelated unfinished worktree changes.
- Validate full desktop tests, type checks, production compilation and package
  guards. Confirm all 86 compiled files match the packaged archive and the
  Developer ID signature verifies; keep local auto-updates disabled.
- Exercise the actual isolated Electron panel in light/dark and wide/narrow
  layouts, including follow-ups, hide/reopen, cancellation and stale replies.
  Provider responses are mocked in these UI checks, not live model runs.
- Prepare the matching standalone server `1.0.1-beta.2` package. Side chat needs
  that server capability installed; neither server deployment, publication nor
  replacement of the running desktop application is part of this local build.

## 2026-09-16 — Side chat in the inspector dock

- Replace the temporary question dialog with a full-height Side chat tab next
  to Details. A labeled chat-header action opens and focuses it directly,
  leaving the main conversation visible and usable.
- Keep per-chat drafts and side answers in memory when the dock is hidden or
  Details is selected. Follow-ups carry only the side conversation's bounded
  completed question/answer pairs; Clear and Cancel affect only Side chat.
- Keep typing local and introduce no polling, main timeline subscription or
  normal chat turn. Fence in-flight work by server profile, generation, chat
  and request identity; unsupported servers explain the missing capability.
- Pair with the standalone server's additive side-history support. Packaging
  does not install, publish or restart either running application or server.

## 2026-09-15 — Independent side questions (unreleased)

- Add a localized Side question entry for Codex and Claude chats. Questions and
  answers stay in a temporary panel, with independent cancellation and explicit
  context limits; they never become a normal prompt, queued turn or goal steer.
- Use one request per question, with no polling or event subscriptions. Fence
  answers and cancellation by server profile, generation, chat and request ID;
  discard stale replies when a panel closes or the user changes chats/servers.
- Require the additive standalone server capability. Older servers explain the
  missing support instead of silently forwarding a question to the main agent.
- Validate request/cancellation races and the actual renderer in light/dark,
  wide/narrow, keyboard focus, pending, answer, error and localized states.
  No installed application replacement, server restart or publication.
- Guard cross-chat Markdown whitespace and preserve the exact sent body. The
  standalone sender guidance discourages joining words and technical values;
  historical text is not rewritten by speculative spacing corrections.

## 2026-09-15 — Keep file changes visible outside collapsed progress (unreleased)

- Keep known changed-file summaries and Review accessible when a turn's progress
  is collapsed. Show a compact filename list with aggregate line counts while
  leaving full diffs and tool activity behind their existing disclosures.
- Reuse recorded diff metadata without fetching activity or parsing arbitrary
  tool output on chat open. Keep scheduled-job summaries single-rendered.
- Validate completed and live-to-completed turns, collapse/expand, exact Review
  targets and scheduled-run identity. Check actual renderer layouts in light
  and dark themes at wide and narrow sizes with network access disabled.
  Type checks, desktop regressions and production compilation pass.
- Desktop-only presentation change; no polling, provider runs, server update,
  publication or running-app replacement.

## 2026-09-15 — Local desktop 1.0.1 build 1169 accepted

- Package committed source `9ca56af` as an Apple Silicon local desktop build,
  including explicit Mail/Bulletin search and the quiet synchronization status.
  Exclude unrelated unfinished worktree changes.
- Verify TypeScript, desktop regressions, compile/license guards and production
  compilation. Confirm all 86 compiled files match the packaged archive, the
  hardened Electron bundle passes its audit, and the Developer ID signature
  verifies. Keep local auto-updates disabled.
- No publication, running-app replacement or server deployment. Indexed search
  still requires the matching standalone server update; the synchronization
  status change works without it.

## 2026-09-15 — Quiet chat synchronization status (unreleased)

- Replace the uncertain incoming-delivery warning during chat synchronization
  with a muted “Syncing…” status. Keep known incoming-delivery notices and
  explicit Stop/Send now confirmations unchanged. This is a desktop-only
  presentation change with no new requests, subscriptions or server changes.

## 2026-09-15 — Indexed Mail and Bulletin search (unreleased)

- Add explicit Search/Enter and Clear controls to Inbox, Sent and Bulletin.
  Search current subjects, message contents and sender names across accessible
  history, with indexed server queries and explicit result pagination. Typing
  stays local; no polling, timers or per-keystroke requests are introduced.
- Keep filtered results separate from ordinary snapshots, unread counts and
  notification acknowledgements. Fence old-query and old-connection results;
  preserve route, read, edit and delete behavior for individual results.
- Capability-gate the feature on the matching standalone server contract and
  migration. Older hosts retain ordinary Mail with an update explanation.
  See [Mail search](TEAM_MAIL_SEARCH.md) for compatibility and migration notes.
- Validate renderer, IPC, direct and secure-peer paths, pagination, stale
  responses, notification isolation and current-content indexing. The actual
  renderer passes eight isolated light/dark and wide/narrow journeys: typing
  and idle issue no requests; Enter searches, open/back retains the query, and
  Clear restores the normal list. Type checks and production compilation pass.
  No published artifact, installed app or running server is changed.

## 2026-09-15 — Desktop 1.0.1 accepted

- Published stable [AgentsDock 1.0.1](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.1),
  build `1168`, from reviewed source `9a13649eb5a8f01d83c4c33b8bd3af3a70163cda`.
  Includes member self-rename, durable join observation and force-update
  confirmation recovery. See [release notes](RELEASE_1.0.1.md).
- All four native build and package gates passed, followed by independent
  package replay before publication. macOS is universal, Developer ID signed,
  notarized and Gatekeeper-accepted. Windows remains unsigned under the
  release owner's standing distribution policy; its status is explicit in
  both public release listings.
- The canonical and legacy repositories publish the same fourteen artifacts.
  Both stable update feeds resolve to `1.0.1` for macOS, Linux x64, Linux arm64
  and Windows. The sealed checksum manifest's SHA-256 is
  `b1fcdc86950f190891ee6c0ea4e9bd1fd8a4495886b821362ed270d6e5250b58`;
  the verified Mac update ZIP is
  `c0649157f5f31a7b9cea37f447f7a3e465666d3f5a4f5a057b764353f01dbfc9`.
- Confirmed the downloaded Mac package contains the member-rename renderer,
  preload and main-process implementation. No installed app, live server,
  mobile distribution or unrelated worktree change was included.

## 2026-09-15 — Member self-rename, desktop 1.0.1 candidate

- Committed member self-rename in `ee277b162b34a341d2d771e92bea2697342bcc3e`.
  The owned member's directory menu now offers Rename. Saving changes its Team
  Network display and recipient names in place, without changing its host role,
  peer identity, connection or local profile label. Other members remain
  protected; stale identities and mismatched receipts are rejected.
- Verified the real paired-service principal, whose identity is distinct from
  its directory node, along with legacy node-shaped sessions. The existing
  published server API passes isolated self-rename, read-only, reprovision,
  current-mention and new-mail-label checks; no server changes were required.
- A clean archive of the committed source passes TypeScript, 4,218 desktop
  tests (10 platform/intentional skips), eight compile/license guards and
  production compilation. The actual renderer passes isolated offscreen
  dark/light and narrow-layout checks for Save, Cancel and editable failures;
  saving preserves row identity and adds no polling or role-switch operation.
- Release notes are prepared in [RELEASE_1.0.1.md](RELEASE_1.0.1.md). Native
  release packaging and publication remain pending per-release Windows signing
  approval. This is not yet an accepted or published application package.
  No installed app or live server was changed.

## 2026-09-15 — Durable team join waiting (unreleased)

- Keep one automatic-join observer attached across long HTTP observation
  windows when the server confirms a durable pending approval or activation.
  Renew only the same held read, with unchanged request, transcript, server and
  cancellation fences. Reject early responses instead of creating a hot retry
  loop; do not add inbox polling, repeated Join requests or UI refresh timers.
- Make legacy expired incoming requests discoverable in a collapsed section,
  separate from pending approvals and without approval controls. A replacement
  request hides the stale attempt. New non-expiring joins require the matching
  standalone server change on both host and joining server.
- Accepted locally: 600 focused desktop checks, type checks, production
  compilation and compile-output verification. Inspect the real host panel
  offscreen at narrow width in light and dark themes, including expired and
  replacement requests; no overflow, new network calls or approval mutations.
  No package, installation, publication or live server restart performed.

## 2026-09-14 — Force-update status recovery (unreleased)

- Recover from a force-update confirmation refused because the queued update
  changed while the confirmation was open. Read status once; never retry a
  restart or update automatically. Follow an already-started update only when
  its schedule, target and track match the approved reservation.
- Show actual installer/preflight failures instead of a stale confirmation
  error. If status cannot be verified, re-enable Check server. Clear only the
  handled recovery notice after a successful check or server-scope change;
  preserve unrelated failures and ignore responses from an old server/boot.
- Support the existing beta.8 response, including bridges that preserve only
  its error prose. No server contract change or background polling is added.
- Validate focused confirmation-race and recovery regressions, the full desktop
  suite, type checks, production compilation and compile/license guards. Inspect
  the actual Settings dialog in isolated offscreen Electron in both themes,
  covering install progress, preflight failure and manual-check recovery.
- Source fix only: no new package, publication, installation or live restart.

## 2026-09-17 — Surface native artifact-open failures

- Propagate operating-system errors when opening an artifact so the existing
  desktop action handlers can report the failure.
- Add focused service coverage for successful opens, native error responses,
  and download failures using synthetic data and mocked native boundaries.

## 2026-09-14 — Desktop 1.0.0 replacement accepted

- Published desktop `1.0.0`, build `1167`, from committed source
  `45eb06c9db69cf0afad0fe8a1a38cf0823f1c035`. The canonical release is
  [AgentsDock v1.0.0](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.0).
  This includes the native subagent setting and corrected untitled-child
  headings. The separate server history-proof correction requires the rebuilt
  standalone server; installing the desktop alone does not repair server imports.
- The explicitly approved same-version replacement preserves a verified backup
  of the withdrawn package. Existing `1.0.0` installations need a manual
  download/reinstall; same-version automatic discovery is not claimed.
- All four native package gates pass. macOS is universal, Developer ID signed,
  notarized and Gatekeeper-verified; Linux x64/arm64 and Windows x64 artifacts
  pass their package and launch checks. Windows remains an explicitly approved
  unsigned preview. The platform source suites pass: 4,130 checks on macOS and
  each Linux architecture, and 4,094 on Windows, with platform-specific skips.
- Both public repositories contain the same fourteen sealed artifacts. All
  eight public update-metadata files match the accepted replacement bytes.
  GitHub permanently retired the deleted immutable legacy `v1.0.0` tag, so the
  [legacy compatibility mirror](https://github.com/ZhengyiLuo/AgentsDock-Releases/releases/tag/1.0.0)
  uses the exact tag `1.0.0`. App versions, package filenames, signatures and
  canonical `v1.0.0` are unchanged; the frozen legacy tag was not modified.
- Actual native updates from Stable `0.2.12` and Beta `1.0.0-beta.2` both install
  the new `1.0.0` ZIP, whose SHA-256 is
  `f6914dfc7cba0ab9d762e0185c41e948a98709afb87bf113b091c3abcab919c2`.
  Real UI download/install and native replacement/relaunch pass; each journey
  retains its profile, language and original channel, then checks the canonical
  feed. Final UI screenshots were reviewed. Validation used disposable CI
  profiles, not live user apps or servers.

## 2026-09-14 — Partial-page cross-chat replay regression

- Reproduce two old, owned async deliveries reimported as provider user text.
  Full-history desktop projection can correlate the original receipts; a
  recent-only page cannot establish that proof locally.
- Add regression coverage for the server's existing source-proven replay
  marker on recent-only pages, stale cache merges, older-page overlap and a
  genuinely user-authored quotation. Original agent messages and answers keep
  their positions. This adds no desktop runtime change or background polling;
  the correction requires the rebuilt standalone server package.

## 2026-09-14 — Untitled subagent headings

- Correct the inspector fallback for native children without an explicit
  title: show a readable task/path heading and retain the provider nickname
  underneath. Explicit titles, child identities, ordering and selected output
  remain unchanged; no polling or provider-state writes are added.
- Regression cases reproduce the former nickname-first behavior and cover
  null/omitted titles, title clearing, legacy identity fields, locale changes,
  separator-only tasks and sixteen simultaneously active children.
- Inspect the actual inspector in isolated offscreen Electron at narrow width
  in light and dark themes, including completed children and open output.
- Prepare an explicitly approved replacement desktop 1.0.0, not a version
  bump. Existing 1.0.0 installations need a manual reinstall to receive it.
  The desktop naming correction is separate from the rebuilt server's
  history-proof correction. Package and publication acceptance is recorded above.

## 2026-09-14 — Local subagent-settings build accepted

- Accepted Apple Silicon local `1.0.0-beta.2`, build `1165`, from committed
  source `a1ef7b0f6314b74c1244d8504f9643099fbf3eb7`. This supersedes local
  build `1164` with caller-bound server selection for settings requests.
- Type checks, focused native HTTP/service scope tests, production compilation,
  and the full desktop suite pass. One existing secure-peer cancellation test
  failed in the initial concurrent full run, then passed independently and in
  the full rerun; its source was not changed in this work.
- Isolated offscreen Electron validation covers light/dark narrow layouts,
  local typing, save/disabled states, compatibility hints and profile-switch
  races. It does not launch the production app or access a live server.
- All 86 packaged compiled files match validated output. Developer ID signature,
  hardened runtime, entitlements, fuses and packaged version checks pass.
  Existing app bundles are preserved; this package is not installed, notarized
  or publicly released, and local automatic updates are disabled.
- The control requires standalone server `1.0.0-beta.8`. Publishing that server
  is separate from updating a live installation; no live runs are interrupted.

## 2026-09-14 — Native Codex subagent setting

- Add Codex subagent limit to desktop Settings > Server. A positive integer
  sets the server's native provider override; clearing it uses Codex's default,
  not an unlimited sentinel. The main agent is excluded from this count.
- Read on opening the settings page and write only on Save. No polling,
  keystroke requests, chat-state writes or provider restarts are introduced.
- Show when an older server, non-admin connection or legacy exec transport
  cannot change the setting. Preserve drafts on failed saves and ignore stale
  replies after switching servers. Explain new/reloaded-thread scope and
  chat-specific override precedence; provide English and Chinese labels.
- Bind settings reads and writes to the server selection displayed by the
  renderer, checking it before dispatch as well as after the response. A stale
  screen cannot send its old draft to a newly selected server.
- Use exact native-admin GET/PUT transport with request validation. Real
  loopback transport and service-scope checks cover token framing, reset,
  errors and profile races; component checks cover local editing and no polls.
- Requires AgentsServer 1.0.0-beta.8 for the setting. That server release also
  fixes plain goal steering with automatically attached saved chat routes;
  the active goal's owner and existing permissions remain unchanged.

## 2026-09-14 — Project licensing

- Add the Apache License 2.0 and project attribution notice. Preserve existing
  Expo, SwiftTerm, native-module, and other third-party licensing terms.
- Document licensing in the README and contribution guide, and declare it in
  first-party desktop, mobile, website, and Team Hub package metadata.
- Include the project LICENSE and NOTICE in future Electron packages. Existing
  published artifacts and tags are unchanged; no release is cut by this change.
- Validate the canonical license text, package metadata, preserved component
  licenses, and Electron's actual resource-copy behavior with focused checks.

## 2026-09-13 — Local live-activity build

- Accepted local-only Apple Silicon `1.0.0-beta.2`, build `1163`, from
  `f76c1f4087d855924a4498f831d8c30e05b8ac0b`, including live activity freshness,
  quiet-run/compaction indicators and native Codex subagent display names.
- Type checks, the full desktop suite, production compilation and isolated
  light/dark renderer journeys pass. All 86 packaged compiled files match the
  validated output; strict Developer ID signature, entitlements and fuse checks
  pass. Existing app bundles were preserved.
- This local app has automatic updates disabled and is not notarized or
  published. It was not launched or installed over a running app.
- Source-proven duplicate answers and leaked native wake imports still require
  the matching standalone server update; this app alone cannot fix the older
  server's history reconciliation.

## 2026-09-13 — Live activity and mailbox replay

- Preserve newer streamed run ownership when an older health request finishes
  late. Connection-only notifications do not replace live activity with cached
  health. Fresh idle health can still settle a run whose terminal was missed.
- Show a compact Working indicator when an owned run has no visible trace yet,
  including a quiet mailbox wake. Show Compacting context during live compaction
  and animate the Running header; completed and historical views stay settled.
- Keep activity reconciliation local and scoped to the connected server. No
  polling, provider requests, synthetic chat messages or minimap rows are added.
- The separate large-history server correction also suppresses source-proven
  duplicate answers imported after mailbox wakes, retaining the original answer,
  peer deliveries and real human messages. It requires a server update.
- Type checks, the full desktop suite and production compilation pass. Isolated
  full-renderer checks cover quiet wake, live compaction, resumed progress and
  actual completion in both themes, with stable timeline geometry and no added
  user messages. The duplicate correction was also checked against source-proven
  native/import pairs without changing stored transcripts or message delivery.
- No installed app, running server or published release has been changed in
  this pass.

## 2026-09-13 — Codex subagent display names

- Show the explicit Codex child-thread title before its nickname, task or path
  fallback. Names stay literal in every locale. Nicknames and paths remain
  available in details; no names are generated from prompts.
- Accept optional `subagent_title` snapshots from the standalone server's
  existing thread metadata and name-update stream. Omitted or malformed fields
  retain the known title; explicit clearing restores the existing fallback.
- Keep one stable child row and update an already-open output panel's title in
  place. Naming does not introduce polling, new provider requests or UI timers.
- Desktop type checks, production compilation, the full suite and focused
  rename/clear/lifecycle regressions pass. Isolated full-renderer checks cover
  dark/light and narrow layouts, including renaming and clearing a title while
  the output panel stays open. The change requires the matching
  standalone server update to supply explicit titles. No installed application,
  running server or published release has been changed.

## 2026-09-13 — Large-history cron and mailbox replay correction

- Correct the standalone server's native-history proof path for large chats.
  Tool-heavy logs no longer bypass duplicate checks at a total-file-size limit.
  Incomplete or cancelled proof defers import without advancing its cursor.
- Existing desktop projection keeps the original scheduled-job group and purple
  mailbox delivery while suppressing only source-proven imported copies. Genuine
  human messages remain intact, including identical quoted text.
- Add a combined desktop regression fixture covering interior same-ID repairs,
  stale event replay, overlapping older pages and SQLite reopen. Type checks and
  focused tests pass. Isolated full-renderer checks verify the read receipt,
  chronology, chat reopen and renderer reload in light and dark themes.
- This requires a server update; no desktop runtime change, package, deployment
  or release was made. Delivery, wake behavior, jobs and provider transcripts are
  unchanged. No polling or per-event filesystem reads were added.

## 2026-09-13 — Video playback in shared chats

- Interactive shares now reuse the existing chat video thumbnails and player
  for videos attached to sent messages or explicitly published by the agent.
  View only snapshots include native video players for those captured videos.
- The matching standalone server provides token-checked playback and seeking
  for the exact shared chat. Unused uploads, unrelated files and workspace paths
  remain inaccessible. Revocation checks are demand-driven; no polling or extra
  stored video copies were added.
- Preserve native event identities and chronology through current, historical
  and trace views. Unsupported native file actions stay hidden in shared mode;
  the normal desktop file controls are unchanged.
- Desktop type checks, focused media/bridge tests, the full desktop suite and
  production compilation pass. Isolated server checks cover ownership, token
  entry, byte ranges, revocation, file mutation and cancellation cleanup.
- Isolated browser acceptance passed for an uploaded WebM and a distinct
  agent-published H.264 MP4 in both viewers: decoded frames, playback, seeking,
  separate token entry and blocked media requests after revocation. Testing
  used synthetic chats and hidden browser windows, not live user sessions.
- This requires a server update, including the generated shared-web bundle.
  Existing Interactive links can be refreshed afterward; older text-only View
  only snapshots must be recreated to include videos. Browser codec support
  still applies. No desktop package, server deployment or release was made.

## 2026-09-13 — Choose a LAN address for chat sharing

- Add one localized Share address field to the existing View only / Interactive
  dialog, defaulting to the selected server connection. Operators may choose
  another reachable HTTP or HTTPS address of the same server when creating a
  share. Previously created links and tokens are unchanged.
- Keep share management and native credentials on the authenticated connection.
  The chosen browser address is validated body data, never a probe or a new
  credential destination. Creation remains one-shot; malformed or mismatched
  responses cannot silently produce a link at the wrong address.
- Editing stays local to the dialog, with no polling, address discovery or
  background refresh. The existing standalone server contract supports this
  client change without an update or restart.
- Accepted local-only Apple Silicon `1.0.0-beta.2`, build `1162`, from
  `b8a100ce75782d22edb9529d90811b5360d67a6d`. Desktop type checks, the full
  desktop suite, focused address/response regressions, and production
  compilation passed. All 151 packaged compile-output files match; bundle/fuse
  audit and strict Developer ID signature verification passed.
- Isolated offscreen renderer checks passed for both modes, light/dark themes,
  narrow layouts, localized labels, keyboard activation, invalid addresses,
  busy state, draft reset, and unchanged existing links. These used synthetic
  services; no real chat share or recipient connection was created for testing.
- This build is not notarized or published and has automatic updates disabled.
  The running app and servers were left untouched.

## 2026-09-13 — Local main integration build

- Accepted local-only Apple Silicon `1.0.0-beta.2`, build `1161`, from
  `bc73ab326c5a6fcc4a8425be41384faf9ec3ff1a`, which merges public main
  `935a76b64af2b2a7c263a15d91af87342dd88381` into the release branch.
- Include the local-chat import label correction while retaining the released
  Team Network changes. Scheduled-job controls remain in each row's context
  menu; this fetched main does not contain visible inline action buttons.
- Type checks, focused import/menu checks and production compilation passed.
  All 151 packaged compile-output files match the source build; bundle/fuse
  audit and strict Developer ID signature verification passed.
- This local build is not notarized or published and has automatic updates
  disabled. No running app, installed server or published artifact was replaced.

## 2026-09-13 — Published server goal-steering correction

- Published [AgentsServer `1.0.0-beta.4`](https://github.com/ZhengyiLuo/AgentsServer/releases/tag/v1.0.0-beta.4)
  from immutable source `b5fa0728ede6e99f228685f625198b5bdcde20a0`.
  The full release gate, downloaded signature, public asset digests and all
  76 packaged source files passed verification.
- Preserve active native Codex goals when steering during the initial turn or
  a continuation, including uploaded attachments and between-turn delivery.
  Keep one chronological follow-up across acknowledgement rollover and prevent
  stale-prompt recovery after accepted or uncertain steering. No polling added.
- Existing desktop `1.0.0-beta.2`, build `1160`, supports this server correction;
  there is no new desktop binary for the regression-only app changes below.
- An accepted idle deployment schedule is not a completed installation.
  Live-provider acceptance remains separate from the isolated protocol tests.
  Stable readiness also requires resolving the idle-goal mailbox-authority
  limitation and completing the stable-upgrade and platform acceptance gates.

## 2026-09-13 — Active-goal steering regression coverage

- Verify Send now and Cmd/Ctrl+Enter while a goal is active across a pending
  server response, acceptance and rejection. The goal and other queued work
  remain unchanged; retries cannot duplicate prompt submission or promotion.
- Confirm native goal follow-ups retain attachment rendering when reopened.
  These are renderer regression checks accompanying a standalone server fix;
  no desktop runtime change or new app build is required.
- Full Composer tests, focused goal timeline tests and desktop type checks pass.
  No app or server installation, deployment or publication is part of this change.

## 2026-09-13 — Published Team Network and cross-chat beta

- Accepted direct desktop `1.0.0-beta.2`, build `1160`, from the immutable
  source `516213ddb27b4fc641c418609a7667d14e391918`. Native build and package
  verification passed for universal macOS, Linux x64/ARM64 and Windows x64.
  macOS is signed and notarized; Windows remains an unsigned beta preview.
- Published the identical 14-asset set to the
  [public release](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.0-beta.2)
  and [legacy mirror](https://github.com/ZhengyiLuo/AgentsDock-Releases/releases/tag/v1.0.0-beta.2).
  Both match checksum-manifest SHA-256
  `6fa6cb2877d411ef423ef0c808a10286cd919f0acc5727c364e1de0620b5c445`.
  The protected publisher independently replayed all platform verifiers;
  publication recovery retained the original artifacts and source identity.
- Include quiet, separately tracked Mail and Bulletin indications through one
  metadata-only connection. Refresh stays explicit; arrivals do not fetch
  content, move the current view, interrupt an agent or change a draft.
  Bulletin edits retain version history, and incomplete refreshes cannot clear
  attention to unseen changes.
- The matching
  [AgentsServer `1.0.0-beta.3`](https://github.com/ZhengyiLuo/AgentsServer/releases/tag/v1.0.0-beta.3)
  fixes Chats provider-tool stdin replies and returns an original canceled
  receipt on exact retries without resending or waking the recipient. The
  complete server release gate, downloaded signature, exact source contents
  and older-updater compatibility passed. An app-only update does not apply
  the server corrections.
- The isolated full-desktop lifecycle journey passed 15 checkpoints using
  actual renderer, IPC and SQLite cache with synthetic transport: sent/read/
  replied messages, disconnect/backfill, reopening, single canceled-message
  identity, explicit Bulletin refresh, author edit/history/delete and scope
  retirement. A 1,000-hint burst preserved drafts, focus and scroll position
  without content requests. Real helper/TLS server journeys additionally
  covered access revocation, concurrent reads, late arrivals and idle wakes.
- No user's active provider run or live server was used for these checks.
  Publication did not install or restart either component. Stable and mobile
  channels are unchanged.

## 2026-09-13 — Quiet Team activity and cross-chat delivery regression

- Local, unreleased candidate: extend the existing single Mail notification
  connection with an independently tracked Bulletin cursor. Posts, revisions
  and deletions produce metadata-only hints; older servers retain Mail v1.
- Show quiet navigation indicators and explicit refresh affordances. Arrival
  never fetches content, navigates, interrupts an agent, or changes a draft.
  Main-process publications coalesce bursts, with no recurring idle timer;
  only small indicator components subscribe to pending state.
- A Bulletin refresh acknowledges the head captured before its complete fresh
  traversal. Partial, failed, cached or stale-scope loads cannot clear it, and
  an update arriving during refresh remains pending. Author-only, versioned
  Bulletin revisions remain supported.
- Add a cross-chat projection regression: an assistant's claim is not a send
  receipt. Actual registered/received events appear on both sides immediately,
  before recipient wake or read, without duplicate rows or repositioning.
  The matching standalone server corrects Chats provider-tool stdin handling;
  that fix and Bulletin v2 require a server update.
- Validation passed: TypeScript, the full desktop suite (3,972 tests passed,
  10 skipped), four compile-output guard tests, and production compilation.
  An isolated Electron UI journey checked dark/light and narrow Chinese
  layouts. A 200-hint burst caused no content/receipt requests or acknowledgments
  and preserved the draft node, text, focus and scroll container. Explicit
  refresh performed only the expected content requests and local acknowledgments.
- This source-change entry preceded release acceptance; see the published
  beta entry above. No live-server deployment is included.

## 2026-09-12 — Published 1.0 desktop migration bridge

- Published `1.0.0-beta.1`, build `1159`, from the exact reviewed source
  `885bfa9a382c734f7b66e9a2b6bb025333ba9d0a`. This is a beta migration bridge;
  stable `1.0.0` is not published.
- Native release builds and platform verification passed for universal macOS,
  Linux x64, Linux ARM64, and Windows x64. The macOS artifacts are Developer ID
  signed and notarized. Windows remains an explicitly unsigned beta preview,
  not a signed stable distribution.
- The release embeds the public AgentsDock desktop feed and preserves
  application identity, saved update-track preference, and explicit installation.
  Its Beta track can select a newer stable release without adding background
  polling or changing Team Network behavior.
- The exact 14-asset set is published in the
  [canonical public release](https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.0.0-beta.1)
  and [legacy mirror](https://github.com/ZhengyiLuo/AgentsDock-Releases/releases/tag/v1.0.0-beta.1).
  Release API checks verified both releases' matching asset digests and sealed
  checksum-manifest identity. The source tag resolves to the reviewed commit above;
  checksum-manifest SHA-256 is
  `237bfd4ef1ed42fbe8e16b5549510eaea88a935296fa6b96903b5335486d169f`.
- The protected publisher replayed all four native platform verifiers and
  published the original sealed artifacts without rebuilding or replacing them.
  Canonical beta download links now point to the public source repository.
- Installed legacy-feed → public-feed upgrade acceptance passed on an isolated
  macOS runner using the signed production packages and actual updater UI.
  `0.2.13-beta.33` downloaded the bridge, completed native replacement and
  relaunch, and then checked the public feed successfully. The profile, Beta
  preference, and language were preserved. Installed application payload matched
  the published bridge; screenshots and a machine-readable receipt were retained.
  No operator app or live server was used for this acceptance journey.
- Current stable `0.2.12` downloads and the Android release feed remain on the
  legacy repository. No standalone server deployment or mobile release is part
  of this desktop migration.

## 2026-09-12 — Public desktop release migration

- Prepare the `1.0.0-beta.1` migration bridge with the public AgentsDock
  repository as its canonical desktop download and update destination.
  Keep the legacy release feed available for older installations and Android;
  publish the same verified desktop artifacts to both repositories.
- Beta subscribers can receive a newer stable release without losing their
  Beta preference. Selecting stable metadata during a normal Beta check does
  not enable downgrades. Existing startup and four-hour checks are unchanged;
  downloads still require an explicit install action to restart the app.
- Preserve application identity, signing requirements, saved settings and
  connections. Merge the current public UI and pinned-message navigation
  changes while retaining shared-chat restrictions and attribution.
- Validate release ordering against both feeds. Publication must pin the public
  source tag to the reviewed commit and resume mirrors only when the sealed
  source identity and artifact checksums match; published conflicts fail closed.
- Stable `1.0.0` remains a separate release gate. Existing stable downloads
  continue to use the verified `0.2.12` artifacts until that promotion.

## 2026-09-12 — Reusable-token chat sharing

- Keep share addresses separate from access tokens. Copy invitation includes
  both on separate lines; opening the interactive address requires manual token
  entry. Existing browser sessions can resume without storing raw tokens in
  browser storage. View-only sharing also offers an explicit token-in-link copy.
- Use one reusable token per share for multiple collaborators. Remove the
  one-person claim wording, and move revoked entries into collapsed history.
- Preserve initial-latest timeline positioning without new scroll timers or
  background refreshes. The matching server supplies paginated full-log
  snapshots and starts their viewer at the latest page.
- Focused component, bridge, URL-validation and timeline-position checks,
  TypeScript, the desktop suite and production compilation passed. Actual
  compiled desktop clicks verified both share actions, separate URL/token,
  copy/open dispatch, snapshot-only token links, and revoked-history folding
  against isolated fixtures without creating real shares.
- Accepted local arm64 candidate: `0.2.13-beta.37`, build `203`, source `699911b`.
  Developer ID signing, strict signature verification, bundle audit, and all
  151 packaged compiled-file byte comparisons passed. This local build is not
  notarized or publicly released; automatic updates are disabled. The running
  desktop was not replaced.
- These changes require AgentsServer `0.1.26-beta.66` or later. Server release
  and installation are tracked separately; the local app does not update a
  server automatically.

## 2026-09-12 — Two-action HTTP chat sharing

- Replace the preview/checkbox workflow with View only and Interactive actions.
  Each explicitly creates, copies and opens a link; existing-link revocation is
  available on demand without background refreshes.
- Derive share addresses from the selected native server connection. Support
  direct HTTP as well as HTTPS without requiring a separately configured domain.
  This requires the matching standalone server change; an app update alone is
  insufficient. HTTP is intended for trusted networks and is not encrypted.
- Serve a styled static snapshot with user bubbles, assistant Markdown, dates
  and responsive light/dark layouts. Interactive sharing reuses the chat UI and
  keeps explicit one-time Join, chat-scoped access, same-origin and CSRF checks.
- Verified actual compiled desktop right-click, both creation buttons, exact
  copy/open dispatch and lazy existing-link management with isolated fixtures.
  Verified served pages on a genuinely non-secure HTTP browser origin: Join,
  reload, prompt, queue Send now, Stop, wrong-origin/CSRF denial and used-invite
  denial. Static pages were checked at desktop and mobile widths in light/dark
  themes. These synthetic journeys did not execute providers or expose real chats.
- Accepted local arm64 candidate: `0.2.13-beta.36`, build `202`, source `ce1e0d9`.
  Production compilation, desktop checks, strict Developer ID signature, bundle
  audit and exact packaged main/preload/renderer byte comparisons passed.
  Automatic updates are disabled; this local candidate is not notarized or
  published. The running desktop was not replaced. Server changes are committed
  separately and were not deployed by this validation.

## 2026-09-12 — Quiet idle-mail wake presentation

- Keep the server-generated mailbox availability input out of the user-message
  timeline while retaining the receiving agent's progress and final answer.
  Suppression requires exact native wake metadata, not matching message text.
- Preserve genuine user inputs and unproved imported history. Verified cold and
  incremental projection for Claude and Codex with focused checks and TypeScript.
- Idle execution requires the corresponding standalone server change; this
  desktop change alone does not wake an idle recipient or update its server.
- Validated the compiled Electron renderer with synthetic Claude and Codex
  live-progress, completion and sidebar-reopen journeys. Each retained one
  genuine user bubble and both original and wake answers, without duplicate
  output or an internal wake notice. No live provider execution was exercised.
- Accepted local arm64 candidate: `0.2.13-beta.35`, build `201`, source `ffe6168`.
  Production compilation, desktop tests, strict Developer ID signature, bundle
  audit and matching packaged main/preload/renderer bytes passed. The app has
  automatic updates disabled; it is not notarized or published. The running
  desktop was not replaced.

## 2026-09-12 — Local desktop beta.34 candidate

- Accepted local universal macOS installer: `0.2.13-beta.34`, build `157`, exact
  committed source `85654170df60df954d0efea1f68d0fd34e37a2a2`.
- Verified Developer ID signing, notarization ticket, Gatekeeper acceptance,
  embedded version/build and updater ZIP checksum. This candidate includes the
  large-share preview and browser-sharing changes described below.
- Desktop publication was canceled at the user's request. No public beta.34
  release was created; the installer was retained locally and the running app
  was not replaced. The signed candidate has normal direct-update support.
- Full cross-platform release acceptance is not claimed: macOS and Linux x64
  build jobs passed, an ARM renderer fixture exposed a passive-effect assertion
  race, and the remaining workflow was canceled. The fixture correction is
  retained separately and is not part of this installer.

## 2026-09-12 — Large chat sharing

- Preview and confirm text snapshots independently of raw tool-log size and
  message count, retaining bounded UTF-8 snapshot and individual message sizes.
  The matching server release preserves existing shared links and revocations
  when upgrading snapshot storage.
- Page the review dialog in groups of 20 messages, resetting scroll position on
  each page. Confirmation still covers the complete reviewed snapshot, not just
  the visible page. Strip native IPC boilerplate from share errors.
- Give snapshot requests transport headroom beyond the server's bounded scan;
  do not change unrelated request deadlines or add retries or background work.
- Verified the actual desktop right-click, preview, paging, confirmation and
  old-server error journey with a synthetic 2,384-message snapshot and a source
  boundary larger than 64 MiB. Only 20 message elements were mounted at once;
  confirmation from the second page retained the original full-snapshot digest.
- Interactive sharing requires the matching standalone server implementation;
  publishing the desktop alone does not add missing server endpoints.

## 2026-09-12 — Shared-browser recovery and control parity

- Resume an already joined browser session on reload without consuming another
  invitation. Preserve session identity when loading older timeline pages.
- Disable shared provider controls and close permission popovers when access is
  lost; retain a usable Close action and explain the disconnected state.
- Stop further writes after an uncertain acknowledgment instead of offering an
  automatic duplicate send. Do not misreport an accepted action as failed when
  only its subsequent refresh fails. Release failed local upload staging slots.
- Expand exact cross-chat message bodies on demand within the shared chat,
  preserving recipient edits without sending messages or marking mail read.
- Wire the web file-drop surface into the existing one-way upload path. Reject
  oversized selections before staging a partial selection. Native desktop file
  selection behavior is unchanged.
- Rechecked the actual compiled shared renderer in an isolated Chromium browser:
  join/reload, older history, expanded message scrolling, queue controls, Stop,
  goal controls, settings/models/permissions, approvals, schedules, uploads,
  pushed owner results, one-use invitations and read-only/interactive revocation.
  The idle stream made no additional chat-history requests across its heartbeat.
  Provider callbacks and owner state were synthetic, not production research jobs.
- The final web pass also verified Claude approval/Stop and revoked-popover
  behavior, actual rejected/accepted file drops, a narrow light-mode layout and
  lost-response duplicate prevention. Confirmed reload after a retained draft
  created a fresh document and restored one accepted queue receipt without a
  resend. Claude permissions saved and re-rendered through browser form events;
  native OS popup interaction remains unverified because the isolated window
  could not take keyboard focus.
- Accepted local arm64 candidate: `0.2.13-beta.33` build `200`, committed desktop
  source `d44e1ad`. Developer ID signature and all 86 compiled archive files
  verified. The running app was preserved; this candidate is not notarized or
  published and has automatic updates disabled. The subsequent web-only drop
  change is included in the separately packaged shared renderer at `6839cf2`.
- The matching standalone server changes and web bundle are committed locally,
  not deployed. Public HTTPS ingress and real provider execution remain separate
  deployment acceptance steps. No direct file, terminal or other-chat API was
  added to guest access; sharing remains trusted agent collaboration, not a sandbox.

## 2026-09-12 — Receipt-based outgoing chat status

- Replace the unconditional outgoing “Sent to” heading with “To” and an
  explicit status. Distinguish unconfirmed delivery, stored unread mail,
  agent-read receipts, cancellation and failure; preserve legacy queue status.
- Correlate receipts to the exact message and participants. A default unread
  state or registration event alone is not proof of mailbox storage. Reading
  is not represented as processing or replying.
- Preserve target navigation, on-demand message expansion and existing
  controls. Add no polling, automatic resend, agent invocation or server change.
- Verified synthetic receipt states in the actual desktop renderer, including
  on-demand expansion and target navigation, plus focused component checks.
  These checks do not establish the delivery of any particular live message.
- Accepted local arm64 candidate: `0.2.13-beta.33` build `198`, source
  `2734708`. Developer ID signature and all 86 compiled archive files verified.
  The running app was preserved. This candidate is not notarized or publicly
  released and has automatic updates disabled.

## 2026-09-12 — Full control within a shared chat

- Expand the interactive invitation disclosure and required confirmation to
  full control of the one shared chat: prompt/upload, stop/steer, send queued
  messages now, manage the queue, change model/chat settings and permissions,
  manage goals, and create/edit/delete scheduled jobs.
- Retain the boundary against direct terminal access, file browsing/download,
  other chats and server administration. The collaborator can still ask the
  existing agent to use its tools and context; this is not a tool sandbox.
- Explicitly explain that revoking access does not undo accepted work or
  scheduled jobs. Snapshot sharing remains read-only and unchanged.
- Reuse the native timeline, composer, queue, approvals, goal and schedule
  components in the token-scoped browser view. Keep file browsing/downloads,
  working-directory controls, terminals, other chats and administration out.
- Receive shared-chat changes through one demand-open stream, not polling.
  Keep model choices across updates and refresh cached Codex/Claude status
  after a snapshot commits. Use the native positioned settings modal.
- Validated the compiled browser UI against the isolated token router and
  native adapters with synthetic provider/store mutations: prompt queueing,
  edit/reorder/send-now/stop, goal pause/resume, settings and permissions,
  model choices, schedule create/edit/delete and approval responses. Verified
  that a second browser cannot reuse an invitation and revocation disables
  further guest actions and ends the live stream. No
  production provider run or live user job was started by these checks.
- The expanded guest controls require the matching standalone server update;
  this source change does not deploy or publish that server.
- Accepted local arm64 candidate: `0.2.13-beta.33` build `197`, desktop source
  `ed1b20e`. Developer ID signature and all 86 compiled archive files verified.
  The running app was preserved. This candidate is not notarized or publicly
  released and has automatic updates disabled. The subsequent settings-modal
  correction affects only the separately packaged web renderer.

## 2026-09-12 — Explicit chat sharing

- Add right-click **Share chat** with two separate choices: a reviewed,
  read-only text snapshot and a one-time invitation to a live chat.
- Interactive sharing explicitly grants trusted use of the existing agent's
  tools/context. The guest web surface has no native terminal, file browser,
  downloads, other chats, or administration; it is not a provider sandbox.
- Use exact native-authenticated, server-scoped management requests with no
  redirects or automatic retries. Show missing HTTPS hosting honestly, retain
  new link secrets only in the open dialog, and provide exact revocation.
- Mark shared-chat prompts as Collaborator in the timeline and queue. Do not
  add an inbox poller, background navigation, or automatic sharing.
- Validated the actual isolated Electron right-click/preview/confirmation,
  copy/revoke and collaborator-label journey against synthetic share responses,
  plus actual loopback native-header transport and affected regression checks.
  New interactive sharing requires the separately updated standalone server;
  no server deployment or public app release is included in this source change.

## 2026-09-12 — Preserve proven assistant replay corrections

- Keep exact server-proven Codex and Claude assistant replay corrections in the
  local SQLite cache when an older page or buffered stream repeats the same
  event. Reuse the existing identity/provenance merge checks; do not infer
  duplicates from similar text or remove original scheduled reports.
- The standalone server also corrects Codex history comparisons when native
  delivery removed leading decorations from the same provider message. That
  server correction is separate and requires deployment before historical
  duplicates can be repaired. No polling or background refresh was added.
- Verified the actual isolated Electron service, SQLite cache and renderer:
  repair, stale replay, switching chats and reload preserve corrections while
  all original scheduled reports, genuine messages and the running job remain
  intact. Provider transport was synthetic. Claude's equivalent cache path was
  verified with SQLite close/reopen and shared provenance checks, not a second
  graphical journey.
- Accepted local arm64 candidate: `0.2.13-beta.33` build `193`, source `c9c5210`.
  Developer ID signature and all 86 compiled archive files verified. The
  running app was preserved; this candidate is not notarized or publicly
  released and has automatic updates disabled. The standalone server patch
  is committed separately and has not been deployed.

## 2026-09-11 — Cross-chat heading navigation

- Make the sender or recipient name on purple cross-chat messages open the
  exact referenced chat. Grouped inbox messages keep a separate unread-count
  disclosure, so clicking the sender does not expand or consume mail.
- Reuse normal chat navigation without additional requests, polling or route
  grants. Guard the originating server scope; do not resolve duplicate display
  names or turn imported label-only messages into guessed links.
- Verified actual isolated Electron navigation for Codex and Claude, both
  directions, keyboard activation, historical exchange legs and grouped inbox
  messages. Unread mail remains unread and collapsed after returning. The
  synthetic transport recorded no mail or execution actions.
- Accepted local arm64 candidate: `0.2.13-beta.33` build `192`, source `9fae5cff`.
  Developer ID signature and all 86 compiled archive files verified. The
  running app was preserved; this local candidate is not notarized or publicly
  released and has automatic updates disabled. No server change is required.

## 2026-09-11 — Lazy history repair after server upgrades

- On an observed server-version change, invalidate only that server's cached
  history verification. Opening a chat then uses the existing bounded
  authoritative history check so corrections to older messages are received.
- Do not clear cached content on version change or refresh every chat.
  Repeated health responses do not trigger another invalidation. Version and
  verification changes share one transaction, preserving retryability if
  storage is exhausted. Failed or offline history requests keep cached content.
- Verified the actual isolated Electron health-upgrade journey: one lazy
  history audit corrects older runtime records, genuine inputs and answers
  remain visible, and the unsent draft survives. Repeated health responses,
  switching chats and reloading do not repeat the audit or fetch unopened
  chats. Transport was synthetic; no live provider run was started.
- Accepted local arm64 candidate: `0.2.13-beta.33` build `190`, source `fb986357`.
  Developer ID signature and all 86 compiled archive files verified. Automatic
  updates are disabled; this candidate is not notarized or publicly released.
  The running app was left untouched. Historical corrections require standalone
  server `0.1.26-beta.61` and reopening the affected chat after the upgrade.
- Published standalone server `0.1.26-beta.61` from `34b66875` after its full
  release validation passed. Verified the downloaded manifest signature,
  archive digest and all 67 packaged files against the committed source.
  Managed activation is when-idle; publication does not imply installation.
  No public desktop or mobile release was made in this pass.

## 2026-09-11 — Typed provider notice coverage

- Extend the same source-proven runtime metadata contract to known provider
  compaction summaries and infrastructure notices. A provider user-role record
  is not automatically a message authored by a person.
- Keep real user text, quotations, assistant output and live activity intact;
  preserve exact repairs through stale event replay and disk-cache reloads.
  No background refresh or polling is added. Historical repair requires the
  matching standalone server update.
- Verified mixed Codex and Claude messages in the actual isolated Electron
  service, SQLite, IPC and renderer: user input, quotations, public progress,
  expanded tool details, final answers, goal activity, scheduled output and
  passive purple mail remain visible. Runtime notices stay out of user bubbles
  across stale replay and reopening. Transport was synthetic; unknown future
  provider formats and live provider execution are not certified by this check.
- Accepted local arm64 candidate: `0.2.13-beta.33` build `189`, source `864e15de`.
  Developer ID signature and all 86 compiled archive files verified. Automatic
  updates are disabled; the app is not notarized or publicly released. Historical
  repair requires standalone server `0.1.26-beta.61`; the running app was left
  untouched.

## 2026-09-11 — Codex interruption notice provenance

- Apply the source-proven runtime notification contract to typed interruption
  notices as well as subagent completions. Neither becomes a message from the
  user, and an old imported notice does not stop current work.
- Preserve genuine user quotations and retain exact corrections across stale
  event responses and disk-cache reloads. Historical corrections require the
  matching standalone server update; this is a local desktop change only.
- Verified both runtime notice types together in the actual isolated Electron
  service, SQLite, IPC and renderer: source-proven corrections, stale replay,
  switching chats and reload preserve genuine quotations and assistant output.
  Provider transport was synthetic; no live provider turn was started.
- Accepted local arm64 candidate: `0.2.13-beta.33` build `188`, source `9cbed1e3`.
  Developer ID signature and all 86 compiled archive files verified. Automatic
  updates are disabled; this candidate is not notarized or publicly released.
  The running app was left untouched. Historical repair requires standalone
  server `0.1.26-beta.61`.

## 2026-09-11 — Codex subagent notification provenance

- Treat source-proven imported subagent completion notifications as runtime
  metadata, not messages authored by the user. Preserve genuine quotations,
  assistant answers, native subagent activity and original timestamps.
- Keep the exact correction across stale same-ID events and disk-cache reloads;
  require source identity, a full-text digest and no positive human provenance.
- Verified the actual isolated Electron service, cache and renderer: the legacy
  bubble is corrected, a genuine identical quotation remains, and stale replay,
  switching chats and reloading do not restore the bogus input. Transport and
  provider history were synthetic; no real provider turn was started.
- Historical repair also requires the matching standalone server correction.
  No mobile or public desktop release is included in this local change.

## 2026-09-11 — Storage recovery and native history replay

- Keep the desktop open after local storage exhaustion. Preserve the original
  database and saved drafts; use temporary storage only for rebuildable cache
  data. Failed draft saves block window close, with an explicit Retry saving
  action after space is freed. An incomplete legacy credential migration keeps
  its original settings protected and requires reopening after recovery.
- Prevent failed event-cache batches from advancing the durable history cursor.
  Handle browser storage quota errors in layout controls without crashing React.
  Recovery is user-triggered, with no new storage or inbox polling.
- Recognize the server's exact source-proven native replay marker. Keep original
  human messages and scheduled reports, suppress only verified imported copies,
  and preserve the correction when an older cached response arrives later.
- Verified disk-full startup, preserved drafts, failed-close handling and a
  successful explicit retry using the actual desktop service, SQLite, IPC,
  preload and renderer with isolated fault injection. The system disk was not
  filled, and no provider turn was started by this check.
- Verified the native replay correction in the actual isolated Electron UI:
  duplicate history is removed while the original human message, scheduled
  report and genuine later question remain, including after switching chats
  and reloading. Preserve unmatched output across silent imported boundaries.
- Accepted local arm64 candidate: `0.2.13-beta.33` build `186`, source `a4fc5ba1`.
  Developer ID signature and all 86 compiled archive files verified. Automatic
  updates are disabled; the app is not notarized or publicly released, and the
  installed/running app was not replaced. Historical corrections and passive
  mailbox reads require standalone server `0.1.26-beta.61`.

## 2026-09-11 — Passive agent mailbox

- Show passive incoming agent messages as compact purple sender groups in
  chronological position. Only adjacent messages are grouped; human follow-ups
  and progress remain boundaries. Preserve individual identities and replies.
- Expand and delete exact messages on demand. Opening a message does not mark
  it read by the agent. Long expanded bodies have a bounded scroll surface.
- Use the existing event stream, without inbox polling or duplicate execution
  queue rows. Grouping is linear and preserves immutable cached inputs.
- Verified the actual desktop main process, cache, IPC and renderer with
  synthetic transport: grouping, edited full-body scrolling, exact deletion,
  read-state updates and reopening. This is not a live-provider execution test.
- Requires the matching standalone server mailbox contract. No server
  deployment or public release is included in this local implementation.
- Accepted local arm64 candidate: `0.2.13-beta.33` build `185`, source `bac1876e`.
  Developer ID signature and all 86 compiled archive files verified. Automatic
  updates are disabled; this candidate is not notarized or published, and the
  installed/running app was not replaced.

## 2026-09-11 — Scheduled history ownership

- Keep explicitly job-owned output inside Scheduled Job cards even when a
  paged response omits the start event or scheduled-purpose field. Match cold
  history, incremental updates, and late ownership metadata.
- Preserve ordinary imported/user messages and independently rendered
  emergency, Mail, and cross-chat receipts.
- Older Claude imports also require the standalone server's source-proven
  historical-page correction; this desktop change does not replace that repair.
- Local arm64 candidate: `0.2.13-beta.33` build `184`, source `3088ead6`.
  Production build, signature and all compiled archive files verified; not
  notarized or published. The installed/running app was left untouched.

## 2026-09-11 — Expanded queued messages

- Keep expanded message rows at their natural height so the queue scrolls
  instead of clipping the body. The queue retains its existing height limit.
- Verified long Codex and Claude messages with wheel scrolling to the final
  paragraph, reachable queue actions, and collapse in light/dark narrow views
  using the actual desktop renderer and synthetic transport.
- Accepted local arm64 candidate: `0.2.13-beta.33` build `183`, source
  `a300d1d9`. Signature and compiled archive verified; not notarized or
  published. No server update is required.

## 2026-09-11 — Chronological agent messages

- Place agent messages between the progress before and after their send or
  delivery-start event. Keep the sender's live or stopped state below the
  message, and retain that position when delivery receipts arrive later.
- Preserve earlier answers during incremental receipt updates. Keep tool
  calls and results together when activity is split around a message, including
  explicitly loaded trace pages.
- Preserve full queued message bodies, recipient edits, and compare-and-swap
  revisions during stream updates and stale receipt replay.
- Do not display scheduled-job input as a public result. Preserve genuine
  user-authored quotations of provider control text.
- Validated live, completed, queued-reply, and reopened views in the actual
  desktop renderer with synthetic Codex and Claude transport. Checked both
  themes, narrow layout, and typing/scrolling in long cached conversations.
  This does not certify live provider execution, server history pagination,
  or minimap navigation. No server deployment or public release is included.
- Accepted local desktop candidate: `0.2.13-beta.33` build `182`, arm64,
  source `22a19ce1`. Developer ID signature and compiled archive contents
  verified. Final desktop UI pass includes stop-after-send, late delivery
  receipts, and reopening for both providers. This candidate is not notarized
  or published, and its automatic updater is disabled.

## 2026-09-11 — Current desktop development

- Bring current desktop changes into this repository: source-proven history
  deduplication, readable asynchronous agent-message queues, revision-safe
  recipient edits, explicit Send now priority, and actual chat names.
- Include on-demand Mail threads, agent-only replies, searchable chat routing,
  guarded Host rename, negotiated unlimited chat routes, and Team Network
  translations. Quiet arrival hints update a badge without polling Inbox
  contents or navigating away from the current chat.
- Include native provider skills and commands in the slash palette, retaining
  capability negotiation and unsupported-server fallbacks.
- Preserve synthetic test data, the source-only CI boundary, and the existing
  public binary update feed. No release, native mobile build, or server
  deployment is part of this source migration.
- Validation: desktop type checks, the complete desktop test run, and the
  production bundle build passed. Local validation used Node 26; source CI
  remains pinned to the documented Node 24 environment.

## Source verification

- Mobile CI now runs the cross-chat protocol, projection, route/queue race,
  rendering, recipient-picker, and native-workspace resolution regressions.
- The additional checks use synthetic data and mocked native boundaries;
  source CI still does not build signed applications or publish releases.

## Documentation

- Reorganized the README into a product overview, installation steps, and
  separate desktop, mobile, and website development workflows.
- Clarified the client/server boundary, current versus legacy client sources,
  and the distinction between local builds and release publishing.
- Checked development commands against package scripts and source CI, and
  checked installation guidance against the standalone server documentation.
- Refreshed the public README hero with a centered product introduction,
  website, community, and release badges, and an approved desktop and mobile
  product image. Placed the introduction below a more compact product image to
  keep the opening layout focused.
- Updated the introduction to name the currently supported agent backends,
  speak directly to AI researchers, and provide direct current download links
  for every available platform with a matching desktop release badge.
- Verified the README with GitHub's Markdown renderer and checked every new
  destination and badge URL before review. Reviewed the supplied image and its
  metadata before inclusion.

## Mobile cross-chat parity — 0.1.1 (171)

- Apple validation and processing completed successfully; build 171 is active
  for internal TestFlight testing with automatic notifications enabled.
  External beta review was not submitted. Binary source: `aa1153be`.
- Align mobile with the current desktop async agent-message protocol: one
  Markdown card per message, pending incoming messages in the queue, and
  delivery-time chronology without duplicating internal provider prompts.
- Show granted chat access, pending grants, route limits, loading/errors, and
  revision-safe Revoke controls. Reconnects fence stale requests and callbacks.
- Add exact queued-message removal with truthful confirmation, duplicate-tap
  protection, and desktop purple pending-message styling.
- Include offline server inboxes in `@@` discovery and distinguish capability-gated
  `@@bulletin` posts from `@@all` inbox broadcasts.
- Validate real component handlers against synthetic native hosts, projection
  and store/API race regressions, broad library tests, and native build checks.
  Synthetic rendering does not substitute for physical-device touch/pixel QA.
- Release preparation uses generated, ignored native projects and resolves the
  configured workspace name rather than assuming the legacy project name.
- Signed arm64 iPhone/iPad archive and exported IPA passed deep signature,
  framework ABI, version, production-entitlement, and matching-symbol checks.
  The production JavaScript bundle contains the new features and excludes the
  visual test fixture.

## Source snapshot

- Includes the Electron desktop and React Native mobile clients, legacy Swift
  targets, compatibility fixtures, and project documentation.
- Private development history, operational incident notes, and unreviewed
  screenshots and recordings are not included.
- This source snapshot does not itself publish or change any installed release.

## Electron workflow controls

- Added native provider skills and commands to the composer slash palette.
- Refined scheduled-job status, direct actions, working-directory navigation,
  and compact unavailable-agent guidance.
- Added a grouped keyboard-shortcuts page to Settings with localized labels.
- Documented privacy-preserving usage events for these workflows.
- Validated the affected Electron behavior with focused tests, type checking,
  a production build, and a local desktop UI pass.

Future entries should describe public-facing changes and validation without
including credentials, user data, private infrastructure, or internal history.
