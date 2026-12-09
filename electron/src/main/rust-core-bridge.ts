import { app } from 'electron'
import { existsSync } from 'node:fs'
import { createRequire } from 'node:module'
import { join, resolve } from 'node:path'
import type { Session } from '../shared/types'
import { appLog } from './logger'

export interface RustFleetStats {
  total_servers: number
  total_agents: number
  running_agents: number
  unread_agents: number
  needs_action_agents: number
  emergency_agents: number
  updates_ingested: number
  updates_coalesced: number
  batches_flushed: number
}

export interface RustQuicSyncResult {
  ok: boolean
  error?: string
  server_global_lsn?: number
  server_instance_id?: string | null
  has_more?: boolean
  sessions?: Session[]
  session_deletes?: string[]
  events?: unknown[]
  health?: unknown
  metrics?: {
    transport: string
    rtt_ms: number
    bytes_raw_in: number
    bytes_wire_in: number
    bytes_raw_out: number
    bytes_wire_out: number
  }
}

interface NativeRustCoreAddon {
  version(): string
  engineCreate(dbPath: string): number
  engineDestroy(handle: number): boolean
  engineDispatchJson(handle: number, cmdJson: string): string
  engineSnapshotJson(handle: number): string
  fleetCreate(): number
  fleetDestroy(handle: number): boolean
  fleetIngestJson(handle: number, serverId: string, sessionsJson: string): string
  fleetQueryJson(handle: number, filterJson: string): string
  fleetRemoveSession?(handle: number, serverId: string, sessionId: string): boolean
  quicSyncDeltaJson(profileJson: string, clientLsn: number, cursorsJson: string): string
  quicSyncDeltaJsonAsync?(profileJson: string, clientLsn: number, cursorsJson: string): Promise<string>
}

let cachedAddon: NativeRustCoreAddon | null | undefined
let sharedFleetHandle: number | null = null

export function nativeAddonFilenames(
  platform: NodeJS.Platform = process.platform,
  arch: string = process.arch
): string[] {
  const names = [`agentsdock_core.${platform}-${arch}.node`]
  if (platform === 'darwin') {
    names.push('agentsdock_core.darwin-universal.node')
  }
  return names
}

export function candidateAddonPaths(options?: {
  isPackaged?: boolean
  resourcesPath?: string
  platform?: NodeJS.Platform
  arch?: string
  baseDir?: string
  cwd?: string
}): string[] {
  const isPackaged = options?.isPackaged ?? Boolean(app?.isPackaged)
  const resourcesPath = options?.resourcesPath ?? (typeof process.resourcesPath === 'string' ? process.resourcesPath : '')
  const names = nativeAddonFilenames(options?.platform ?? process.platform, options?.arch ?? process.arch)
  const candidates: string[] = []
  if (resourcesPath.length > 0) {
    for (const name of names) {
      candidates.push(join(resourcesPath, 'native', name))
    }
  }
  // load-bearing: packaged signed apps must never probe process.cwd() or relative workspace paths
  // so an attacker-controlled working directory cannot hijack dlopen inside Electron Main.
  if (isPackaged) {
    return candidates
  }
  const baseDir = options?.baseDir ?? __dirname
  const cwd = options?.cwd ?? process.cwd()
  for (const name of names) {
    candidates.push(
      resolve(baseDir, '../../native', name),
      resolve(cwd, 'native', name),
      resolve(cwd, 'electron/native', name)
    )
  }
  return [...new Set(candidates)]
}

function loadAddon(): NativeRustCoreAddon | null {
  if (cachedAddon !== undefined) return cachedAddon
  const nativeRequire = createRequire(__filename)
  for (const candidate of candidateAddonPaths()) {
    if (!existsSync(candidate)) continue
    try {
      const mod = nativeRequire(candidate) as NativeRustCoreAddon
      if (typeof mod?.version === 'function' && typeof mod?.quicSyncDeltaJson === 'function') {
        cachedAddon = mod
        appLog('rust-core', 'loaded native N-API addon', { path: candidate, version: mod.version() })
        return mod
      }
    } catch (error) {
      appLog('rust-core', 'failed loading native N-API addon candidate', {
        path: candidate,
        error: error instanceof Error ? error.message : String(error)
      })
    }
  }
  cachedAddon = null
  return null
}

