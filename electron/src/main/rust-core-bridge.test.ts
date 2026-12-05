import { describe, expect, it } from 'vitest'
import { deriveQuicAddr, RustCoreBridge } from './rust-core-bridge'
import type { Session } from '../shared/types'

describe('RustCoreBridge (embedded Node-API v8 native core)', () => {
  it('loads the compiled Rust N-API addon natively', () => {
    expect(RustCoreBridge.isAvailable()).toBe(true)
    expect(RustCoreBridge.version()).toContain('rust-napi')
  })

  it('normalizes loopback IPv6 and hostnames for QUIC UDP dialing', () => {
    expect(deriveQuicAddr('http://[::1]:7851', 7852)).toBe('127.0.0.1:7852')
    expect(deriveQuicAddr('http://localhost:7851', 7852)).toBe('127.0.0.1:7852')
    expect(deriveQuicAddr('http://100.97.237.26:7851', 7852)).toBe('100.97.237.26:7852')
    expect(deriveQuicAddr('http://127.0.0.1:7851', 0)).toBeNull()
  })

  it('aggregates and queries 1,000 concurrent agents natively in Rust FleetAggregator', () => {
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
      running: i < 350
    } as unknown as Session))

    const stats = RustCoreBridge.fleetIngest('fleet-test-server', sessions)
    expect(stats).not.toBeNull()
    expect(stats!.total_agents).toBeGreaterThanOrEqual(1000)
    expect(stats!.running_agents).toBeGreaterThanOrEqual(350)

    const running = RustCoreBridge.fleetQuery('running', 50)
    expect(running).not.toBeNull()
    expect(running!.items.length).toBe(50)
  })

  it('runs SQLite WAL + FTS5 local engine commands through N-API', () => {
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
