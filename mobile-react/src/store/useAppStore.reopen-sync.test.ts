import assert from 'node:assert/strict'
import { createServer, type IncomingMessage, type ServerResponse } from 'node:http'
import AsyncStorage from '@react-native-async-storage/async-storage'
import * as SecureStore from 'expo-secure-store'
import * as Notifications from 'expo-notifications'
import { AppState as NativeAppState } from 'react-native'
import { SNAPSHOT_CACHE_VERSION } from '../lib/history'
import { summarizeTraceCounts } from '../lib/trace-detail'
import type { Event, Session, Snapshot, StoredProfileSettings, Surface } from '../types'

// Covers every reopen-sync path:
// 1. Re-selecting an already-open live chat (including returning from a surface) never drops its WS or flashes Syncing.
// 2. Switching across up to 4 recent foreground chats (A->B->C->D->A) keeps healthy streams warm, delivers live events
//    while parked without marking off-screen chats read, and promotes them synchronously at 0 ms with zero Syncing frames.
// 3. Evicting beyond 4 chats closes the LRU warm stream; reopening a cached evicted chat launches WS and HTTP delta in
//    parallel, skips duplicate WS catchup already applied by HTTP, and preserves newer WS queue state.
// 4. Dropped parked streams evict cleanly without background retry or disturbing the selected chat; backgrounding stops all streams.
// 5. Servers advertising api_contract_version >= 9 without semantic paging (Rust server) are cached as non-semantic after
//    the first probe (1 request instead of 2 on subsequent cold opens) and preserve historyRevision on cold opens.

const timestamp = '2026-12-09T00:00:00.000Z'

interface RecordedRequest {
  method: string
  pathname: string
  query: URLSearchParams
}

class ControlledWebSocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3
  static instances: ControlledWebSocket[] = []
  static autoOpenDelayMs = 0

  readyState = ControlledWebSocket.CONNECTING
  onopen: (() => void) | null = null
  onmessage: ((event: { data: string }) => void) | null = null
  onclose: ((event: { code: number; reason: string }) => void) | null = null
  onerror: (() => void) | null = null
  closed = false
  private openTimer: ReturnType<typeof setTimeout> | null = null

  constructor(public readonly url: string, public readonly protocols?: string[]) {
    ControlledWebSocket.instances.push(this)
    const delay = ControlledWebSocket.autoOpenDelayMs
    if (delay >= 0) {
      this.openTimer = setTimeout(() => {
        this.openTimer = null
        if (this.closed || this.readyState !== ControlledWebSocket.CONNECTING) return
        this.readyState = ControlledWebSocket.OPEN
        this.onopen?.()
      }, delay)
      ;(this.openTimer as { unref?: () => void }).unref?.()
    }
  }

  emitOpen(): void {
    if (this.closed || this.readyState === ControlledWebSocket.OPEN) return
    if (this.openTimer) { clearTimeout(this.openTimer); this.openTimer = null }
    this.readyState = ControlledWebSocket.OPEN
    this.onopen?.()
  }

  emitMessage(payload: unknown): void {
    if (this.closed || this.readyState !== ControlledWebSocket.OPEN) return
    this.onmessage?.({ data: JSON.stringify(payload) })
  }

  emitDrop(code = 1006, reason = 'dropped'): void {
    if (this.closed) return
    if (this.openTimer) { clearTimeout(this.openTimer); this.openTimer = null }
    this.closed = true
    this.readyState = ControlledWebSocket.CLOSED
    this.onclose?.({ code, reason })
  }

  close(): void {
    if (this.openTimer) { clearTimeout(this.openTimer); this.openTimer = null }
    this.closed = true
    this.readyState = ControlledWebSocket.CLOSED
  }
}

const sessionOf = (id: string, latest = 5, extra: Partial<Session> = {}): Session => ({
  id,
  title: id,
  backend: 'cursor',
  archived: false,
  created_at: timestamp,
  updated_at: timestamp,
  latest_event_seq: latest,
  latest_event_at: timestamp,
  latest_agent_event_seq: latest,
  last_read_agent_event_seq: latest,
  manual_unread: false,
  ...extra,
})

const eventOf = (sessionId: string, seq: number, text = `msg ${seq}`): Event => ({
  id: `${sessionId}-ev-${seq}`,
  seq,
  session_id: sessionId,
  type: 'assistant_text',
  text,
  ts: timestamp,
})

const requests: RecordedRequest[] = []
const sessionsById = new Map<string, Session>([
  ['chat-1', sessionOf('chat-1', 5)],
  ['chat-2', sessionOf('chat-2', 5)],
  ['chat-3', sessionOf('chat-3', 5)],
  ['chat-4', sessionOf('chat-4', 5)],
  ['chat-5', sessionOf('chat-5', 5)],
  ['chat-rewound', sessionOf('chat-rewound', 40, { history_revision: 2 })],
  ['chat-cold-2', sessionOf('chat-cold-2', 30)],
])
let pageDelayMs = 0
let advertiseRustNative = false
let advertiseSummaryEvents = false
let toolRunAfter: number | null = null
let holdSessionPage: { sessionId: string; tailOnly?: boolean; release: () => void; promise: Promise<void> } | null = null
let holdSessionsList: { release: () => void; promise: Promise<void> } | null = null
let pageQueuedTurnsOverride: Record<string, Array<{ queued_id: string; prompt: string; file_ids: string[]; created_at: string; position: number }>> = {}