function ensureFleetHandle(addon: NativeRustCoreAddon): number {
  if (sharedFleetHandle === null) {
    sharedFleetHandle = addon.fleetCreate()
  }
  return sharedFleetHandle
}

/**
 * Embedded Rust headless core bridge for Electron Main:
 * - ADK2 QUIC + Stateful Zstd + 5-tier QoS delta transport when server advertises `adk2_quic_v1`
 * - Native 1,000-agent `FleetAggregator` dirty-key summary coalescing off the JS main-loop array path
 * - SQLite WAL + FTS5 + content-addressed Zstd blob engine
 */
export const RustCoreBridge = {
  isAvailable(): boolean {
    return loadAddon() !== null
  },

  version(): string | null {
    return loadAddon()?.version() ?? null
  },

  tryQuicSyncDelta(input: {
    profileId: string
    baseURL: string
    quicAddr: string
    certFingerprint?: string | null
    token: string
    clientLsn: number
    cursors?: Array<[string, number]>
  }): RustQuicSyncResult | null {
    const addon = loadAddon()
    if (!addon) return null
    try {
      const profileJson = JSON.stringify({
        id: input.profileId,
        name: input.profileId,
        server_url: input.baseURL,
        quic_addr: input.quicAddr,
        cert_fingerprint_sha256: input.certFingerprint ?? null,
        access_token: input.token,
        hidden: false,
        preferred_transport: 'adk2quic',
        bandwidth_mode: 'auto'
      })
      const raw = addon.quicSyncDeltaJson(
        profileJson,
        input.clientLsn,
        JSON.stringify(input.cursors ?? [])
      )
      return JSON.parse(raw) as RustQuicSyncResult
    } catch (error) {
      return {
        ok: false,
        error: error instanceof Error ? error.message : String(error)
      }
    }
  },

  /** Non-blocking ADK2 QUIC + Stateful Zstd sync running on libuv's worker pool (never freezes Electron Main). */
  async tryQuicSyncDeltaAsync(input: {
    profileId: string
    baseURL: string
    quicAddr: string
    certFingerprint?: string | null
    token: string
    clientLsn: number
    cursors?: Array<[string, number]>
  }): Promise<RustQuicSyncResult | null> {
    const addon = loadAddon()
    if (!addon) return null
    try {
      const profileJson = JSON.stringify({
        id: input.profileId,
        name: input.profileId,
        server_url: input.baseURL,
        quic_addr: input.quicAddr,
        cert_fingerprint_sha256: input.certFingerprint ?? null,
        access_token: input.token,
        hidden: false,
        preferred_transport: 'adk2quic',
        bandwidth_mode: 'auto'
      })
      const cursorsJson = JSON.stringify(input.cursors ?? [])
      const raw = typeof addon.quicSyncDeltaJsonAsync === 'function'
        ? await addon.quicSyncDeltaJsonAsync(profileJson, input.clientLsn, cursorsJson)
        : addon.quicSyncDeltaJson(profileJson, input.clientLsn, cursorsJson)
      return JSON.parse(raw) as RustQuicSyncResult
    } catch (error) {
      return {
        ok: false,
        error: error instanceof Error ? error.message : String(error)
      }
    }
  },

  fleetIngest(serverId: string, sessions: Session[], activeSessionIds?: ReadonlySet<string>): RustFleetStats | null {
    const addon = loadAddon()
    if (!addon || sessions.length === 0) return null
    try {
      const handle = ensureFleetHandle(addon)
      const compact = sessions.map(s => {
        const extra = s as unknown as {
          running?: boolean
          active?: boolean
          manual_unread?: boolean
          needs_user_action?: boolean
          emergency_alert?: unknown
        }
        const running = Boolean(
          extra.running
          || extra.active
          || activeSessionIds?.has(s.id)
          || s.codex_thread_status?.type === 'active'
        )
        const needsUserAction = Boolean(
          extra.needs_user_action
          || s.needs_user_action
          || s.codex_needs_user_action
          || s.claude_needs_user_action
          || (typeof s.pending_interaction_count === 'number' && s.pending_interaction_count > 0)
          || (typeof s.codex_pending_interaction_count === 'number' && s.codex_pending_interaction_count > 0)
          || (typeof s.claude_pending_interaction_count === 'number' && s.claude_pending_interaction_count > 0)
        )
        return {
          id: s.id,
          title: s.title || 'New chat',
          backend: s.backend || 'claude',
          running,
          archived: Boolean(s.archived),
          manual_unread: Boolean(extra.manual_unread),
          needs_user_action: needsUserAction,
          emergency_alert: extra.emergency_alert ?? null,
          latest_event_seq: Number(s.latest_event_seq ?? 0),
          latest_agent_event_seq: Number(s.latest_agent_event_seq ?? 0),
          last_read_agent_event_seq: Number(s.last_read_agent_event_seq ?? 0)
        }
      })
      const parsed = JSON.parse(
        addon.fleetIngestJson(handle, serverId, JSON.stringify(compact))
      ) as { stats?: RustFleetStats }
      return parsed.stats ?? null
    } catch {
      return null
    }
  },

  fleetRemove(serverId: string, sessionId: string): void {
    const addon = loadAddon()
    if (!addon || sharedFleetHandle === null || typeof addon.fleetRemoveSession !== 'function') return
    try {
      addon.fleetRemoveSession(sharedFleetHandle, serverId, sessionId)
    } catch {
      // Best-effort cleanup
    }
  },

  fleetQuery(filter: 'all' | 'running' | 'unread' | 'needs_action' | 'emergency' = 'all', limit = 200): {
    stats: RustFleetStats
    total: number
    items: unknown[]
  } | null {
    const addon = loadAddon()
    if (!addon) return null
    try {
      const handle = ensureFleetHandle(addon)
      return JSON.parse(addon.fleetQueryJson(handle, JSON.stringify({ filter, limit }))) as {
        stats: RustFleetStats
        total: number
        items: unknown[]
      }
    } catch {
      return null
    }
  },

  createEngine(dbPath: string): {
    dispatch(cmd: Record<string, unknown>): { ok: boolean; error?: string; data?: unknown; revision?: number }
    snapshot(): Record<string, unknown>
    destroy(): void
  } | null {
    const addon = loadAddon()
    if (!addon) return null
    const handle = addon.engineCreate(dbPath)
    return {
      dispatch(cmd) {
        return JSON.parse(addon.engineDispatchJson(handle, JSON.stringify(cmd))) as {
          ok: boolean
          error?: string
          data?: unknown
          revision?: number
        }
      },
      snapshot() {
        return JSON.parse(addon.engineSnapshotJson(handle)) as Record<string, unknown>
      },
      destroy() {
        addon.engineDestroy(handle)
      }
    }
  }
}

export function deriveQuicAddr(baseURL: string, quicPort: number): string | null {
  if (!Number.isInteger(quicPort) || quicPort <= 0 || quicPort > 65535) return null
  try {
    const parsed = new URL(baseURL)
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return null
    // Hub-proxied remote profiles must stay on HTTP/WS through the hub instead of dialing QUIC UDP to the hub host.
    if (/(?:^|\/)api\/remote(?:\/|$)/.test(parsed.pathname)) return null
    let host = parsed.hostname
    if (!host) return null
    // Rust Hub binds QUIC UDP on 0.0.0.0:<port>; normalize loopback IPv6 [::1]/localhost to 127.0.0.1 for UDP
    if (host === '::1' || host === '[::1]' || host === 'localhost') {
      host = '127.0.0.1'
    } else if (host.includes(':') && !host.startsWith('[')) {
      host = `[${host}]`
    }
    return `${host}:${quicPort}`
  } catch {
    return null
  }
}
