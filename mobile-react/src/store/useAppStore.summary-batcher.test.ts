import assert from 'node:assert/strict'
import test from 'node:test'
import AsyncStorage from '@react-native-async-storage/async-storage'
import * as SecureStore from 'expo-secure-store'
import { AppState as NativeAppState } from 'react-native'
import { loadCachedSessions, saveProfileSettings } from '../storage/cache'
import type { Health, PublicServerProfile, Session, StoredProfileSettings } from '../types'

const appState = NativeAppState as typeof NativeAppState & { __emitAppState(state: string): void }
const timestamp = '2026-12-05T00:00:00.000Z'
const makeSession = (id: string, overrides: Partial<Session> = {}): Session => ({
  id,
  title: id,
  backend: 'codex',
  folder: 'General',
  archived: false,
  created_at: timestamp,
  updated_at: timestamp,
  latest_event_seq: 1,
  latest_agent_event_seq: 1,
  last_read_agent_event_seq: 1,
  manual_unread: false,
  ...overrides,
})

const profile: PublicServerProfile = {
  id: 'batcher-profile',
  name: 'Batcher',
  serverURL: 'http://127.0.0.1:7850',
  serverIdentity: 'batcher-srv',
  serverConfigured: true,
  credentialVersion: 1,
  createdAt: timestamp,
  updatedAt: timestamp,
  hasAccessToken: false,
  connectionState: 'online',
  cachedUnreadCount: 0,
}

const storedSettings: StoredProfileSettings = {
  schemaVersion: 2,
  activeProfileId: profile.id,
  profiles: [{
    id: profile.id,
    name: profile.name,
    serverURL: profile.serverURL,
    serverIdentity: profile.serverIdentity,
    serverConfigured: true,
    credentialVersion: 1,
    createdAt: timestamp,
    updatedAt: timestamp,
  }],
  fontScale: 1,
}

const health: Health = {
  ok: true,
  server_identity: 'batcher-srv',
  api_contract_version: 8,
  active: [],
  capabilities: {
    session_summary_events_v1: {
      available: true,
      version: 2,
      stream_path: '/api/session-summaries/events',
    },
  },
}

let serverSessions = Array.from({ length: 35 }, (_, i) => makeSession(`chat-${i}`))
let streamHandlers: Parameters<(typeof import('./useAppStore'))['client']['sessionSummaryStream']>[0] | null = null
let streamStoppedCount = 0

const originalFetch = globalThis.fetch
const originalSetInterval = globalThis.setInterval
globalThis.setInterval = (() => 1) as unknown as typeof setInterval
globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
  const url = String(input)
  if (url.endsWith('/api/health')) {
    return new Response(JSON.stringify(health), { status: 200, headers: { 'Content-Type': 'application/json' } })
  }
  if (url.includes('/api/sessions?summary=true')) {
    return new Response(JSON.stringify({ sessions: serverSessions }), { status: 200, headers: { 'Content-Type': 'application/json' } })
  }
  if (init?.method === 'DELETE' && url.includes('/api/sessions/')) {
    const deletedId = decodeURIComponent(url.split('/api/sessions/')[1] ?? '')
    serverSessions = serverSessions.filter(s => s.id !== deletedId)
    return new Response(JSON.stringify({ deleted: true }), { status: 200, headers: { 'Content-Type': 'application/json' } })
  }
  if (init?.method === 'POST' && url.endsWith('/api/sessions')) {
    const body = JSON.parse(String(init.body ?? '{}')) as { title?: string; folder?: string; cwd?: string; backend?: Session['backend'] }
    const created = makeSession('created-via-stream-race', {
      title: body.title || 'New chat',
      folder: body.folder || 'General',
      cwd: body.cwd || '/work',
      backend: body.backend || 'gemini',
      gemini_permission_mode: 'full_access',
    })
    serverSessions = [...serverSessions, created]
    // Simulate Rust v2 store.create_session broadcasting session_summary before the HTTP response completes.
    const { gemini_permission_mode: _stripped, ...summary } = created
    streamHandlers?.onSession(summary)
    return new Response(JSON.stringify({ session: created, id: created.id }), { status: 200, headers: { 'Content-Type': 'application/json' } })
  }
  if (init?.method === 'POST' && url.includes('/api/sessions/') && url.endsWith('/fork')) {
    const forked = makeSession('forked-via-stream-race', {
      title: 'Forked chat',
      folder: 'HeroRun',
      backend: 'gemini',
      gemini_permission_mode: 'full_access',
    })
    serverSessions = [...serverSessions, forked]
    const { gemini_permission_mode: _stripped, ...summary } = forked
    streamHandlers?.onSession(summary)
    return new Response(JSON.stringify({ session: forked }), { status: 200, headers: { 'Content-Type': 'application/json' } })
  }
  if (url.endsWith('/api/surfaces')) {
    return new Response(JSON.stringify({ surfaces: [] }), { status: 200, headers: { 'Content-Type': 'application/json' } })
  }
  if (url.endsWith('/api/jobs')) {
    return new Response(JSON.stringify({ jobs: [] }), { status: 200, headers: { 'Content-Type': 'application/json' } })
  }
  if (url.endsWith('/api/runtime/catalog')) {
    return new Response(JSON.stringify({ backends: [], default_backend: 'codex' }), { status: 200, headers: { 'Content-Type': 'application/json' } })
  }
  return new Response('{}', { status: 200, headers: { 'Content-Type': 'application/json' } })
}) as typeof fetch

