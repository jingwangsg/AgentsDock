import { existsSync, readFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  candidateAddonPaths,
  deriveQuicAddr,
  nativeAddonFilenames,
  RustCoreBridge
} from './rust-core-bridge'
import { AgentServerClient } from './server-client'
import type { Session } from '../shared/types'

const hasNativeAddon = candidateAddonPaths({ isPackaged: false }).some(candidate => existsSync(candidate))

function makeSession(overrides: Partial<Session> & { id: string }): Session {
  return {
    title: overrides.id,
    backend: 'codex',
    folder: 'General',
    created_at: '2026-12-05T00:00:00Z',
    updated_at: '2026-12-05T00:00:00Z',
    ...overrides
  }
}

describe('RustCoreBridge (embedded Node-API v8 native core)', () => {
  afterEach(() => {
    vi.restoreAllMocks()
    vi.unstubAllGlobals()
  })

  it('resolves platform-arch native addon filenames dynamically with macOS universal fallback', () => {
    expect(nativeAddonFilenames('darwin', 'arm64')).toEqual([
      'agentsdock_core.darwin-arm64.node',
      'agentsdock_core.darwin-universal.node'
    ])
    expect(nativeAddonFilenames('darwin', 'x64')).toEqual([
      'agentsdock_core.darwin-x64.node',
      'agentsdock_core.darwin-universal.node'
    ])
    expect(nativeAddonFilenames('linux', 'x64')).toEqual(['agentsdock_core.linux-x64.node'])
    expect(nativeAddonFilenames('win32', 'x64')).toEqual(['agentsdock_core.win32-x64.node'])
  })

  it('restricts candidateAddonPaths exclusively to process.resourcesPath/native when app.isPackaged is true', () => {
    const packagedPaths = candidateAddonPaths({
      isPackaged: true,
      resourcesPath: '/Applications/AgentsDock.app/Contents/Resources',
      platform: 'darwin',
      arch: 'arm64',
      baseDir: '/tmp/untrusted/out/main',
      cwd: '/tmp/attacker-cwd'
    })
    expect(packagedPaths).toEqual([
      join('/Applications/AgentsDock.app/Contents/Resources', 'native', 'agentsdock_core.darwin-arm64.node'),
      join('/Applications/AgentsDock.app/Contents/Resources', 'native', 'agentsdock_core.darwin-universal.node')
    ])
    expect(packagedPaths.some(p => p.includes('attacker-cwd') || p.includes('untrusted'))).toBe(false)

    // Fail closed if resourcesPath is unavailable while packaged.
    expect(candidateAddonPaths({
      isPackaged: true,
      resourcesPath: '',
      platform: 'linux',
      arch: 'x64',
      cwd: '/tmp/attacker-cwd'
    })).toEqual([])

    const devPaths = candidateAddonPaths({
      isPackaged: false,
      resourcesPath: '',
      platform: 'linux',
      arch: 'x64',
      baseDir: '/workspace/electron/out/main',
      cwd: '/workspace'
    })
    expect(devPaths).toContain(resolve('/workspace/electron/out/main', '../../native', 'agentsdock_core.linux-x64.node'))
    expect(devPaths).toContain(resolve('/workspace', 'native', 'agentsdock_core.linux-x64.node'))
    expect(devPaths).toContain(resolve('/workspace', 'electron/native', 'agentsdock_core.linux-x64.node'))
  })

  it('scopes native addon extraResources per platform and enables .node signing on Windows', () => {
    const pkg = JSON.parse(readFileSync(resolve(__dirname, '../../package.json'), 'utf8')) as {
      build: {
        extraResources: Array<{ from?: string; to?: string }>
        mac?: { extraResources?: Array<{ from?: string; to?: string; filter?: string[] }> }
        linux?: { extraResources?: Array<{ from?: string; to?: string; filter?: string[] }> }
        win?: { extraResources?: Array<{ from?: string; to?: string; filter?: string[] }>; signExts?: string[] }
      }
    }
    expect(pkg.build.extraResources.some(entry => entry.to === 'native')).toBe(false)
    expect(pkg.build.mac?.extraResources?.[0]?.filter).toContain('agentsdock_core.darwin-${arch}.node')
    expect(pkg.build.mac?.extraResources?.[0]?.filter).toContain('agentsdock_core.darwin-universal.node')
    expect(pkg.build.linux?.extraResources?.[0]?.filter).toEqual(['agentsdock_core.linux-${arch}.node'])
    expect(pkg.build.win?.extraResources?.[0]?.filter).toEqual(['agentsdock_core.win32-${arch}.node'])
    expect(pkg.build.win?.signExts).toContain('.node')
  })

  it('normalizes loopback/IPv6 literals, validates ports, and disables QUIC for /api/remote/ profiles', () => {
    expect(deriveQuicAddr('http://[::1]:7851', 7852)).toBe('127.0.0.1:7852')
    expect(deriveQuicAddr('http://localhost:7851', 7852)).toBe('127.0.0.1:7852')
    expect(deriveQuicAddr('http://100.97.237.26:7851', 7852)).toBe('100.97.237.26:7852')
    expect(deriveQuicAddr('http://[2001:db8::1]:7851', 7852)).toBe('[2001:db8::1]:7852')
    expect(deriveQuicAddr('https://[fd7a:115c:a1e0::42]:7851', 7852)).toBe('[fd7a:115c:a1e0::42]:7852')
    expect(deriveQuicAddr('http://hub.example:7850/api/remote/gpu-1', 7852)).toBeNull()
    expect(deriveQuicAddr('https://hub.example:7850/api/remote/gpu-1/', 7852)).toBeNull()
    expect(deriveQuicAddr('https://hub.example/prefix/api/remote/node-2', 7852)).toBeNull()
    expect(deriveQuicAddr('http://127.0.0.1:7851', 0)).toBeNull()
    expect(deriveQuicAddr('http://127.0.0.1:7851', -1)).toBeNull()
    expect(deriveQuicAddr('http://127.0.0.1:7851', 65536)).toBeNull()
    expect(deriveQuicAddr('http://127.0.0.1:7851', 7852.5)).toBeNull()
    expect(deriveQuicAddr('ws://127.0.0.1:7851', 7852)).toBeNull()
  })

  it('loads the compiled Rust N-API addon when built for this platform and degrades cleanly otherwise', () => {
    if (!hasNativeAddon) {
      expect(RustCoreBridge.isAvailable()).toBe(false)
      expect(RustCoreBridge.version()).toBeNull()
      expect(RustCoreBridge.createEngine(':memory:')).toBeNull()
      return
    }
    expect(RustCoreBridge.isAvailable()).toBe(true)
    expect(RustCoreBridge.version()).toContain('rust-napi')
  })

  it('aggregates 1,000 agents natively and projects codex/claude needs_user_action and active status', () => {
    if (!hasNativeAddon) return
    const sessions: Session[] = Array.from({ length: 1000 }, (_, i) => ({
      id: `agent_${i}`,
      title: `Worker ${i}`,
      backend: i % 2 === 0 ? 'claude' : 'codex',
      folder: 'Fleet',
      created_at: '2026-12-05T00:00:00Z',
      updated_at: '2026-12-05T00:00:00Z',
      latest_event_seq: i,
      latest_agent_event_seq: i,
      last_read_agent_event_seq: i % 4 === 0 ? 0 : i,
      running: i < 349,
      codex_thread_status: i === 349 ? { type: 'active', activeFlags: [] } : { type: 'idle' },
      codex_needs_user_action: i === 500,
      claude_needs_user_action: i === 501
    } as unknown as Session))

    const stats = RustCoreBridge.fleetIngest('fleet-test-server', sessions)
    expect(stats).not.toBeNull()
    expect(stats!.total_agents).toBeGreaterThanOrEqual(1000)
    expect(stats!.running_agents).toBeGreaterThanOrEqual(350)
    expect(stats!.needs_action_agents).toBeGreaterThanOrEqual(2)

    const running = RustCoreBridge.fleetQuery('running', 50)
    expect(running).not.toBeNull()
    expect(running!.items.length).toBe(50)

    const needsAction = RustCoreBridge.fleetQuery('needs_action', 50)
    expect(needsAction).not.toBeNull()
    expect(needsAction!.total).toBeGreaterThanOrEqual(2)
  })

  it('runs SQLite WAL + FTS5 local engine commands through N-API when native binary is present', () => {
    if (!hasNativeAddon) return
    const engine = RustCoreBridge.createEngine(':memory:')
    expect(engine).not.toBeNull()
    try {
      const created = engine!.dispatch({
        type: 'create_session',
        title: 'Embedded N-API Chat',
        backend: 'codex',
        folder: 'General'
      })
      expect(created.ok).toBe(true)
      const sid = (created.data as { id: string }).id
      const sent = engine!.dispatch({
        type: 'send_turn',
        session_id: sid,
        prompt: 'Benchmark stateful zstd compression over QUIC',
        mode: 'start'
      })
      expect(sent.ok).toBe(true)
      const hits = engine!.dispatch({
        type: 'search_history',
        query: 'stateful zstd'
      })
      expect(hits.ok).toBe(true)
      expect((hits.data as unknown[]).length).toBeGreaterThanOrEqual(1)
    } finally {
      engine!.destroy()
    }
  })
})

