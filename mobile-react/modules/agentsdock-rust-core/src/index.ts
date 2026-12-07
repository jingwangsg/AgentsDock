import { requireOptionalNativeModule } from 'expo-modules-core'

export interface RustCoreStatus {
  available: boolean
  version: string
  error: string
  dbPath: string
}

export interface RustQuicSyncDeltaResponse<TSession = unknown> {
  ok: boolean
  error?: string
  server_global_lsn?: number
  server_instance_id?: string | null
  has_more?: boolean
  sessions?: TSession[]
  session_deletes?: string[]
  health?: unknown
  metrics?: {
    transport: string
    rtt_ms: number
    bytes_raw_in: number
    bytes_wire_in: number
    bytes_raw_out: number
    bytes_wire_out: number
    frames_coalesced: number
  }
}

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

interface AgentsDockRustCoreNativeModule {
  isAvailable(): boolean
  readBundledAsset?(assetPath: string): string | null
  getStatusAsync(): Promise<RustCoreStatus>
  quicSyncDeltaAsync(profileJson: string, clientLsn: number, cursorsJson: string): Promise<string>
  fleetIngestAsync(serverId: string, sessionsJson: string): Promise<string>
  fleetQueryAsync(filterJson: string): Promise<string>
  fleetRemoveSessionAsync?(serverId: string, sessionId: string): Promise<boolean>
  engineDispatchAsync(commandJson: string): Promise<string>
  engineSnapshotAsync(): Promise<string>
  suspendTransportAsync?(): Promise<number>
}

const nativeModule = requireOptionalNativeModule<AgentsDockRustCoreNativeModule>('AgentsDockRustCore')

export function rustCoreAvailable(): boolean {
  try {
    return nativeModule != null && nativeModule.isAvailable()
  } catch {
    return false
  }
}

export function readBundledWebViewAsset(assetPath: string): string {
  if (!nativeModule || typeof nativeModule.readBundledAsset !== 'function') {
    throw new Error(`AgentsDockRustCore.readBundledAsset is unavailable for ${assetPath}`)
  }
  const content = nativeModule.readBundledAsset(assetPath)
  if (typeof content !== 'string' || content.length === 0) {
    throw new Error(`Bundled Android WebView asset missing: ${assetPath}`)
  }
  return content
}

export async function getRustCoreStatusAsync(): Promise<RustCoreStatus> {
  if (!nativeModule) {
    return { available: false, version: '', error: 'module not linked', dbPath: '' }
  }
  return nativeModule.getStatusAsync()
}

export async function rustQuicSyncDeltaAsync<TSession = unknown>(
  profile: {
    id: string
    name: string
    server_url: string
    quic_addr: string
    cert_fingerprint_sha256?: string | null
    access_token: string
    server_identity?: string | null
  },
  clientLsn = 0,
  cursors: Array<[string, number]> = [],
): Promise<RustQuicSyncDeltaResponse<TSession> | null> {
  if (!nativeModule) return null
  try {
    const raw = await nativeModule.quicSyncDeltaAsync(
      JSON.stringify({
        hidden: false,
        preferred_transport: 'adk2quic',
        bandwidth_mode: 'auto',
        ...profile,
      }),
      clientLsn,
      JSON.stringify(cursors),
    )
    return JSON.parse(raw) as RustQuicSyncDeltaResponse<TSession>
  } catch {
    return null
  }
}

export async function rustFleetIngestAsync(
  serverId: string,
  sessions: unknown[],
): Promise<{ stats: RustFleetStats; deltas: unknown[] } | null> {
  if (!nativeModule || !sessions.length) return null
  try {
    const raw = await nativeModule.fleetIngestAsync(serverId, JSON.stringify(sessions))
    const parsed = JSON.parse(raw) as { stats?: RustFleetStats; deltas?: unknown[]; error?: string }
    if (!parsed.stats) return null
    return { stats: parsed.stats, deltas: parsed.deltas ?? [] }
  } catch {
    return null
  }
}

export async function rustFleetQueryAsync(
  filter: 'all' | 'running' | 'unread' | 'needs_action' | 'emergency' = 'all',
  limit = 200,
): Promise<{ stats: RustFleetStats; total: number; items: unknown[] } | null> {
  if (!nativeModule) return null
  try {
    const raw = await nativeModule.fleetQueryAsync(JSON.stringify({ filter, limit }))
    const parsed = JSON.parse(raw) as { stats?: RustFleetStats; total?: number; items?: unknown[] }
    if (!parsed.stats) return null
    return { stats: parsed.stats, total: parsed.total ?? 0, items: parsed.items ?? [] }
  } catch {
    return null
  }
}

export async function rustFleetRemoveSession(
  serverId: string,
  sessionId: string,
): Promise<boolean> {
  if (!nativeModule || typeof nativeModule.fleetRemoveSessionAsync !== 'function') return false
  try {
    return await nativeModule.fleetRemoveSessionAsync(serverId, sessionId)
  } catch {
    return false
  }
}

export async function rustEngineDispatchAsync<T = unknown>(command: Record<string, unknown>): Promise<{
  ok: boolean
  error?: string | null
  data?: T
  revision?: number
} | null> {
  if (!nativeModule) return null
  try {
    const raw = await nativeModule.engineDispatchAsync(JSON.stringify(command))
    return JSON.parse(raw) as { ok: boolean; error?: string | null; data?: T; revision?: number }
  } catch {
    return null
  }
}

export async function rustSuspendTransportAsync(): Promise<number> {
  if (!nativeModule || typeof nativeModule.suspendTransportAsync !== 'function') return 0
  try {
    return await nativeModule.suspendTransportAsync()
  } catch {
    return 0
  }
}