const server = createServer((req: IncomingMessage, res: ServerResponse) => {
  const url = new URL(req.url ?? '/', 'http://127.0.0.1')
  const pathname = url.pathname.replace(/^\/api\/remote\/[^/]+/, '') || '/'
  requests.push({ method: req.method ?? 'GET', pathname, query: url.searchParams })
  const send = (status: number, body: unknown) => {
    const json = JSON.stringify(body)
    res.writeHead(status, { 'Content-Type': 'application/json', 'Content-Length': String(Buffer.byteLength(json)) })
    res.end(json)
  }
  if (req.headers['x-zenithdock-token'] !== 'tok-reopen' && req.headers['x-agentsdock-token'] !== 'tok-reopen') {
    return send(401, { detail: 'unauthorized' })
  }
  if (pathname === '/api/health') {
    // Rust server wire contract: api_contract_version 28 (>= 9) without page_mode=semantic support.
    return send(200, {
      ok: true,
      server_identity: advertiseRustNative ? 'srv-reopen-rust' : 'srv-reopen',
      server_instance_id: 'inst-reopen-1',
      api_contract_version: 28,
      active: [],
      capabilities: {
        websocket_auth_v1: { available: true },
        ...(advertiseSummaryEvents ? { session_summary_events_v1: { available: true } } : {}),
        ...(advertiseRustNative ? { rust_native_v2: { available: true, version: 1 }, skeleton_events_v1: { available: true } } : {}),
      },
    })
  }
  if (pathname === '/api/sessions') {
    const snap = [...sessionsById.values()]
    if (holdSessionsList) {
      const gate = holdSessionsList
      void gate.promise.then(() => send(200, { sessions: snap }))
      return
    }
    return send(200, { sessions: snap })
  }
  if (pathname === '/api/sessions/chat-rust-cold/fork' && req.method === 'POST') {
    const fork = sessionOf('chat-fork', 5)
    sessionsById.set(fork.id, fork)
    return send(200, { session: fork })
  }
  if (pathname === '/api/sessions/chat-rust-cold/order' && req.method === 'POST') {
    const sessions = [...sessionsById.values()]
    return void holdSessionsList!.promise.then(() => send(200, { sessions }))
  }
  if (pathname === '/api/runtime/catalog') return send(200, { backends: { cursor: { available: true } } })
  if (pathname === '/api/jobs') return send(200, { jobs: [] })
  const filesMatch = /^\/api\/sessions\/([^/]+)\/files$/.exec(pathname)
  if (filesMatch) return send(200, { files: [], total: 0, offset: 0, limit: 60, has_more: false })
  const subagentsMatch = /^\/api\/sessions\/([^/]+)\/subagents$/.exec(pathname)
  if (subagentsMatch) {
    return send(200, { session_id: decodeURIComponent(subagentsMatch[1]), subagents: [], count: 0, active_count: 0, latest_seq: null })
  }
  const readMatch = /^\/api\/sessions\/([^/]+)\/read$/.exec(pathname)
  if (readMatch && req.method === 'POST') {
    const id = decodeURIComponent(readMatch[1])
    const sess = sessionsById.get(id)!
    const updated = { ...sess, last_read_agent_event_seq: sess.latest_agent_event_seq, manual_unread: false }
    sessionsById.set(id, updated)
    return send(200, { session: updated })
  }
  const pageMatch = /^\/api\/sessions\/([^/]+)$/.exec(pathname)
  if (pageMatch && req.method === 'GET') {
    const id = decodeURIComponent(pageMatch[1])
    const sess = sessionsById.get(id)
    if (!sess) return send(404, { detail: 'not found' })
    const latest = sess.latest_event_seq ?? 5
    const after = Number(url.searchParams.get('after') ?? 0)
    const limit = Number(url.searchParams.get('limit') ?? 240)
    const isTail = url.searchParams.get('tail') !== 'false' && after <= 0
    // Emulate Rust server: ignores page_mode=semantic and omits semantic_item_count.
    const progress = id === 'chat-rust-cold' ? toolRunAfter : null
    const until = Math.min(latest, Number(url.searchParams.get('before') ?? Infinity) - 1,
      url.searchParams.get('compact') === 'true' && progress != null ? progress : latest)
    const allSeqs = Array.from({ length: until }, (_, idx) => idx + 1)
    const selected = isTail
      ? allSeqs.slice(-limit)
      : allSeqs.filter(seq => seq > after).slice(0, limit)
    const answer = () => send(200, {
      session: sess,
      events: selected.map(seq => progress != null && seq > progress
        ? { ...eventOf(id, seq), type: 'tool_finished', run_id: 'busy', tool_id: `t${seq}` }
        : eventOf(id, seq)),
      queued_turns: pageQueuedTurnsOverride[id] ?? [],
      events_omitted_before: isTail ? Math.max(0, until - selected.length) : 0,
      events_omitted_after: isTail ? 0 : Math.max(0, allSeqs.filter(seq => seq > after).length - selected.length),
      latest_seq: latest,
      event_count: latest,
    })
    if (holdSessionPage && holdSessionPage.sessionId === id && (!holdSessionPage.tailOnly || isTail)) {
      void holdSessionPage.promise.then(answer)
      return
    }
    if (pageDelayMs > 0) {
      const t = setTimeout(answer, pageDelayMs)
      ;(t as { unref?: () => void }).unref?.()
      return
    }
    return answer()
  }
  return send(404, { detail: `unhandled ${url.pathname}` })
})

async function waitFor(condition: () => boolean, message: string, timeoutMs = 5_000): Promise<void> {
  for (const started = Date.now(); Date.now() - started < timeoutMs;) {
    if (condition()) return
    await new Promise(resolve => setTimeout(resolve, 10))
  }
  throw new Error(message)
}

const timelineSocketsFor = (sessionId: string) => ControlledWebSocket.instances.filter(
  ws => ws.url.includes(`/api/sessions/${encodeURIComponent(sessionId)}/events`),
)

const originalSetInterval = globalThis.setInterval
const originalWebSocket = globalThis.WebSocket

