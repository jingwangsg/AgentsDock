import assert from 'node:assert/strict'
import * as Notifications from 'expo-notifications'
import { AppState as NativeAppState } from 'react-native'
import { SNAPSHOT_CACHE_VERSION } from '../lib/history'
import type { AgentFile, Event, FilesPage, Health, Session, Snapshot, TimelinePage } from '../types'
import { client, useAppStore } from './useAppStore'

const timestamp = '2026-09-28T12:00:00.000Z'
const session = (id: string): Session => ({
  id,
  title: `Title ${id}`,
  backend: 'codex',
  archived: false,
  created_at: timestamp,
  updated_at: timestamp,
  latest_event_seq: 5,
  latest_agent_event_seq: 5,
  last_read_agent_event_seq: 5,
  manual_unread: false,
})
const sessionA = session('chat-a')
const sessionB = { ...session('chat-b'), backend: 'cursor' as const }
const event = (seq: number, type: string, extra: Partial<Event> = {}): Event => ({
  id: `event-${seq}`, seq, session_id: sessionA.id, type, ts: timestamp, ...extra,
})
const initialEvents = [
  event(1, 'turn_started', { run_id: 'run-1', prompt: 'First' }),
  event(2, 'turn_finished', { run_id: 'run-1', result_text: 'One' }),
  event(3, 'turn_started', { run_id: 'run-2', prompt: 'Second' }),
  event(4, 'assistant_text', { run_id: 'run-2', text: 'Two' }),
  event(5, 'turn_finished', { run_id: 'run-2', result_text: 'Two' }),
]
const snapshot = (value: Session): Snapshot => ({
  cacheVersion: SNAPSHOT_CACHE_VERSION,
  session: value,
  events: value.id === sessionA.id ? initialEvents : [],
  queuedTurns: [],
  files: [],
  filesTotal: 0,
  hasMore: false,
  total: value.id === sessionA.id ? 5 : 0,
  latestSeq: 5,
  nextBefore: null,
  semanticPaging: null,
  cachedAt: Date.now(),
})
const page = (value: Session): TimelinePage => ({
  session: value,
  events: value.id === sessionA.id ? initialEvents : [],
  queued_turns: [],
  has_more: false,
  before: null,
  next_before: null,
  total: value.id === sessionA.id ? 5 : 0,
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
let health: Health = { ok: true, server_identity: 'uninitialized', api_contract_version: 8, active: [] }

const appState = NativeAppState as typeof NativeAppState & { __emitAppState(state: string): void }
const notifications = Notifications as typeof Notifications & { __scheduledNotifications(): Array<{ title?: string; body?: string }> }
const originalSessionPage = client.sessionPage.bind(client)
const originalFiles = client.files.bind(client)
const originalStream = client.stream.bind(client)
const originalHealth = client.health.bind(client)
const originalSessions = client.sessions.bind(client)
let emit: ((event: Event) => void) | null = null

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
    syncSessionId: sessionA.id,
    syncStatus: 'cached',
    syncError: null,
    liveConnected: false,
    error: null,
  })
  await useAppStore.getState().selectSession(sessionA.id)
  assert.ok(emit, 'selecting a chat must open its live stream')
  const live = emit as (event: Event) => void

  // A history_rewound tombstone drops its closed range before it is appended.
  live(event(6, 'history_rewound', { from_seq: 3, through_seq: 5, to_run_id: 'run-2', removed_events: 3, provider_rewind: 'codex_fork' }))
  const rewound = useAppStore.getState().snapshots[sessionA.id]!
  assert.deepEqual(rewound.events.map(value => value.seq), [1, 2, 6], 'events inside [from_seq, through_seq] are pruned and the tombstone is kept')
  assert.equal(rewound.latestSeq, 6, 'the tombstone advances the known tail')
  assert.equal(rewound.total, 2, 'the server total shrinks by the removed events (live appends never adjust it)')

  // Notifications: one per finished turn, only for live terminal events.
  const scheduled = notifications.__scheduledNotifications()
  const before = scheduled.length
  appState.__emitAppState('background')
  live(event(7, 'assistant_text', { run_id: 'run-3', text: 'Streaming' }))
  assert.equal(scheduled.length, before, 'assistant text never notifies')
  live(event(8, 'turn_finished', { run_id: 'run-3', result_text: 'Three' }))
  live(event(8, 'turn_finished', { run_id: 'run-3', result_text: 'Three' }))
  live(event(9, 'turn_stopped', { run_id: 'run-3' }))
  assert.equal(scheduled.length, before + 1, 'redelivered or repeated terminals of one run notify once')
  assert.deepEqual(scheduled.at(-1), { title: sessionA.title, body: 'Response finished' })
  live(event(10, 'turn_finished', { run_id: 'import_x', result_text: 'Replayed', imported: true }))
  assert.equal(scheduled.length, before + 1, 'imported terminals are replayed history, not a finished turn')
  live(event(11, 'turn_finished', { run_id: 'run-4', result_text: 'Four' }))
  assert.equal(scheduled.length, before + 2, 'a different run notifies again')

  // A chat that is not on screen notifies when the health poll drops it from `active`.
  appState.__emitAppState('active')
  useAppStore.setState(state => ({ activeSessionIds: new Set([...state.activeSessionIds, sessionB.id]) }))
  health = { ...health, active: [] }
  await useAppStore.getState().refreshSessions()
  assert.equal(scheduled.length, before + 3, 'a background chat leaving the active set notifies once')
  assert.deepEqual(scheduled.at(-1), { title: sessionB.title, body: 'Cursor turn finished' })
  await useAppStore.getState().refreshSessions()
  assert.equal(scheduled.length, before + 3, 'an unchanged idle set does not notify again')

  // Job run chats other than the open one, archived or not, do not notify when the health poll drops
  // them from `active`, unless an emergency alert in one is still active.
  const run = { job_id: 'job-1', session_id: sessionA.id }
  const runChat: Session = { ...session('run-chat'), scheduled_job_run: run }
  const archivedRun: Session = { ...session('run-archived'), scheduled_job_run: run, archived: true }
  const alertRun: Session = { ...session('run-alert'), scheduled_job_run: run, emergency_alert: { id: 'alert-1', status: 'active', severity: 'critical', message: 'Disk full', raised_at: timestamp } }
  client.sessions = async () => [sessionA, sessionB, runChat, archivedRun, alertRun]
  useAppStore.setState(state => ({ activeSessionIds: new Set([...state.activeSessionIds, runChat.id, archivedRun.id, alertRun.id]) }))
  await useAppStore.getState().refreshSessions()
  assert.equal(scheduled.length, before + 4, 'of the job run chats, only the one with an active emergency alert notifies')
  assert.deepEqual(scheduled.at(-1), { title: alertRun.title, body: 'Response finished' })
  client.sessions = async () => [sessionA, sessionB]
  await useAppStore.getState().refreshSessions()

  // Editing an earlier turn seeds the composer with its text, attachments, and references and restores all on cancel.
  const attachment = (id: string): AgentFile => ({ id, session_id: sessionA.id, kind: 'upload', filename: `${id}.png`, size: 1, content_type: 'image/png', created_at: timestamp } as unknown as AgentFile)
  const previousChatRef = { session_id: sessionB.id, display_title_snapshot: 'Second chat', source_text_start: 0, source_text_end: 12, action: 'route' as const, grant_intent: true as const }
  const previousTeamRef = { kind: 'recipient' as const, recipient_kind: 'server' as const, team_id: 'team-1', target_id: 'node-1', display_name_snapshot: 'Studio', source_text_start: 13, source_text_end: 21, grant_intent: true as const }
  const turnChatRef = { session_id: sessionB.id, display_title_snapshot: 'Second chat', source_text_start: 0, source_text_end: 12, action: 'route' as const, grant_intent: true as const }
  const turnTeamRef = { kind: 'recipient' as const, recipient_kind: 'server' as const, team_id: 'team-1', target_id: 'node-2', display_name_snapshot: 'Mac', source_text_start: 13, source_text_end: 18, grant_intent: true as const }
  useAppStore.getState().setSessionDraft(sessionA.id, '@Second chat @@Studio half typed')
  useAppStore.setState({
    uploads: { [sessionA.id]: [attachment('shelf-file')] },
    chatReferencesBySession: { [sessionA.id]: [previousChatRef] },
    teamReferencesBySession: { [sessionA.id]: [previousTeamRef] },
  })
  useAppStore.getState().beginEditingTurn(
    sessionA.id, 'run-1', '@Second chat @@Mac First', undefined, [attachment('first-file')], [turnChatRef], [turnTeamRef],
  )
  assert.deepEqual(useAppStore.getState().editingTurn[sessionA.id], {
    runId: 'run-1',
    seq: undefined,
    previousDraft: '@Second chat @@Studio half typed',
    previousUploads: [attachment('shelf-file')],
    previousChatReferences: [previousChatRef],
    previousTeamReferences: [previousTeamRef],
  })
  assert.equal(useAppStore.getState().drafts[sessionA.id], '@Second chat @@Mac First')
  assert.deepEqual(useAppStore.getState().uploads[sessionA.id].map(value => value.id), ['first-file'], 'the edited message\'s attachments are back in the composer')
  assert.deepEqual(useAppStore.getState().chatReferencesBySession[sessionA.id], [turnChatRef], 'edited turn @Chat references load into the composer')
  assert.deepEqual(useAppStore.getState().teamReferencesBySession[sessionA.id], [turnTeamRef], 'edited turn @@Team references load into the composer')
  useAppStore.getState().cancelEditingTurn(sessionA.id)
  assert.equal(useAppStore.getState().editingTurn[sessionA.id], null)
  assert.equal(useAppStore.getState().drafts[sessionA.id], '@Second chat @@Studio half typed')
  assert.deepEqual(useAppStore.getState().uploads[sessionA.id].map(value => value.id), ['shelf-file'], 'cancel restores the previous attachments')
  assert.deepEqual(useAppStore.getState().chatReferencesBySession[sessionA.id], [previousChatRef], 'cancel restores previous @Chat references')
  assert.deepEqual(useAppStore.getState().teamReferencesBySession[sessionA.id], [previousTeamRef], 'cancel restores previous @@Team references')
  useAppStore.setState({ uploads: {}, chatReferencesBySession: {}, teamReferencesBySession: {} })

  // Rewind is refused without the capability, and does not touch the server.
  let rewindCalls = 0
  client.rewindSession = async () => { rewindCalls += 1; throw new Error('unexpected') }
  assert.equal(await useAppStore.getState().rewindSession(sessionA.id, 'run-1'), false)
  assert.match(useAppStore.getState().error ?? '', /Update AgentsServer/)
  assert.equal(rewindCalls, 0)

  // With the capability, a busy chat is refused; an idle chat prunes from the response.
  useAppStore.setState({
    health: { ...health, capabilities: { session_rewind_v1: { available: true, version: 1, supported_backends: ['codex'], checkpoint_restore: true } } },
    error: null,
  })
  useAppStore.setState(state => ({ activeSessionIds: new Set([...state.activeSessionIds, sessionA.id]) }))
  assert.equal(await useAppStore.getState().rewindSession(sessionA.id, 'run-1'), false)
  assert.match(useAppStore.getState().error ?? '', /Wait for the current turn/)
  assert.equal(rewindCalls, 0)
  useAppStore.setState(state => {
    const active = new Set(state.activeSessionIds)
    active.delete(sessionA.id)
    return { activeSessionIds: active, error: null }
  })
  let expectedLatestSeq = -1
  let resolveRewind!: (value: { ok: true; from_seq: number; through_seq: number; removed_events: number; provider_rewind: string; session: typeof sessionA }) => void
  client.rewindSession = async (_sessionId, _runId, latestSeq) => {
    rewindCalls += 1
    expectedLatestSeq = latestSeq
    return await new Promise(resolve => { resolveRewind = resolve })
  }
  useAppStore.getState().beginEditingTurn(sessionA.id, 'run-1', 'First edited')
  const pendingRewind = useAppStore.getState().rewindSession(sessionA.id, 'run-1')
  assert.equal(useAppStore.getState().rewindingSessionIds.has(sessionA.id), true, 'rewindingSessionIds tracks an in-flight rewind for UI busy feedback')
  useAppStore.getState().cancelEditingTurn(sessionA.id)
  assert.notEqual(useAppStore.getState().editingTurn[sessionA.id], null, 'cancelEditingTurn is ignored while rewind is in flight')
  assert.equal(await useAppStore.getState().rewindSession(sessionA.id, 'run-1'), false, 'duplicate rewind while in flight is rejected')
  assert.equal(rewindCalls, 1)
  resolveRewind({ ok: true, from_seq: 2, through_seq: 11, removed_events: 5, provider_rewind: 'codex_fork', session: sessionA })
  assert.equal(await pendingRewind, true)
  assert.equal(useAppStore.getState().rewindingSessionIds.has(sessionA.id), false, 'rewindingSessionIds clears once rewind finishes')
  assert.equal(rewindCalls, 1)
  assert.equal(expectedLatestSeq, 11, 'the guard is the highest event seq received for the chat')
  assert.deepEqual(useAppStore.getState().snapshots[sessionA.id]!.events.map(value => value.seq), [1], 'the response range is pruned locally')
  assert.equal(useAppStore.getState().editingTurn[sessionA.id], null, 'a successful rewind ends the edit')

  // Checkpoint restore reads the workspace revision, restores, then rewinds.
  const calls: string[] = []
  client.workspaceGitStatus = async () => { calls.push('status'); return { root: '/', branch: 'main', head: 'abc', revision: 'rev-1' } }
  client.restoreCheckpoint = async (_sessionId, runId, expectedRevision) => { calls.push(`restore:${runId}:${expectedRevision}`); return { root: '/', branch: 'main', head: 'def', revision: 'rev-2' } }
  client.rewindSession = async (_sessionId, runId) => { calls.push(`rewind:${runId}`); return { ok: true, from_seq: 2, through_seq: 2, removed_events: 0, provider_rewind: 'codex_reset', session: sessionA } }
  assert.equal(await useAppStore.getState().restoreCheckpoint(sessionA.id, 'run-1', undefined, [attachment('restored-file')]), true)
  assert.deepEqual(calls, ['status', 'restore:run-1:rev-1', 'rewind:run-1'])
  assert.deepEqual((useAppStore.getState().uploads[sessionA.id] ?? []).map(value => value.id), ['restored-file'], 'a restored message leaves its attachments in the composer')

  // Reload history prunes every removed batch locally.
  useAppStore.setState(state => ({ snapshots: { ...state.snapshots, [sessionA.id]: { ...state.snapshots[sessionA.id]!, events: initialEvents } } }))
  client.reloadHistory = async () => ({ removed: [{ from_seq: 2, through_seq: 2 }, { from_seq: 4, through_seq: 5 }], session: sessionA })
  assert.equal(await useAppStore.getState().reloadHistory(sessionA.id), true)
  assert.deepEqual(useAppStore.getState().snapshots[sessionA.id]!.events.map(value => value.seq), [1, 3], 'each removed range is pruned locally')

  // A rewind done elsewhere while this chat was not streaming arrives as a tombstone in the
  // catch-up page: the cached range it names leaves the snapshot instead of lingering as ghosts.
  useAppStore.setState(state => ({ snapshots: { ...state.snapshots, [sessionA.id]: {
    ...state.snapshots[sessionA.id]!, events: initialEvents, latestSeq: 5, total: 5, hasMore: false,
    files: [{ id: 'file-4', session_id: sessionA.id, filename: 'two.png', seq: 4 }], filesTotal: 1,
  } } }))
  client.sessionPage = async (sessionId, options) => sessionId === sessionA.id && (options as { after?: number } | undefined)?.after === 5
    ? { ...page(sessionA), events: [event(6, 'history_rewound', { from_seq: 3, through_seq: 5 }), event(7, 'turn_started', { run_id: 'run-3', prompt: 'Third' })], latest_seq: 7, total: 4 }
    : page(sessionId === sessionB.id ? sessionB : sessionA)
  await useAppStore.getState().selectSession(sessionB.id)
  await useAppStore.getState().selectSession(sessionA.id)
  assert.deepEqual(useAppStore.getState().snapshots[sessionA.id]!.events.map(value => value.seq), [1, 2, 6, 7], 'a tombstone fetched while catching up prunes the cached range')
  assert.deepEqual(useAppStore.getState().snapshots[sessionA.id]!.files, [], 'the artifact of a rewound turn leaves the file list')
  assert.equal(useAppStore.getState().snapshots[sessionA.id]!.hasMore, false, 'the pruned range is not mistaken for tail eviction')

  // A revision the catch-up page's tombstones do not reach means a rewind this cache never saw:
  // the window is rebuilt from the server tail instead of merged over rows that may be gone.
  let fullTailFetches = 0
  useAppStore.setState(state => ({ snapshots: { ...state.snapshots, [sessionA.id]: {
    ...state.snapshots[sessionA.id]!, events: initialEvents, latestSeq: 5, total: 5, hasMore: false, files: [], filesTotal: 0, historyRevision: 0,
  } } }))
  const rewoundSession = { ...sessionA, history_revision: 1 }
  const thirdTurn = event(7, 'turn_started', { run_id: 'run-3', prompt: 'Third' })
  client.sessionPage = async (sessionId, options) => {
    if (sessionId !== sessionA.id) return page(sessionB)
    if ((options as { tail?: boolean } | undefined)?.tail) {
      fullTailFetches += 1
      return { ...page(sessionA), session: rewoundSession, latest_seq: 7, total: 4, events: [
        initialEvents[0], initialEvents[1], event(6, 'history_rewound', { from_seq: 3, through_seq: 5, history_revision: 1 }), thirdTurn,
      ] }
    }
    // The delta that should have carried the tombstone arrives without it.
    return { ...page(sessionA), session: rewoundSession, latest_seq: 7, total: 4, events: [thirdTurn] }
  }
  await useAppStore.getState().selectSession(sessionB.id)
  await useAppStore.getState().selectSession(sessionA.id)
  assert.equal(fullTailFetches, 1, 'a history revision behind the server fetches the authoritative tail')
  assert.deepEqual(useAppStore.getState().snapshots[sessionA.id]!.events.map(value => value.seq), [1, 2, 6, 7], 'the cached window is rebuilt from the server')
  assert.equal(useAppStore.getState().snapshots[sessionA.id]!.historyRevision, 1, 'the snapshot records the revision it now matches')

  // Deleting the open chat opens the first chat the sidebar lists, never a job run chat.
  const doomed = session('doomed')
  const originalDelete = client.deleteSession.bind(client)
  client.deleteSession = async () => {}
  useAppStore.setState({ sessions: [runChat, doomed, sessionA, sessionB], selectedSessionId: doomed.id })
  await useAppStore.getState().deleteSession(doomed.id, useAppStore.getState().profileGeneration)
  assert.equal(useAppStore.getState().selectedSessionId, sessionA.id, 'deleting the open chat skips the job run chat')
  client.deleteSession = originalDelete

  console.log('store rewind and notification regressions passed')
} finally {
  appState.__emitAppState('background')
  client.sessionPage = originalSessionPage
  client.files = originalFiles
  client.stream = originalStream
  client.health = originalHealth
  client.sessions = originalSessions
  appState.__emitAppState('active')
}
