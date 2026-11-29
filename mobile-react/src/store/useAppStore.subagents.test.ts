import assert from 'node:assert/strict'
import { AppState as NativeAppState } from 'react-native'
import { SNAPSHOT_CACHE_VERSION } from '../lib/history'
import type { Event, FilesPage, Health, Session, Snapshot, SubagentSnapshot, TimelinePage } from '../types'
import { client, useAppStore } from './useAppStore'

const timestamp = '2026-09-28T12:00:00.000Z'
const session = (id: string): Session => ({
  id,
  title: `Title ${id}`,
  backend: 'claude',
  archived: false,
  created_at: timestamp,
  updated_at: timestamp,
  latest_event_seq: 5,
  latest_agent_event_seq: 5,
  last_read_agent_event_seq: 5,
  manual_unread: false,
})
const sessionA = session('chat-a')
const sessionB = session('chat-b')
const event = (seq: number, type: string, extra: Partial<Event> = {}): Event => ({
  id: `event-${seq}`, seq, session_id: sessionA.id, type, ts: timestamp, ...extra,
})
const snapshot = (value: Session): Snapshot => ({
  cacheVersion: SNAPSHOT_CACHE_VERSION,
  session: value,
  events: [],
  queuedTurns: [],
  files: [],
  filesTotal: 0,
  hasMore: false,
  total: 0,
  latestSeq: 5,
  nextBefore: null,
  semanticPaging: null,
  cachedAt: Date.now(),
})
const page = (value: Session): TimelinePage => ({
  session: value,
  events: [],
  queued_turns: [],
  has_more: false,
  before: null,
  next_before: null,
  total: 0,
  latest_seq: 5,
  events_omitted_before: 0,
  events_omitted_after: 0,
  semantic_item_count: null,
  semantic_total: null,
  semantic_omitted_before: null,
  semantic_omitted_after: null,
  next_semantic_before: null,
  semantic_paging: null,
})
const health: Health = { ok: true, server_identity: 'uninitialized', api_contract_version: 8, active: [] }

const appState = NativeAppState as typeof NativeAppState & { __emitAppState(state: string): void }
let emit: ((event: Event) => void) | null = null
const subagentCalls: string[] = []
let subagentRecords: Event[] = []
let subagentTotalCount: number | null = null
// While set, subagent requests stay pending so overlapping polls can be observed.
let gate: Promise<void> | null = null
let openGate: () => void = () => {}

client.markValidated()
client.sessionPage = async sessionId => page(sessionId === sessionB.id ? sessionB : sessionA)
client.files = async (): Promise<FilesPage> => ({ files: [], total: 0, offset: 0, limit: 60, has_more: false })
client.stream = (_sessionId, _after, handlers) => {
  emit = handlers.onEvent
  handlers.onState(true)
  return () => { emit = null }
}
client.health = async () => health
client.sessions = async () => [sessionA, sessionB]
client.markRead = async () => sessionA
client.subagents = async (sessionId): Promise<SubagentSnapshot> => {
  subagentCalls.push(sessionId)
  if (gate) await gate
  const subagents = subagentRecords.filter(record => record.session_id === sessionId)
  return { session_id: sessionId, subagents, count: subagentTotalCount ?? subagents.length, active_count: 0, latest_seq: subagents.at(-1)?.seq ?? null }
}

const originalSetInterval = globalThis.setInterval
const originalClearInterval = globalThis.clearInterval
const intervals = new Map<number, { delay: number; tick: () => void }>()
let nextInterval = 700_000
globalThis.setInterval = ((handler: TimerHandler, delay?: number) => {
  const id = nextInterval++
  intervals.set(id, { delay: delay ?? 0, tick: typeof handler === 'function' ? () => { handler() } : () => {} })
  return id as unknown as ReturnType<typeof setInterval>
}) as unknown as typeof setInterval
globalThis.clearInterval = ((id?: unknown) => { intervals.delete(id as number) }) as typeof clearInterval
const polls = () => [...intervals.values()].filter(timer => timer.delay === 5_000)
async function flush(): Promise<void> {
  for (let index = 0; index < 8; index += 1) await Promise.resolve()
}