describe('AgentServerClient ADK2 QUIC sessions() fast-path parity', () => {
  afterEach(() => {
    vi.restoreAllMocks()
    vi.unstubAllGlobals()
  })

  function stubHealthWithQuic(instanceId = 'inst-1', httpSessions: Session[] = []) {
    return vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input)
      if (url.endsWith('/api/health')) {
        return new Response(JSON.stringify({
          ok: true,
          server_identity: 'srv-1',
          server_instance_id: instanceId,
          capabilities: {
            adk2_quic_v1: { available: true, quic_port: 7852, cert_fingerprint_sha256: 'fp-1' }
          }
        }), { status: 200, headers: { 'Content-Type': 'application/json' } })
      }
      if (url.includes('/api/sessions?summary=true')) {
        return new Response(JSON.stringify({ sessions: httpSessions }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' }
        })
      }
      return new Response('{}', { status: 200, headers: { 'Content-Type': 'application/json' } })
    })
  }

  it('serializes concurrent QUIC sessions() calls and sorts adk2SessionCache deterministically', async () => {
    vi.stubGlobal('fetch', stubHealthWithQuic('inst-1'))
    vi.spyOn(RustCoreBridge, 'isAvailable').mockReturnValue(true)
    const fleetRemoveSpy = vi.spyOn(RustCoreBridge, 'fleetRemove').mockImplementation(() => {})

    let releaseFirst!: () => void
    const firstGate = new Promise<void>(resolve => { releaseFirst = resolve })
    const seenClientLsns: number[] = []
    const syncSpy = vi.spyOn(RustCoreBridge, 'tryQuicSyncDeltaAsync').mockImplementation(async input => {
      seenClientLsns.push(input.clientLsn)
      if (seenClientLsns.length === 1) {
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
            makeSession({ id: 'to-delete', folder: 'Alpha', sort_order: 0 })
          ],
          session_deletes: []
        }
      }
      return {
        ok: true,
        server_global_lsn: 12,
        server_instance_id: 'inst-1',
        sessions: [
          makeSession({ id: 'a-1-tie', folder: 'alpha', sort_order: 1, created_at: '2026-12-05T00:00:01Z' })
        ],
        session_deletes: ['to-delete']
      }
    })

    const client = new AgentServerClient('http://127.0.0.1:7851', 'tok')
    await client.health()

    const firstCall = client.sessions()
    const secondCall = client.sessions()
    await Promise.resolve()
    // Second call must wait for the first to finish before dialing QUIC.
    expect(syncSpy).toHaveBeenCalledTimes(1)
    releaseFirst()

    const [firstResult, secondResult] = await Promise.all([firstCall, secondCall])
    expect(seenClientLsns).toEqual([0, 10])
    expect(firstResult.map(s => s.id)).toEqual(['pin-1', 'pin-2', 'to-delete', 'a-1', 'a-2', 'z-1', 'arch-1'])
    expect(secondResult.map(s => s.id)).toEqual(['pin-1', 'pin-2', 'a-1', 'a-1-tie', 'a-2', 'z-1', 'arch-1'])
    expect(fleetRemoveSpy).toHaveBeenCalledWith('http://127.0.0.1:7851', 'to-delete')
  })

  it('rejects with AbortError on config swap or dispose instead of returning []', async () => {
    vi.stubGlobal('fetch', stubHealthWithQuic('inst-1'))
    vi.spyOn(RustCoreBridge, 'isAvailable').mockReturnValue(true)

    let releaseSync!: () => void
    const gate = new Promise<void>(resolve => { releaseSync = resolve })
    vi.spyOn(RustCoreBridge, 'tryQuicSyncDeltaAsync').mockImplementation(async () => {
      await gate
      return {
        ok: true,
        server_global_lsn: 5,
        sessions: [makeSession({ id: 'stale-chat' })],
        session_deletes: []
      }
    })

    const client = new AgentServerClient('http://127.0.0.1:7851', 'tok')
    await client.health()

    const inflight = client.sessions()
    await Promise.resolve()
    client.configure('http://127.0.0.1:7859', 'new-tok')
    releaseSync()

    await expect(inflight).rejects.toMatchObject({ name: 'AbortError' })

    // Already-disposed client rejects immediately before dialing QUIC.
    client.dispose()
    await expect(client.sessions()).rejects.toMatchObject({ name: 'AbortError' })
  })

  it('resets cache on server_instance_id change or LSN regression and loops on has_more', async () => {
    vi.stubGlobal('fetch', stubHealthWithQuic('inst-1'))
    vi.spyOn(RustCoreBridge, 'isAvailable').mockReturnValue(true)
    vi.spyOn(RustCoreBridge, 'fleetRemove').mockImplementation(() => {})

    const lsns: number[] = []
    vi.spyOn(RustCoreBridge, 'tryQuicSyncDeltaAsync').mockImplementation(async input => {
      lsns.push(input.clientLsn)
      const call = lsns.length
      if (call === 1) {
        return {
          ok: true,
          server_global_lsn: 20,
          server_instance_id: 'inst-1',
          sessions: [makeSession({ id: 'old-chat', sort_order: 1 })],
          session_deletes: [],
          has_more: true
        }
      }
      if (call === 2) {
        return {
          ok: true,
          server_global_lsn: 30,
          server_instance_id: 'inst-1',
          sessions: [makeSession({ id: 'page-2-chat', sort_order: 2 })],
          session_deletes: [],
          has_more: false
        }
      }
      if (call === 3) {
        // Server restarted with new instance id and lower LSN.
        return {
          ok: true,
          server_global_lsn: 3,
          server_instance_id: 'inst-2',
          sessions: [],
          session_deletes: []
        }
      }
      return {
        ok: true,
        server_global_lsn: 3,
        server_instance_id: 'inst-2',
        sessions: [makeSession({ id: 'fresh-chat', sort_order: 1 })],
        session_deletes: []
      }
    })

    const client = new AgentServerClient('http://127.0.0.1:7851', 'tok')
    await client.health()

    const initial = await client.sessions()
    expect(initial.map(s => s.id)).toEqual(['old-chat', 'page-2-chat'])

    const afterRestart = await client.sessions()
    expect(afterRestart.map(s => s.id)).toEqual(['fresh-chat'])
    expect(lsns).toEqual([0, 20, 30, 0])
  })

  it('activates UDP backoff circuit-breaker and falls back to HTTP on QUIC failure', async () => {
    const httpFallback = [makeSession({ id: 'http-chat' })]
    const fetchMock = stubHealthWithQuic('inst-1', httpFallback)
    vi.stubGlobal('fetch', fetchMock)
    vi.spyOn(RustCoreBridge, 'isAvailable').mockReturnValue(true)
    const syncSpy = vi.spyOn(RustCoreBridge, 'tryQuicSyncDeltaAsync').mockResolvedValue({
      ok: false,
      error: 'udp unreachable'
    })

    const client = new AgentServerClient('http://127.0.0.1:7851', 'tok')
    await client.health()

    const first = await client.sessions()
    expect(first.map(s => s.id)).toEqual(['http-chat'])
    expect(syncSpy).toHaveBeenCalledTimes(1)

    // Subsequent poll during backoff must skip QUIC completely and go directly to HTTP.
    const second = await client.sessions()
    expect(second.map(s => s.id)).toEqual(['http-chat'])
    expect(syncSpy).toHaveBeenCalledTimes(1)
  })
})
