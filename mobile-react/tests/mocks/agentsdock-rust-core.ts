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
  sessions?: TSession[]
  session_deletes?: string[]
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

export function rustCoreAvailable(): boolean {
  return false
}

export async function getRustCoreStatusAsync(): Promise<RustCoreStatus> {
  return { available: false, version: '', error: 'mock', dbPath: '' }
}

export async function rustQuicSyncDeltaAsync<TSession = unknown>(): Promise<RustQuicSyncDeltaResponse<TSession> | null> {
  return null
}

export async function rustFleetIngestAsync(): Promise<{ stats: RustFleetStats; deltas: unknown[] } | null> {
  return null
}

export async function rustFleetQueryAsync(): Promise<{ stats: RustFleetStats; total: number; items: unknown[] } | null> {
  return null
}

export async function rustEngineDispatchAsync(): Promise<{ ok: boolean; error?: string | null; data?: unknown; revision?: number } | null> {
  return null
}
