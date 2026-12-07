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

export interface RustCoreMockHandlers {
  available?: boolean
  quicSyncDelta?: <TSession = unknown>(
    profile: {
      id: string
      name: string
      server_url: string
      quic_addr: string
      cert_fingerprint_sha256?: string | null
      access_token: string
      server_identity?: string | null
    },
    clientLsn: number,
    cursors: Array<[string, number]>,
  ) => Promise<RustQuicSyncDeltaResponse<TSession> | null>
  fleetIngest?: (serverId: string, sessions: unknown[]) => Promise<{ stats: RustFleetStats; deltas: unknown[] } | null>
  fleetQuery?: (
    filter: 'all' | 'running' | 'unread' | 'needs_action' | 'emergency',
    limit: number,
  ) => Promise<{ stats: RustFleetStats; total: number; items: unknown[] } | null>
  fleetRemoveSession?: (serverId: string, sessionId: string) => Promise<boolean>
  engineDispatch?: <T = unknown>(command: Record<string, unknown>) => Promise<{
    ok: boolean
    error?: string | null
    data?: T
    revision?: number
  } | null>
  suspendTransport?: () => Promise<number>
}

let mockHandlers: RustCoreMockHandlers = {}

export function __setRustCoreMock(handlers: RustCoreMockHandlers): void {
  mockHandlers = { ...handlers }
}

export function __resetRustCoreMock(): void {
  mockHandlers = {}
}

export function rustCoreAvailable(): boolean {
  return mockHandlers.available === true
}

export async function getRustCoreStatusAsync(): Promise<RustCoreStatus> {
  return {
    available: rustCoreAvailable(),
    version: rustCoreAvailable() ? 'mock-rust-core' : '',
    error: rustCoreAvailable() ? '' : 'mock',
    dbPath: '',
  }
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
  if (!mockHandlers.quicSyncDelta) return null
  return mockHandlers.quicSyncDelta<TSession>(profile, clientLsn, cursors)
}

export async function rustFleetIngestAsync(
  serverId: string,
  sessions: unknown[],
): Promise<{ stats: RustFleetStats; deltas: unknown[] } | null> {
  if (!mockHandlers.fleetIngest) return null
  return mockHandlers.fleetIngest(serverId, sessions)
}

export async function rustFleetQueryAsync(
  filter: 'all' | 'running' | 'unread' | 'needs_action' | 'emergency' = 'all',
  limit = 200,
): Promise<{ stats: RustFleetStats; total: number; items: unknown[] } | null> {
  if (!mockHandlers.fleetQuery) return null
  return mockHandlers.fleetQuery(filter, limit)
}

export async function rustFleetRemoveSession(
  serverId: string,
  sessionId: string,
): Promise<boolean> {
  if (!mockHandlers.fleetRemoveSession) return false
  return mockHandlers.fleetRemoveSession(serverId, sessionId)
}

export async function rustEngineDispatchAsync<T = unknown>(command: Record<string, unknown>): Promise<{
  ok: boolean
  error?: string | null
  data?: T
  revision?: number
} | null> {
  if (!mockHandlers.engineDispatch) return null
  return mockHandlers.engineDispatch<T>(command)
}

export async function rustSuspendTransportAsync(): Promise<number> {
  if (!mockHandlers.suspendTransport) return 0
  return mockHandlers.suspendTransport()
}