try {
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve))
  const address = server.address()
  assert(address && typeof address === 'object')
  const serverURL = `http://127.0.0.1:${address.port}`
  ;(globalThis as { expo?: { uuidv4: () => string } }).expo = { uuidv4: () => crypto.randomUUID() }
  await AsyncStorage.clear()
  ;(SecureStore as typeof SecureStore & { __resetSecureStore(): void }).__resetSecureStore()
  ;(Notifications as typeof Notifications & { __resetNotifications(): void }).__resetNotifications()
  const appState = NativeAppState as typeof NativeAppState & { __emitAppState(state: string): void }
  appState.__emitAppState('active')

  const settings: StoredProfileSettings = {
    schemaVersion: 2,
    activeProfileId: 'remote-oci',
    profiles: [{
      id: 'remote-oci',
      name: 'oci_posttrain_512g',
      serverURL,
      serverIdentity: 'srv-reopen',
      serverConfigured: true,
      credentialVersion: 1,
      createdAt: timestamp,
      updatedAt: timestamp,
    }],
    fontScale: 1,
    appearance: 'dark',
  }
  const cache = await import('../storage/cache')
  await cache.prepareSnapshotCacheGeneration()
  await cache.saveProfileSettings(settings)
  await cache.saveProfileToken('remote-oci', 1, 'tok-reopen')
  await cache.saveCachedSessions('srv-reopen', [...sessionsById.values()])
  await cache.saveWorkspacePreferences('srv-reopen', {
    selectedSessionId: 'chat-1',
    folderOrder: ['General'],
    collapsedFolders: [],
    drafts: {},
  })
  // Pre-seed chats 1..5 in local cache so they simulate previously opened chats.
  for (const id of ['chat-1', 'chat-2', 'chat-3', 'chat-4', 'chat-5']) {
    const snap: Snapshot = {
      cacheVersion: SNAPSHOT_CACHE_VERSION,
      session: sessionsById.get(id)!,
      events: [1, 2, 3, 4, 5].map(seq => eventOf(id, seq)),
      queuedTurns: [],
      files: [],
      filesTotal: 0,
      hasMore: false,
      total: 5,
      latestSeq: 5,
      nextBefore: null,
      semanticPaging: false,
      historyRevision: 0,
      cachedAt: Date.now(),
    }
    await cache.saveSnapshot('srv-reopen', snap)
  }

  globalThis.setInterval = (() => 1) as unknown as typeof setInterval
  globalThis.WebSocket = ControlledWebSocket as unknown as typeof WebSocket

  const { useAppStore } = await import('./useAppStore')
  await useAppStore.getState().initialize()
  await waitFor(
    () => useAppStore.getState().connected
      && useAppStore.getState().selectedSessionId === 'chat-1'
      && useAppStore.getState().syncStatus === 'live',
    'initial chat-1 did not become live',
  )

  // ── Scenario 1: Re-selecting already-open live chat (including returning from a surface) ──
  const observedStatuses: string[] = []
  const unsubscribeStatus = useAppStore.subscribe(state => {
    observedStatuses.push(`${state.syncSessionId}:${state.syncStatus}`)
  })
  const surface: Surface = {
    id: 'term-1', kind: 'terminal', name: 'Shell', folder: 'General', sort_order: 0, created_at: timestamp, updated_at: timestamp,
  }
  useAppStore.setState({ surfaces: [surface], selectedSurfaceId: 'term-1' })
  const reqCountBeforeReselect = requests.length
  const wsCountBeforeReselect = ControlledWebSocket.instances.length
  observedStatuses.length = 0
  await useAppStore.getState().selectSession('chat-1')
  assert.equal(useAppStore.getState().selectedSurfaceId, null, 're-selecting chat leaves surface')
  assert.equal(useAppStore.getState().syncStatus, 'live')
  assert.ok(!observedStatuses.some(entry => entry.endsWith(':syncing')), 're-selecting already-live chat must never flash Syncing')
  assert.equal(requests.length, reqCountBeforeReselect, 're-selecting already-live chat makes zero HTTP requests')
  assert.equal(ControlledWebSocket.instances.length, wsCountBeforeReselect, 're-selecting already-live chat opens zero WebSockets')

  // ── Scenario 2: Open chats 2, 3, 4 then cycle back A->B->C->D with ZERO Syncing and ZERO WS reconnects ──
  for (const id of ['chat-2', 'chat-3', 'chat-4']) {
    await useAppStore.getState().selectSession(id)
    await waitFor(() => useAppStore.getState().selectedSessionId === id && useAppStore.getState().syncStatus === 'live', `${id} did not become live`)
  }
  assert.equal(timelineSocketsFor('chat-1').filter(ws => !ws.closed).length, 1, 'chat-1 stream stays warm across 4 recent chats')
  assert.equal(timelineSocketsFor('chat-2').filter(ws => !ws.closed).length, 1, 'chat-2 stream stays warm')
  assert.equal(timelineSocketsFor('chat-3').filter(ws => !ws.closed).length, 1, 'chat-3 stream stays warm')
  assert.equal(timelineSocketsFor('chat-4').filter(ws => !ws.closed).length, 1, 'chat-4 stream is active')

  // Deliver a live event on parked chat-1 while viewing chat-4: must update chat-1 without marking it read or evicting chat-4.
  const chat1Socket = timelineSocketsFor('chat-1').at(-1)!
  const readsBeforeParkedEvent = requests.filter(r => r.pathname === '/api/sessions/chat-1/read').length
  sessionsById.set('chat-1', sessionOf('chat-1', 6, { latest_agent_event_seq: 6, last_read_agent_event_seq: 5 }))
  chat1Socket.emitMessage(eventOf('chat-1', 6, 'arrived while parked'))
  assert.equal(useAppStore.getState().snapshots['chat-1']?.events.at(-1)?.text, 'arrived while parked')
  assert.ok(useAppStore.getState().snapshots['chat-4'], 'parked chat event must not evict selected chat-4')
  assert.equal(
    requests.filter(r => r.pathname === '/api/sessions/chat-1/read').length,
    readsBeforeParkedEvent,
    'parked chat must not send read receipts while off screen',
  )

  // Now cycle back through chat-1 -> chat-2 -> chat-3 -> chat-4 with artificial 150ms server page latency:
  // every single switch must become `live` synchronously with ZERO `syncing` frames and ZERO new WebSockets!
  pageDelayMs = 150
  const wsBeforeWarmCycle = ControlledWebSocket.instances.length
  observedStatuses.length = 0
  for (const id of ['chat-1', 'chat-2', 'chat-3', 'chat-4']) {
    const selectionPromise = useAppStore.getState().selectSession(id)
    assert.equal(useAppStore.getState().selectedSessionId, id)
    assert.equal(useAppStore.getState().syncStatus, 'live', `reopening warm ${id} must be live synchronously on frame 1`)
    assert.equal(useAppStore.getState().liveConnected, true, `reopening warm ${id} must keep liveConnected true`)
    await selectionPromise
    assert.equal(useAppStore.getState().syncStatus, 'live', `reopening warm ${id} stays live after silent reconcile`)
  }
  assert.ok(
    !observedStatuses.some(entry => entry.endsWith(':syncing')),
    `reopening recently-opened chats must never flash Syncing (observed: ${observedStatuses.join(', ')})`,
  )
  assert.equal(ControlledWebSocket.instances.length, wsBeforeWarmCycle, 'cycling among 4 warm chats opens zero new WebSockets')
  pageDelayMs = 0

  // ── Scenario 3: 5th chat evicts LRU warm stream (chat-1), and reopening chat-1 runs WS + HTTP in parallel ──
  await useAppStore.getState().selectSession('chat-5')
  await waitFor(() => useAppStore.getState().selectedSessionId === 'chat-5' && useAppStore.getState().syncStatus === 'live', 'chat-5 did not become live')
  assert.equal(chat1Socket.closed, true, 'opening a 5th chat evicts the LRU parked stream (chat-1)')
  const openTimelineSockets = ControlledWebSocket.instances.filter(ws => ws.url.includes('/api/sessions/') && !ws.closed)
  assert.equal(openTimelineSockets.length, 4, 'total open foreground timeline streams stays capped at 4')

  // Hold chat-1's HTTP delta page and verify its WebSocket opens IN PARALLEL BEFORE HTTP resolves,
  // transitions UI to `live` immediately on WS open, and preserves newer WS queue state when slower HTTP arrives!
  let releaseChat1Page!: () => void
  holdSessionPage = {
    sessionId: 'chat-1',
    promise: new Promise<void>(resolve => { releaseChat1Page = resolve }),
    release: () => releaseChat1Page(),
  }
  pageQueuedTurnsOverride['chat-1'] = [{ queued_id: 'q-stale', prompt: 'stale from http', file_ids: [], created_at: timestamp, position: 0 }]
  sessionsById.set('chat-1', sessionOf('chat-1', 6))
  const chat1WsBefore = timelineSocketsFor('chat-1').length
  const reopenPromise = useAppStore.getState().selectSession('chat-1')
  await waitFor(
    () => timelineSocketsFor('chat-1').length === chat1WsBefore + 1 && useAppStore.getState().syncStatus === 'live',
    'cached chat reopen must connect WebSocket in parallel before HTTP sessionPage finishes',
  )
  // Deliver a newer seq=7 queue_removed event over WS BEFORE the slower seq=6 HTTP page resolves.
  const parallelChat1Socket = timelineSocketsFor('chat-1').at(-1)!
  parallelChat1Socket.emitMessage({
    id: 'chat-1-ev-7', seq: 7, session_id: 'chat-1', type: 'turn_queued', queued_id: 'q-live', prompt: 'live queue', ts: timestamp,
  })
  assert.deepEqual(
    useAppStore.getState().snapshots['chat-1']?.queuedTurns.map(turn => turn.queued_id),
    ['q-live'],
  )
  // Release the slower HTTP page (latest_seq=6 with stale q-stale) — must NOT overwrite seq=7 queue state!
  holdSessionPage.release()
  holdSessionPage = null
  await reopenPromise
  delete pageQueuedTurnsOverride['chat-1']
  // Advance server-side latest_event_seq to match the live seq=7 event already delivered over WS.
  sessionsById.set('chat-1', sessionOf('chat-1', 7))
  assert.equal(useAppStore.getState().syncStatus, 'live')
  assert.deepEqual(
    useAppStore.getState().snapshots['chat-1']?.queuedTurns.map(turn => turn.queued_id),
    ['q-live'],
    'slower parallel HTTP delta must not roll back newer WS queuedTurns',
  )
  // Replay of seq=6 after HTTP reconciled through seq=6 must not duplicate or trigger extra refreshes.
  const eventsBeforeDup = useAppStore.getState().snapshots['chat-1']!.events
  parallelChat1Socket.emitMessage(eventOf('chat-1', 6, 'duplicate catchup'))
  assert.strictEqual(useAppStore.getState().snapshots['chat-1']!.events, eventsBeforeDup, 'lagging WS catchup <= reconciledThrough is ignored')

  // ── Scenario 4: Dropped parked stream evicts without disturbing active chat; backgrounding stops all streams ──
  const parkedChat5Socket = timelineSocketsFor('chat-5').at(-1)!
  assert.equal(parkedChat5Socket.closed, false)
  parkedChat5Socket.emitDrop(1006, 'idle drop')
  assert.equal(useAppStore.getState().selectedSessionId, 'chat-1')
  assert.equal(useAppStore.getState().syncStatus, 'live', 'a dropped parked stream must not disturb selected chat live status')
  assert.equal(useAppStore.getState().liveConnected, true)

  appState.__emitAppState('background')
  const stillOpenInBackground = ControlledWebSocket.instances.filter(ws => ws.url.includes('/api/sessions/') && !ws.closed)
  assert.equal(stillOpenInBackground.length, 0, 'backgrounding must close every selected and warm timeline stream')
  appState.__emitAppState('active')
  await waitFor(() => useAppStore.getState().syncStatus === 'live', 'returning to foreground restores live stream')

  // ── Scenario 5: Rust server (api_contract_version 28, no semantic paging) caches non-semantic + preserves historyRevision ──
  const markCold1 = requests.length
  await useAppStore.getState().selectSession('chat-rewound')
  await waitFor(() => useAppStore.getState().selectedSessionId === 'chat-rewound' && useAppStore.getState().syncStatus === 'live', 'chat-rewound did not load')
  const cold1Reqs = requests.slice(markCold1).filter(r => r.pathname === '/api/sessions/chat-rewound')
  assert.equal(cold1Reqs.length, 2, 'first cold open probes semantic once then falls back to legacy tail')
  assert.equal(cold1Reqs[0]?.query.get('page_mode'), 'semantic')
  assert.equal(cold1Reqs[1]?.query.get('page_mode'), null)
  assert.equal(useAppStore.getState().snapshots['chat-rewound']?.historyRevision, 2, 'cold non-semantic open must record session.history_revision')

  const markCold2 = requests.length
  await useAppStore.getState().selectSession('chat-cold-2')
  await waitFor(() => useAppStore.getState().selectedSessionId === 'chat-cold-2' && useAppStore.getState().syncStatus === 'live', 'chat-cold-2 did not load')
  const cold2Reqs = requests.slice(markCold2).filter(r => r.pathname === '/api/sessions/chat-cold-2')
  assert.equal(cold2Reqs.length, 1, 'subsequent cold opens skip semantic probe once server is known non-semantic')
  assert.equal(cold2Reqs[0]?.query.get('page_mode'), null)
  assert.equal(cold2Reqs[0]?.query.get('limit'), '60', 'legacy cold tail uses compact 60-event mobile page limit')

  // Background (clears warm streams) then return and reopen chat-rewound: must use delta (after=40), NOT full tail!
  appState.__emitAppState('background')
  appState.__emitAppState('active')
  await waitFor(() => useAppStore.getState().syncStatus === 'live', 'foreground recovery after background')
  const markReopenRewound = requests.length
  await useAppStore.getState().selectSession('chat-rewound')
  await waitFor(() => useAppStore.getState().selectedSessionId === 'chat-rewound' && useAppStore.getState().syncStatus === 'live', 'chat-rewound reopen')
  const reopenRewoundReqs = requests.slice(markReopenRewound).filter(r => r.pathname === '/api/sessions/chat-rewound')
  assert.equal(reopenRewoundReqs.length, 1, 'reopening previously opened rewound chat uses a single delta request')
  assert.equal(reopenRewoundReqs[0]?.query.get('after'), '40', 'recorded historyRevision prevents false knownRewind full-tail refetch')

  // ── Scenario 6: Stale cached chat with moderate lag (> 8, <= TAIL_LIMIT) waits for one-shot HTTP delta ──
  // Evict chat-2 from warm streams via background/foreground cycle, then advance server chat-2 by 120 events.
  appState.__emitAppState('background')
  appState.__emitAppState('active')
  await waitFor(() => useAppStore.getState().syncStatus === 'live', 'foreground recovery before stale chat-2 test')
  const staleChat2 = sessionOf('chat-2', 125)
  sessionsById.set('chat-2', staleChat2)
  useAppStore.setState(state => ({
    sessions: state.sessions.map(item => item.id === 'chat-2' ? staleChat2 : item),
  }))
  let releaseChat2Page!: () => void
  holdSessionPage = {
    sessionId: 'chat-2',
    promise: new Promise<void>(resolve => { releaseChat2Page = resolve }),
    release: () => releaseChat2Page(),
  }
  const chat2WsBefore = timelineSocketsFor('chat-2').length
  const chat2ObservedSeqs: Array<number | undefined> = []
  let lastChat2Snap = useAppStore.getState().snapshots['chat-2']
  const unsubChat2 = useAppStore.subscribe(state => {
    if (state.snapshots['chat-2'] !== lastChat2Snap) {
      lastChat2Snap = state.snapshots['chat-2']
      chat2ObservedSeqs.push(lastChat2Snap?.latestSeq)
    }
  })
  const staleSelectPromise = useAppStore.getState().selectSession('chat-2')
  await waitFor(
    () => requests.some(r => r.pathname === '/api/sessions/chat-2' && r.query.get('after') === '5'),
    'stale chat-2 must issue HTTP delta request',
  )
  assert.equal(
    timelineSocketsFor('chat-2').length,
    chat2WsBefore,
    'stale cached chat with catchup backlog must NOT open WS at old cursor before HTTP delta resolves',
  )
  holdSessionPage.release()
  holdSessionPage = null
  await staleSelectPromise
  unsubChat2()
  assert.deepEqual(
    chat2ObservedSeqs,
    [5, 125],
    `stale cached chat must paint cache (5) then jump straight to 125 with zero intermediate ticks (got ${JSON.stringify(chat2ObservedSeqs)})`,
  )
  assert.equal(useAppStore.getState().snapshots['chat-2']?.latestSeq, 125)
  assert.equal(
    new URL(timelineSocketsFor('chat-2').at(-1)!.url).searchParams.get('after'),
    '125',
    'WS opens at reconciled latest seq after one-shot HTTP delta',
  )

  // ── Scenario 7: Stale session metadata causing a surprise WS catchup burst buffers past 8 events ──
  // Keep chat-3 cached at seq=5 with stale session metadata latest_event_seq=5, while server actually has seq=60.
  appState.__emitAppState('background')
  appState.__emitAppState('active')
  await waitFor(() => useAppStore.getState().syncStatus === 'live', 'foreground recovery before burst test')
  const staleMetaChat3 = sessionOf('chat-3', 5)
  sessionsById.set('chat-3', sessionOf('chat-3', 60))
  useAppStore.setState(state => ({
    sessions: state.sessions.map(item => item.id === 'chat-3' ? staleMetaChat3 : item),
  }))
  let releaseChat3Page!: () => void
  holdSessionPage = {
    sessionId: 'chat-3',
    promise: new Promise<void>(resolve => { releaseChat3Page = resolve }),
    release: () => releaseChat3Page(),
  }
  const chat3WsBefore = timelineSocketsFor('chat-3').length
  let chat3SnapshotUpdatesDuringBurst = 0
  let lastChat3Snap = useAppStore.getState().snapshots['chat-3']
  const unsubChat3 = useAppStore.subscribe(state => {
    if (state.snapshots['chat-3'] !== lastChat3Snap) {
      lastChat3Snap = state.snapshots['chat-3']
      chat3SnapshotUpdatesDuringBurst += 1
    }
  })
  const burstSelectPromise = useAppStore.getState().selectSession('chat-3')
  await waitFor(
    () => timelineSocketsFor('chat-3').length === chat3WsBefore + 1 && useAppStore.getState().syncStatus === 'live',
    'chat-3 with stale zero-lag metadata starts parallel WS',
  )
  const burstSocket = timelineSocketsFor('chat-3').at(-1)!
  for (let seq = 6; seq <= 62; seq += 1) {
    burstSocket.emitMessage(eventOf('chat-3', seq, `catchup ${seq}`))
  }
  assert.ok(
    chat3SnapshotUpdatesDuringBurst <= 9,
    `surprise WS catchup burst must buffer past live budget instead of committing 57 renders (got ${chat3SnapshotUpdatesDuringBurst})`,
  )
  holdSessionPage.release()
  holdSessionPage = null
  await burstSelectPromise
  unsubChat3()
  assert.equal(
    useAppStore.getState().snapshots['chat-3']?.latestSeq,
    62,
    'buffered WS events newer than HTTP page (seq 61..62) are folded into the single HTTP reconcile commit',
  )

  // A transport retry is independent of selection. A stalled socket can also
  // deliver a whole backlog without ever reporting a disconnect.
  let cursor = 62
  const currentChat = () => useAppStore.getState().snapshots['chat-3']!
  const currentSocket = () => timelineSocketsFor('chat-3').at(-1)!
  for (const run_id of ['retry', 'stalled']) {
    if (run_id === 'retry') {
      burstSocket.emitDrop()
      await waitFor(() => currentSocket() !== burstSocket && currentSocket().readyState === ControlledWebSocket.OPEN, 'timeline did not retry')
      assert.equal(new URL(currentSocket().url).searchParams.get('after'), String(cursor))
    }
    const socket = currentSocket()
    const published: number[] = []
    const unwatch = useAppStore.subscribe((state, previous) => {
      if (state.snapshots['chat-3']?.events !== previous.snapshots['chat-3']?.events) published.push(currentChat().latestSeq!)
    })
    for (let i = 0; i < 425; i++) {
      if (i % 95 === 0) socket.emitMessage({ ...eventOf('chat-3', ++cursor), type: 'reasoning_summary', run_id })
      if (run_id === 'stalled' && i % 50 === 0) {
        socket.emitMessage({ ...eventOf('chat-3', ++cursor), type: 'task_notification', backend: 'cursor', run_id, text: undefined })
      }
      for (const type of ['tool_started', 'tool_finished']) {
        socket.emitMessage({ ...eventOf('chat-3', ++cursor), type, tool_id: `call-${i}`, run_id })
      }
    }
    if (run_id === 'retry') socket.emitMessage(eventOf('chat-3', ++cursor, 'latest progress'))
    await waitFor(() => currentChat().latestSeq === cursor, `${run_id}: the last event was never published`)
    unwatch()
    assert.equal(published.length, 1, `${run_id}: one burst must not render ${published.length} intermediate timelines`)
    const trace = currentChat().events.filter(event => event.run_id === run_id)
    assert.ok(!trace.some(event => event.type === 'task_notification'), 'background receipts must not evict conversation history')
    const counts = summarizeTraceCounts(trace, trace)
    assert.equal(counts.toolCount, 425, 'the bounded window must account for earlier tool pairs')
    assert.equal(counts.summaryCount, 5)
    assert.equal(currentChat().events.at(-1)?.text, run_id === 'retry' ? 'latest progress' : `msg ${cursor}`)
    socket.emitMessage(eventOf('chat-3', ++cursor, 'new live reply'))
    assert.equal(currentChat().events.at(-1)?.text, 'new live reply')
    sessionsById.set('chat-3', sessionOf('chat-3', cursor))
  }

  // Replaying one Markdown layout per paragraph blocks navigation even when
  // there are no tool calls. A trailing tool must not hide the last unread text.
  for (const run_id of ['paragraphs', 'mixed']) {
    const socket = currentSocket()
    const published: number[] = []
    const unwatch = useAppStore.subscribe((state, previous) => {
      if (state.snapshots['chat-3']?.events !== previous.snapshots['chat-3']?.events) published.push(currentChat().latestSeq!)
    })
    const paragraphs = Array.from({ length: 64 }, (_, i) => `progress ${i}`)
    for (const text of paragraphs) {
      socket.emitMessage({ ...eventOf('chat-3', ++cursor, text), run_id })
      if (run_id === 'mixed') socket.emitMessage({ ...eventOf('chat-3', ++cursor), type: 'tool_finished', run_id })
    }
    await waitFor(() => currentChat().latestSeq === cursor, `${run_id} never reached the last event`)
    unwatch()
    assert.ok(published.length <= 2, `${run_id}: expected at most the first and last render, got ${published.length}`)
    const received = currentChat().events.filter(ev => ev.run_id === run_id && ev.type === 'assistant_text')
    assert.deepEqual(received.map(ev => ev.text), paragraphs)
    const summary = useAppStore.getState().sessions.find(s => s.id === 'chat-3')!
    assert.equal(summary.latest_agent_event_seq, received.at(-1)!.seq)
    assert.equal(summary.latest_event_type, 'assistant_text')
  }
  const socket = currentSocket()
  socket.emitMessage(eventOf('chat-3', ++cursor, 'first progress'))
  socket.emitMessage(eventOf('chat-3', ++cursor, 'more progress'))
  socket.emitMessage({ ...eventOf('chat-3', ++cursor, 'streaming'), delta: true })
  assert.equal(currentChat().events.at(-1)?.text, 'streaming', 'native text deltas must remain immediate')
  socket.emitMessage(eventOf('chat-3', ++cursor, 'last progress'))
  socket.emitMessage({ ...eventOf('chat-3', ++cursor), type: 'turn_stopped' })
  assert.equal(currentChat().events.at(-1)?.type, 'turn_stopped')
  assert.equal(currentChat().events.at(-2)?.text, 'last progress')
  assert.equal(useAppStore.getState().sessions.find(s => s.id === 'chat-3')?.latest_agent_event_seq, cursor - 1)

  // The rest of a much larger backlog is still on the wire. Get the
  // authoritative latest page without waiting to receive the missing packets.
  const slowSocket = currentSocket()
  const target = cursor + 8000
  useAppStore.setState({ activeSessionIds: new Set(['chat-3']) })
  sessionsById.set('chat-3', sessionOf('chat-3', target, { running: false, latest_event_type: 'turn_finished' }))
  const beforeBacklog = requests.length
  for (let i = 0; i < 1500; i++) {
    slowSocket.emitMessage({ ...eventOf('chat-3', ++cursor), type: 'tool_finished', run_id: 'far-behind' })
  }
  await waitFor(() => currentChat().latestSeq === target && currentSocket().readyState === ControlledWebSocket.OPEN, 'stalled stream never jumped to latest')
  const catchUpReads = requests.slice(beforeBacklog).filter(r => r.pathname === '/api/sessions/chat-3')
  assert.equal(catchUpReads.length, 1, 'fast-forward needs one bounded read, not every intervening page')
  assert.equal(catchUpReads[0]?.query.get('tail'), 'true')
  assert.equal(slowSocket.closed, true)
  assert.equal(new URL(currentSocket().url).searchParams.get('after'), String(target))
  assert.ok(!useAppStore.getState().activeSessionIds.has('chat-3'), 'a turn that ended during replay must not keep showing Working')
  currentSocket().emitMessage(eventOf('chat-3', target + 1, 'follow-up'))
  assert.equal(currentChat().events.at(-1)?.text, 'follow-up')

  // An ordinary HTTP refresh can overtake a pending batch on the same stream.
  const liveSocket = currentSocket()
  liveSocket.emitMessage({ ...eventOf('chat-3', target + 2, 'stale'), type: 'tool_started' })
  sessionsById.set('chat-3', sessionOf('chat-3', target + 3))
  await useAppStore.getState().syncSelectedSession('server-ahead')
  assert.equal(currentSocket(), liveSocket, 'a small delta must not reconnect the live stream')
  liveSocket.emitMessage(eventOf('chat-3', target + 4))
  assert.equal(currentChat().events.find(event => event.seq === target + 2)?.text, `msg ${target + 2}`)
  assert.equal(currentChat().latestSeq, target + 4)

  // At 0.2 MiB/s the socket delivered ~48 events every 157 ms. The silence
  // between packets isn't the end of the replay.
  const chunkedSocket = currentSocket()
  const chunkedTarget = target + 2400
  sessionsById.set('chat-3', sessionOf('chat-3', chunkedTarget))
  const paints: number[] = []
  let releaseLatest!: () => void
  holdSessionPage = { sessionId: 'chat-3', promise: new Promise(resolve => { releaseLatest = resolve }), release: () => releaseLatest() }
  const stopWatching = useAppStore.subscribe((state, previous) => {
    if (state.snapshots['chat-3']?.events !== previous.snapshots['chat-3']?.events) paints.push(currentChat().latestSeq!)
  })
  for (let chunk = 0; chunk < 8; chunk++) {
    for (let i = 0; i < 48; i++) {
      chunkedSocket.emitMessage({ ...eventOf('chat-3', target + 5 + chunk * 48 + i), type: 'tool_finished', run_id: 'chunked' })
    }
    await new Promise(resolve => setTimeout(resolve, 157))
  }
  holdSessionPage.release()
  holdSessionPage = null
  await waitFor(() => currentChat().latestSeq === chunkedTarget, 'chunked replay never reached the latest page')
  stopWatching()
  assert.deepEqual(paints, [chunkedTarget], 'packet gaps must not expose intermediate tool counts')

  // A parked socket can still be open but thousands of packets behind.
  // A successful HTTP jump must also unblock the very next live message.
  await waitFor(() => currentSocket().readyState === ControlledWebSocket.OPEN, 'chunked stream did not reopen')
  const parked = currentSocket()
  await useAppStore.getState().selectSession('chat-4')
  assert.equal(parked.closed, false)
  const promotedTarget = chunkedTarget + 4023
  sessionsById.set('chat-3', sessionOf('chat-3', promotedTarget, { running: true }))
  await useAppStore.getState().selectSession('chat-3')
  assert.equal(currentChat().latestSeq, promotedTarget)
  assert.ok(parked.closed, 'promoted stream still has to drain 2,000 old tool calls')
  assert.equal(new URL(currentSocket().url).searchParams.get('after'), String(promotedTarget))
  await waitFor(() => currentSocket().readyState === ControlledWebSocket.OPEN, 'fast-forwarded stream did not open')
  currentSocket().emitMessage(eventOf('chat-3', promotedTarget + 1, 'immediate follow-up'))
  assert.equal(currentChat().events.at(-1)?.text, 'immediate follow-up')

  // ── Scenario 8: Fresh Rust server (`rust_native_v2`) skips wasted semantic probe on first cold open ──
  advertiseRustNative = true
  sessionsById.set('chat-rust-cold', sessionOf('chat-rust-cold', 120))
  await cache.saveProfileToken('remote-rust', 1, 'tok-reopen')
  useAppStore.setState(state => ({
    profiles: [
      ...state.profiles,
      {
        id: 'remote-rust',
        name: 'rtx6000_dev_64g_tools',
        serverURL: `${serverURL}/api/remote/rtx6000`,
        serverIdentity: 'srv-reopen-rust',
        serverConfigured: true,
        credentialVersion: 1,
        createdAt: timestamp,
        updatedAt: timestamp,
        hasAccessToken: true,
        connectionState: 'cached',
        cachedUnreadCount: 0,
      },
    ],
  }))
  let releaseRustList!: () => void
  holdSessionsList = { promise: new Promise(resolve => { releaseRustList = resolve }), release: () => releaseRustList() }
  await useAppStore.getState().switchServerProfile('remote-rust')
  await waitFor(() => useAppStore.getState().connected && useAppStore.getState().health?.capabilities?.rust_native_v2?.available === true, 'rust_native_v2 profile did not connect')
  const markRustCold = requests.length
  // Let the reconnect list arrive between the user's tap and the first page.
  let releaseRustPage!: () => void
  holdSessionPage = { sessionId: 'chat-rust-cold', promise: new Promise(resolve => { releaseRustPage = resolve }), release: () => releaseRustPage() }
  const opening = useAppStore.getState().selectSession('chat-rust-cold')
  await waitFor(() => requests.some(r => r.pathname === '/api/sessions/chat-rust-cold'), 'first timeline request did not start')
  holdSessionsList.release()
  holdSessionsList = null
  await waitFor(() => useAppStore.getState().sessions.some(s => s.id === 'chat-rust-cold'), 'reconnect list did not arrive')
  holdSessionPage.release()
  holdSessionPage = null
  await opening
  await waitFor(() => useAppStore.getState().selectedSessionId === 'chat-rust-cold' && useAppStore.getState().syncStatus === 'live', 'chat-rust-cold did not load')
  const rustColdReqs = requests.slice(markRustCold).filter(r => r.pathname === '/api/sessions/chat-rust-cold')
  assert.equal(rustColdReqs.length, 1, 'fresh rust_native_v2 server must skip page_mode=semantic probe on very first cold open')
  assert.equal(rustColdReqs[0]?.query.get('page_mode'), null)
  assert.equal(rustColdReqs[0]?.query.get('limit'), '60')
  assert.equal(useAppStore.getState().snapshots['chat-rust-cold']?.events.length, 60)

  // A quick A -> B -> A can fit within one React commit. The previous A
  // request cannot satisfy the new visit or clear its loading indicator.
  let releaseOlder!: () => void
  holdSessionPage = { sessionId: 'chat-rust-cold', promise: new Promise(resolve => { releaseOlder = resolve }), release: () => releaseOlder() }
  const staleOlder = useAppStore.getState().loadOlder('chat-rust-cold')
  try {
    await waitFor(() => requests.some(r => r.pathname.endsWith('/chat-rust-cold') && r.query.has('before')), 'older page never started')
    holdSessionPage = null
    await useAppStore.getState().selectSession('chat-1')
    await useAppStore.getState().selectSession('chat-rust-cold')
    assert.ok(!useAppStore.getState().loadingOlder['chat-rust-cold'])
    const newOlder = useAppStore.getState().loadOlder('chat-rust-cold')
    assert.notEqual(newOlder, staleOlder)
    releaseOlder()
    assert.equal(await staleOlder, 0)
    assert.equal(await newOlder, 60)
    const restored = useAppStore.getState().historyWindow
    assert.equal(restored?.snapshot.events.length, 120)
    await useAppStore.getState().selectSession('chat-rust-cold')
    assert.equal(useAppStore.getState().historyWindow, restored, 'reselecting the active chat must not discard the attached conversation')
  } finally {
    holdSessionPage = null
    releaseOlder()
  }

  // A stale list cannot predict a long foreground gap. The existing Rust
  // skeleton endpoint can deliver all 425 pairs + progress in one response.
  appState.__emitAppState('background')
  sessionsById.set('chat-rust-cold', sessionOf('chat-rust-cold', 976))
  const beforeWake = requests.length
  appState.__emitAppState('active')
  await waitFor(() => useAppStore.getState().snapshots['chat-rust-cold']?.latestSeq === 976 && useAppStore.getState().syncStatus === 'live', 'Rust wake did not reach latest')
  const wakeReads = requests.slice(beforeWake).filter(r => r.pathname === '/api/sessions/chat-rust-cold')
  assert.equal(wakeReads.length, 1, 'foreground recovery must not fetch a partial page then discard it')
  assert.equal(wakeReads[0]?.query.get('after'), '120')
  assert.equal(wakeReads[0]?.query.get('skeleton'), 'true')

  // A conversation window is already attached. Its old messages must not mask
  // the new progress between the first delta and a very long tool-only tail.
  assert.ok(useAppStore.getState().historyWindow)
  appState.__emitAppState('background')
  toolRunAfter = 3000
  sessionsById.set('chat-rust-cold', sessionOf('chat-rust-cold', 6600))
  const beforeJump = requests.length
  let releaseTail!: () => void
  holdSessionPage = {
    sessionId: 'chat-rust-cold', tailOnly: true,
    promise: new Promise(resolve => { releaseTail = resolve }), release: () => releaseTail(),
  }
  try {
    appState.__emitAppState('active')
    await waitFor(() => requests.slice(beforeJump).filter(r =>
      r.pathname === '/api/sessions/chat-rust-cold' && r.query.get('tail') === 'true',
    ).length === 2, 'recent activity and conversation must start in parallel even on a slow link')
  } finally {
    holdSessionPage.release()
    holdSessionPage = null
  }
  await waitFor(() => useAppStore.getState().snapshots['chat-rust-cold']?.latestSeq === 6600 && useAppStore.getState().syncStatus === 'live', 'tool-only wake did not reach latest')
  const caughtUp = useAppStore.getState().snapshots['chat-rust-cold']!
  assert.ok(caughtUp.events.some(event => event.type === 'assistant_text' && event.text === 'msg 3000'), 'latest assistant progress lost behind 1,800 tool pairs')
  assert.equal(caughtUp.events.at(-1)?.seq, 6600)
  const jumpReads = requests.slice(beforeJump).filter(r => r.pathname === '/api/sessions/chat-rust-cold')
  assert.ok(jumpReads.length <= 3, 'jump directly to the tail and one compact page, never walk the gap')
  assert.equal(jumpReads.filter(r => r.query.get('compact') === 'true').length, 1)
  toolRunAfter = null

  // A fork may be admitted before a push or an earlier full list reaches the phone.
  let releaseLists!: () => void
  holdSessionsList = { promise: new Promise(resolve => { releaseLists = resolve }), release: () => releaseLists() }
  const beforeFork = requests.length
  const staleList = useAppStore.getState().refreshSessions()
  const staleOrder = useAppStore.getState().reorderSession('chat-rust-cold', 'chat-1', 'before')
  await waitFor(() => requests.slice(beforeFork).filter(r => r.pathname === '/api/sessions' || r.pathname.endsWith('/chat-rust-cold/order')).length === 2, 'list reads did not start')
  await useAppStore.getState().forkSession('chat-rust-cold')
  assert.equal(useAppStore.getState().selectedSessionId, 'chat-fork')
  useAppStore.getState().setDraft('Keep this draft')
  holdSessionsList.release()
  holdSessionsList = null
  await Promise.all([staleList, staleOrder])
  assert.equal(useAppStore.getState().drafts['chat-fork'], 'Keep this draft')
  assert.equal(useAppStore.getState().selectedSessionId, 'chat-fork')
  assert.equal(useAppStore.getState().sessions.filter(s => s.id === 'chat-fork').length, 1)

  // ── Scenario 9 (R2-04, R2-05, R2-06): Summary WS deletion switching, server_identity verification, and stale GET guard ──
  advertiseSummaryEvents = true
  advertiseRustNative = false
  sessionsById.set('chat-del-1', sessionOf('chat-del-1', 5))
  sessionsById.set('chat-del-2', sessionOf('chat-del-2', 5))
  sessionsById.set('chat-del-keep', sessionOf('chat-del-keep', 5))
  await useAppStore.getState().switchServerProfile('remote-oci')
  await waitFor(
    () => useAppStore.getState().connected
      && ControlledWebSocket.instances.some(ws => !ws.closed && ws.url.includes('/api/session-summaries/events')),
    'summary WS did not open on p-reopen',
  )
  const summaryWs = ControlledWebSocket.instances.filter(ws => !ws.closed && ws.url.includes('/api/session-summaries/events')).at(-1)!
  await useAppStore.getState().selectSession('chat-del-1')
  await waitFor(
    () => useAppStore.getState().selectedSessionId === 'chat-del-1' && useAppStore.getState().syncSessionId === 'chat-del-1',
    'chat-del-1 did not become selected live session',
  )

  // (a) R2-05: Wrong server_identity deletion frame must NOT remove local sessions or snapshots.
  summaryWs.emitMessage({ type: 'session_deleted', server_identity: 'WRONG-SERVER', session_id: 'chat-del-keep' })
  await new Promise(resolve => setTimeout(resolve, 25))
  assert.ok(
    useAppStore.getState().sessions.some(s => s.id === 'chat-del-keep'),
    'mismatched server_identity session_deleted must never remove local session (R2-05)',
  )

  // (b) R2-06: Start a stale /api/sessions GET holding [chat-del-1, ...], delete chat-del-1 via WS,
  // then release the stale GET -> chat-del-1 must NOT resurrect, AND R2-04: selection must transition
  // cleanly with live syncSessionId + active WS on the fallback chat.
  let releaseStaleList!: () => void
  holdSessionsList = { promise: new Promise<void>(resolve => { releaseStaleList = resolve }), release: () => releaseStaleList() }
  const staleRefreshPromise = useAppStore.getState().refreshSessions()
  await waitFor(
    () => requests.some(r => r.pathname === '/api/sessions'),
    'stale sessions GET started',
  )
  await new Promise(resolve => setTimeout(resolve, 15))
  sessionsById.delete('chat-del-1')
  summaryWs.emitMessage({ type: 'session_deleted', server_identity: 'srv-reopen', session_id: 'chat-del-1' })
  await waitFor(
    () => !useAppStore.getState().sessions.some(s => s.id === 'chat-del-1')
      && useAppStore.getState().selectedSessionId !== 'chat-del-1'
      && useAppStore.getState().syncSessionId === useAppStore.getState().selectedSessionId
      && timelineSocketsFor(useAppStore.getState().selectedSessionId!).some(ws => !ws.closed),
    'WS session_deleted must switch selected session and open its live WS (R2-04)',
  )
  const fallbackAfterWsDelete = useAppStore.getState().selectedSessionId!
  holdSessionsList.release()
  holdSessionsList = null
  await staleRefreshPromise
  assert.equal(
    useAppStore.getState().sessions.some(s => s.id === 'chat-del-1'),
    false,
    'stale in-flight GET /api/sessions must never resurrect WS-deleted chat-del-1 (R2-06)',
  )
  assert.equal(useAppStore.getState().syncSessionId, fallbackAfterWsDelete)

  // (c) R2-04: Lagged no-ID session_deleted triggers authoritative refresh and cleans up removed selected session.
  const toDeleteNoId = useAppStore.getState().selectedSessionId!
  sessionsById.delete(toDeleteNoId)
  summaryWs.emitMessage({ type: 'session_deleted', server_identity: 'srv-reopen' })
  await waitFor(
    () => !useAppStore.getState().sessions.some(s => s.id === toDeleteNoId)
      && useAppStore.getState().selectedSessionId !== toDeleteNoId
      && !useAppStore.getState().snapshots[toDeleteNoId]
      && useAppStore.getState().syncSessionId === useAppStore.getState().selectedSessionId,
    'lagged no-ID session_deleted must reconcile list, drop old snapshot/WS, and select next chat (R2-04)',
  )

  unsubscribeStatus()
  // A slow cache deletion must not send the user back to the automatic fallback.
  const delayed = useAppStore.getState().selectedSessionId!
  const remove = AsyncStorage.removeItem
  const removeMany = AsyncStorage.multiRemove
  let releaseRemoval!: () => void
  const blockRemoval = new Promise<void>(resolve => { releaseRemoval = resolve })
  let pendingRemoval = false
  const beforeRemoval = async (key: string) => {
    if (key.endsWith('.' + delayed)) { pendingRemoval = true; await blockRemoval }
  }
  AsyncStorage.removeItem = async key => { await beforeRemoval(key); await remove(key) }
  AsyncStorage.multiRemove = async keys => { await Promise.all(keys.map(beforeRemoval)); await removeMany(keys) }
  try {
    sessionsById.delete(delayed)
    summaryWs.emitMessage({ type: 'session_deleted', server_identity: 'srv-reopen', session_id: delayed })
    await waitFor(() => pendingRemoval, 'deletion must remove the snapshot')
    const target = useAppStore.getState().sessions.find(s => s.id !== useAppStore.getState().selectedSessionId)!.id
    await useAppStore.getState().selectSession(target)
    releaseRemoval()
    await new Promise(resolve => setTimeout(resolve, 50))
    assert.equal(useAppStore.getState().selectedSessionId, target)
  } finally {
    releaseRemoval()
    AsyncStorage.removeItem = remove
    AsyncStorage.multiRemove = removeMany
  }

  const burst = Array.from({ length: 100 }, (_, i) => 'burst-' + i)
  for (const id of burst) sessionsById.set(id, sessionOf(id, 2))
  await useAppStore.getState().refreshSessions()
  await new Promise(resolve => setTimeout(resolve, 20))
  const write = AsyncStorage.setItem
  let listWrites = 0
  let recentWrites = 0
  AsyncStorage.setItem = async (key, value) => {
    if (key === 'agentsdock.react.sessions.srv-reopen') listWrites++
    if (key === 'agentsdock.react.recent.srv-reopen') recentWrites++
    await write(key, value)
  }
  try {
    for (const id of burst) {
      sessionsById.delete(id)
      summaryWs.emitMessage({ type: 'session_deleted', server_identity: 'srv-reopen', session_id: id })
    }
    await waitFor(() => listWrites > 0 && recentWrites > 0, 'deletion burst did not persist')
    assert.equal(listWrites, 1)
    assert.equal(recentWrites, 1)
    assert.equal(useAppStore.getState().sessions.some(s => s.id.startsWith('burst-')), false)
  } finally { AsyncStorage.setItem = write }

  appState.__emitAppState('background')
  console.log('reopen sync, warm stream pool, parallel reconcile, one-shot stale catchup, and non-semantic caching regressions passed')
} finally {
  globalThis.setInterval = originalSetInterval
  globalThis.WebSocket = originalWebSocket
  server.closeAllConnections?.()
  await new Promise<void>(resolve => server.close(() => resolve()))
}