try {
  appState.__emitAppState('active')
  useAppStore.setState({
    initialized: true,
    activeProfileId: 'uninitialized',
    profiles: [{
      id: 'uninitialized', name: 'Test hub', serverURL: 'http://127.0.0.1:7850', serverIdentity: 'uninitialized', serverConfigured: true,
      credentialVersion: 1, createdAt: timestamp, updatedAt: timestamp,
      hasAccessToken: false, connectionState: 'online', cachedUnreadCount: 0,
    }],
    profileGeneration: 0,
    serverConfigured: true,
    connected: true,
    connecting: false,
    workspaceAdopting: false,
    health,
    sessions: [sessionA, sessionB],
    selectedSessionId: sessionA.id,
    snapshots: { [sessionA.id]: snapshot(sessionA), [sessionB.id]: snapshot(sessionB) },
    activeSessionIds: new Set(),
    subagentsBySession: {},
    syncSessionId: sessionA.id,
    syncStatus: 'cached',
    syncError: null,
    liveConnected: false,
    error: null,
  })

  // Opening a chat fetches its snapshot once; an idle chat is not polled.
  await useAppStore.getState().selectSession(sessionA.id)
  await flush()
  assert.deepEqual(subagentCalls, [sessionA.id], 'opening a chat fetches its subagent snapshot')
  assert.equal(polls().length, 0, 'an idle chat has no subagent poll')
  assert.ok(emit, 'selecting a chat must open its live stream')
  const live = emit as (event: Event) => void

  // Streamed state lands in the slice, never in the timeline.
  live(event(6, 'subagent_state', { run_id: 'run-1', subagent_id: 'child-1', subagent_status: 'running', subagent_name: 'Audit the renderer' }))
  let slice = useAppStore.getState().subagentsBySession[sessionA.id]
  assert.equal(slice?.['child-1']?.seq, 6, 'a streamed subagent_state is stored by subagent id')
  assert.equal(useAppStore.getState().snapshots[sessionA.id]!.events.some(value => value.type === 'subagent_state'), false, 'subagent_state never becomes a timeline event')
  live(event(4, 'subagent_state', { run_id: 'run-1', subagent_id: 'child-1', subagent_status: 'starting' }))
  assert.equal(useAppStore.getState().subagentsBySession[sessionA.id], slice, 'an older record for the same id leaves the slice reference untouched')

  // A running child keeps the 5 s poll; ticks fetch; a pending request is never overlapped.
  assert.equal(polls().length, 1, 'a running child is polled')
  live(event(7, 'turn_started', { run_id: 'run-1' }))
  assert.ok(useAppStore.getState().activeSessionIds.has(sessionA.id))
  assert.equal(polls().length, 1, 'its turn starting adds no second poll')
  polls()[0].tick()
  await flush()
  assert.equal(subagentCalls.length, 2, 'a poll tick fetches the snapshot')
  gate = new Promise<void>(resolve => { openGate = resolve })
  polls()[0].tick()
  polls()[0].tick()
  await flush()
  assert.equal(subagentCalls.length, 3, 'ticks while a request is pending do not start another')
  openGate()
  gate = null
  await flush()

  // Snapshot records merge by seq: newer wins, an older server record never regresses a streamed one.
  subagentRecords = [
    event(9, 'subagent_state', { run_id: 'run-1', subagent_id: 'child-1', subagent_status: 'completed' }),
    event(8, 'subagent_state', { run_id: 'run-1', subagent_id: 'child-2', subagent_status: 'running' }),
  ]
  polls()[0].tick()
  await flush()
  slice = useAppStore.getState().subagentsBySession[sessionA.id]
  assert.equal(slice?.['child-1']?.subagent_status, 'completed')
  assert.equal(slice?.['child-2']?.seq, 8)
  subagentRecords = [event(3, 'subagent_state', { run_id: 'run-1', subagent_id: 'child-1', subagent_status: 'running' })]
  polls()[0].tick()
  await flush()
  assert.equal(useAppStore.getState().subagentsBySession[sessionA.id], slice, 'a stale snapshot record keeps the newer state and the reference')

  // child-2 is still running when its turn ends: a background agent outlives its turn, so the poll stays.
  const callsBeforeEnd = subagentCalls.length
  live(event(10, 'turn_finished', { run_id: 'run-1' }))
  await flush()
  assert.equal(polls().length, 1, 'a running child keeps the poll after its turn ends')
  assert.equal(subagentCalls.length, callsBeforeEnd, 'the turn end alone does not fetch while the poll continues')

  // The tick that reports the last child finished stops the poll. Its closing fetch joins that tick's request,
  // which already carries the final statuses, so no second request goes out.
  subagentRecords = [event(9, 'subagent_state', { run_id: 'run-1', subagent_id: 'child-2', subagent_status: 'completed' })]
  polls()[0].tick()
  await flush()
  assert.equal(polls().length, 0, 'the poll stops once no child runs and the chat left the active set')
  assert.equal(subagentCalls.length, callsBeforeEnd + 1, 'the last tick is the final fetch')

  // A rewind drops the chat's records and refetches.
  subagentRecords = []
  const callsBeforeRewind = subagentCalls.length
  live(event(11, 'history_rewound', { from_seq: 6, through_seq: 10, to_run_id: 'run-0', removed_events: 5 }))
  await flush()
  assert.equal(subagentCalls.length, callsBeforeRewind + 1, 'history_rewound refetches the snapshot')
  assert.equal(useAppStore.getState().subagentsBySession[sessionA.id], undefined, 'history_rewound clears the rewound chat\'s records')

  // A turn with no child is not polled; its end fetches once, which also brings a child its events did not show.
  const callsBeforeQuietTurn = subagentCalls.length
  live(event(12, 'turn_started', { run_id: 'run-2' }))
  live(event(13, 'tool_started', { run_id: 'run-2', backend: 'claude', tool_id: 'bash-1', tool: { id: 'bash-1', name: 'Bash', input: { command: 'sleep 60' } } }))
  live(event(14, 'assistant_message', { run_id: 'run-2', text: 'still working' }))
  await flush()
  assert.equal(polls().length, 0, 'a turn without a child has no subagent poll')
  assert.equal(subagentCalls.length, callsBeforeQuietTurn, 'nor any subagent request while it runs')
  live(event(15, 'turn_finished', { run_id: 'run-2' }))
  await flush()
  assert.equal(subagentCalls.length, callsBeforeQuietTurn + 1, 'the turn end fetches once')
  assert.equal(polls().length, 0)

  // A Claude agent launched in the background: its Agent tool starts the poll during the turn, and the server's
  // state keeps it after the turn, until the agent finishes.
  live(event(16, 'turn_started', { run_id: 'run-3' }))
  assert.equal(polls().length, 0)
  live(event(17, 'tool_started', { run_id: 'run-3', backend: 'claude', tool_id: 'agent-1', tool: { id: 'agent-1', name: 'Agent', input: { description: 'Watch the build', run_in_background: true } } }))
  assert.equal(polls().length, 1, 'an Agent tool starts the poll while its turn runs')
  live(event(18, 'tool_finished', { run_id: 'run-3', backend: 'claude', tool_id: 'agent-1', output: 'Async agent launched' }))
  assert.equal(polls().length, 1, 'a background agent keeps running past its launch receipt')
  subagentRecords = [event(19, 'subagent_state', { run_id: 'run-3', subagent_id: 'task-1', subagent_tool_id: 'agent-1', subagent_status: 'running', backend: 'claude' })]
  polls()[0].tick()
  await flush()
  live(event(20, 'turn_finished', { run_id: 'run-3' }))
  await flush()
  assert.ok(!useAppStore.getState().activeSessionIds.has(sessionA.id), 'the turn ended')
  assert.equal(polls().length, 1, 'the server still reports the background agent running after its turn')
  subagentRecords = [event(21, 'subagent_state', { run_id: 'run-3', subagent_id: 'task-1', subagent_tool_id: 'agent-1', subagent_status: 'completed', backend: 'claude' })]
  polls()[0].tick()
  await flush()
  assert.equal(polls().length, 0, 'the poll stops when the background agent finishes')

  // An unchanged snapshot (the client hands back the copy it holds on a 304) writes nothing to the store.
  let writes = 0
  const unsubscribe = useAppStore.subscribe(() => { writes += 1 })
  await useAppStore.getState().refreshSubagents(sessionA.id)
  unsubscribe()
  assert.equal(writes, 0, 'nothing newer, no store write')

  // Switching chats stops the previous chat's poll and fetches the new chat once.
  live(event(22, 'subagent_state', { run_id: 'run-3', subagent_id: 'task-2', subagent_status: 'running', backend: 'claude' }))
  assert.equal(polls().length, 1)
  await useAppStore.getState().selectSession(sessionB.id)
  await flush()
  assert.equal(polls().length, 0, 'the poll follows the open chat; chat-b is idle')
  assert.equal(subagentCalls.at(-1), sessionB.id, 'opening the other chat fetches its snapshot')

  // A Codex collaborator: spawn_agent starts the poll, attaching keeps it, and the server's state ends it.
  const liveB = emit as unknown as (event: Event) => void
  const codexEvent = (seq: number, type: string, extra: Partial<Event> = {}): Event => ({ ...event(seq, type, { backend: 'codex', ...extra }), session_id: sessionB.id })
  liveB(codexEvent(6, 'turn_started', { run_id: 'run-b' }))
  assert.equal(polls().length, 0)
  liveB(codexEvent(7, 'tool_started', { run_id: 'run-b', tool_id: 'spawn-1', tool: { id: 'spawn-1', name: 'spawn_agent', input: { task_name: 'review_tests' } } }))
  assert.equal(polls().length, 1, 'spawn_agent starts the poll')
  liveB(codexEvent(8, 'tool_finished', { run_id: 'run-b', tool_id: 'spawn-1', output: '{"agent_id":"thread-9"}' }))
  assert.equal(polls().length, 1, 'an attached collaborator keeps the poll')
  subagentRecords = [codexEvent(9, 'subagent_state', { run_id: 'run-b', subagent_id: 'thread-9', subagent_tool_id: 'spawn-1', subagent_status: 'running' })]
  polls()[0].tick()
  await flush()
  liveB(codexEvent(10, 'turn_finished', { run_id: 'run-b' }))
  await flush()
  assert.equal(polls().length, 1, 'a collaborator outlives its turn')
  subagentRecords = [codexEvent(11, 'subagent_state', { run_id: 'run-b', subagent_id: 'thread-9', subagent_tool_id: 'spawn-1', subagent_status: 'completed' })]
  polls()[0].tick()
  await flush()
  assert.equal(polls().length, 0, 'and the poll ends with it')

  // A Cursor sub-agent: its `task` tool starts the poll, each step the server read from the CLI's transcript arrives
  // at the seq of the last chat event, and the sub-agent ends with its call.
  useAppStore.setState(state => ({ snapshots: { ...state.snapshots, [sessionB.id]: { ...state.snapshots[sessionB.id]!, session: { ...sessionB, backend: 'cursor' } } } }))
  const cursorEvent = (seq: number, type: string, extra: Partial<Event> = {}): Event => ({ ...event(seq, type, { run_id: 'run-c', ...extra }), session_id: sessionB.id })
  const cursorState = (seq: number, status: string, activity: string, extra: Partial<Event> = {}): Event => cursorEvent(seq, 'subagent_state', {
    backend: 'cursor', subagent_id: 'call-a', subagent_tool_id: 'call-a', subagent_status: status, subagent_activity: activity, ...extra,
  })
  liveB(cursorEvent(12, 'turn_started', { backend: 'cursor' }))
  assert.equal(polls().length, 0)
  liveB(cursorEvent(13, 'tool_started', { tool_id: 'call-a', tool: { id: 'call-a', name: 'task', input: { description: 'Scan the server' } } }))
  assert.equal(polls().length, 1, 'a Cursor task tool starts the poll')
  const starting = { subagent_kind: 'agent', subagent_log: [{ ts: timestamp, text: 'Starting Scan the server' }] }
  subagentRecords = [cursorState(13, 'running', 'Starting Scan the server', starting)]
  polls()[0].tick()
  await flush()
  // The CLI has created the sub-agent's store: its type and id are known, at the same seq and with the same activity.
  subagentRecords = [cursorState(13, 'running', 'Starting Scan the server', { ...starting, subagent_kind: 'generalPurpose', subagent_provider_ref: 'agent-a' })]
  polls()[0].tick()
  await flush()
  let cursorSlice = useAppStore.getState().subagentsBySession[sessionB.id]
  assert.equal(cursorSlice?.['call-a']?.subagent_kind, 'generalPurpose', 'a type learned at the same seq replaces the placeholder')
  assert.equal(cursorSlice?.['call-a']?.subagent_provider_ref, 'agent-a')
  const read = { ts: timestamp, text: 'Read: server/routes.py' }
  subagentRecords = [cursorState(13, 'running', 'Read: server/routes.py', { subagent_kind: 'generalPurpose', subagent_log: [read] })]
  polls()[0].tick()
  await flush()
  cursorSlice = useAppStore.getState().subagentsBySession[sessionB.id]
  assert.equal(cursorSlice?.['call-a']?.subagent_activity, 'Read: server/routes.py', 'a step at the same seq replaces the earlier one')
  // The same step again: the activity text is unchanged, the log is longer.
  subagentRecords = [cursorState(13, 'running', 'Read: server/routes.py', { subagent_kind: 'generalPurpose', subagent_log: [read, { ...read, ts: '2026-09-28T12:00:05.000Z' }] })]
  polls()[0].tick()
  await flush()
  cursorSlice = useAppStore.getState().subagentsBySession[sessionB.id]
  assert.equal(cursorSlice?.['call-a']?.subagent_log?.length, 2, 'a longer log with the same activity replaces the record')
  // An equal record, as new objects (another sub-agent's change resends the whole snapshot), writes nothing.
  subagentRecords = [structuredClone(cursorSlice!['call-a'])]
  polls()[0].tick()
  await flush()
  assert.equal(useAppStore.getState().subagentsBySession[sessionB.id], cursorSlice, 'the same record again leaves the slice reference untouched')
  // The call returns while the last state still says running: the tool event ends the sub-agent, and the closing
  // fetch brings its answer.
  subagentRecords = [cursorState(14, 'completed', 'Subagent completed', { subagent_summary: 'Found two routes.' })]
  const callsBeforeReturn = subagentCalls.length
  liveB(cursorEvent(14, 'tool_finished', { tool_id: 'call-a', tool: { id: 'call-a', name: 'task' }, exit_code: 0, output: '{"conversationSteps":[],"isBackground":false}' }))
  await flush()
  assert.equal(polls().length, 0, 'the poll stops when the task call has returned')
  assert.equal(subagentCalls.length, callsBeforeReturn + 1, 'with one closing fetch')
  cursorSlice = useAppStore.getState().subagentsBySession[sessionB.id]
  assert.equal(cursorSlice?.['call-a']?.subagent_summary, 'Found two routes.')

  // R8: subagentSnapshotMetaBySession tracks snapshot completeness & truncation floor,
  // stays write-free on identical snapshots, and resets cleanly on history_rewound.
  assert.deepEqual(useAppStore.getState().subagentSnapshotMetaBySession[sessionB.id], { complete: true, truncatedFloorSeq: null })
  subagentTotalCount = 70
  await useAppStore.getState().refreshSubagents(sessionB.id)
  assert.deepEqual(useAppStore.getState().subagentSnapshotMetaBySession[sessionB.id], { complete: false, truncatedFloorSeq: 14 })
  let truncWrites = 0
  const unsubTrunc = useAppStore.subscribe(() => { truncWrites += 1 })
  await useAppStore.getState().refreshSubagents(sessionB.id)
  unsubTrunc()
  assert.equal(truncWrites, 0, 'repeated identical truncated snapshot triggers zero store writes')
  subagentTotalCount = null
  subagentRecords = []
  liveB(cursorEvent(15, 'history_rewound'))
  await flush()
  assert.deepEqual(useAppStore.getState().subagentSnapshotMetaBySession[sessionB.id], { complete: true, truncatedFloorSeq: null })

  // Cold tail open fetches /subagents in parallel with fetchTimelineTail and commits
  // snapshots[sessionId], subagentsBySession[sessionId], and subagentSnapshotMetaBySession[sessionId]
  // atomically in the same store update (no post-mount strip growth).
  const sessionC = session('chat-c')
  const coldSubagent = { ...event(9, 'subagent_state', { run_id: 'run-cold', subagent_id: 'cold-1', subagent_status: 'completed' }), session_id: sessionC.id }
  subagentRecords = [coldSubagent]
  useAppStore.setState(state => ({ sessions: [...state.sessions, sessionC] }))
  const prevSessionPage = client.sessionPage
  let sessionPageStarted = false
  let subagentsStartedDuringPage = false
  const callsBeforeCold = subagentCalls.length
  client.sessionPage = async id => {
    if (id === sessionC.id) {
      sessionPageStarted = true
      await Promise.resolve()
      subagentsStartedDuringPage = subagentCalls.length > callsBeforeCold
      return page(sessionC)
    }
    return prevSessionPage(id)
  }
  let sawSnapshotWithoutMeta = false
  const unsubCold = useAppStore.subscribe(state => {
    if (state.snapshots[sessionC.id] && !state.subagentSnapshotMetaBySession[sessionC.id]) {
      sawSnapshotWithoutMeta = true
    }
  })
  try {
    await useAppStore.getState().selectSession(sessionC.id)
    await flush()
  } finally {
    unsubCold()
    client.sessionPage = prevSessionPage
  }
  assert.equal(sessionPageStarted, true, 'cold open fetches timeline tail')
  assert.equal(subagentsStartedDuringPage, true, 'cold open launches /subagents in parallel with fetchTimelineTail')
  assert.equal(sawSnapshotWithoutMeta, false, 'cold open commits snapshot and subagent metadata in the same store update')
  assert.equal(subagentCalls.length, callsBeforeCold + 1, 'cold open does not trigger a duplicate follow-up /subagents fetch')
  assert.equal(useAppStore.getState().subagentsBySession[sessionC.id]?.['cold-1']?.subagent_status, 'completed')
  assert.deepEqual(useAppStore.getState().subagentSnapshotMetaBySession[sessionC.id], { complete: true, truncatedFloorSeq: null })

  // Adopting a workspace on identity confirmation clears stale subagent state.
  const prevHealth = client.health
  const prevSessions = client.sessions
  const prevRuntime = client.runtime
  client.runtime = async () => ({ backends: [], active_backend: 'claude' } as unknown as Awaited<ReturnType<typeof client.runtime>>)
  client.sessions = async () => []
  try {
    useAppStore.setState(state => ({
      profiles: state.profiles.map(p => p.id === 'uninitialized' ? { ...p, serverIdentity: null, serverConfigured: true } : p),
      connected: false,
      connecting: false,
      selectedSessionId: null,
      subagentsBySession: { [sessionC.id]: { 'cold-1': coldSubagent } },
      subagentSnapshotMetaBySession: { [sessionC.id]: { complete: true, truncatedFloorSeq: null } },
    }))
    client.health = async () => ({ ok: true, server_identity: 'adopted-server-1', api_contract_version: 8, active: [] })
    await useAppStore.getState().reconnect()
    await flush()
    assert.equal(useAppStore.getState().profiles[0]?.serverIdentity, 'adopted-server-1', 'reconnect adopted the server identity')
    assert.deepEqual(useAppStore.getState().subagentsBySession, {}, 'adoptWorkspace clears subagentsBySession')
    assert.deepEqual(useAppStore.getState().subagentSnapshotMetaBySession, {}, 'adoptWorkspace clears subagentSnapshotMetaBySession')

    // Switching server profiles clears both subagentsBySession and subagentSnapshotMetaBySession.
    useAppStore.setState(state => ({
      profiles: [
        ...state.profiles,
        {
          id: 'profile-2', name: 'Second hub', serverURL: 'http://127.0.0.1:7851', serverIdentity: 'server-2', serverConfigured: true,
          credentialVersion: 1, createdAt: timestamp, updatedAt: timestamp,
          hasAccessToken: false, connectionState: 'cached', cachedUnreadCount: 0,
        },
      ],
      subagentsBySession: { [sessionC.id]: { 'cold-1': coldSubagent } },
      subagentSnapshotMetaBySession: { [sessionC.id]: { complete: true, truncatedFloorSeq: null } },
    }))
    const switched = await useAppStore.getState().switchServerProfile('profile-2')
    assert.equal(switched, true)
    assert.deepEqual(useAppStore.getState().subagentsBySession, {}, 'switchServerProfile clears subagentsBySession')
    assert.deepEqual(useAppStore.getState().subagentSnapshotMetaBySession, {}, 'switchServerProfile clears subagentSnapshotMetaBySession')
  } finally {
    client.health = prevHealth
    client.sessions = prevSessions
    client.runtime = prevRuntime
  }
} finally {
  globalThis.setInterval = originalSetInterval
  globalThis.clearInterval = originalClearInterval
}

console.log('subagent store regressions passed')
