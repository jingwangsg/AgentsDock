import assert from 'node:assert/strict'
import AsyncStorage from '@react-native-async-storage/async-storage'
import NetInfo from '@react-native-community/netinfo'
import * as Notifications from 'expo-notifications'
import * as SecureStore from 'expo-secure-store'
import * as RustCore from 'agentsdock-rust-core'
import { AppState as NativeAppState } from 'react-native'
import { SNAPSHOT_CACHE_VERSION } from '../lib/history'
import {
  subscribeProviderRuntimeChanged,
  type ProfileProviderRuntimeNotification,
} from '../lib/provider-runtime-events'
import type { Event, Session, Snapshot, StoredProfileSettings, WorkspacePreferences } from '../types'

function deferred<T>(): { promise: Promise<T>; resolve(value: T): void } {
  let resolve: (value: T) => void = () => {}
  const promise = new Promise<T>(done => { resolve = done })
  return { promise, resolve }
}

function jsonResponse(value: unknown): Response {
  return new Response(JSON.stringify(value), {
    status: 200,
    headers: { 'Content-Type': 'application/json' },
  })
}

function nextTurn(): Promise<void> {
  return new Promise(resolve => setImmediate(resolve))
}

async function waitFor(condition: () => boolean, message: string): Promise<void> {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    if (condition()) return
    await new Promise(resolve => setTimeout(resolve, 5))
  }
  throw new Error(message)
}

interface RequestRecord {
  method: string
  pathname: string
}

class FakeWebSocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3
  static readonly instances: FakeWebSocket[] = []

  readonly url: string
  readyState = FakeWebSocket.CONNECTING
  onopen: (() => void) | null = null
  onmessage: ((event: { data: string }) => void) | null = null
  onclose: ((event: { code: number; reason: string }) => void) | null = null
  onerror: (() => void) | null = null

  constructor(url: string) {
    this.url = url
    FakeWebSocket.instances.push(this)
  }

  close(): void {
    if (this.readyState === FakeWebSocket.CLOSED) return
    this.readyState = FakeWebSocket.CLOSED
    this.onclose?.({ code: 1000, reason: '' })
  }

  emitMessage(event: unknown): void {
    this.onmessage?.({ data: JSON.stringify(event) })
  }
}

const timestamp = '2026-07-31T12:00:00.000Z'
const session: Session = {
  id: 'chat-1',
  title: 'Lifecycle regression',
  backend: 'claude',
  archived: false,
  created_at: timestamp,
  updated_at: timestamp,
  latest_event_seq: 5,
  latest_event_at: timestamp,
  latest_event_type: 'assistant_message',
  latest_agent_event_seq: 5,
  latest_agent_event_at: timestamp,
  latest_agent_event_type: 'assistant_message',
  last_read_agent_event_seq: 5,
  manual_unread: false,
}
const cachedEvent: Event = {
  seq: 5,
  id: 'event-5',
  session_id: session.id,
  type: 'assistant_message',
  ts: timestamp,
  text: 'Cached response',
}
const snapshot: Snapshot = {
  cacheVersion: SNAPSHOT_CACHE_VERSION,
  session,
  events: [cachedEvent],
  queuedTurns: [],
  files: [],
  filesTotal: 0,
  hasMore: false,
  total: 1,
  latestSeq: 5,
  nextBefore: null,
  semanticPaging: null,
  cachedAt: Date.now(),
}
const settings: StoredProfileSettings = {
  schemaVersion: 2,
  activeProfileId: 'profile-lifecycle',
  profiles: [{
    id: 'profile-lifecycle',
    name: 'Lifecycle',
    serverURL: 'https://lifecycle.example',
    serverIdentity: 'server-lifecycle',
    serverConfigured: true,
    credentialVersion: 1,
    createdAt: timestamp,
    updatedAt: timestamp,
  }],
  fontScale: 1,
}
const workspace: WorkspacePreferences = {
  selectedSessionId: session.id,
  folderOrder: [],
  collapsedFolders: [],
  drafts: {},
}

