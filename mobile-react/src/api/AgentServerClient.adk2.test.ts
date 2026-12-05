import assert from 'node:assert/strict'
import * as RustCore from 'agentsdock-rust-core'
import {
  AgentServerClient,
  AgentServerClientDisposedError,
  AgentServerClientUnvalidatedError,
  deriveQuicAddr,
} from './AgentServerClient'
import type { Session } from '../types'

type RustCoreMockModule = typeof RustCore & {
  __setRustCoreMock(handlers: {
    available?: boolean
    quicSyncDelta?: (
      profile: Record<string, unknown>,
      clientLsn: number,
      cursors: Array<[string, number]>,
    ) => Promise<RustCore.RustQuicSyncDeltaResponse<Session> | null>
    fleetRemoveSession?: (serverId: string, sessionId: string) => Promise<boolean>
  }): void
  __resetRustCoreMock(): void
}

const rustMock = RustCore as RustCoreMockModule

function makeSession(overrides: Partial<Session> & { id: string }): Session {
  return {
    title: overrides.id,
    backend: 'codex',
    folder: 'General',
    created_at: '2026-12-05T00:00:00Z',
    updated_at: '2026-12-05T00:00:00Z',
    ...overrides,
  }
}

// 1. deriveQuicAddr validation, IPv6 bracketing, and /api/remote/ hub-proxy bypass
assert.equal(deriveQuicAddr('http://localhost:7851', 7852), '127.0.0.1:7852')
assert.equal(deriveQuicAddr('http://[::1]:7851', 7852), '127.0.0.1:7852')
assert.equal(deriveQuicAddr('http://[2001:db8::1]:7851', 7852), '[2001:db8::1]:7852')
assert.equal(deriveQuicAddr('https://[fd7a:115c:a1e0::42]:7851', 7852), '[fd7a:115c:a1e0::42]:7852')
assert.equal(deriveQuicAddr('http://100.97.237.26:7851', 7852), '100.97.237.26:7852')
assert.equal(deriveQuicAddr('http://hub.example:7850/api/remote/gpu-1', 7852), null)
assert.equal(deriveQuicAddr('https://hub.example:7850/api/remote/gpu-1/', 7852), null)
assert.equal(deriveQuicAddr('https://hub.example/prefix/api/remote/node-2', 7852), null)
assert.equal(deriveQuicAddr('http://127.0.0.1:7851', 0), null)
assert.equal(deriveQuicAddr('http://127.0.0.1:7851', -1), null)
assert.equal(deriveQuicAddr('http://127.0.0.1:7851', 65536), null)
assert.equal(deriveQuicAddr('http://127.0.0.1:7851', 7852.5), null)
assert.equal(deriveQuicAddr('http://127.0.0.1:7851', Number.NaN), null)
assert.equal(deriveQuicAddr('ws://127.0.0.1:7851', 7852), null)

const originalFetch = globalThis.fetch
let httpSessionsPayload: Session[] = []
let currentInstanceId = 'inst-1'
const fetchedUrls: string[] = []

globalThis.fetch = (async (input: RequestInfo | URL) => {
  const url = String(input)
  fetchedUrls.push(url)
  if (url.endsWith('/api/health')) {
    return new Response(JSON.stringify({
      ok: true,
      server_identity: 'srv-mobile',
      server_instance_id: currentInstanceId,
      capabilities: {
        adk2_quic_v1: { available: true, quic_port: 7852, cert_fingerprint_sha256: 'fp-1' },
      },
    }), { status: 200, headers: { 'Content-Type': 'application/json' } })
  }
  if (url.includes('/api/sessions?summary=true')) {
    return new Response(JSON.stringify({ sessions: httpSessionsPayload }), {
      status: 200,
      headers: { 'Content-Type': 'application/json' },
    })
  }
  return new Response('{}', { status: 200, headers: { 'Content-Type': 'application/json' } })
}) as typeof fetch