try {
  await AsyncStorage.clear()
  ;(SecureStore as typeof SecureStore & { __resetSecureStore(): void }).__resetSecureStore()
  appState.__emitAppState('active')
  await saveProfileSettings(storedSettings)

  const { AgentServerClient } = await import('../api/AgentServerClient')
  const originalSessionSummaryStream = AgentServerClient.prototype.sessionSummaryStream
  AgentServerClient.prototype.sessionSummaryStream = function (handlers) {
    streamHandlers = handlers
    return () => {
      streamStoppedCount += 1
      if (streamHandlers === handlers) streamHandlers = null
    }
  }
  const { useAppStore } = await import('./useAppStore')
  try {
    await useAppStore.getState().initialize()
    // Wait for connect() microtasks to settle.
    for (let i = 0; i < 40 && !streamHandlers; i += 1) {
      await new Promise(resolve => setTimeout(resolve, 10))
    }
    assert.ok(streamHandlers, 'session summary stream should be attached after initialize()')
    assert.equal(useAppStore.getState().sessions.length, 35)

  await test('turn_started flushes immediately in >=32-chat workspaces so activeSessionIds and backgroundTurnIds stay populated on backgrounding', async () => {
    const stopsBefore = streamStoppedCount
    streamHandlers!.onSession(makeSession('chat-2', {
      title: 'Started Turn',
      latest_event_seq: 2,
      latest_event_type: 'turn_started',
      latest_agent_event_seq: 1,
      latest_agent_event_type: 'turn_finished',
    }))

    // Flushed synchronously (without 40ms wait) so activeSessionIds is immediately updated.
    assert.equal(useAppStore.getState().activeSessionIds.has('chat-2'), true)

    // A mid-turn metadata push (e.g. markRead during tool_started while latest_agent_event_type is still
    // the previous turn's turn_finished) must keep chat-2 active through the 40ms batch window and backgrounding.
    streamHandlers!.onSession(makeSession('chat-2', {
      title: 'Started Turn',
      latest_event_seq: 3,
      latest_event_type: 'tool_started',
      latest_agent_event_seq: 1,
      latest_agent_event_type: 'turn_finished',
      last_read_agent_event_seq: 1,
    }))
    await new Promise(resolve => setTimeout(resolve, 60))
    assert.equal(useAppStore.getState().activeSessionIds.has('chat-2'), true, 'mid-turn tool_started summary must not clear activeSessionIds')

    // Backgrounding immediately after turn_started must keep the summary stream open for backgroundTurnIds!
    appState.__emitAppState('background')
    assert.equal(streamStoppedCount, stopsBefore, 'summary stream must stay open for active turn_started background notification')

    // Return to active and clear activeSessionIds for subsequent tests.
    appState.__emitAppState('active')
    await new Promise(resolve => setTimeout(resolve, 20))
    useAppStore.setState({ activeSessionIds: new Set<string>() })
  })

  await test('stopSessionSummaryStream flushes pending 400ms summaryCacheSaveTimer before clearing on app backgrounding', async () => {
    assert.ok(streamHandlers)
    // Clear cached sessions so we can observe the exact moment saveCachedSessions runs.
    await AsyncStorage.removeItem('agentsdock.react.sessions.batcher-srv')

    // Terminal summary in >=32-chat workspace updates state immediately and arms 400ms summaryCacheSaveTimer.
    streamHandlers!.onSession(makeSession('chat-3', {
      title: 'Saved On Background Flush',
      latest_event_seq: 5,
      latest_event_type: 'turn_finished',
      latest_agent_event_seq: 5,
      latest_agent_event_type: 'turn_finished',
    }))
    // Before 400ms elapses and before backgrounding, cache has not been written yet.
    await new Promise(resolve => setTimeout(resolve, 20))
    assert.equal((await loadCachedSessions('batcher-srv')).length, 0)

    // Backgrounding with no active runs calls stopSessionSummaryStream(), which MUST flush summaryCacheSaveTimer immediately.
    appState.__emitAppState('background')
    await new Promise(resolve => setTimeout(resolve, 20))
    const cached = await loadCachedSessions('batcher-srv')
    assert.equal(cached.find(s => s.id === 'chat-3')?.title, 'Saved On Background Flush')

    // Return to active for the next test.
    appState.__emitAppState('active')
    for (let i = 0; i < 20 && !streamHandlers; i += 1) {
      await new Promise(resolve => setTimeout(resolve, 10))
    }
    assert.ok(streamHandlers, 'stream should reattach on returning to active')
  })

  await test('deleteSession evicts deleted sessionId from pendingSummaryBatch so 40ms flush cannot resurrect it', async () => {
    assert.ok(streamHandlers)
    // Non-terminal summary updates in >=32-chat workspace buffer in the 40ms pendingSummaryBatch.
    streamHandlers!.onSession(makeSession('chat-0', {
      title: 'Queued Before Delete',
      latest_event_seq: 2,
      latest_event_type: 'assistant_text',
      latest_agent_event_seq: 2,
      latest_agent_event_type: 'assistant_text',
    }))
    streamHandlers!.onSession(makeSession('chat-1', {
      title: 'Sibling Updated',
      latest_event_seq: 2,
      latest_event_type: 'assistant_text',
      latest_agent_event_seq: 2,
      latest_agent_event_type: 'assistant_text',
    }))

    await useAppStore.getState().deleteSession('chat-0')
    assert.equal(useAppStore.getState().sessions.some(s => s.id === 'chat-0'), false)

    // Wait past the 40ms batch timer; chat-1 flushes and chat-0 MUST NOT resurrect.
    await new Promise(resolve => setTimeout(resolve, 70))
    assert.equal(useAppStore.getState().sessions.some(s => s.id === 'chat-0'), false, 'deleted session must not resurrect')
    assert.equal(useAppStore.getState().sessions.find(s => s.id === 'chat-1')?.title, 'Sibling Updated')
  })

  await test('session_summary pushed before POST /api/sessions or /fork returns does not create duplicate chat rows', async () => {
    assert.ok(streamHandlers)
    // Small workspace (<32 chats): applyPushedSessionSummary flushes synchronously before fetch resolves.
    const parent = makeSession('existing-chat', { folder: 'HeroRun', backend: 'gemini' })
    const sibling = makeSession('sibling-chat', { folder: 'HeroRun', backend: 'cursor' })
    serverSessions = [parent, sibling]
    const originalSelectSession = useAppStore.getState().selectSession
    useAppStore.setState({
      sessions: [parent, sibling],
      selectedSessionId: parent.id,
      health: {
        ...health,
        capabilities: {
          ...health.capabilities,
          gemini_backend: { available: true, version: 1 },
        },
      },
      runtime: {
        backends: {
          gemini: { available: true, models: [{ value: 'gemini-4', label: 'Gemini 4' }], efforts: [] },
        },
      },
      selectSession: async sessionId => {
        useAppStore.setState({ selectedSessionId: sessionId })
      },
    })
    try {
      const generation = useAppStore.getState().profileGeneration
      assert.equal(await useAppStore.getState().quickCreateSession(generation, { folder: 'HeroRun', backend: 'gemini' }), true)
      const createdMatches = useAppStore.getState().sessions.filter(s => s.id === 'created-via-stream-race')
      assert.equal(createdMatches.length, 1, 'exactly one row exists for the created AGY chat')
      assert.equal(createdMatches[0]?.gemini_permission_mode, 'full_access')
      assert.equal(useAppStore.getState().selectedSessionId, 'created-via-stream-race')

      await useAppStore.getState().forkSession(parent.id, generation)
      const forkedMatches = useAppStore.getState().sessions.filter(s => s.id === 'forked-via-stream-race')
      assert.equal(forkedMatches.length, 1, 'exactly one row exists for the forked chat')
      assert.equal(forkedMatches[0]?.gemini_permission_mode, 'full_access')
      assert.equal(useAppStore.getState().selectedSessionId, 'forked-via-stream-race')
    } finally {
      useAppStore.setState({ selectSession: originalSelectSession })
    }
  })
  } finally {
    AgentServerClient.prototype.sessionSummaryStream = originalSessionSummaryStream
  }
} finally {
  appState.__emitAppState('background')
  globalThis.fetch = originalFetch
  globalThis.setInterval = originalSetInterval
}