const appState = NativeAppState as typeof NativeAppState & { __emitAppState(state: string): void }
const originalFetch = globalThis.fetch
const originalWebSocket = globalThis.WebSocket
const originalSetInterval = globalThis.setInterval
const requests: RequestRecord[] = []
const firstHealthStarted = deferred<void>()
const firstHealthResponse = deferred<Response>()
let delayFirstHealth = true
let heldHealth: Promise<Response> | null = null
// The server's copy of the chat and the events it returns after the app's cursor.
let serverSession = session
let serverNewEvents: Event[] = []

try {
  await AsyncStorage.clear()
  ;(SecureStore as typeof SecureStore & { __resetSecureStore(): void }).__resetSecureStore()
  ;(Notifications as typeof Notifications & { __resetNotifications(): void }).__resetNotifications()
  appState.__emitAppState('active')

  const cache = await import('../storage/cache')
  await cache.prepareSnapshotCacheGeneration()
  await cache.saveProfileSettings(settings)
  await cache.saveProfileToken('profile-lifecycle', 1, 'token-lifecycle')
  await cache.saveCachedSessions('server-lifecycle', [session])
  await cache.saveWorkspacePreferences('server-lifecycle', workspace)
  await cache.saveSnapshot('server-lifecycle', snapshot)

  globalThis.setInterval = (() => 1) as unknown as typeof setInterval
  globalThis.WebSocket = FakeWebSocket as unknown as typeof WebSocket
  globalThis.fetch = (async (input, init) => {
    const rawURL = typeof input === 'string'
      ? input
      : input instanceof URL
        ? input.toString()
        : input.url
    const url = new URL(rawURL)
    const method = init?.method ?? 'GET'
    requests.push({ method, pathname: url.pathname })

    if (url.pathname === '/api/health') {
      if (delayFirstHealth) {
        delayFirstHealth = false
        firstHealthStarted.resolve(undefined)
        return firstHealthResponse.promise
      }
      if (heldHealth) return heldHealth
      return jsonResponse({
        ok: true,
        server_identity: 'server-lifecycle',
        server_version: 'test-lifecycle',
        api_contract_version: 9,
        capabilities: { session_summary_events_v1: { available: true } },
        active_sessions: [],
      })
    }
    if (url.pathname === '/api/sessions') return jsonResponse({ sessions: [serverSession] })
    if (url.pathname === '/api/runtime/catalog') return jsonResponse({ backends: { claude: { available: true }, cursor: { available: true } } })
    if (url.pathname === '/api/jobs') return jsonResponse({ jobs: [] })
    if (url.pathname === `/api/sessions/${session.id}`) {
      return jsonResponse({
        session: serverSession,
        events: serverNewEvents,
        queued_turns: [],
        events_omitted_before: 0,
        events_omitted_after: 0,
        latest_seq: serverSession.latest_event_seq,
        event_count: 1,
      })
    }
    if (url.pathname === `/api/sessions/${session.id}/files`) {
      return jsonResponse({ files: [], total: 0, offset: 0, limit: 60, has_more: false })
    }
    if (url.pathname === `/api/sessions/${session.id}/read`) {
      serverSession = { ...serverSession, last_read_agent_event_seq: serverSession.latest_agent_event_seq }
      return jsonResponse({ session: serverSession })
    }
    if (url.pathname === `/api/sessions/${session.id}/turns` && method === 'POST') {
      return jsonResponse({
        queued: true,
        queued_id: 'q_follow_up',
        session: serverSession,
        event: {
          seq: (serverSession.latest_event_seq ?? 0) + 1,
          id: 'evt-queued-follow-up',
          session_id: session.id,
          type: 'turn_queued',
          queued_id: 'q_follow_up',
          prompt: 'go on',
          ts: timestamp,
        },
      })
    }
    return new Response(JSON.stringify({ detail: `Unhandled test endpoint: ${url.pathname}` }), { status: 404 })
  }) as typeof fetch

  const { useAppStore } = await import('./useAppStore')
  const initialization = useAppStore.getState().initialize()
  await firstHealthStarted.promise
  appState.__emitAppState('background')
  firstHealthResponse.resolve(jsonResponse({
    ok: true,
    server_identity: 'server-lifecycle',
    server_version: 'test-lifecycle',
    api_contract_version: 9,
    active_sessions: [],
  }))
  await initialization
  await nextTurn()

  assert.deepEqual(
    requests.map(request => request.pathname),
    ['/api/health'],
    'backgrounding during health must stop launch before sessions, jobs, runtime, timeline, files, or streams start',
  )
  assert.equal(FakeWebSocket.instances.length, 0)
  assert.equal(useAppStore.getState().connecting, false)
  assert.equal(useAppStore.getState().connected, false)
  assert.equal(useAppStore.getState().liveConnected, false)

  appState.__emitAppState('active')
  await waitFor(
    () => FakeWebSocket.instances.some(ws => ws.url.includes('/sessions/chat-1/events'))
      && requests.filter(request => request.pathname === `/api/sessions/${session.id}`).length === 1
      && requests.filter(request => request.pathname === `/api/sessions/${session.id}/files`).length === 1,
    'foreground reconciliation did not reach one timeline, files, and stream request',
  )
  await nextTurn()
  await nextTurn()

  assert.equal(requests.filter(request => request.pathname === '/api/health').length, 2)
  assert.equal(requests.filter(request => request.pathname === '/api/sessions').length, 1)
  assert.equal(requests.filter(request => request.pathname === '/api/runtime/catalog').length, 1)
  assert.equal(requests.filter(request => request.pathname === '/api/jobs').length, 1)
  assert.equal(requests.filter(request => request.pathname === `/api/sessions/${session.id}`).length, 1)
  assert.equal(requests.filter(request => request.pathname === `/api/sessions/${session.id}/files`).length, 1)
  const timelineSockets = () => FakeWebSocket.instances.filter(ws => ws.url.includes('/sessions/chat-1/events'))
  assert.equal(timelineSockets().length, 1, 'foreground recovery must create one selected-session stream')
  assert.equal(
    requests.filter(request => request.pathname === `/api/sessions/${session.id}/read`).length,
    0,
    'an already-read session must not send a redundant read receipt during reconciliation',
  )

  const socket = timelineSockets()[0]
  const sessionsBeforeTrace = useAppStore.getState().sessions
  const profilesBeforeTrace = useAppStore.getState().profiles
  socket.emitMessage({
    seq: 6,
    id: 'reasoning-6',
    session_id: session.id,
    type: 'reasoning_summary',
    ts: timestamp,
    text: 'Inspecting lifecycle state',
  })
  socket.emitMessage({
    seq: 7,
    id: 'tool-7',
    session_id: session.id,
    type: 'tool_finished',
    ts: timestamp,
    text: 'Inspection complete',
  })
  await waitFor(() => useAppStore.getState().snapshots[session.id]?.latestSeq === 7, 'a quiet trace must publish without a following message')
  assert.strictEqual(useAppStore.getState().sessions, sessionsBeforeTrace, 'passive trace packets must preserve session-list identity')
  assert.strictEqual(useAppStore.getState().profiles, profilesBeforeTrace, 'passive trace packets must preserve profile-list identity')
  assert.deepEqual(
    useAppStore.getState().snapshots[session.id]?.events.slice(-2).map(event => event.id),
    ['reasoning-6', 'tool-7'],
    'passive trace packets must still append to the selected timeline',
  )

  const runtimeNotifications: ProfileProviderRuntimeNotification[] = []
  const unsubscribeRuntime = subscribeProviderRuntimeChanged(notification => {
    runtimeNotifications.push(notification)
  })
  const snapshotBeforeRuntime = useAppStore.getState().snapshots[session.id]
  socket.emitMessage({
    type: 'provider_runtime_changed',
    session_id: session.id,
    backend: 'claude',
    runtime: 'context_usage',
    ephemeral: true,
    usage_generation: 7,
  })
  assert.equal(runtimeNotifications.length, 1, 'the selected stream must forward Claude runtime invalidations')
  assert.equal(runtimeNotifications[0]?.profileId, settings.activeProfileId, 'runtime invalidations must retain their profile fence')
  assert.equal(runtimeNotifications[0]?.profileGeneration, useAppStore.getState().profileGeneration, 'runtime invalidations must retain their profile-generation fence')
  assert.strictEqual(
    useAppStore.getState().snapshots[session.id],
    snapshotBeforeRuntime,
    'ephemeral runtime invalidations must not mutate the timeline snapshot',
  )

  const requestsBeforeExplicitMarkRead = requests.length
  const sessionsBeforeExplicitMarkRead = useAppStore.getState().sessions
  await useAppStore.getState().markRead(session.id)
  assert.equal(requests.length, requestsBeforeExplicitMarkRead)
  assert.strictEqual(useAppStore.getState().sessions, sessionsBeforeExplicitMarkRead)

  appState.__emitAppState('background')
  socket.emitMessage({
    type: 'provider_runtime_changed',
    session_id: session.id,
    backend: 'claude',
    runtime: 'context_usage',
    ephemeral: true,
    usage_generation: 8,
  })
  assert.equal(runtimeNotifications.length, 1, 'a stopped stale stream must not publish runtime invalidations')
  unsubscribeRuntime()

  // Returning with a chat open that moved on while the app was away: its timeline catches up and its stream
  // restarts while the server's health is still on its way. Through a hub each read of a remote is a round trip
  // of its own, and the timeline waits for none of them.
  const requestCount = (pathname: string) => requests.filter(request => request.pathname === pathname).length
  const timelinePath = `/api/sessions/${session.id}`
  const readReceiptPath = `/api/sessions/${session.id}/read`
  serverSession = { ...session, latest_event_seq: 8, latest_agent_event_seq: 8 }
  serverNewEvents = [{ seq: 8, id: 'event-8', session_id: session.id, type: 'assistant_message', ts: timestamp, text: 'Written while away' }]
  const timelineRequestsBeforeReturn = requestCount(timelinePath)
  const chatListRequestsBeforeReturn = requestCount('/api/sessions')
  const streamsBeforeReturn = timelineSockets().length
  const foregroundHealthResponse = deferred<Response>()
  heldHealth = foregroundHealthResponse.promise
  appState.__emitAppState('active')
  await waitFor(() => timelineSockets().length === streamsBeforeReturn + 1, 'the open chat must catch up before the server health arrives')
  assert.equal(useAppStore.getState().snapshots[session.id]?.events.at(-1)?.id, 'event-8')
  assert.equal(requestCount(timelinePath), timelineRequestsBeforeReturn + 1, 'the catch-up is one read from the cached cursor')
  assert.equal(requestCount('/api/sessions'), chatListRequestsBeforeReturn, 'the chat list still waits for the health')
  // The chat list is computed without this receipt: sent first, the list would bring the old read marker back.
  assert.equal(requestCount(readReceiptPath), 0, 'the read receipt must wait for the chat list')
  heldHealth = null
  foregroundHealthResponse.resolve(jsonResponse({
    ok: true,
    server_identity: 'server-lifecycle',
    server_version: 'test-lifecycle',
    api_contract_version: 9,
    capabilities: { session_summary_events_v1: { available: true } },
    active_sessions: [],
  }))
  await waitFor(() => requestCount(readReceiptPath) === 1, 'the read receipt must follow the chat list')
  await nextTurn()
  await nextTurn()
  assert.equal(requestCount('/api/sessions'), chatListRequestsBeforeReturn + 1)
  assert.equal(requestCount(timelinePath), timelineRequestsBeforeReturn + 1, 'the chat list arriving afterwards must not read the timeline again')
  assert.equal(useAppStore.getState().sessions.find(value => value.id === session.id)?.last_read_agent_event_seq, 8, 'the open chat ends read')

  const summaries = FakeWebSocket.instances.filter(ws => ws.url.includes('/session-summaries/events')).at(-1)!
  const running = {
    ...serverSession,
    backend: 'cursor' as const,
    latest_event_type: 'turn_started',
    latest_event_seq: 9,
    latest_agent_event_type: 'turn_finished',
    latest_agent_event_seq: 8,
  }
  summaries.emitMessage({ type: 'session_summary', session: running })
  assert.ok(useAppStore.getState().activeSessionIds.has(session.id))
  const notices = (Notifications as typeof Notifications & { __scheduledNotifications(): { body?: string }[] }).__scheduledNotifications()
  const priorMidTurn = notices.length
  // Mid-turn metadata pushes (e.g. markRead while tools/await are running before any assistant_text)
  // still carry the previous turn's latest_agent_event_type='turn_finished'; neither legacy nor Rust
  // summaries may drop the active session or emit a premature completion notice.
  summaries.emitMessage({
    type: 'session_summary',
    session: { ...running, latest_event_type: 'tool_started', latest_event_seq: 10, last_read_agent_event_seq: 8 },
  })
  assert.equal(useAppStore.getState().activeSessionIds.has(session.id), true, 'mid-turn legacy summary during tool_started must keep the chat active')
  assert.equal(notices.length, priorMidTurn, 'mid-turn legacy summary must not emit a turn-finished notification')
  // Even if activeSessionIds missed turn_started, an explicit running=true summary heals it, and a stale running=false summary cannot undo it.
  useAppStore.setState({ activeSessionIds: new Set() })
  summaries.emitMessage({
    type: 'session_summary',
    session: { ...running, running: true, latest_event_type: 'tool_started', latest_event_seq: 11, last_read_agent_event_seq: 8 },
  })
  assert.equal(useAppStore.getState().activeSessionIds.has(session.id), true, 'mid-turn running=true summary must restore active state')
  summaries.emitMessage({
    type: 'session_summary',
    session: { ...running, running: false, latest_event_type: 'turn_finished', latest_event_seq: 8, latest_agent_event_seq: 8 },
  })
  assert.equal(useAppStore.getState().activeSessionIds.has(session.id), true, 'stale summary older than observed latest_event_seq must not clear active state')
  useAppStore.setState({ onScreenSessionId: session.id })
  let suspendTransportCalls = 0
  ;(RustCore as typeof RustCore & { __setRustCoreMock(h: { suspendTransport: () => Promise<number> }): void }).__setRustCoreMock({
    suspendTransport: async () => { suspendTransportCalls += 1; return 1 },
  })
  appState.__emitAppState('background')
  assert.equal(suspendTransportCalls, 1, 'backgrounding must suspend pooled Rust QUIC transport')
  assert.equal(timelineSockets().at(-1)?.readyState, FakeWebSocket.CLOSED)
  assert.notEqual(summaries.readyState, FakeWebSocket.CLOSED, 'Home keeps the running chat’s summary subscription')
  const prior = notices.length
  const finished = { ...running, running: false, latest_event_type: 'turn_finished', latest_agent_event_type: 'turn_finished', latest_event_seq: 12, latest_agent_event_seq: 12 }
  summaries.emitMessage({ type: 'session_summary', session: { ...finished, id: 'unrelated' } })
  assert.equal(notices.length, prior)
  summaries.emitMessage({ type: 'session_summary', session: finished })
  summaries.emitMessage({ type: 'session_summary', session: finished })
  assert.equal(notices.length, prior + 1)
  assert.equal(notices.at(-1)?.body, 'Cursor turn finished')
  assert.equal(summaries.readyState, FakeWebSocket.CLOSED, 'the final notice closes the summary subscription')

  // Returning active: syncSelectedSession and sendPrompt also heal activeSessionIds from non-stale `session.running === true`,
  // while rejecting a stale `running: true` from an older seq.
  serverSession = {
    ...running,
    backend: 'claude',
    running: true,
    latest_event_type: 'tool_started',
    latest_event_seq: 13,
    latest_agent_event_type: 'turn_finished',
    latest_agent_event_seq: 12,
  }
  serverNewEvents = [{ seq: 13, id: 'event-13', session_id: session.id, type: 'tool_started', ts: timestamp }]
  appState.__emitAppState('active')
  await waitFor(() => FakeWebSocket.instances.filter(ws => ws.url.includes('/session-summaries/events')).at(-1) !== summaries, 'summary stream should reconnect on foreground')
  useAppStore.setState({ activeSessionIds: new Set() })
  await useAppStore.getState().syncSelectedSession('manual')
  assert.equal(useAppStore.getState().activeSessionIds.has(session.id), true, 'syncSelectedSession must heal activeSessionIds when page.session.running is true')

  useAppStore.setState(state => ({
    activeSessionIds: new Set(),
    drafts: { ...state.drafts, [session.id]: 'go on' },
  }))
  assert.equal(
    await useAppStore.getState().sendPrompt(false, useAppStore.getState().profileGeneration, session.id),
    true,
    `sendPrompt failed: error=${useAppStore.getState().error} connected=${useAppStore.getState().connected} selected=${useAppStore.getState().selectedSessionId}`,
  )
  assert.equal(useAppStore.getState().activeSessionIds.has(session.id), true, 'queued sendPrompt must heal activeSessionIds when response.session.running is true')

  // Stale running=true from an older event cursor must not resurrect a stopped turn.
  serverSession = { ...serverSession, running: true, latest_event_seq: 10 }
  serverNewEvents = []
  useAppStore.setState({ activeSessionIds: new Set() })
  await useAppStore.getState().syncSelectedSession('manual')
  assert.equal(useAppStore.getState().activeSessionIds.has(session.id), false, 'stale page.session.running must not resurrect an idle chat')

  const network = NetInfo as typeof NetInfo & { __emit(state: { type: string; isConnected: boolean; details: null }): void }
  const healthCount = () => requests.filter(request => request.pathname === '/api/health').length
  network.__emit({ type: 'none', isConnected: false, details: null })
  heldHealth = Promise.resolve(new Response('Unavailable', { status: 502 }))
  await useAppStore.getState().reconnect()
  assert.equal(useAppStore.getState().connected, false)
  const offlineCount = healthCount()
  heldHealth = null
  network.__emit({ type: 'wifi', isConnected: true, details: null })
  network.__emit({ type: 'wifi', isConnected: true, details: null })
  await waitFor(() => useAppStore.getState().connected, 'network return must wake the pending retry without waiting for its deadline')
  await nextTurn()
  assert.equal(healthCount(), offlineCount + 1)

  heldHealth = Promise.resolve(new Response('Unavailable', { status: 503 }))
  await useAppStore.getState().reconnect()
  appState.__emitAppState('background')
  const backgroundCount = healthCount()
  heldHealth = null
  network.__emit({ type: 'cellular', isConnected: true, details: null })
  await nextTurn()
  assert.equal(healthCount(), backgroundCount, 'a network change in background cannot start health checks')
  appState.__emitAppState('active')
  await waitFor(() => useAppStore.getState().connected, 'foreground return must recover immediately')
  assert.equal(healthCount(), backgroundCount + 1)

  console.log('store lifecycle, runtime invalidation, passive trace, and read-receipt regressions passed')
} finally {
  appState.__emitAppState('background')
  globalThis.fetch = originalFetch
  globalThis.WebSocket = originalWebSocket
  globalThis.setInterval = originalSetInterval
}