try {
  // 2. Pre-QUIC captureScope(): unvalidated, closed-address, and disposed clients must fail before dialing QUIC
  let quicCalls = 0
  rustMock.__setRustCoreMock({
    available: true,
    quicSyncDelta: async () => {
      quicCalls += 1
      return { ok: true, server_global_lsn: 1, sessions: [] }
    },
  })

  let addressIsOpen = true
  const gatedClient = new AgentServerClient('http://127.0.0.1:7851', 'tok', {
    requireValidation: true,
    addressOpen: () => addressIsOpen,
  })
  await gatedClient.health()
  await assert.rejects(() => gatedClient.sessions(), error => error instanceof AgentServerClientUnvalidatedError)
  assert.equal(quicCalls, 0, 'unvalidated client must not dial QUIC')

  gatedClient.markValidated()
  addressIsOpen = false
  await assert.rejects(() => gatedClient.sessions(), error => error instanceof AgentServerClientUnvalidatedError)
  assert.equal(quicCalls, 0, 'closed-address client must not dial QUIC')

  addressIsOpen = true
  gatedClient.dispose()
  await assert.rejects(() => gatedClient.sessions(), error => error instanceof AgentServerClientDisposedError)
  assert.equal(quicCalls, 0, 'disposed client must not dial QUIC')

  // 3. Concurrent serialization, deterministic sort, and rustFleetRemoveSession on session_deletes
  let releaseFirst!: () => void
  const firstGate = new Promise<void>(resolve => { releaseFirst = resolve })
  const seenLsns: number[] = []
  const fleetRemovals: Array<[string, string]> = []
  rustMock.__setRustCoreMock({
    available: true,
    fleetRemoveSession: async (serverId, sessionId) => {
      fleetRemovals.push([serverId, sessionId])
      return true
    },
    quicSyncDelta: async (_profile, clientLsn) => {
      seenLsns.push(clientLsn)
      if (seenLsns.length === 1) {
        await firstGate
        return {
          ok: true,
          server_global_lsn: 10,
          server_instance_id: 'inst-1',
          sessions: [
            makeSession({ id: 'arch-1', archived: true, pinned: true, folder: 'Alpha', sort_order: 0 }),
            makeSession({ id: 'z-1', folder: 'zeta', sort_order: 1, created_at: '2026-12-05T00:00:02Z' }),
            makeSession({ id: 'a-2', folder: 'Alpha', sort_order: 2, created_at: '2026-12-05T00:00:01Z' }),
            makeSession({ id: 'a-1', folder: 'alpha', sort_order: 1, created_at: '2026-12-05T00:00:01Z' }),
            makeSession({ id: 'pin-2', pinned: true, folder: 'Alpha', sort_order: 2 }),
            makeSession({ id: 'pin-1', pinned: true, folder: 'Zeta', sort_order: 1 }),
            makeSession({ id: 'deleted-chat', folder: 'Alpha', sort_order: 0 }),
          ],
          session_deletes: [],
        }
      }
      return {
        ok: true,
        server_global_lsn: 14,
        server_instance_id: 'inst-1',
        sessions: [
          makeSession({ id: 'a-1-tie', folder: 'alpha', sort_order: 1, created_at: '2026-12-05T00:00:01Z' }),
        ],
        session_deletes: ['deleted-chat'],
      }
    },
  })

  const client = new AgentServerClient('http://127.0.0.1:7851', 'tok')
  await client.health()
  const p1 = client.sessions()
  const p2 = client.sessions()
  await Promise.resolve()
  assert.equal(seenLsns.length, 1, 'second concurrent QUIC sessions() must wait for first')
  releaseFirst()
  const [res1, res2] = await Promise.all([p1, p2])
  assert.deepEqual(seenLsns, [0, 10])
  assert.deepEqual(res1.map(s => s.id), ['pin-1', 'pin-2', 'deleted-chat', 'a-1', 'a-2', 'z-1', 'arch-1'])
  assert.deepEqual(res2.map(s => s.id), ['pin-1', 'pin-2', 'a-1', 'a-1-tie', 'a-2', 'z-1', 'arch-1'])
  assert.deepEqual(fleetRemovals, [['srv-mobile', 'deleted-chat']])

  // 4. Post-await assertScopeActive(): configure() mid-flight must reject and NEVER hit the new server
  let releaseSwap!: () => void
  const swapGate = new Promise<void>(resolve => { releaseSwap = resolve })
  rustMock.__setRustCoreMock({
    available: true,
    quicSyncDelta: async () => {
      await swapGate
      return { ok: false, error: 'stale failure' }
    },
  })
  const fetchedBeforeSwap = fetchedUrls.length
  const inflightSwap = client.sessions()
  await Promise.resolve()
  client.configure('http://127.0.0.1:7999', 'new-tok')
  releaseSwap()
  await assert.rejects(() => inflightSwap, error => (error as Error)?.name === 'AbortError')
  assert.equal(fetchedUrls.length, fetchedBeforeSwap, 'aborted QUIC sessions() must not fall through to HTTP on newly configured server')

  // 5. Server restart invalidation (server_instance_id / client_lsn > server_global_lsn) + has_more loop
  const restartLsns: number[] = []
  rustMock.__setRustCoreMock({
    available: true,
    fleetRemoveSession: async (serverId, sessionId) => {
      fleetRemovals.push([serverId, sessionId])
      return true
    },
    quicSyncDelta: async (_profile, clientLsn) => {
      restartLsns.push(clientLsn)
      const n = restartLsns.length
      if (n === 1) {
        return {
          ok: true,
          server_global_lsn: 20,
          server_instance_id: 'inst-1',
          sessions: [makeSession({ id: 'page-1', sort_order: 1 })],
          has_more: true,
        }
      }
      if (n === 2) {
        return {
          ok: true,
          server_global_lsn: 30,
          server_instance_id: 'inst-1',
          sessions: [makeSession({ id: 'page-2', sort_order: 2 })],
          has_more: false,
        }
      }
      if (n === 3) {
        return {
          ok: true,
          server_global_lsn: 4,
          server_instance_id: 'inst-2',
          sessions: [],
        }
      }
      return {
        ok: true,
        server_global_lsn: 4,
        server_instance_id: 'inst-2',
        sessions: [makeSession({ id: 'restarted-chat', sort_order: 1 })],
      }
    },
  })
  const restartClient = new AgentServerClient('http://127.0.0.1:7851', 'tok')
  await restartClient.health()
  const paged = await restartClient.sessions()
  assert.deepEqual(paged.map(s => s.id), ['page-1', 'page-2'])
  const afterRestart = await restartClient.sessions()
  assert.deepEqual(afterRestart.map(s => s.id), ['restarted-chat'])
  assert.deepEqual(restartLsns, [0, 20, 30, 0])

  // 6. Unreachable UDP backoff circuit-breaker skips QUIC on subsequent polls and falls back to HTTP
  httpSessionsPayload = [makeSession({ id: 'http-fallback' })]
  let failedQuicCalls = 0
  rustMock.__setRustCoreMock({
    available: true,
    quicSyncDelta: async () => {
      failedQuicCalls += 1
      return { ok: false, error: 'udp timeout' }
    },
  })
  const fallbackClient = new AgentServerClient('http://127.0.0.1:7851', 'tok')
  await fallbackClient.health()
  const firstFallback = await fallbackClient.sessions()
  assert.deepEqual(firstFallback.map(s => s.id), ['http-fallback'])
  assert.equal(failedQuicCalls, 1)
  const secondFallback = await fallbackClient.sessions()
  assert.deepEqual(secondFallback.map(s => s.id), ['http-fallback'])
  assert.equal(failedQuicCalls, 1, 'circuit-breaker must skip QUIC while backoff window is active')

  console.log('mobile AgentServerClient ADK2 QUIC parity tests passed')
} finally {
  rustMock.__resetRustCoreMock()
  globalThis.fetch = originalFetch
}
