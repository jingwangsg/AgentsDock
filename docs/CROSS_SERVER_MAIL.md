# Cross-server chat mail

It extends the same-server passive mailbox (`async_route_v1`, see
[CROSS_CHAT_HANDOFFS_PLAN.md](CROSS_CHAT_HANDOFFS_PLAN.md)) to chats on the
remote servers a hub manages.

## Product contract

- The `@` picker lists chats on every live server under the active server's
  hub: the hub itself and each remote that answers and supports
  `cross_server_mail_v1`. An unreachable server is left out.
- Each row carries its server name as a tag. Chats on the hub carry none.
- Ranking: a title match first, ranked as the sidebar search ranks it
  (exact, prefix, word start, substring); then chats where every
  space-separated term matches the title, folder or server name as
  characters in order (`fuzzyScore`, a title match counting double); then
  chats matching what the sidebar search also covers (backend, model, folder
  path, ids) or a pasted remote chat id.
- The other servers' chats arrive after the list opens. With the query
  unchanged, the highlighted chat stays highlighted when they do.
- Choosing a chat on another server inserts `@<title> · <server>` (no server
  for a hub chat). On send, the client asks the hub to pair the two chats, then
  sends the turn with the chip (`target_kind: "cross_server"`, the chat's id
  and its server's identity). The sending chat's server accepts it only while
  that pair exists, and `chats list` marks that chat `mentioned: true`. A server
  that does not advertise `cross_chat_handoffs_v1.features.
  cross_server_chat_references` gets the turn without the chip, whose text
  stays in the prompt.
- The paired chats exchange mail with the existing helper commands (`chats
  list`, `send --route`, `inbox`, `read`, `send --reply-to`). A message from
  another server is an ordinary mailbox message on the receiving server: idle
  wake, the running-turn hint, read receipts and the timeline cards are the
  same.

## Benchmark Maintainer

Use a Benchmark Maintainer only when the user explicitly requests one for
the current task. Discussing this role, changing a prompt or receiving a
review alone does not authorize creating a chat or sending any material.

When requested, the coordinator must hand off every fix the Reviewer
confirms, including minor fixes. Workers report to the coordinator so each
fix reaches the maintainer once. Include the reproducer, cause, change and
verification evidence. Reuse an authorized route in the project workspace.
Create a new chat only with the user's authorization.

For each bug, check whether it reveals a system constraint that has yet to
be formalized. If so, specify the invariant and when it applies, identify
the code that must enforce it, and add a replayable counterexample to CI.

For every fixed bug, the maintainer adds permanent automated regression
coverage to the repository and the regular CI run. Preserve the original
reproducer and cover the whole failure class it reveals. Identify why the
suite missed it. Apply the same rule to every related bug once fixed.

Cover local invariants in unit tests, contracts between components in
integration tests and user-visible behavior in end-to-end tests. Measure
performance with repeatable workloads, baselines and thresholds. Extend
shared fixtures and checks so related cases benefit. Verify that the check
fails on the original defect and passes with the fix. Return any new failures
with reproducible steps to the coordinator for repair and verification.

## Authority

- Only the hub creates pairs, from an authenticated client request, and only
  the hub moves mail. A remote never calls the hub.
- The hub relays an item only when its own pair registry links exactly the
  item's source and target. The source server is the end the hub read the
  item from, never a field of the item, so a remote cannot send to a chat it
  was not paired with. A remote that reports the hub's or another server's
  identity is not relayed to or from, and the hub re-verifies `server_identity`
  on remote outbox polls and reconnect health probes so an identity change on a
  registered host drops the stale remote end rather than delivering by display
  name.
- The receiving server checks its own half of the pair before storing.
- User delegation: a pair exists only because a user picked one of its two
  chats in the composer, so when the sender's turn is the user's own, the
  sender's server attaches the user's instruction to every message sent to a
  paired chat, from either side of the pair and whether or not the turn names
  the chat again. The instruction is the user's latest message in the turn:
  the last message steered into it that has text, or its prompt if none was.
  A turn without text attaches none. The receiving server stores the
  instruction as that peer's attestation, so a hub trusts its registered
  remotes to attest their users' turns. The receiving agent treats every
  message as a request from the user's own agent and needs the user's
  authorization, in the receiving chat or in this instruction, only for
  destructive or irreversible actions.

## Wire

Server-to-server, with the remote's own token through the hub's tunnel:

```text
GET    /api/admin/cross-server/outbox?wait=S&hub=ID&state_version=V  due items, state_version, and server_identity; long poll up to 55 s
POST   /api/admin/cross-server/outbox/wake        bring forward backed-off pending items for a reconnected target (404-tolerant)
POST   /api/admin/cross-server/outbox/delivered   list delivered-but-unread mail for backup-restore recovery (404-tolerant)
GET    /api/admin/cross-server/outbox/{id}/attachments/{n}  a sent message's file
POST   /api/admin/cross-server/outbox/{id}/result delivered | failed | pending (retry_after, hub)
PUT    /api/admin/cross-server/inbox/{message_id}/attachments/{n}  a file of the mail delivered next
POST   /api/admin/cross-server/inbox              store mail from a paired chat
POST   /api/admin/cross-server/inbox/inspect      batch presence and read status for cross-server message ids (404-tolerant)
POST   /api/admin/cross-server/receipts           a sent message was read
POST   /api/admin/cross-server/titles             the paired chat gave this chat a title
GET    /api/admin/cross-server/sessions/{id}      title/backend, for pairing
POST   /api/admin/cross-server/inspect            batch session lifecycle & route state for hub reconciliation
POST   /api/admin/cross-server/routes             install (or refresh) this server's half (`peer_archived`)
DELETE /api/admin/cross-server/pairs/{pair_id}    remove this server's halves
```

Client-facing, on the hub:

```text
GET    /api/cross-server/chats                    live servers, their chats and default directories (`default_cwd`)
POST   /api/cross-server/chats                    create a chat on one of them (the composer's "Create new agent")
POST   /api/cross-server/pairs                    pair two chats (idempotent); `target_label` is the chip's title part
GET    /api/cross-server/pairs?server_identity=&session_id=
DELETE /api/cross-server/pairs/{pair_id}
```

A client whose profile is `<hub>/api/remote/<id>` calls `<hub>/api/cross-server/…`
with that profile's token (the hub token); any other server is its own hub.

## Delivery

- Each server keeps `cross_server_routes` (its halves) and
  `cross_server_outbox` (sent mail, read receipts, and titles its chats gave
  to their paired chats with `chats title --route`) in the cross-chat ledger;
  the hub also keeps `cross_server_pairs`.
- The hub runs one pump per server: its own outbox wakes on an in-process
  event, each remote's on a long poll over the existing tunnel. A server's own
  pump takes only mail of pairs it created; the rest waits for its hub.
- Request paths (the chat list, pairing) use the remotes the relay last found
  reachable and never probe; the relay probes the registry every 30 s.
- For a valid pair, an unreachable target's `mail` and read-receipt items are
  retried with bounded exponential backoff (15 s doubling, capped at 10 min)
  and stay `pending` across outages longer than 24 hours until the target
  reconnects or the pair or chat is explicitly removed, archived, or deleted;
  the rest of that batch for the same target waits without a call. Stale
  `title` items and items whose pair is not in the hub's registry still expire
  after 24 hours. When the receiving server refuses the item, the hub
  reconciles that pair first: if the target chat is still active and was only
  missing its route half, the hub reinstalls the half and retries delivery
  once; otherwise the item fails at once with the specific reason (archived,
  deleted, or not paired). Removing a pair fails its undelivered mail. A
  failed mail shows on the sender's timeline; a failed title is written to the
  source server's log.
- Reconnect and backup-restore recovery: on startup, newly discovered remotes,
  remote reconnects after an outage (polled immediately with `wait=0` after
  re-verifying `server_identity`), or `state_version` resets, the hub runs pair
  reconciliation first and then recovers mail on active pairs:
  - Delivered-but-unread reconciliation: the hub queries the source's
    `delivered` mail with `read_at IS NULL` (`POST /api/admin/cross-server/outbox/delivered`)
    and checks presence/read status on the target (`POST /api/admin/cross-server/inbox/inspect`).
    Messages missing from the target (for example after restoring an older
    backup with the same `server_identity` and `session_id`) are redelivered in
    original order with their original `message_id`, `idempotency_key`, and
    attachments; messages already present and read heal any missing read
    receipt on the source without redelivering or waking the recipient;
    messages already present and unread (or cancelled/excluded) are left alone.
    Older remotes returning 404 skip redelivery rather than guessing.
  - Immediate pending wake: after checking delivered-but-unread mail (so older
    recovered messages stay ahead of newer pending ones), the hub wakes
    backed-off `pending` outbox rows (`POST /api/admin/cross-server/outbox/wake`)
    so queued mail and read receipts deliver without waiting out a 10 min
    backoff.
- Lifecycle sync: archiving, unarchiving, or deleting a paired chat increments
  that server's outbox `state_version` and wakes the hub's outbox long poll
  immediately. The hub batches `POST /api/admin/cross-server/inspect` (falling
  back to `GET /api/sessions?summary=true` for older remotes) on startup,
  periodic refresh, `state_version` changes, delivery refusals, and remote
  server removal (`DELETE /api/admin/remote-servers/{id}`):
  - Archived peer: sets `peer_archived=1` on the surviving side's route so
    `chats list`, `reply_routes`, and `@` references omit it and `send`/`title`
    fail synchronously with HTTP 409 (`"The receiving chat is archived."`)
    while already-delivered unread mail from that peer stays readable.
    Unarchiving restores `peer_archived=0` automatically.
  - Deleted chat or removed remote server: deletes the local chat's routes on
    its server, uninstalls surviving peer halves, and deletes the hub's
    `cross_server_pairs` row once surviving ends confirm removal (temporarily
    offline or in-place updated remotes are never pruned).
- A title is set on the target chat as an agent's title, by the target
  server, after it has cleaned it again (one line, capped, no leading `@`). A
  newer title for the same chat fails an older one that still waits, so the
  two cannot arrive in reverse order. A title is not delivered after 24
  hours, unlike mail, and an archived chat keeps its title.
- An item whose pair is not in this hub's registry is not failed: the hub
  reports it as pending with its own identity (`hub`), and the server leaves
  the item out of that hub's outbox reads for 5 minutes. A server listed by
  two hubs is thus drained by the hub that paired the item, which reads it at
  once; the item fails after 24 hours. The server keeps these skips in memory,
  so after a restart each hub skips such an item once more. When the hub
  without the pair or the server predates `hub`, the item is rescheduled for
  every hub instead, and the hub that paired it gets it up to 5 minutes later.
- Peer mail ends a Claude run that only waits on background tasks only when its
  mailbox wake can start right after (not after Stop, for a removed pair, or
  behind an update).

## Attachments

- `--attach` works as for a chat on the same server
  ([CROSS_CHAT_HANDOFFS_PLAN.md](CROSS_CHAT_HANDOFFS_PLAN.md#attachments)), with
  at most 64 MiB in one message: hub-to-remote links measured 100-400 KiB/s.
- The sending server keeps a snapshot of each file in its state until the
  receiving server confirms the message was read, or until the message fails,
  the pair is removed, or the sending chat is deleted (so backup-restore
  recovery can redeliver unread mail with its files intact); its outbox item
  lists each file's name, size, SHA-256 and type.
- For each file the hub downloads the snapshot from the sending server and
  uploads it to the receiving server, then delivers the message. A transfer
  fails when it stalls for 15 s or runs longer than 15 s plus one second per
  32 KiB. The sending server's pump waits for it, so its other mail queues
  behind a large file.
- The receiving server checks each file's size and SHA-256, copies the files
  into the receiving chat as for local mail, then stores the message. When a
  file arrived incomplete or could not be copied it answers 503, and the hub
  uploads every file again on its next attempt.
- The hub asks for mail with files with `attachments=1` on the outbox poll. A
  hub that predates attachments does not, so such mail waits until a newer hub
  picks it up. When the receiving remote's `cross_server_mail_v1` capability
  lacks `attachments: true`, the hub probes it again; if it still lacks it,
  the message fails at once with a request to update that server.
- The sender's card shows no files, because they are on the other server.

## Not covered

- No UI lists or removes cross-server pairs yet; `DELETE
  /api/cross-server/pairs/{pair_id}` does. If a server is unreachable at
  removal, the hub persists a pending uninstall and removes that server's half
  automatically on reconnect.
- Delegation is attached only on the user's own turn, never on a steer, a
  scheduled job or a relayed turn.
- Files the hub uploaded for a message that then fails before delivery (for
  example, its pair is removed or an unknown-pair message expires after 24
  hours) stay in the receiving server's state.
