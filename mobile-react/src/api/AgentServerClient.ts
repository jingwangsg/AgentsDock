import { File } from 'expo-file-system'
import { rustCoreAvailable, rustFleetRemoveSession, rustQuicSyncDeltaAsync } from 'agentsdock-rust-core'
import { isReasoningSummaryStream } from '../lib/reasoning-stream'
import { eventEndSeq, eventsEndSeq } from '../lib/history'
import { decodeUtf8 } from '../lib/utf8'

import type {
  AgentFile,
  Backend,
  BulkImportSessionItem,
  BulkImportSessionResult,
  LocalSessionCandidate,
  AgentCrossChatRoutesSnapshot,
  ReasoningSummaryStreamSnapshot,
  CodexKillWritersResult,
  DeleteAgentCrossChatRouteResponse,
  QueuedCrossChatDeliveryIdentity,
  CodexBackgroundTerminalTerminateInput,
  CodexBackgroundTerminalsCleanInput,
  CodexBackgroundTerminalsSnapshot,
  CodexGoalInput,
  CodexGoalSnapshot,
  CodexGoalsConfiguration,
  HandoverTemplatePreference,
  CodexOperationAccepted,
  CodexPendingInteraction,
  CodexReviewInput,
  CodexRollbackInput,
  CodexRollbackResult,
  CodexRuntimeSnapshot,
  CodexShellInput,
  ClaudePendingInteraction,
  ClaudeMcpControlInput,
  ClaudeMcpSnapshot,
  ClaudeRuntimeSnapshot,
  CursorGoalInput,
  CursorRuntimeSnapshot,
  ChatReference,
  CrossServerChatsSnapshot,
  CrossServerChatInput,
  CrossServerPairInput,
  CreateGroupChatInput,
  GroupChat,
  GroupChatDetailSnapshot,
  GroupChatEvent,
  GroupChatListSnapshot,
  GroupChatMember,
  GroupChatMemberRef,
  GroupChatStreamPacket,
  SendGroupMessageInput,
  UpdateGroupChatInput,
  CanvasCommentAnchor,
  CanvasCommentInput,
  CanvasCommentThread,
  CanvasRecord,
  CanvasSummary,
  TeamReference,
  CreateJobInput,
  CreateSessionInput,
  Event,
  CrossChatExchange,
  CrossChatHandoff,
  CrossChatHandoffSummary,
  FilesPage,
  Health,
  Job,
  JobRunResponse,
  JobRunHistoryPage,
  JsonValue,
  ProcessSnapshot,
  ProviderReloadResult,
  ProviderCommandSelection,
  ProviderCommandsSnapshot,
  ProviderPendingInteraction,
  ProviderRuntimeChanged,
  QueuedRunNowResponse,
  QueuedTurn,
  DelegatedHubStatus,
  DelegatedHubSyncAuthResult,
  RemoteServer,
  ServerRunningChats,
  RemoteServerDeployJob,
  RuntimeCatalog,
  RuntimeDiagnostic,
  ServerUpdateStatus,
  Session,
  SessionHistoryReloadResult,
  SessionRewindResult,
  TerminalAction,
  TerminalWindowsSnapshot,
  TimelineIndex,
  SubagentSnapshot,
  TimelinePage,
  TimelineTracePage,
  TimelineSearchResult,
  TmuxPane,
  TurnStopResult,
  UpdateJobInput,
  UploadRef,
  WorkspaceEntriesPage,
  WorkspaceCreateResult,
  WorkspaceGitAction,
  WorkspaceGitConflict,
  WorkspaceGitDiff,
  WorkspaceGitStatus,
  WorkspaceGitView,
  WorkingDirectoryCompletion,
  WorkspaceFile,
  WorkspaceInfo,
  WorkspaceRemoveResult,
  WorkspaceRenameResult,
  WorkspaceSearchPage,
  CreateSurfaceInput,
  FolderOrder,
  Surface,
  UpdateSurfaceInput,
} from '../types'
import { base64 } from '../lib/base64'
import { normalizeServerURL } from '../lib/format'
import { hubProxyBaseURL } from '../lib/server-profiles'
import { parseProviderUsage, type ProviderUsageSnapshot, type UsageBackend } from '../lib/provider-usage'
import { parseSyncedSideChat, type SideChatRewindInput, type SyncedSideChat } from '../lib/side-chat'
import type { BackgroundActivityItem } from '../lib/background-activity'
import { teamNetworkRequestPath } from '../lib/team-network'
import { retriesStaleGitAction } from '../lib/workspace-changes'
import type { ConversationExportFormat } from '../lib/file-transfer'
import { createDownloadSpeedTracker, parseContentLengthHeader, type DownloadProgress } from '../lib/download-progress'
import { utf8ByteLength } from '../lib/workspace-file-editing'
import { Utf8FilenameFormData } from '../lib/upload-filename'
import { parseBulkImportSessionResultsResponse, parseLocalSessionCandidatesResponse } from '../lib/local-session-import'

interface SessionResponse {
  session: Session
  events: Event[]
  queued_turns?: QueuedTurn[]
  events_omitted_before?: number
  events_omitted_after?: number
  next_before?: number | null
  semantic_item_count?: number | null
  semantic_total?: number | null
  semantic_omitted_before?: number | null
  semantic_omitted_after?: number | null
  next_semantic_before?: number | null
  latest_seq?: number
  event_count?: number
}

// Multi-hop remote tunnels (e.g. cellular/VPN -> Mac Hub -> SkyPilot SSH proxy -> GPU pod)
// routinely spike past 12s; align with the 30s default request timeout so healthy reads finish
// in one attempt instead of aborting mid-transfer and looping retries.
const TIMELINE_REQUEST_TIMEOUT_MS = 30_000
// A rewind forks the provider thread; over a remote hub tunnel that outlasts an
// ordinary request, and the server finishes it even after the client gives up.
const REWIND_REQUEST_TIMEOUT_MS = 120_000
// A bulk-import batch copies up to LOCAL_SESSION_IMPORT_HARD_BATCH_LIMIT provider transcripts on the server.
const LOCAL_SESSION_IMPORT_REQUEST_TIMEOUT_MS = 10 * 60_000
// The chat list and the open chats' subagent and files lists.
const MAX_REVALIDATED_COPIES = 6
const STREAM_CONNECT_TIMEOUT_MS = 10_000
const STREAM_RETRY_INITIAL_MS = 500
const STREAM_RETRY_MAX_MS = 30_000
const STREAM_STABLE_CONNECTION_MS = 10_000
// Cap how long low-priority background reads yield while the active chat's
// timeline page is in flight so a stalled sync can never starve them.
const SYNC_PRIORITY_MAX_WAIT_MS = 4_500
const DEFERRED_DURING_SYNC_PATH_RE = /^(?:\/api\/jobs|\/api\/admin\/remote-servers|\/api\/surfaces|\/api\/group-chats|\/api\/folders\/order|\/api\/sessions\/[^/?#]+\/(?:files|agent-handoff-routes|cursor\/runtime|claude\/runtime|codex\/runtime|background-activity))(?:\?.*)?$/
// A size-based upload deadline assumed 1 MiB/s; measured through a slow relay, 27 KiB/s, so
// an 84 MB file needed about an hour and was cut off at five minutes. Like the desktop, an
// upload is given up only when it stalls: no byte taken for UPLOAD_STALL_TIMEOUT_MS, no
// answer UPLOAD_RESPONSE_TIMEOUT_MS after the last byte, or UPLOAD_TIMEOUT_CAP_MS in all.
const UPLOAD_STALL_TIMEOUT_MS = 2 * 60_000
const UPLOAD_RESPONSE_TIMEOUT_MS = 5 * 60_000
const UPLOAD_TIMEOUT_CAP_MS = 8 * 60 * 60_000
const FATAL_WEBSOCKET_CLOSE_CODES = new Set([4401, 4404, 4409])
const EVENTS_STREAM_PROTOCOL = 'agentsdock-events-v1'
const TERMINAL_STREAM_PROTOCOL = 'agentsdock-terminal-v1'
const SESSION_SUMMARY_STREAM_PROTOCOL = 'agentsdock-session-summaries-v1'
// v1 plus folder_order packets; a server without it accepts v1 from the same offer.
const SESSION_SUMMARY_STREAM_PROTOCOL_V2 = 'agentsdock-session-summaries-v2'
// v2 plus group_chat_summary and group_chat_deleted packets (group_chats_v1).
const SESSION_SUMMARY_STREAM_PROTOCOL_V3 = 'agentsdock-session-summaries-v3'
// v3 plus session_deleted packets (with optional session_id; omitted ID requests full reconcile).
const SESSION_SUMMARY_STREAM_PROTOCOL_V4 = 'agentsdock-session-summaries-v4'

/** A summary stream v2 packet: the shared folder order after a change. */
export interface PushedFolderOrder extends FolderOrder {
  server_identity: string
}

export interface CodeDiffResponse {
  text: string
  truncated: boolean
}

export const CODE_DIFF_MAX_BYTES = 512 * 1024

export interface RequestDownloadOptions {
  signal?: AbortSignal
  expectedBytes?: number | null
  label?: string
  onProgress?: (progress: DownloadProgress) => void
}

export class ServerError extends Error {
  constructor(public status: number, message: string, public detail?: unknown) { super(message) }
}

export class AgentServerClientDisposedError extends Error {
  constructor() {
    super('Agent server client has been disposed')
    this.name = 'AgentServerClientDisposedError'
  }
}

export class AgentServerClientUnvalidatedError extends Error {
  constructor() {
    super('Agent server client has not passed server identity validation')
    this.name = 'AgentServerClientUnvalidatedError'
  }
}

export class WebSocketConnectionError extends Error {
  constructor(
    public code: number,
    public reason: string,
    public fatal: boolean,
    transport: 'timeline' | 'terminal',
  ) {
    super(reason || `${transport === 'timeline' ? 'Timeline' : 'Terminal'} connection closed (${code})`)
    this.name = 'WebSocketConnectionError'
  }
}

export interface WebSocketStateDetail {
  code: number
  reason: string
  fatal: boolean
  retrying: boolean
  error: WebSocketConnectionError
}

export interface TimelineStreamHandlers {
  onEvent: (event: Event) => void
  onState: (connected: boolean, detail?: WebSocketStateDetail) => void
  onReasoningStream?: (snapshot: ReasoningSummaryStreamSnapshot) => void
  onProviderRuntime?: (event: ProviderRuntimeChanged) => void
  onProviderUsage?: (backend: UsageBackend) => void
  onSideChatChanged?: (revision: number) => void
  onCanvasCommentsChanged?: () => void
}

const ADK2_QUIC_BACKOFF_INITIAL_MS = 5_000
const ADK2_QUIC_BACKOFF_MAX_MS = 60_000
const ADK2_QUIC_MAX_SYNC_PAGES = 32

interface ClientConfiguration {
  readonly baseURL: string
  readonly token: string
  /** Learned from /api/health; a reconfigured client starts over at false. */
  websocketSubprotocolAuth: boolean
  sessionSummaryEvents: boolean
  /** Learned from /api/health (`skeleton_events_v1`): enables skeleton=true event pages & WS streams. */
  skeletonEventsSupported: boolean
  /** Learned from page_mode=semantic responses; null until first semantic probe. */
  semanticPagingSupported: boolean | null
  adk2QuicAddr: string | null
  adk2CertFingerprint: string | null
  adk2ServerInstanceId: string | null
  adk2ClientLsn: number
  adk2SessionCache: Map<string, Session>
  adk2SyncChain: Promise<void>
  adk2ConsecutiveFailures: number
  adk2BackoffUntilMs: number
  serverIdentity: string | null
}

interface ClientScope {
  readonly configuration: ClientConfiguration
  readonly signal: AbortSignal
}

export interface AgentServerClientOptions {
  /** Restrict this instance to health checks until markValidated() is called. */
  requireValidation?: boolean
  /** Called synchronously after the active scope rejects authenticated access. */
  onAuthorizationFailure?: (error: ServerError | WebSocketConnectionError) => void
  /** Called synchronously for an HTTP rejection from the active request scope. */
  onServerError?: (error: ServerError) => void
  /** Called synchronously when a request or a stream loses its connection, before any retry. */
  onConnectionLost?: () => void
  /** Called synchronously whenever client validation is granted or revoked. */
  onValidationChange?: () => void
  /**
   * Consulted before every request, stream connection, URL and credential header: while it returns false nothing goes
   * to this client's address, health checks included. A second address is open only while its proof holds.
   */
  addressOpen?: () => boolean
  /** Test seams; production aborts an upload after these windows (UPLOAD_STALL_TIMEOUT_MS, UPLOAD_RESPONSE_TIMEOUT_MS, UPLOAD_TIMEOUT_CAP_MS). */
  uploadStallTimeoutMs?: number
  uploadResponseTimeoutMs?: number
  uploadTimeoutMs?: number
}

export class AgentServerClient {
  private configuration: ClientConfiguration
  private scopeController = new AbortController()
  private readonly transportStops = new Set<() => void>()
  private readonly streamNudges = new Set<() => void>()
  private syncPriorityCount = 0
  private readonly syncPriorityWaiters = new Set<() => void>()
  private readonly validationRequired: boolean
  private readonly onAuthorizationFailure?: (error: ServerError | WebSocketConnectionError) => void
  private readonly onServerError?: (error: ServerError) => void
  private readonly onConnectionLost?: () => void
  private readonly onValidationChange?: () => void
  private readonly addressOpen?: () => boolean
  private readonly uploadStallTimeoutMs: number
  private readonly uploadResponseTimeoutMs: number
  private readonly uploadTimeoutMs: number
  private validated: boolean
  private validationRevisionValue = 0
  private disposed = false
  /** getRevalidated's copies: the last tagged body per path, a few chats' worth. */
  private readonly revalidated = new Map<string, { etag: string; value: unknown }>()
  /** Bounded LRU cache for content-addressed `/api/blobs/:sha256` tool output text. */
  private readonly blobCache = new Map<string, CodeDiffResponse>()

  constructor(baseURL: string, token = '', options: AgentServerClientOptions = {}) {
    this.configuration = createConfiguration(baseURL, token)
    this.validationRequired = options.requireValidation === true
    this.onAuthorizationFailure = options.onAuthorizationFailure
    this.onServerError = options.onServerError
    this.onConnectionLost = options.onConnectionLost
    this.onValidationChange = options.onValidationChange
    this.addressOpen = options.addressOpen
    this.uploadStallTimeoutMs = options.uploadStallTimeoutMs ?? UPLOAD_STALL_TIMEOUT_MS
    this.uploadResponseTimeoutMs = options.uploadResponseTimeoutMs ?? UPLOAD_RESPONSE_TIMEOUT_MS
    this.uploadTimeoutMs = options.uploadTimeoutMs ?? UPLOAD_TIMEOUT_CAP_MS
    this.validated = !this.validationRequired
  }

  /** @deprecated Create and dispose client instances instead of reconfiguring one instance. */
  configure(baseURL: string, token: string): void {
    this.assertActive()
    const next = createConfiguration(baseURL, token)
    if (next.baseURL === this.configuration.baseURL && next.token === this.configuration.token) return
    this.stopCurrentScope()
    this.configuration = next
    this.scopeController = new AbortController()
    this.validated = !this.validationRequired
    this.validationRevisionValue += 1
  }

  get isDisposed(): boolean { return this.disposed }
  get isValidated(): boolean { return !this.disposed && this.validated && this.isAddressOpen }
  get serverIdentity(): string | null { return this.configuration.serverIdentity }
  get isAddressOpen(): boolean { return this.addressOpen?.() ?? true }
  /** Learned from semantic sessionPage responses for this connection; null until probed. */
  get semanticPagingSupported(): boolean | null { return this.configuration.semanticPagingSupported }
  /** Learned from /api/health (`skeleton_events_v1`) for this connection. */
  get skeletonEventsSupported(): boolean { return this.configuration.skeletonEventsSupported }
  /** Monotonic epoch used to reject health results older than an invalidation. */
  get validationRevision(): number { return this.validationRevisionValue }

  markValidated(): void {
    this.assertActive()
    if (this.validated) return
    this.validated = true
    this.reportValidationChange()
  }

  /** Return a validation-required client to health-only mode and stop authenticated work. */
  revokeValidation(): void {
    this.assertActive()
    if (!this.validationRequired || !this.validated) return
    this.invalidateValidation()
  }

  get baseURL(): string { return this.configuration.baseURL }

  dispose(): void {
    if (this.disposed) return
    this.disposed = true
    this.validationRevisionValue += 1
    this.stopCurrentScope()
  }

  /**
   * Hold priority for the active chat's timeline sync so non-critical background reads
   * (runtime catalog, jobs, surfaces, per-chat enhancers, warming) yield OkHttp's
   * 5-connection-per-host pool until the active timeline arrives.
   */
  enterSyncPriority(): () => void {
    this.syncPriorityCount += 1
    let released = false
    return () => {
      if (released) return
      released = true
      this.syncPriorityCount = Math.max(0, this.syncPriorityCount - 1)
      if (this.syncPriorityCount === 0) this.flushSyncPriorityWaiters()
    }
  }

  /** Immediately wake streams sleeping in exponential retry backoff after HTTP proved the server reachable. */
  nudgeStreams(): void {
    for (const nudge of [...this.streamNudges]) {
      try { nudge() } catch { /* continue nudging remaining streams */ }
    }
  }

  url(path: string): string {
    this.assertValidated()
    return buildURL(this.configuration.baseURL, path)
  }
  fileURL(sessionId: string, fileId: string): string {
    return this.url(`/api/sessions/${encodeURIComponent(sessionId)}/files/${encodeURIComponent(fileId)}`)
  }
  workspacePreviewURL(sessionId: string, path: string): string {
    return this.url(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/preview?path=${encodeURIComponent(path)}`)
  }
  workspaceDownloadURL(sessionId: string, path: string): string {
    return this.url(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/download?path=${encodeURIComponent(path)}`)
  }
  workspaceAbsolutePreviewURL(sessionId: string, path: string): string {
    return this.url(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/absolute-preview?path=${encodeURIComponent(path)}`)
  }
  workspaceAbsoluteDownloadURL(sessionId: string, path: string): string {
    return this.url(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/absolute-download?path=${encodeURIComponent(path)}`)
  }
  sessionExportURL(sessionId: string, format: ConversationExportFormat): string {
    return this.url(`/api/sessions/${encodeURIComponent(sessionId)}/export?format=${format}`)
  }
  authHeaders(): Record<string, string> {
    this.assertValidated()
    return authHeaders(this.configuration.token)
  }

  async health(): Promise<Health> {
    const configuration = this.configuration
    const health = await this.request<Health>('/api/health', {}, 30_000, true)
    // Same rule as the desktop client: the capability is advertised per server,
    // so only the configuration that made this request learns it.
    if (this.configuration === configuration) {
      configuration.websocketSubprotocolAuth = health.capabilities?.websocket_auth_v1?.available === true
      configuration.sessionSummaryEvents = health.capabilities?.session_summary_events_v1?.available === true
      configuration.skeletonEventsSupported = health.capabilities?.skeleton_events_v1?.available === true
      configuration.serverIdentity = health.server_identity ?? null
      const quicCap = health.capabilities?.adk2_quic_v1
      const nextQuicAddr = quicCap?.available === true && typeof quicCap.quic_port === 'number'
        ? deriveQuicAddr(configuration.baseURL, quicCap.quic_port)
        : null
      const nextCertFingerprint = typeof quicCap?.cert_fingerprint_sha256 === 'string' && quicCap.cert_fingerprint_sha256.length > 0
        ? quicCap.cert_fingerprint_sha256
        : null
      const nextInstanceId = typeof health.server_instance_id === 'string' && health.server_instance_id.length > 0
        ? health.server_instance_id
        : null
      const instanceChanged = Boolean(
        nextInstanceId
        && configuration.adk2ServerInstanceId
        && configuration.adk2ServerInstanceId !== nextInstanceId,
      )
      const endpointChanged = (
        configuration.adk2QuicAddr !== nextQuicAddr
        || configuration.adk2CertFingerprint !== nextCertFingerprint
      )
      if (instanceChanged || endpointChanged) {
        const fleetServerId = configuration.serverIdentity ?? configuration.baseURL
        if (rustCoreAvailable()) {
          for (const existingId of configuration.adk2SessionCache.keys()) {
            void rustFleetRemoveSession(fleetServerId, existingId)
          }
        }
        configuration.adk2SessionCache.clear()
        configuration.adk2ClientLsn = 0
        configuration.adk2ConsecutiveFailures = 0
        configuration.adk2BackoffUntilMs = 0
        configuration.semanticPagingSupported = null
      }
      if (nextInstanceId) configuration.adk2ServerInstanceId = nextInstanceId
      configuration.adk2QuicAddr = nextQuicAddr
      configuration.adk2CertFingerprint = nextCertFingerprint
    }
    return health
  }
  codexServerGoals(): Promise<CodexGoalsConfiguration> {
    return this.request('/api/admin/codex/goals', {}, 30_000, false, 'native-control')
  }
  handoverTemplate(): Promise<HandoverTemplatePreference> {
    return this.request('/api/preferences/handover-template')
  }
  setHandoverTemplate(template: string | null): Promise<HandoverTemplatePreference> {
    return this.request('/api/preferences/handover-template', {
      method: 'PUT', body: JSON.stringify({ template }),
    })
  }
  setCodexServerGoals(enabled: boolean): Promise<CodexGoalsConfiguration> {
    return this.request('/api/admin/codex/goals', {
      method: 'PUT', body: JSON.stringify({ enabled }),
    }, 30_000, false, 'native-control')
  }
  /** Ends every other Codex process holding this chat's thread (see server kill_codex_writers). */
  killCodexWriters(sessionId: string): Promise<CodexKillWritersResult> {
    return this.request(`/api/sessions/${encodeURIComponent(sessionId)}/codex/kill-writers`, { method: 'POST' }, 30_000, false, 'native-control')
  }
  setClaudeToken(token: string): Promise<{ oauth_token_configured: boolean }> {
    return this.request('/api/admin/claude/token', {
      method: 'PUT', body: JSON.stringify({ token }),
    }, 30_000, false, 'native-control')
  }
  /** The server stops the CLI after 10 minutes; a download can take several. */
  async updateRuntimeCli(backend: Backend): Promise<{ output: string; diagnostic: RuntimeDiagnostic }> {
    try {
      return await this.request(`/api/admin/runtimes/${backend}/update`, { method: 'POST' }, 11 * 60_000, false, 'native-control')
    } catch (error) {
      if ((backend === 'cursor' || backend === 'gemini') && error instanceof ServerError
        && (error.status === 422 || (error.status === 404 && error.detail === 'Not Found'))) {
        throw new Error(`Update this AgentsServer to enable ${backend === 'gemini' ? 'Antigravity' : 'Cursor'} CLI updates.`)
      }
      throw error
    }
  }
  serverUpdateStatus(): Promise<ServerUpdateStatus> { return this.get('/api/admin/update') }
  // Hub for SSH-only remote servers (see server/remote_servers.py): the
  // active server can deploy and proxy other AgentsServer installs it
  // reaches by SSH. Never returns a remote's own token; the client keeps
  // using the hub's own token for the `/api/remote/{id}` profile it saves.
  /** `running_job_id`: the deploy or update-all job the hub runs now; a hub from before the field sends none. */
  remoteServers(): Promise<{ servers: RemoteServer[]; running_job_id?: string | null; delegated_hub?: DelegatedHubStatus }> {
    return this.request('/api/admin/remote-servers', {}, 30_000, false, 'native-control')
  }
  delegatedHub(): Promise<{ delegated_hub: DelegatedHubStatus }> {
    return this.request('/api/admin/remote-servers/delegated-hub', {}, 30_000, false, 'native-control')
  }
  setDelegatedHub(input: { remote_id: string; sync_auth?: boolean; reverse_port?: number; proxy_remotes?: boolean; register_self?: boolean }): Promise<{ delegated_hub: DelegatedHubStatus; auth_sync?: DelegatedHubSyncAuthResult | null }> {
    return this.request('/api/admin/remote-servers/delegated-hub', {
      method: 'PUT', body: JSON.stringify(input),
    }, 30_000, false, 'native-control')
  }
  clearDelegatedHub(): Promise<{ delegated_hub: DelegatedHubStatus }> {
    return this.request('/api/admin/remote-servers/delegated-hub', { method: 'DELETE' }, 30_000, false, 'native-control')
  }
  syncDelegatedHubAuth(remoteId?: string): Promise<DelegatedHubSyncAuthResult> {
    return this.request('/api/admin/remote-servers/delegated-hub/sync-auth', {
      method: 'POST',
      body: JSON.stringify(remoteId ? { remote_id: remoteId, promote_standalone_hub: true } : { promote_standalone_hub: true }),
    }, 30_000, false, 'native-control')
  }
  startRemoteDeploy(input: { ssh_host: string; install_dir?: string; name?: string; password?: string }): Promise<{ job_id: string }> {
    return this.request('/api/admin/remote-servers/deploy', {
      method: 'POST', body: JSON.stringify(input),
    }, 30_000, false, 'native-control')
  }
  startRemoteAttach(input: { ssh_host: string; install_dir?: string; name?: string; password?: string }): Promise<{ job_id: string }> {
    return this.request('/api/admin/remote-servers/attach', {
      method: 'POST', body: JSON.stringify(input),
    }, 30_000, false, 'native-control')
  }
  remoteDeployStatus(jobId: string): Promise<RemoteServerDeployJob> {
    return this.request(`/api/admin/remote-servers/deploy/${encodeURIComponent(jobId)}`, {}, 30_000, false, 'native-control')
  }
  cancelRemoteDeploy(jobId: string): Promise<{ cancelled: boolean }> {
    return this.request(`/api/admin/remote-servers/deploy/${encodeURIComponent(jobId)}/cancel`, { method: 'POST' }, 30_000, false, 'native-control')
  }
  removeRemoteServer(remoteId: string): Promise<void> {
    return this.request(`/api/admin/remote-servers/${encodeURIComponent(remoteId)}`, { method: 'DELETE' }, 30_000, false, 'native-control')
  }
  reorderRemoteServers(ids: string[]): Promise<void> {
    return this.request('/api/admin/remote-servers/order', { method: 'PUT', body: JSON.stringify({ ids }) }, 30_000, false, 'native-control')
  }
  /** Same id, new host or install dir (an omitted field stays): the hub deploys there and reports the job, or null when nothing moved. */
  moveRemoteServer(remoteId: string, input: { ssh_host?: string; install_dir?: string }): Promise<{ job_id: string | null }> {
    return this.request(`/api/admin/remote-servers/${encodeURIComponent(remoteId)}`, {
      method: 'PATCH', body: JSON.stringify(input),
    }, 30_000, false, 'native-control')
  }
  /** The same PATCH with only the flag: the hub neither redeploys nor touches the remote's tunnels. */
  setRemoteServerHidden(remoteId: string, hidden: boolean): Promise<{ server: RemoteServer }> {
    return this.request(`/api/admin/remote-servers/${encodeURIComponent(remoteId)}`, {
      method: 'PATCH', body: JSON.stringify({ hidden }),
    }, 30_000, false, 'native-control')
  }
  /** The same PATCH with only the name: the hub keeps the tunnel and moves its ssh alias to the new name. */
  renameRemoteServer(remoteId: string, name: string): Promise<{ server: RemoteServer }> {
    return this.request(`/api/admin/remote-servers/${encodeURIComponent(remoteId)}`, {
      method: 'PATCH', body: JSON.stringify({ name }),
    }, 30_000, false, 'native-control')
  }
  /**
   * One remote as the hub sees it: its health (null: it did not answer the hub) and `deploy_waits`, whether a deploy
   * nobody confirmed would wait for work there. A hub from before the field sends none.
   */
  remoteServerStatus(remoteId: string): Promise<{ health: Health | null; deploy_waits?: boolean | null }> {
    return this.request(`/api/admin/remote-servers/${encodeURIComponent(remoteId)}/status`, {}, 30_000, false, 'native-control')
  }
  /** `force`: the user confirmed that the remote's running work stops. Without it the hub's deploy waits for that work. */
  startRemoteRedeploy(remoteId: string, force: boolean): Promise<{ job_id: string }> {
    return this.request(`/api/admin/remote-servers/${encodeURIComponent(remoteId)}/redeploy`, { method: 'POST', body: JSON.stringify({ force }) }, 30_000, false, 'native-control')
  }
  /**
   * Update & redeploy all on the hub; without force, the servers with running chats come back instead of a job.
   * `hub_first`: a hub with `update_all_hub_first` restarts before it redeploys its remotes; an earlier hub ignores
   * the field and restarts last.
   */
  startHubUpdateAll(force: boolean): Promise<{ job_id: string } | { running: ServerRunningChats[] }> {
    return this.request('/api/admin/remote-servers/update-all', { method: 'POST', body: JSON.stringify({ force, hub_first: true }) }, 30_000, false, 'native-control')
  }
  cancelServerUpdate(scheduleId: string): Promise<ServerUpdateStatus> {
    return this.post('/api/admin/update/cancel', { schedule_id: scheduleId })
  }
  runtimeCatalog(refresh = false): Promise<RuntimeCatalog> {
    return this.get(`/api/runtime/catalog${refresh ? '?refresh=true' : ''}`)
  }
  async runtimeUsage(backend: UsageBackend, sessionId: string, options: { refresh?: boolean } = {}): Promise<ProviderUsageSnapshot> {
    const query = new URLSearchParams({ backend, session_id: sessionId })
    if (options.refresh) query.set('refresh', 'true')
    return parseProviderUsage(await this.request(`/api/runtime/usage?${query}`, {}, 30_000, false, 'native-control'), backend)
  }
  private async sideChatRequest(sessionId: string, path: string, init: RequestInit = {}): Promise<SyncedSideChat> {
    const value = await this.request(`/api/sessions/${encodeURIComponent(sessionId)}/side-chat${path}`, init, 30_000, false, 'native-control')
    return parseSyncedSideChat(value, sessionId)
  }
  readSideChat(sessionId: string): Promise<SyncedSideChat> {
    return this.sideChatRequest(sessionId, '')
  }
  submitSideChat(sessionId: string, input: { request_id: string; question: string; side_chat_id: string; after_request_id?: string; file_ids?: string[] }): Promise<SyncedSideChat> {
    return this.sideChatRequest(sessionId, '', { method: 'POST', body: JSON.stringify(input) })
  }
  stopSideChat(sessionId: string, requestId: string): Promise<SyncedSideChat> {
    return this.sideChatRequest(sessionId, `/requests/${encodeURIComponent(requestId)}`, { method: 'DELETE' })
  }
  clearSideChat(sessionId: string, sideChatId: string): Promise<SyncedSideChat> {
    return this.sideChatRequest(sessionId, `/${encodeURIComponent(sideChatId)}`, { method: 'DELETE' })
  }
  rewindSideChat(sessionId: string, input: SideChatRewindInput): Promise<SyncedSideChat> {
    return this.sideChatRequest(sessionId, '/rewind', { method: 'POST', body: JSON.stringify(input) })
  }
  teamNetworkGet<T>(basePath: string, path: string): Promise<T> {
    return this.request(teamNetworkRequestPath(basePath, path), { redirect: 'error' }, 30_000, false, 'team-network')
  }
  teamNetworkPost<T>(basePath: string, path: string, body: unknown): Promise<T> {
    return this.request(
      teamNetworkRequestPath(basePath, path),
      { method: 'POST', body: JSON.stringify(body) },
      30_000,
      false,
      'team-network',
    )
  }
  async sessions(): Promise<Session[]> {
    // load-bearing: the server keeps these two keys sparse in summary rows on
    // purpose (agent_server.public_session, pinned by test_emergency_alerts) and
    // sends the explicit null/0 tombstone only on the emergency stream. This
    // store merges list rows over the retained session by spreading, so a
    // summary consumer must restore the tombstone itself or an alert another
    // client already acknowledged would survive here.
    const normalizeSummary = (session: Session): Session => 'emergency_alert' in session
      ? session
      : { ...session, emergency_alert: null, unacknowledged_emergency_count: 0 }
    const scope = this.captureScope()
    const config = scope.configuration
    if (config.adk2QuicAddr && rustCoreAvailable() && Date.now() >= config.adk2BackoffUntilMs) {
      const synced = await this.syncSessionsViaAdk2Quic(scope, normalizeSummary)
      this.assertScopeActive(scope)
      if (synced !== null) return synced
    }
    this.assertScopeActive(scope)
    return this.getRevalidated('/api/sessions?summary=true', ({ sessions }: { sessions: Session[] }) => sessions.map(normalizeSummary))
  }

  private syncSessionsViaAdk2Quic(
    scope: ClientScope,
    normalizeSummary: (session: Session) => Session,
  ): Promise<Session[] | null> {
    const config = scope.configuration
    const run = config.adk2SyncChain.then(async (): Promise<Session[] | null> => {
      let resetPerformed = false
      const fleetServerId = config.serverIdentity ?? config.baseURL
      for (let page = 0; page < ADK2_QUIC_MAX_SYNC_PAGES; page += 1) {
        this.assertScopeActive(scope)
        if (!config.adk2QuicAddr || Date.now() < config.adk2BackoffUntilMs) return null
        const sentClientLsn = config.adk2ClientLsn
        const quic = await rustQuicSyncDeltaAsync<Session>({
          id: fleetServerId,
          name: fleetServerId,
          server_url: config.baseURL,
          quic_addr: config.adk2QuicAddr,
          cert_fingerprint_sha256: config.adk2CertFingerprint,
          access_token: config.token,
          server_identity: config.serverIdentity,
        }, sentClientLsn, [])
        this.assertScopeActive(scope)
        if (this.configuration !== config) {
          this.throwScopeAbort(scope.signal)
        }
        if (!quic?.ok || !Array.isArray(quic.sessions)) {
          config.adk2ConsecutiveFailures += 1
          const delayMs = Math.min(
            ADK2_QUIC_BACKOFF_INITIAL_MS * 2 ** (config.adk2ConsecutiveFailures - 1),
            ADK2_QUIC_BACKOFF_MAX_MS,
          )
          config.adk2BackoffUntilMs = Date.now() + delayMs
          return null
        }
        config.adk2ConsecutiveFailures = 0
        config.adk2BackoffUntilMs = 0

        const deltaInstanceId = extractAdk2ServerInstanceId(quic)
        const instanceChanged = Boolean(
          deltaInstanceId
          && config.adk2ServerInstanceId
          && config.adk2ServerInstanceId !== deltaInstanceId,
        )
        const serverLsn = typeof quic.server_global_lsn === 'number' && Number.isFinite(quic.server_global_lsn)
          ? quic.server_global_lsn
          : null
        const lsnRegressed = serverLsn !== null && sentClientLsn > serverLsn

        if (instanceChanged || lsnRegressed) {
          for (const existingId of config.adk2SessionCache.keys()) {
            void rustFleetRemoveSession(fleetServerId, existingId)
          }
          config.adk2SessionCache.clear()
          config.adk2ClientLsn = 0
          if (deltaInstanceId) config.adk2ServerInstanceId = deltaInstanceId
          if (!resetPerformed && sentClientLsn > 0) {
            resetPerformed = true
            continue
          }
        } else if (deltaInstanceId) {
          config.adk2ServerInstanceId = deltaInstanceId
        }

        for (const sess of quic.sessions) {
          config.adk2SessionCache.set(sess.id, normalizeSummary(sess))
        }
        for (const delId of quic.session_deletes ?? []) {
          config.adk2SessionCache.delete(delId)
          void rustFleetRemoveSession(fleetServerId, delId)
        }
        if (serverLsn !== null) {
          config.adk2ClientLsn = serverLsn
        }

        if (quic.has_more === true) {
          if (serverLsn === null || serverLsn <= sentClientLsn) {
            config.adk2SessionCache.clear()
            config.adk2ClientLsn = 0
            return null
          }
          continue
        }

        return Array.from(config.adk2SessionCache.values()).sort(compareAdk2Sessions)
      }
      config.adk2SessionCache.clear()
      config.adk2ClientLsn = 0
      return null
    })
    config.adk2SyncChain = run.then(() => undefined, () => undefined)
    return run
  }
  async jobs(): Promise<Job[]> { return (await this.get<{ jobs: Job[] }>('/api/jobs')).jobs }

  workspaceInfo(sessionId: string): Promise<WorkspaceInfo> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/workspace`)
  }
  workspaceEntries(sessionId: string, path = '', offset = 0, limit = 500): Promise<WorkspaceEntriesPage> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/entries?path=${encodeURIComponent(path)}&offset=${offset}&limit=${limit}`)
  }
  workspaceSearch(sessionId: string, query = '', limit = 100): Promise<WorkspaceSearchPage> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/search?q=${encodeURIComponent(query)}&limit=${limit}`)
  }
  completeWorkingDirectory(path: string, limit = 24): Promise<WorkingDirectoryCompletion> {
    const query = new URLSearchParams({ path, limit: String(limit) })
    return this.get(`/api/working-directories/complete?${query}`)
  }
  workspaceFile(sessionId: string, path: string, options?: RequestDownloadOptions): Promise<WorkspaceFile> {
    const endpoint = `/api/sessions/${encodeURIComponent(sessionId)}/workspace/file?path=${encodeURIComponent(path)}`
    if (options?.onProgress) return this.getJsonWithProgress<WorkspaceFile>(endpoint, 60_000, options)
    return this.get(endpoint)
  }
  workspaceAbsoluteFile(sessionId: string, path: string, options?: RequestDownloadOptions): Promise<WorkspaceFile> {
    const endpoint = `/api/sessions/${encodeURIComponent(sessionId)}/workspace/absolute-file?path=${encodeURIComponent(path)}`
    if (options?.onProgress) return this.getJsonWithProgress<WorkspaceFile>(endpoint, 60_000, options)
    return this.get(endpoint)
  }
  workspaceWriteFile(sessionId: string, path: string, content: string, expectedRevision: string): Promise<WorkspaceFile> {
    return this.put(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/file`, {
      path,
      content,
      expected_revision: expectedRevision,
    })
  }
  workspaceCreateEntry(sessionId: string, path: string, kind: 'file' | 'directory'): Promise<WorkspaceCreateResult> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/entry`, { path, kind })
  }
  workspaceRenameEntry(sessionId: string, path: string, newName: string, expectedRevision: string): Promise<WorkspaceRenameResult> {
    return this.patch(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/entry`, {
      path,
      new_name: newName,
      expected_revision: expectedRevision,
    })
  }
  workspaceRemoveEntry(sessionId: string, path: string, expectedRevision: string, recursive = false): Promise<WorkspaceRemoveResult> {
    const query = new URLSearchParams({
      path,
      expected_revision: expectedRevision,
      recursive: String(recursive),
    })
    return this.delete(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/entry?${query}`)
  }

  async createSession(input: CreateSessionInput): Promise<Session> {
    if (input.providerId && input.backend === 'gemini' && !/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(input.providerId)) {
      throw new Error('Antigravity requires a canonical conversation UUID.')
    }
    return (await this.post<{ session: Session }>('/api/sessions', {
      title: input.title,
      folder: input.folder,
      cwd: input.cwd,
      backend: input.backend,
      model: input.model || null,
      effort: input.effort || null,
      system_prompt: input.system_prompt || null,
      provider_jobs_access: input.provider_jobs_access ?? null,
      provider_session_id: input.providerId || null,
      // Cursor history arrives only as a snapshot through bulk import.
      import_history: Boolean(input.providerId) && input.backend !== 'cursor' && input.backend !== 'gemini',
    })).session
  }
  /** Full rows carry each chat's provider IDs, which the summary list omits. */
  async sessionsWithProviderIds(): Promise<Session[]> {
    return (await this.get<{ sessions: Session[] }>('/api/sessions')).sessions
  }
  async listLocalSessions(limit: number, includeCursor = false, includeGemini = false, backend?: Backend): Promise<LocalSessionCandidate[]> {
    const response = await this.get<unknown>(`/api/local-sessions?limit=${limit}${includeCursor ? '&include_cursor=true' : ''}${includeGemini ? '&include_gemini=true' : ''}${backend ? `&backend=${encodeURIComponent(backend)}` : ''}`)
    return parseLocalSessionCandidatesResponse(response, limit)
  }
  async bulkImportSessions(items: BulkImportSessionItem[]): Promise<BulkImportSessionResult[]> {
    const response = await this.request<unknown>('/api/sessions/bulk-import', { method: 'POST', body: JSON.stringify({ items }) }, LOCAL_SESSION_IMPORT_REQUEST_TIMEOUT_MS)
    return parseBulkImportSessionResultsResponse(response, items)
  }

  async updateSession(sessionId: string, patch: Partial<Session>): Promise<Session> {
    return (await this.patch<{ session: Session }>(`/api/sessions/${encodeURIComponent(sessionId)}`, patch)).session
  }
  async reloadProvider(sessionId: string): Promise<ProviderReloadResult> {
    try {
      return await this.post<ProviderReloadResult>(
        `/api/sessions/${encodeURIComponent(sessionId)}/provider/reload`,
        {},
      )
    } catch (error) {
      const routeIsUnavailable = error instanceof ServerError && (
        [405, 501].includes(error.status)
        || (error.status === 404 && error.message.trim().toLowerCase() === 'not found')
      )
      if (routeIsUnavailable) {
        throw new Error('This AgentsServer version does not support reloading a chat agent. Update the server and try again.')
      }
      throw error
    }
  }
  async deleteSession(sessionId: string): Promise<boolean> {
    const config = this.configuration
    const result = await this.delete<{ deleted?: boolean }>(`/api/sessions/${encodeURIComponent(sessionId)}`)
    const deleted = result.deleted !== false
    if (deleted && this.configuration === config) {
      config.adk2SessionCache.delete(sessionId)
      if (rustCoreAvailable()) {
        void rustFleetRemoveSession(config.serverIdentity ?? config.baseURL, sessionId)
      }
    }
    return deleted
  }
  async listSurfaces(): Promise<Surface[]> { return (await this.get<{ surfaces: Surface[] }>('/api/surfaces')).surfaces }
  async createSurface(input: CreateSurfaceInput): Promise<Surface> { return (await this.post<{ surface: Surface }>('/api/surfaces', input)).surface }
  async updateSurface(surfaceId: string, patch: UpdateSurfaceInput): Promise<Surface> {
    return (await this.patch<{ surface: Surface }>(`/api/surfaces/${encodeURIComponent(surfaceId)}`, patch)).surface
  }
  async deleteSurface(surfaceId: string): Promise<void> { await this.delete(`/api/surfaces/${encodeURIComponent(surfaceId)}`) }
  async reorderSurfaces(ids: string[]): Promise<Surface[]> { return (await this.put<{ surfaces: Surface[] }>('/api/surfaces/order', { ids })).surfaces }
  /** The shared folder order; null until a client first sends one. */
  folderOrder(): Promise<{ order: string[] | null; revision: number }> { return this.get('/api/folders/order') }
  /** Replaces the whole order; the server trims names, drops empty and repeated ones, and answers with what it keeps. */
  putFolderOrder(order: string[]): Promise<FolderOrder> { return this.put('/api/folders/order', { order }) }
  forkSession(sessionId: string): Promise<{ session: Session; sessions?: Session[] }> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/fork`, {})
  }
  /**
   * `expectedLatestSeq` is the highest event seq this client has received for
   * the chat. Anything appended after it also lies after the target turn, so a
   * stale guard is retried once with the server's value; a refreshing Codex
   * sign-in (`rewind_provider_busy`) is retried once after its advertised delay.
   */
  /** Removes what history sync appended after the chat's first turn and syncs again. */
  reloadHistory(sessionId: string): Promise<SessionHistoryReloadResult> {
    return this.post<SessionHistoryReloadResult>(`/api/sessions/${encodeURIComponent(sessionId)}/history/reload`, {})
  }

  async rewindSession(sessionId: string, toRunId: string, expectedLatestSeq: number, toSeq?: number): Promise<SessionRewindResult> {
    const rewind = (latestSeq: number) => this.request<SessionRewindResult>(`/api/sessions/${encodeURIComponent(sessionId)}/rewind`, {
      method: 'POST', body: JSON.stringify({ to_run_id: toRunId, to_seq: toSeq, expected_latest_seq: latestSeq, confirmed: true }),
    }, REWIND_REQUEST_TIMEOUT_MS)
    let latestSeq = expectedLatestSeq
    let staleRetried = false
    let busyRetried = false
    for (;;) {
      try {
        return await rewind(latestSeq)
      } catch (error) {
        const detail = error instanceof ServerError && error.status === 409
          ? error.detail as { code?: unknown; latest_seq?: unknown; latest_event_seq?: unknown; retry_after_seconds?: unknown } | undefined
          : undefined
        const serverLatestSeq = detail?.latest_seq ?? detail?.latest_event_seq
        if (detail?.code === 'stale_latest_seq' && !staleRetried && Number.isSafeInteger(serverLatestSeq)) {
          staleRetried = true
          latestSeq = serverLatestSeq as number
          continue
        }
        if (detail?.code === 'rewind_provider_busy' && !busyRetried) {
          busyRetried = true
          const seconds = typeof detail.retry_after_seconds === 'number' && detail.retry_after_seconds > 0 ? detail.retry_after_seconds : 5
          await new Promise(resolve => setTimeout(resolve, Math.min(seconds, 30) * 1_000))
          continue
        }
        throw error
      }
    }
  }
  workspaceGitStatus(sessionId: string): Promise<WorkspaceGitStatus> {
    return this.request(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/git`, {}, 40_000, false, 'native-control')
  }
  workspaceGitDiff(sessionId: string, path: string, view: WorkspaceGitView): Promise<WorkspaceGitDiff> {
    return this.request(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/git/diff?path=${encodeURIComponent(path)}&view=${view}`, {}, 40_000, false, 'native-control')
  }
  workspaceGitConflict(sessionId: string, path: string): Promise<WorkspaceGitConflict> {
    return this.request(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/git/conflict?path=${encodeURIComponent(path)}`, {}, 40_000, false, 'native-control')
  }
  /**
   * Returns the status after the action. A stage or unstage rejected with
   * 409 `git_stale_revision` re-reads the status and is retried once against
   * the current revision (same shape as rewindSession's stale guard); any
   * other rejection, including a second stale one, surfaces to the caller.
   */
  async workspaceGitAction(sessionId: string, input: WorkspaceGitAction): Promise<WorkspaceGitStatus> {
    const post = (action: WorkspaceGitAction) => this.request<WorkspaceGitStatus>(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/git/action`, {
      method: 'POST', body: JSON.stringify(action),
    }, 120_000, false, 'native-control')
    try {
      return await post(input)
    } catch (error) {
      if (!retriesStaleGitAction(input.action, error)) throw error
      const current = await this.workspaceGitStatus(sessionId)
      return post({ ...input, expected_revision: current.revision })
    }
  }
  restoreCheckpoint(sessionId: string, runId: string, expectedRevision: string): Promise<WorkspaceGitStatus> {
    return this.request(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/git/checkpoint/restore`, {
      method: 'POST', body: JSON.stringify({ run_id: runId, expected_revision: expectedRevision, confirmed: true }),
    }, 120_000, false, 'native-control')
  }
  async reorderSession(sessionId: string, targetId: string, placement: 'before' | 'after', targetFolder?: string): Promise<Session[]> {
    return (await this.post<{ sessions: Session[] }>(`/api/sessions/${encodeURIComponent(sessionId)}/order`, { target_id: targetId, placement, ...(targetFolder ? { target_folder: targetFolder } : {}) })).sessions
  }
  async markRead(sessionId: string, seq?: number | null): Promise<Session> {
    return (await this.post<{ session: Session }>(`/api/sessions/${encodeURIComponent(sessionId)}/read`, { last_read_agent_event_seq: seq ?? null })).session
  }
  async markUnread(sessionId: string): Promise<Session> {
    return (await this.post<{ session: Session }>(`/api/sessions/${encodeURIComponent(sessionId)}/unread`, {})).session
  }

  async acknowledgeEmergency(sessionId: string, alertId: string): Promise<Session> {
    return (await this.post<{ session: Session }>(`/api/sessions/${encodeURIComponent(sessionId)}/emergency/acknowledge`, {
      expected_alert_id: alertId,
    })).session
  }

  /** `prefetch`: a background read for the cache, not an open; the server starts nothing an open would. */
  async sessionPage(sessionId: string, options: { after?: number; before?: number; limit?: number; tail?: boolean; visible?: boolean; compact?: boolean; pageMode?: 'semantic'; prefetch?: boolean; skeleton?: boolean } = {}): Promise<TimelinePage> {
    const query = new URLSearchParams()
    if (options.after != null) query.set('after', String(options.after))
    if (options.before != null) query.set('before', String(options.before))
    query.set('limit', String(options.limit ?? 240))
    query.set('tail', String(options.tail ?? true))
    query.set('visible', String(options.visible ?? true))
    if (options.compact === true) query.set('compact', 'true')
    if (options.pageMode === 'semantic') query.set('page_mode', 'semantic')
    if (options.prefetch === true) query.set('prefetch', 'true')
    const configuration = this.configuration
    if ((options.skeleton ?? configuration.skeletonEventsSupported) === true) {
      query.set('skeleton', 'true')
    }
    const response = await this.get<SessionResponse>(`/api/sessions/${encodeURIComponent(sessionId)}?${query}`, TIMELINE_REQUEST_TIMEOUT_MS)
    const semanticRequested = options.pageMode === 'semantic'
    const semanticHonored = semanticRequested && response.semantic_item_count != null
    if (semanticRequested && this.configuration === configuration) {
      configuration.semanticPagingSupported = semanticHonored
    }
    const nextSemanticBefore = response.next_semantic_before ?? null
    return {
      session: response.session,
      events: response.events,
      queued_turns: response.queued_turns ?? [],
      has_more: semanticHonored
        ? (response.semantic_omitted_before ?? response.events_omitted_before ?? 0) > 0
        : (response.events_omitted_before ?? 0) > 0,
      before: response.events[0]?.seq ?? null,
      next_before: semanticHonored
        ? nextSemanticBefore
        : response.next_before ?? response.events[0]?.seq ?? null,
      total: response.event_count ?? null,
      latest_seq: response.latest_seq ?? (response.events.length ? eventsEndSeq(response.events) : null),
      events_omitted_before: response.events_omitted_before ?? 0,
      events_omitted_after: response.events_omitted_after ?? 0,
      semantic_item_count: response.semantic_item_count ?? null,
      semantic_total: response.semantic_total ?? null,
      semantic_omitted_before: response.semantic_omitted_before ?? null,
      semantic_omitted_after: response.semantic_omitted_after ?? null,
      next_semantic_before: nextSemanticBefore,
      semantic_paging: semanticRequested ? semanticHonored : null,
    }
  }

  timelineIndex(sessionId: string): Promise<TimelineIndex> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/timeline-index`)
  }
  runTrace(
    sessionId: string,
    runId: string,
    anchorSeq: number,
    afterSeq = 0,
    limit = 160,
  ): Promise<TimelineTracePage> {
    const query = new URLSearchParams()
    const normalizedAnchor = Math.max(0, Math.floor(anchorSeq))
    // A zero anchor is not an actual timeline occurrence. Omitting it lets the
    // server select the newest occurrence of a reused run ID instead of
    // accidentally binding the request to the start of history.
    if (normalizedAnchor > 0) query.set('anchor_seq', String(normalizedAnchor))
    query.set('after_seq', String(Math.max(0, Math.floor(afterSeq))))
    query.set('limit', String(limit))
    return this.get(
      `/api/sessions/${encodeURIComponent(sessionId)}/runs/${encodeURIComponent(runId)}/trace?${query}`,
      TIMELINE_REQUEST_TIMEOUT_MS,
    )
  }
  async jobRuns(
    sessionId: string,
    jobId: string,
    beforeSeq?: number | null,
    limit = 20,
  ): Promise<JobRunHistoryPage> {
    const query = new URLSearchParams({ limit: String(limit) })
    if (beforeSeq != null) query.set('before_seq', String(beforeSeq))
    const response = await this.get<Omit<JobRunHistoryPage, 'supported'>>(
      `/api/sessions/${encodeURIComponent(sessionId)}/jobs/${encodeURIComponent(jobId)}/runs?${query}`,
      TIMELINE_REQUEST_TIMEOUT_MS,
    )
    return { ...response, supported: true }
  }
  codeDiff(sessionId: string, runId: string): Promise<CodeDiffResponse> {
    return this.requestBoundedText(
      `/api/sessions/${encodeURIComponent(sessionId)}/diffs/${encodeURIComponent(runId)}`,
      CODE_DIFF_MAX_BYTES,
    )
  }
  async blobText(sha256: string, maxBytes = CODE_DIFF_MAX_BYTES): Promise<CodeDiffResponse> {
    const normalized = sha256.trim().toLowerCase()
    if (!/^[0-9a-f]{64}$/u.test(normalized)) {
      throw new Error('Invalid blob digest')
    }
    const cached = this.blobCache.get(normalized)
    if (cached) {
      this.blobCache.delete(normalized)
      this.blobCache.set(normalized, cached)
      return cached
    }
    const scope = this.captureScope()
    const headers = new Headers(authHeaders(scope.configuration.token))
    headers.set('Accept', 'text/plain')
    const response = await this.fetchWithTimeout(
      buildURL(scope.configuration.baseURL, `/api/blobs/${normalized}`),
      { headers },
      30_000,
      scope.signal,
    )
    if (!response.ok) {
      const error = await this.serverError(response)
      this.assertScopeActive(scope)
      this.reportServerError(error)
      this.revokeForAuthorizationFailure(error)
      throw error
    }
    const contentLengthHeader = response.headers.get('content-length')
    const contentLength = contentLengthHeader && /^\d+$/u.test(contentLengthHeader) ? Number(contentLengthHeader) : null
    if (contentLength != null && contentLength > maxBytes * 4) {
      try { await response.body?.cancel() } catch { /* ignore */ }
      this.assertScopeActive(scope)
      return { text: '', truncated: true }
    }
    const raw = await response.text()
    this.assertScopeActive(scope)
    const result: CodeDiffResponse = {
      text: raw.length > maxBytes ? raw.slice(0, maxBytes) : raw,
      truncated: raw.length > maxBytes,
    }
    this.blobCache.delete(normalized)
    this.blobCache.set(normalized, result)
    if (this.blobCache.size > MAX_REVALIDATED_COPIES) {
      this.blobCache.delete(this.blobCache.keys().next().value!)
    }
    return result
  }
  listCanvases(sessionId: string): Promise<{ canvases: CanvasSummary[]; capability?: { runtime_version?: string | null } }> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/canvases`)
  }
  /** The record without its source, about half of the download. A server without the `source` option sends the source too. */
  getCanvas(sessionId: string, name: string, options?: RequestDownloadOptions): Promise<CanvasRecord> {
    // The server compiles the report on first read (agentsdock_canvas.COMPILE_TIMEOUT_SECONDS = 180).
    const endpoint = `/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}?source=false`
    if (options?.onProgress) return this.getJsonWithProgress<CanvasRecord>(endpoint, 180_000, options)
    return this.get(endpoint, 180_000)
  }
  /** The source, with the revision it belongs to, for a record that came without it. */
  getCanvasSource(sessionId: string, name: string, options?: RequestDownloadOptions): Promise<{ source: string; revision: number }> {
    const endpoint = `/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}/source`
    if (options?.onProgress) return this.getJsonWithProgress<{ source: string; revision: number }>(endpoint, 180_000, options)
    return this.get(endpoint, 180_000)
  }
  getCanvasState(sessionId: string, name: string): Promise<{ state: Record<string, unknown> }> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}/state`)
  }
  putCanvasState(sessionId: string, name: string, state: Record<string, unknown>): Promise<{ state: Record<string, unknown> }> {
    return this.put(`/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}/state`, { state })
  }
  /** Saves an edited source; the server answers 409 when the canvas changed after `baseRevision`. */
  putCanvasSource(sessionId: string, name: string, source: string, baseRevision: number): Promise<CanvasRecord> {
    // A save sends the source and waits for the compiled record: the same limit as getCanvas.
    return this.request(`/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}/source`, {
      method: 'PUT', body: JSON.stringify({ source, base_revision: baseRevision }),
    }, 180_000)
  }
  listCanvasComments(sessionId: string, name: string): Promise<{ threads: CanvasCommentThread[] }> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}/comments`)
  }
  /** Stores the thread and starts its turn; the server refuses both together. */
  createCanvasComment(sessionId: string, name: string, anchor: CanvasCommentAnchor, input: CanvasCommentInput): Promise<{ thread: CanvasCommentThread }> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}/comments`, { anchor, ...input })
  }
  replyCanvasComment(sessionId: string, name: string, threadId: string, input: CanvasCommentInput): Promise<{ thread: CanvasCommentThread }> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}/comments/${encodeURIComponent(threadId)}/messages`, input)
  }
  setCanvasCommentStatus(sessionId: string, name: string, threadId: string, status: CanvasCommentThread['status']): Promise<{ thread: CanvasCommentThread }> {
    return this.patch(`/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}/comments/${encodeURIComponent(threadId)}`, { status })
  }
  deleteCanvasComment(sessionId: string, name: string, threadId: string): Promise<{ deleted: string }> {
    return this.delete(`/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}/comments/${encodeURIComponent(threadId)}`)
  }
  /** shell.html / vendor.js for the Canvas page: text bodies, so this bypasses request()'s JSON decoding. */
  async canvasRuntimeAsset(asset: 'shell.html' | 'vendor.js', options?: RequestDownloadOptions): Promise<string> {
    const endpoint = `/api/canvas-runtime/${asset}`
    if (options?.onProgress) return this.getTextWithProgress(endpoint, 60_000, options)
    const scope = this.captureScope()
    const response = await this.fetchWithTimeout(
      buildURL(scope.configuration.baseURL, endpoint),
      { headers: authHeaders(scope.configuration.token) },
      60_000,
      scope.signal,
    )
    if (!response.ok) {
      const error = await this.serverError(response)
      this.assertScopeActive(scope)
      this.reportServerError(error)
      this.revokeForAuthorizationFailure(error)
      throw error
    }
    const text = await response.text()
    this.assertScopeActive(scope)
    return text
  }
  async searchTimeline(sessionId: string, query: string, limit = 50): Promise<TimelineSearchResult[]> {
    const params = new URLSearchParams({ q: query, limit: String(limit) })
    return (await this.get<{ results?: TimelineSearchResult[] }>(`/api/sessions/${encodeURIComponent(sessionId)}/search?${params}`)).results ?? []
  }
  async searchSessions(query: string, limit = 80): Promise<TimelineSearchResult[]> {
    const params = new URLSearchParams({ q: query, limit: String(limit) })
    return (await this.get<{ results?: TimelineSearchResult[] }>(`/api/search?${params}`)).results ?? []
  }

  sendTurn(
    sessionId: string,
    prompt: string,
    fileIds: string[],
    model?: string | null,
    effort?: string | null,
    clientCapabilities: readonly string[] = [],
    chatReferences: readonly ChatReference[] = [],
    teamReferences: readonly TeamReference[] = [],
    skillSelection?: ProviderCommandSelection,
    clientRequestId?: string,
  ): Promise<{ session: Session; event?: Event; queued?: boolean; queued_id?: string; position?: number }> {
    const body: Record<string, unknown> = {
      prompt,
      file_ids: fileIds,
      model: model ?? '',
      effort: effort ?? '',
    }
    // Interactive requests can pause waiting for an approval or user answer.
    // Mobile callers must opt in only after they can surface those prompts.
    if (clientCapabilities.length) body.client_capabilities = [...clientCapabilities]
    if (chatReferences.length) body.chat_references = chatReferences.map(reference => ({ ...reference }))
    if (teamReferences.length) body.team_references = teamReferences.map(reference => ({ ...reference }))
    // Only the opaque id and revision travel; the server rejects anything else.
    if (skillSelection) body.skill_selection = { id: skillSelection.id, revision: skillSelection.revision }
    if (clientRequestId) body.client_request_id = clientRequestId
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/turns`, body)
  }
  providerCommands(sessionId: string, refresh = false): Promise<ProviderCommandsSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/provider-commands?refresh=${refresh ? 'true' : 'false'}`)
  }
  async stopTurn(sessionId: string): Promise<TurnStopResult> {
    const response = await this.post<Partial<TurnStopResult>>(`/api/sessions/${encodeURIComponent(sessionId)}/stop`, {})
    return {
      ...response,
      // Older servers returned only { ok: true }. Preserve that compatibility
      // while retaining all additive acknowledgement fields on newer servers.
      stopped: response.stopped ?? response.ok ?? true,
    }
  }

  codexRuntime(sessionId: string): Promise<CodexRuntimeSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/codex/runtime`)
  }

  async resolveCodexInteraction(
    sessionId: string,
    interactionId: string,
    response: Record<string, JsonValue>,
  ): Promise<CodexPendingInteraction> {
    return (await this.post<{ interaction: CodexPendingInteraction }>(
      `/api/sessions/${encodeURIComponent(sessionId)}/codex/interactions/${encodeURIComponent(interactionId)}/resolve`,
      { response },
    )).interaction
  }

  claudeRuntime(sessionId: string): Promise<ClaudeRuntimeSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/claude/runtime`)
  }

  claudeMcp(sessionId: string): Promise<ClaudeMcpSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/claude/mcp`)
  }

  controlClaudeMcp(sessionId: string, input: ClaudeMcpControlInput): Promise<ClaudeMcpSnapshot> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/claude/mcp`, input)
  }

  setClaudeGoal(sessionId: string, condition: string): Promise<ClaudeRuntimeSnapshot> {
    return this.put(`/api/sessions/${encodeURIComponent(sessionId)}/claude/goal`, { condition })
  }

  clearClaudeGoal(sessionId: string): Promise<ClaudeRuntimeSnapshot> {
    return this.delete(`/api/sessions/${encodeURIComponent(sessionId)}/claude/goal`)
  }

  /** The Antigravity CLI's `/goal <objective>` as the chat's next turn; a running turn is stopped first. */
  setGeminiGoal(sessionId: string, objective: string): Promise<{ accepted: boolean }> {
    return this.put(`/api/sessions/${encodeURIComponent(sessionId)}/gemini/goal`, { objective })
  }

  /** The CLI's `/goal clear`; a running turn is stopped first. */
  clearGeminiGoal(sessionId: string): Promise<{ accepted: boolean }> {
    return this.delete(`/api/sessions/${encodeURIComponent(sessionId)}/gemini/goal`)
  }

  cursorRuntime(sessionId: string): Promise<CursorRuntimeSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/cursor/runtime`)
  }

  setCursorGoal(sessionId: string, input: CursorGoalInput): Promise<CursorRuntimeSnapshot> {
    return this.put(`/api/sessions/${encodeURIComponent(sessionId)}/cursor/goal`, input)
  }

  clearCursorGoal(sessionId: string): Promise<CursorRuntimeSnapshot> {
    return this.delete(`/api/sessions/${encodeURIComponent(sessionId)}/cursor/goal`)
  }

  refreshClaudeContextUsage(sessionId: string): Promise<ClaudeRuntimeSnapshot> {
    return this.post(
      `/api/sessions/${encodeURIComponent(sessionId)}/claude/context-usage/refresh`,
      {},
    )
  }

  async resolveClaudeInteraction(
    sessionId: string,
    interactionId: string,
    response: Record<string, JsonValue>,
  ): Promise<ClaudePendingInteraction> {
    return (await this.post<{ interaction: ClaudePendingInteraction }>(
      `/api/sessions/${encodeURIComponent(sessionId)}/claude/interactions/${encodeURIComponent(interactionId)}/resolve`,
      { response },
    )).interaction
  }

  getSessionInteractions(
    sessionId: string,
  ): Promise<{ session_id: string; pending_interactions: ProviderPendingInteraction[] }> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/interactions`)
  }

  async resolveSessionInteraction(
    sessionId: string,
    interactionId: string,
    response: Record<string, JsonValue>,
  ): Promise<ProviderPendingInteraction> {
    return (await this.post<{ interaction: ProviderPendingInteraction }>(
      `/api/sessions/${encodeURIComponent(sessionId)}/interactions/${encodeURIComponent(interactionId)}/resolve`,
      { response },
    )).interaction
  }

  codexGoal(sessionId: string): Promise<CodexGoalSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/codex/goal`)
  }

  setCodexGoal(sessionId: string, input: CodexGoalInput): Promise<CodexGoalSnapshot> {
    return this.put(`/api/sessions/${encodeURIComponent(sessionId)}/codex/goal`, input)
  }

  clearCodexGoal(sessionId: string): Promise<CodexGoalSnapshot> {
    return this.delete(`/api/sessions/${encodeURIComponent(sessionId)}/codex/goal`)
  }

  compactCodexThread(sessionId: string): Promise<CodexOperationAccepted> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/codex/compact`, {})
  }

  /** Runs Claude's native /compact as one validated command turn with lifecycle rows. */
  compactClaudeContext(sessionId: string): Promise<CodexOperationAccepted> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/claude/compact`, {})
  }

  rollbackCodexThread(sessionId: string, input: CodexRollbackInput): Promise<CodexRollbackResult> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/codex/rollback`, input)
  }

  reviewCodexThread(sessionId: string, input: CodexReviewInput): Promise<CodexOperationAccepted> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/codex/review`, {
      target: input.target,
      delivery: input.delivery ?? 'inline',
    })
  }

  shellCodexThread(sessionId: string, input: CodexShellInput): Promise<CodexOperationAccepted> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/codex/shell`, input)
  }

  async backgroundActivity(sessionId: string): Promise<BackgroundActivityItem[]> {
    return (await this.get<{ items: BackgroundActivityItem[] }>(`/api/sessions/${encodeURIComponent(sessionId)}/background-activity`)).items
  }

  async stopBackgroundActivity(sessionId: string, id: string): Promise<boolean> {
    return (await this.post<{ stopped: boolean }>(`/api/sessions/${encodeURIComponent(sessionId)}/background-activity/stop`, { id })).stopped
  }

  codexBackgroundTerminals(sessionId: string): Promise<CodexBackgroundTerminalsSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/codex/background-terminals`)
  }

  async terminateCodexBackgroundTerminal(
    sessionId: string,
    input: CodexBackgroundTerminalTerminateInput,
  ): Promise<boolean> {
    return (await this.post<{ terminated: boolean }>(
      `/api/sessions/${encodeURIComponent(sessionId)}/codex/background-terminals/terminate`,
      input,
    )).terminated
  }

  async cleanCodexBackgroundTerminals(
    sessionId: string,
    input: CodexBackgroundTerminalsCleanInput,
  ): Promise<boolean> {
    return (await this.post<{ cleaned: boolean }>(
      `/api/sessions/${encodeURIComponent(sessionId)}/codex/background-terminals/clean`,
      input,
    )).cleaned
  }
  async queue(sessionId: string): Promise<QueuedTurn[]> {
    return (await this.sessionPage(sessionId, { limit: 1, tail: true, visible: false })).queued_turns
  }
  subagents(sessionId: string, limit = 64): Promise<SubagentSnapshot> {
    return this.getRevalidated(`/api/sessions/${encodeURIComponent(sessionId)}/subagents?limit=${limit}`)
  }
  async updateQueued(
    sessionId: string,
    queuedId: string,
    prompt: string,
    chatReferences?: readonly ChatReference[],
    clientCapabilities?: readonly string[],
    teamReferences?: readonly TeamReference[],
  ): Promise<void> {
    await this.patch(`/api/sessions/${encodeURIComponent(sessionId)}/queue/${encodeURIComponent(queuedId)}`, {
      prompt,
      ...(chatReferences ? { chat_references: chatReferences.map(reference => ({ ...reference })) } : {}),
      ...(clientCapabilities ? { client_capabilities: [...clientCapabilities] } : {}),
      ...(teamReferences ? { team_references: teamReferences.map(reference => ({ ...reference })) } : {}),
    })
  }
  async crossChatHandoff(envelopeId: string): Promise<CrossChatHandoff> {
    return (await this.get<{ handoff: CrossChatHandoff }>(
      `/api/cross-chat/handoffs/${encodeURIComponent(envelopeId)}`,
    )).handoff
  }
  /** Chats on every live server under this server's hub; the hub relays mail between them. */
  crossServerChats(): Promise<CrossServerChatsSnapshot> {
    return this.request('/api/cross-server/chats', {}, 30_000, false, 'standard', 'hub')
  }
  async createCrossServerPair(input: CrossServerPairInput): Promise<void> {
    await this.request('/api/cross-server/pairs', { method: 'POST', body: JSON.stringify(input) }, 30_000, false, 'standard', 'hub')
  }
  async createCrossServerChat(input: CrossServerChatInput): Promise<Session> {
    return (await this.request<{ session: Session }>('/api/cross-server/chats', { method: 'POST', body: JSON.stringify(input) }, 30_000, false, 'standard', 'hub')).session
  }
  listGroupChats(): Promise<GroupChatListSnapshot> {
    return this.request('/api/group-chats', {}, 30_000, false, 'standard', 'hub')
  }
  async createGroupChat(input: CreateGroupChatInput): Promise<GroupChat> {
    return (await this.request<{ group: GroupChat }>('/api/group-chats', { method: 'POST', body: JSON.stringify(input) }, 30_000, false, 'standard', 'hub')).group
  }
  getGroupChat(groupId: string, options?: { after?: number; before?: number; limit?: number }): Promise<GroupChatDetailSnapshot> {
    const params = new URLSearchParams()
    if (options?.after !== undefined) params.set('after', String(options.after))
    if (options?.before !== undefined) params.set('before', String(options.before))
    if (options?.limit !== undefined) params.set('limit', String(options.limit))
    const query = params.toString()
    return this.request(`/api/group-chats/${encodeURIComponent(groupId)}${query ? `?${query}` : ''}`, {}, 30_000, false, 'standard', 'hub')
  }
  async updateGroupChat(groupId: string, patch: UpdateGroupChatInput): Promise<GroupChat> {
    return (await this.request<{ group: GroupChat }>(`/api/group-chats/${encodeURIComponent(groupId)}`, { method: 'PATCH', body: JSON.stringify(patch) }, 30_000, false, 'standard', 'hub')).group
  }
  async deleteGroupChat(groupId: string): Promise<void> {
    await this.request(`/api/group-chats/${encodeURIComponent(groupId)}`, { method: 'DELETE' }, 30_000, false, 'standard', 'hub')
  }
  addGroupChatMembers(groupId: string, members: GroupChatMemberRef[]): Promise<{ group: GroupChat; added: GroupChatMember[]; events: GroupChatEvent[] }> {
    return this.request(`/api/group-chats/${encodeURIComponent(groupId)}/members`, { method: 'POST', body: JSON.stringify({ members }) }, 30_000, false, 'standard', 'hub')
  }
  removeGroupChatMember(groupId: string, member: GroupChatMemberRef): Promise<{ group: GroupChat; event: GroupChatEvent }> {
    return this.request(`/api/group-chats/${encodeURIComponent(groupId)}/members/remove`, { method: 'POST', body: JSON.stringify(member) }, 30_000, false, 'standard', 'hub')
  }
  sendGroupChatMessage(groupId: string, input: SendGroupMessageInput): Promise<{ group: GroupChat; event: GroupChatEvent; added_members: GroupChatMember[]; deduplicated: boolean }> {
    return this.request(`/api/group-chats/${encodeURIComponent(groupId)}/messages`, { method: 'POST', body: JSON.stringify(input) }, 30_000, false, 'standard', 'hub')
  }
  stopGroupChat(groupId: string): Promise<{ group: GroupChat; event: GroupChatEvent; cancelled_count: number }> {
    return this.request(`/api/group-chats/${encodeURIComponent(groupId)}/stop`, { method: 'POST', body: '{}' }, 30_000, false, 'standard', 'hub')
  }
  async markGroupChatRead(groupId: string, seq?: number): Promise<GroupChat> {
    return (await this.request<{ group: GroupChat }>(`/api/group-chats/${encodeURIComponent(groupId)}/read`, { method: 'POST', body: JSON.stringify(seq !== undefined ? { seq } : {}) }, 30_000, false, 'standard', 'hub')).group
  }
  agentHandoffRoutes(sessionId: string): Promise<AgentCrossChatRoutesSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/agent-handoff-routes`)
  }
  deleteAgentHandoffRoute(sessionId: string, routeId: string, expectedRevision: string): Promise<DeleteAgentCrossChatRouteResponse> {
    if (!expectedRevision.trim()) throw new Error('Refresh this grant before revoking it.')
    const params = new URLSearchParams({ expected_revision: expectedRevision })
    return this.delete(`/api/sessions/${encodeURIComponent(sessionId)}/agent-handoff-routes/${encodeURIComponent(routeId)}?${params}`)
  }
  async cancelCrossChatHandoff(envelopeId: string): Promise<CrossChatHandoffSummary> {
    return (await this.post<{ handoff: CrossChatHandoffSummary }>(
      `/api/cross-chat/handoffs/${encodeURIComponent(envelopeId)}/cancel`,
      {},
    )).handoff
  }
  async crossChatExchange(exchangeId: string): Promise<CrossChatExchange> {
    return (await this.get<{ exchange: CrossChatExchange }>(
      `/api/cross-chat/exchanges/${encodeURIComponent(exchangeId)}`,
    )).exchange
  }
  async cancelCrossChatExchange(exchangeId: string): Promise<CrossChatExchange> {
    return (await this.post<{ exchange: CrossChatExchange }>(
      `/api/cross-chat/exchanges/${encodeURIComponent(exchangeId)}/cancel`,
      {},
    )).exchange
  }
  async skipQueuedCrossChatDelivery(
    sessionId: string,
    queuedId: string,
    identity: QueuedCrossChatDeliveryIdentity,
  ): Promise<void> {
    await this.post(
      `/api/sessions/${encodeURIComponent(sessionId)}/queue/${encodeURIComponent(queuedId)}/skip-cross-chat-delivery`,
      identity,
    )
  }
  async removeQueued(sessionId: string, queuedId: string): Promise<void> {
    await this.delete(`/api/sessions/${encodeURIComponent(sessionId)}/queue/${encodeURIComponent(queuedId)}`)
  }
  async moveQueued(sessionId: string, queuedId: string, direction: 'up' | 'down'): Promise<void> {
    await this.post(`/api/sessions/${encodeURIComponent(sessionId)}/queue/${encodeURIComponent(queuedId)}/move`, { direction })
  }
  runQueuedNow(sessionId: string, queuedId: string): Promise<QueuedRunNowResponse> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/queue/${encodeURIComponent(queuedId)}/run-now`, {
      accept_deferred_queue_response: true,
    })
  }

  async createJob(input: CreateJobInput): Promise<Job> { return (await this.post<{ job: Job }>('/api/jobs', input)).job }
  async updateJob(jobId: string, patch: UpdateJobInput): Promise<Job> { return (await this.patch<{ job: Job }>(`/api/jobs/${encodeURIComponent(jobId)}`, patch)).job }
  async deleteJob(jobId: string): Promise<void> { await this.delete(`/api/jobs/${encodeURIComponent(jobId)}`) }
  runJob(jobId: string): Promise<JobRunResponse> {
    return this.post(`/api/jobs/${encodeURIComponent(jobId)}/run`, {})
  }

  files(sessionId: string, offset = 0, limit = 60, contentPrefix?: string): Promise<FilesPage> {
    const query = new URLSearchParams({ offset: String(offset), limit: String(limit) })
    if (contentPrefix) query.set('content_prefix', contentPrefix)
    return this.getRevalidated(`/api/sessions/${encodeURIComponent(sessionId)}/files?${query}`)
  }
  async upload(sessionId: string, file: UploadRef): Promise<AgentFile> {
    const scope = this.captureScope()
    if (!new File(file.uri).exists) {
      // The native layer reports an unreadable `uri` part only as a generic network
      // error after sending starts, so this stat is the one pre-flight signal for an
      // iOS photo whose bytes never materialized (iCloud, limited library, File provider).
      throw new Error(`Couldn’t read “${file.name || 'this file'}”. If it’s a photo stored in iCloud, open it once in Photos to download it, then try again.`)
    }
    // React Native streams a `uri` part from storage and names it after `name`; its
    // XMLHttpRequest reports upload progress, which fetch does not.
    const form = new Utf8FilenameFormData()
    form.append('file', { uri: file.uri, name: file.name, type: file.type || 'application/octet-stream' } as unknown as Blob)
    const request = new XMLHttpRequest()
    request.open('POST', buildURL(scope.configuration.baseURL, `/api/sessions/${encodeURIComponent(sessionId)}/files`))
    for (const [key, value] of Object.entries(authHeaders(scope.configuration.token))) request.setRequestHeader(key, value)
    // iOS otherwise ends a request idle for 60 s; Android applies this to the whole call,
    // hence `ontimeout` below. Either way it is the ceiling, the only fixed deadline.
    request.timeout = this.uploadTimeoutMs
    const timeoutError = (message: string) => Object.assign(new Error(message), { name: 'TimeoutError' })
    let watchdog: ReturnType<typeof setTimeout> | null = null
    let ceiling: ReturnType<typeof setTimeout> | null = null
    const onScopeAbort = () => request.abort()
    let result: { status: number; body: string }
    try {
      result = await new Promise<{ status: number; body: string }>((resolve, reject) => {
        const fail = (error: Error) => {
          reject(error)
          request.abort()
        }
        // Progress is the connection taking more of the file. After the last byte is handed
        // over, a relay's buffer can still be in flight before the server sees the end of the
        // body, so the response window is the longer one.
        const expectProgressWithin = (timeoutMs: number, failure: string) => {
          if (watchdog !== null) clearTimeout(watchdog)
          watchdog = setTimeout(() => fail(timeoutError(failure)), timeoutMs)
        }
        ceiling = setTimeout(() => fail(timeoutError('The upload took too long.')), this.uploadTimeoutMs)
        expectProgressWithin(this.uploadStallTimeoutMs, 'The upload stalled.')
        request.upload.onprogress = event => (event.lengthComputable && event.loaded >= event.total
          ? expectProgressWithin(this.uploadResponseTimeoutMs, 'The server did not answer the upload.')
          : expectProgressWithin(this.uploadStallTimeoutMs, 'The upload stalled.'))
        request.onload = () => resolve({ status: request.status, body: request.responseText })
        request.onerror = () => reject(new Error(request.responseText || 'Network request failed'))
        request.ontimeout = () => reject(timeoutError('The upload took too long.'))
        // Settles a scope abort; the catch below rethrows it as the scope's own error.
        request.onabort = () => reject(new Error('aborted'))
        if (scope.signal.aborted) onScopeAbort()
        else scope.signal.addEventListener('abort', onScopeAbort, { once: true })
        request.send(form)
      })
    } catch (error) {
      if (scope.signal.aborted) this.throwScopeAbort(scope.signal)
      throw error
    } finally {
      if (watchdog !== null) clearTimeout(watchdog)
      if (ceiling !== null) clearTimeout(ceiling)
      scope.signal.removeEventListener('abort', onScopeAbort)
    }
    this.assertScopeActive(scope)
    if (result.status < 200 || result.status >= 300) {
      const error = await this.serverError(new Response(result.body, { status: result.status }))
      this.reportServerError(error)
      this.revokeForAuthorizationFailure(error)
      throw error
    }
    return (JSON.parse(result.body) as { file: AgentFile }).file
  }

  processes(sessionId: string): Promise<ProcessSnapshot> { return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/processes`) }
  async processLog(sessionId: string, path: string, lines = 300): Promise<string> {
    const query = new URLSearchParams({ path, lines: String(lines) })
    const value = await this.get<{ text?: string; output?: string }>(`/api/sessions/${encodeURIComponent(sessionId)}/processes/log?${query}`)
    return value.text ?? value.output ?? ''
  }
  async tmux(sessionId: string, includeAll = false): Promise<TmuxPane[]> {
    return (await this.get<{ panes?: TmuxPane[] }>(`/api/sessions/${encodeURIComponent(sessionId)}/tmux?include_all=${includeAll}`)).panes ?? []
  }
  async captureTmux(sessionId: string, paneId: string, lines = 500): Promise<string> {
    const query = new URLSearchParams({ pane_id: paneId, lines: String(lines) })
    const value = await this.get<{ text?: string; output?: string }>(`/api/sessions/${encodeURIComponent(sessionId)}/tmux/capture?${query}`)
    return value.text ?? value.output ?? ''
  }
  terminalWindows(sessionId: string): Promise<TerminalWindowsSnapshot> { return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/terminal/windows`) }
  terminalAction(sessionId: string, action: TerminalAction, target?: string): Promise<TerminalWindowsSnapshot> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/terminal/action`, { action, target: target ?? null })
  }
  async deleteTerminal(sessionId: string): Promise<void> { await this.delete(`/api/sessions/${encodeURIComponent(sessionId)}/terminal`) }
  terminalSocketConfig(sessionId: string, cwd?: string | null): { url: string; protocols?: string[] } {
    const endpoint = new URL(this.url(`/api/sessions/${encodeURIComponent(sessionId)}/terminal/ws`))
    endpoint.protocol = endpoint.protocol === 'https:' ? 'wss:' : 'ws:'
    endpoint.searchParams.set('columns', '100')
    endpoint.searchParams.set('rows', '30')
    if (cwd) endpoint.searchParams.set('cwd', cwd)
    const token = this.authHeaders()['X-ZenithDock-Token'] ?? ''
    if (this.configuration.websocketSubprotocolAuth) {
      const protocols = [
        TERMINAL_STREAM_PROTOCOL,
        ...(token ? [`agentsdock-token.${base64(token).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')}`] : []),
      ]
      return { url: endpoint.toString(), protocols }
    }
    if (token) endpoint.searchParams.set('token', token)
    return { url: endpoint.toString() }
  }

  async previewDigest(sourceSessionId: string, targetSessionId: string, detail: string, userPrompt: string): Promise<string> {
    return (await this.post<{ digest: string }>(`/api/sessions/${encodeURIComponent(sourceSessionId)}/digest`, {
      target_session_id: targetSessionId || null,
      detail,
      user_prompt: userPrompt || null,
    })).digest
  }
  async sendDigest(sourceSessionId: string, targetSessionId: string, detail: string, userPrompt: string): Promise<void> {
    await this.post(`/api/sessions/${encodeURIComponent(sourceSessionId)}/digest/send`, {
      target_session_id: targetSessionId,
      detail,
      user_prompt: userPrompt || null,
    })
  }

  stream(sessionId: string, after: number, handlers: TimelineStreamHandlers): () => void {
    const { onEvent, onState, onReasoningStream, onProviderRuntime, onProviderUsage, onSideChatChanged, onCanvasCommentsChanged } = handlers
    const scope = this.captureScope()
    const endpoint = new URL(buildURL(scope.configuration.baseURL, `/api/sessions/${encodeURIComponent(sessionId)}/events`))
    endpoint.protocol = endpoint.protocol === 'https:' ? 'wss:' : 'ws:'
    const token = scope.configuration.token
    let socket: WebSocket | null = null
    let stopped = false
    let lastSeq = after
    let retryDelay = STREAM_RETRY_INITIAL_MS
    let retry: ReturnType<typeof setTimeout> | null = null
    let connectTimeout: ReturnType<typeof setTimeout> | null = null
    let stableConnectionTimer: ReturnType<typeof setTimeout> | null = null
    let reportedState: boolean | null = null
    const reportState = (connected: boolean, detail?: WebSocketStateDetail) => {
      if (reportedState === connected && !detail) return
      reportedState = connected
      onState(connected, detail)
    }
    const clearConnectTimeout = () => {
      if (connectTimeout) clearTimeout(connectTimeout)
      connectTimeout = null
    }
    const clearStableConnectionTimer = () => {
      if (stableConnectionTimer) clearTimeout(stableConnectionTimer)
      stableConnectionTimer = null
    }
    const unregister = () => {
      this.transportStops.delete(stop)
      this.streamNudges.delete(nudge)
    }
    const nudge = () => {
      if (stopped || !retry) return
      clearTimeout(retry)
      retry = null
      retryDelay = STREAM_RETRY_INITIAL_MS
      connect()
    }
    const scheduleRetry = () => {
      if (stopped || retry) return
      const delay = retryDelay
      retryDelay = Math.min(STREAM_RETRY_MAX_MS, retryDelay * 2)
      retry = setTimeout(() => {
        retry = null
        connect()
      }, delay)
    }
    const connect = () => {
      if (stopped || !this.isAddressOpen) return
      clearConnectTimeout()
      const url = new URL(endpoint)
      url.searchParams.set('after', String(lastSeq))
      url.searchParams.set('visible', 'true')
      if (scope.configuration.skeletonEventsSupported) {
        url.searchParams.set('skeleton', 'true')
      }
      url.searchParams.set('reasoning_stream', 'true')
      url.searchParams.set('reasoning_text', 'true')
      // Once /api/health advertised websocket_auth_v1 the token travels as a
      // subprotocol, in the desktop client's exact `agentsdock-token.<base64url>`
      // form, instead of a query parameter that proxies and access logs see.
      // Older servers keep the query form.
      const protocols = scope.configuration.websocketSubprotocolAuth
        ? [EVENTS_STREAM_PROTOCOL, ...(token ? [`agentsdock-token.${base64(token).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')}`] : [])]
        : undefined
      if (!protocols && token) url.searchParams.set('token', token)
      try {
        socket = new WebSocket(url.toString(), protocols)
      } catch (error) {
        reportState(false, websocketErrorDetail('timeline', error))
        scheduleRetry()
        return
      }
      const connectingSocket = socket
      connectTimeout = setTimeout(() => {
        if (stopped || socket !== connectingSocket || connectingSocket.readyState !== WebSocket.CONNECTING) return
        reportState(false)
        connectingSocket.close()
      }, STREAM_CONNECT_TIMEOUT_MS)
      socket.onopen = () => {
        if (stopped || socket !== connectingSocket) return
        clearConnectTimeout()
        clearStableConnectionTimer()
        // Do not reset backoff merely because a failing endpoint completed
        // the WebSocket handshake. Servers and proxies can accept and then
        // immediately drop a socket, which otherwise creates a permanent
        // two-connects-per-second battery loop.
        stableConnectionTimer = setTimeout(() => {
          stableConnectionTimer = null
          if (!stopped && socket === connectingSocket && connectingSocket.readyState === WebSocket.OPEN) {
            retryDelay = STREAM_RETRY_INITIAL_MS
          }
        }, STREAM_STABLE_CONNECTION_MS)
        reportState(true)
      }
      socket.onmessage = message => {
        if (stopped || socket !== connectingSocket) return
        try {
          const packet = JSON.parse(String(message.data)) as unknown
          if (packet && typeof packet === 'object' && 'type' in packet && (packet as Record<string, unknown>).type === 'reasoning_summary_stream') {
            if (isReasoningSummaryStream(packet) && packet.session_id === sessionId) {
              onReasoningStream?.(packet)
            }
            return
          }
          if (isProviderUsageChanged(packet)) {
            if (packet.session_id === sessionId) onProviderUsage?.(packet.backend)
            return
          }
          if (isProviderRuntimeChanged(packet)) {
            if (packet.session_id === sessionId) onProviderRuntime?.(packet)
            return
          }
          if (isSideChatUpdated(packet)) {
            if (packet.session_id === sessionId) onSideChatChanged?.(packet.revision)
            return
          }
          if (isCanvasCommentsUpdated(packet)) {
            if (packet.session_id === sessionId) onCanvasCommentsChanged?.()
            return
          }
          const event = packet as Event
          const endSeq = eventEndSeq(event)
          if (Number.isFinite(event.seq) && endSeq > lastSeq) { lastSeq = endSeq; onEvent(event) }
        } catch { /* malformed packets are ignored */ }
      }
      socket.onclose = event => {
        clearConnectTimeout()
        clearStableConnectionTimer()
        if (socket === connectingSocket) socket = null
        if (stopped) return
        const fatal = FATAL_WEBSOCKET_CLOSE_CODES.has(event.code)
        const detail = fatal ? websocketCloseDetail('timeline', event.code, event.reason, true, false) : undefined
        // A 4401 is an explicit authentication rejection. Return validation-
        // required clients to health-only mode before notifying UI callers so
        // no HTTP work can slip through while the reconnect UI is catching up.
        if (event.code === 4401 && detail) {
          this.invalidateValidation(true)
          this.reportAuthorizationFailure(detail.error)
        }
        reportState(false, detail)
        if (fatal) {
          stopped = true
          unregister()
          return
        }
        this.reportConnectionLost()
        scheduleRetry()
      }
      socket.onerror = () => { if (!stopped) reportState(false) }
    }
    const stop = () => {
      if (stopped) {
        unregister()
        return
      }
      stopped = true
      clearConnectTimeout()
      clearStableConnectionTimer()
      if (retry) clearTimeout(retry)
      retry = null
      const activeSocket = socket
      socket = null
      unregister()
      activeSocket?.close()
    }
    this.transportStops.add(stop)
    this.streamNudges.add(nudge)
    connect()
    return stop
  }

  /**
   * Live chat list rows for chats without an open timeline: a turn starting or
   * ending, a provider waiting for the user; on v2 also the shared folder
   * order after each change. Only servers advertising
   * session_summary_events_v1; the list poll stays as the fallback. Same
   * backoff rules as stream(): a socket that is accepted and dropped must not
   * reconnect twice a second.
   */
  sessionSummaryStream(handlers: {
    onSession: (session: Session) => void
    onSessionDeleted?: (sessionId?: string, serverIdentity?: string) => void
    onFolderOrder: (packet: PushedFolderOrder) => void
    onGroupChatSummary?: (group: GroupChat) => void
    onGroupChatDeleted?: (groupId: string) => void
    onOpen: () => void
    canConnect?: () => boolean
  }): () => void {
    const scope = this.captureScope()
    if (!scope.configuration.sessionSummaryEvents) return () => undefined
    const endpoint = new URL(buildURL(scope.configuration.baseURL, '/api/session-summaries/events'))
    endpoint.protocol = endpoint.protocol === 'https:' ? 'wss:' : 'ws:'
    const token = scope.configuration.token
    let socket: WebSocket | null = null
    let stopped = false
    let retryDelay = STREAM_RETRY_INITIAL_MS
    let retry: ReturnType<typeof setTimeout> | null = null
    let connectTimeout: ReturnType<typeof setTimeout> | null = null
    let stableConnectionTimer: ReturnType<typeof setTimeout> | null = null
    const clearConnectTimeout = () => {
      if (connectTimeout) clearTimeout(connectTimeout)
      connectTimeout = null
    }
    const clearStableConnectionTimer = () => {
      if (stableConnectionTimer) clearTimeout(stableConnectionTimer)
      stableConnectionTimer = null
    }
    const unregister = () => {
      this.transportStops.delete(stop)
      this.streamNudges.delete(nudge)
    }
    const nudge = () => {
      if (stopped || !retry) return
      clearTimeout(retry)
      retry = null
      retryDelay = STREAM_RETRY_INITIAL_MS
      connect()
    }
    const scheduleRetry = () => {
      if (stopped || retry) return
      const delay = retryDelay
      retryDelay = Math.min(STREAM_RETRY_MAX_MS, retryDelay * 2)
      retry = setTimeout(() => {
        retry = null
        connect()
      }, delay)
    }
    const connect = () => {
      if (stopped || !this.isAddressOpen) return
      clearConnectTimeout()
      clearStableConnectionTimer()
      const url = new URL(endpoint)
      const protocols = [SESSION_SUMMARY_STREAM_PROTOCOL_V4, SESSION_SUMMARY_STREAM_PROTOCOL_V3, SESSION_SUMMARY_STREAM_PROTOCOL_V2, SESSION_SUMMARY_STREAM_PROTOCOL]
      if (handlers.canConnect && !handlers.canConnect()) return
      if (scope.configuration.websocketSubprotocolAuth && token) {
        protocols.push(`agentsdock-token.${base64(token).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')}`)
      } else if (token) url.searchParams.set('token', token)
      try {
        socket = new WebSocket(url.toString(), protocols)
      } catch {
        scheduleRetry()
        return
      }
      const connectingSocket = socket
      connectTimeout = setTimeout(() => {
        if (stopped || socket !== connectingSocket || connectingSocket.readyState !== WebSocket.CONNECTING) return
        connectingSocket.close()
      }, STREAM_CONNECT_TIMEOUT_MS)
      connectingSocket.onopen = () => {
        if (stopped || socket !== connectingSocket) return
        clearConnectTimeout()
        clearStableConnectionTimer()
        stableConnectionTimer = setTimeout(() => {
          stableConnectionTimer = null
          if (!stopped && socket === connectingSocket && connectingSocket.readyState === WebSocket.OPEN) retryDelay = STREAM_RETRY_INITIAL_MS
        }, STREAM_STABLE_CONNECTION_MS)
        handlers.onOpen()
      }
      connectingSocket.onmessage = message => {
        if (stopped || socket !== connectingSocket) return
        try {
          const packet = JSON.parse(String(message.data)) as { type?: unknown; session?: Session; session_id?: unknown; server_identity?: unknown; order?: unknown; revision?: unknown; group?: GroupChat; group_id?: unknown }
          if (packet.type === 'session_summary' && packet.session && typeof packet.session.id === 'string') handlers.onSession(packet.session)
          else if (packet.type === 'session_deleted' && (packet.session_id === undefined || packet.session_id === null || typeof packet.session_id === 'string')) {
            const deletedId = typeof packet.session_id === 'string' && packet.session_id.trim() ? packet.session_id : undefined
            const packetIdentity = typeof packet.server_identity === 'string' && packet.server_identity.trim()
              ? packet.server_identity.trim()
              : undefined
            handlers.onSessionDeleted?.(deletedId, packetIdentity)
          }
          else if (
            packet.type === 'folder_order' && typeof packet.server_identity === 'string' && Number.isInteger(packet.revision)
            && Array.isArray(packet.order) && packet.order.every(name => typeof name === 'string')
          ) handlers.onFolderOrder(packet as PushedFolderOrder)
          else if (packet.type === 'group_chat_summary' && packet.group && typeof packet.group.id === 'string') {
            handlers.onGroupChatSummary?.(packet.group)
          } else if (packet.type === 'group_chat_deleted' && typeof packet.group_id === 'string') {
            handlers.onGroupChatDeleted?.(packet.group_id)
          }
        } catch { /* malformed packets are ignored */ }
      }
      connectingSocket.onclose = event => {
        clearConnectTimeout()
        clearStableConnectionTimer()
        if (socket === connectingSocket) socket = null
        if (stopped) return
        if (FATAL_WEBSOCKET_CLOSE_CODES.has(event.code)) {
          stopped = true
          unregister()
          return
        }
        this.reportConnectionLost()
        scheduleRetry()
      }
    }
    const stop = () => {
      stopped = true
      clearConnectTimeout()
      clearStableConnectionTimer()
      if (retry) clearTimeout(retry)
      retry = null
      const activeSocket = socket
      socket = null
      unregister()
      activeSocket?.close()
    }
    this.transportStops.add(stop)
    this.streamNudges.add(nudge)
    connect()
    return stop
  }

  groupChatEventStream(
    groupId: string,
    afterSeq: () => number | undefined,
    handlers: {
      onPacket: (packet: GroupChatStreamPacket) => void
      onOpen?: () => void
      canConnect?: () => boolean
    },
  ): () => void {
    const scope = this.captureScope()
    const baseURL = hubProxyBaseURL(scope.configuration.baseURL) ?? scope.configuration.baseURL
    const token = scope.configuration.token
    let socket: WebSocket | null = null
    let stopped = false
    let retryDelay = STREAM_RETRY_INITIAL_MS
    let retry: ReturnType<typeof setTimeout> | null = null
    let connectTimeout: ReturnType<typeof setTimeout> | null = null
    let stableConnectionTimer: ReturnType<typeof setTimeout> | null = null
    const clearTimers = () => {
      if (connectTimeout) clearTimeout(connectTimeout)
      if (stableConnectionTimer) clearTimeout(stableConnectionTimer)
      connectTimeout = null
      stableConnectionTimer = null
    }
    const unregister = () => {
      this.transportStops.delete(stop)
      this.streamNudges.delete(nudge)
    }
    const nudge = () => {
      if (stopped || !retry) return
      clearTimeout(retry)
      retry = null
      retryDelay = STREAM_RETRY_INITIAL_MS
      connect()
    }
    const scheduleRetry = () => {
      if (stopped || retry) return
      const delay = retryDelay
      retryDelay = Math.min(STREAM_RETRY_MAX_MS, retryDelay * 2)
      retry = setTimeout(() => {
        retry = null
        connect()
      }, delay)
    }
    const connect = () => {
      if (stopped || !this.isAddressOpen) return
      if (handlers.canConnect && !handlers.canConnect()) return
      clearTimers()
      const url = new URL(buildURL(baseURL, `/api/group-chats/${encodeURIComponent(groupId)}/events`))
      url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:'
      const after = afterSeq()
      if (after !== undefined) url.searchParams.set('after', String(after))
      const protocols = [EVENTS_STREAM_PROTOCOL]
      if (scope.configuration.websocketSubprotocolAuth && token) {
        protocols.push(`agentsdock-token.${base64(token).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')}`)
      } else if (token) url.searchParams.set('token', token)
      try {
        socket = new WebSocket(url.toString(), protocols)
      } catch {
        scheduleRetry()
        return
      }
      const connectingSocket = socket
      connectTimeout = setTimeout(() => {
        if (stopped || socket !== connectingSocket || connectingSocket.readyState !== WebSocket.CONNECTING) return
        connectingSocket.close()
      }, STREAM_CONNECT_TIMEOUT_MS)
      connectingSocket.onopen = () => {
        if (stopped || socket !== connectingSocket) return
        clearTimers()
        stableConnectionTimer = setTimeout(() => {
          stableConnectionTimer = null
          if (!stopped && socket === connectingSocket && connectingSocket.readyState === WebSocket.OPEN) retryDelay = STREAM_RETRY_INITIAL_MS
        }, STREAM_STABLE_CONNECTION_MS)
        handlers.onOpen?.()
      }
      connectingSocket.onmessage = message => {
        if (stopped || socket !== connectingSocket) return
        try {
          const packet = JSON.parse(String(message.data)) as GroupChatStreamPacket
          if ((packet.type === 'group_event' || packet.type === 'group_state') && packet.group_id === groupId && packet.group) {
            handlers.onPacket(packet)
          }
        } catch { /* ignore malformed packets */ }
      }
      connectingSocket.onclose = event => {
        clearTimers()
        if (socket === connectingSocket) socket = null
        if (stopped) return
        if (FATAL_WEBSOCKET_CLOSE_CODES.has(event.code)) {
          stopped = true
          unregister()
          return
        }
        scheduleRetry()
      }
    }
    const stop = () => {
      stopped = true
      clearTimers()
      if (retry) clearTimeout(retry)
      retry = null
      const activeSocket = socket
      socket = null
      unregister()
      activeSocket?.close()
    }
    this.transportStops.add(stop)
    this.streamNudges.add(nudge)
    connect()
    return stop
  }

  private get<T>(path: string, timeoutMs?: number): Promise<T> { return this.request(path, {}, timeoutMs) }
  private post<T>(path: string, body: unknown): Promise<T> { return this.request(path, { method: 'POST', body: JSON.stringify(body) }) }
  private put<T>(path: string, body: unknown): Promise<T> { return this.request(path, { method: 'PUT', body: JSON.stringify(body) }) }
  private patch<T>(path: string, body: unknown): Promise<T> { return this.request(path, { method: 'PATCH', body: JSON.stringify(body) }) }
  private delete<T>(path: string): Promise<T> { return this.request(path, { method: 'DELETE' }) }

  /**
   * GET for a list the server tags with an ETag (agent_server.RevalidatedGzipRoute). The tag of the copy held here
   * goes back as If-None-Match; a 304, or a 200 that a platform HTTP cache answered with that same tag, resolves to
   * that same parsed copy, so a caller sees by identity that nothing changed. An older server sends no tag and is
   * read in full every time.
   */
  private async getRevalidated<T>(path: string, parse: (body: any) => T = body => body): Promise<T> {
    const scope = this.captureScope()
    if (isDeferredDuringSync(path, {})) {
      await this.waitForSyncPriority(scope.signal)
      this.assertScopeActive(scope)
    }
    // Keyed by path: a client has one base URL.
    const held = this.revalidated.get(path)
    const headers = new Headers(authHeaders(scope.configuration.token))
    if (held) headers.set('If-None-Match', held.etag)
    const response = await this.fetchWithTimeout(buildURL(scope.configuration.baseURL, path), { headers }, 30_000, scope.signal)
    const etag = response.headers.get('etag')
    const unchanged = held !== undefined && (response.status === 304 || (response.ok && etag === held.etag))
    if (!unchanged && !response.ok) {
      const error = await this.serverError(response)
      this.assertScopeActive(scope)
      this.reportServerError(error)
      this.revokeForAuthorizationFailure(error)
      throw error
    }
    const copy = unchanged && held ? held : { etag, value: parse(await response.json()) }
    this.assertScopeActive(scope)
    this.revalidated.delete(path)
    if (copy.etag) {
      this.revalidated.set(path, { etag: copy.etag, value: copy.value })
      // The least recently read goes first.
      if (this.revalidated.size > MAX_REVALIDATED_COPIES) this.revalidated.delete(this.revalidated.keys().next().value!)
    }
    return copy.value as T
  }
  private async requestBoundedText(path: string, maxBytes: number): Promise<CodeDiffResponse> {
    const scope = this.captureScope()
    const headers = new Headers(authHeaders(scope.configuration.token))
    headers.set('Accept', 'text/plain')
    headers.set('Range', `bytes=0-${Math.max(0, maxBytes - 1)}`)
    const response = await this.fetchWithTimeout(
      buildURL(scope.configuration.baseURL, path),
      { headers },
      30_000,
      scope.signal,
    )
    if (!response.ok) {
      const error = await this.serverError(response)
      this.assertScopeActive(scope)
      this.reportServerError(error)
      this.revokeForAuthorizationFailure(error)
      throw error
    }
    const contentLengthHeader = response.headers.get('content-length')
    const contentLength = contentLengthHeader && /^\d+$/u.test(contentLengthHeader) ? Number(contentLengthHeader) : null
    const contentRange = response.headers.get('content-range')?.match(/^bytes\s+(\d+)-(\d+)\/(\d+|\*)$/iu) ?? null
    const rangeStart = contentRange ? Number(contentRange[1]) : null
    const rangeEnd = contentRange ? Number(contentRange[2]) : null
    const rangeLength = rangeStart != null && rangeEnd != null && rangeEnd >= rangeStart ? rangeEnd - rangeStart + 1 : null
    const rangeTotal = contentRange?.[3] && contentRange[3] !== '*' ? Number(contentRange[3]) : null
    const validRangeTotal = contentRange?.[3] === '*' || (rangeTotal != null && rangeEnd != null && rangeTotal >= rangeEnd + 1)
    const boundedResponse = response.status === 206
      ? contentLength != null
        && contentLength <= maxBytes
        && rangeStart === 0
        && rangeLength === contentLength
        && rangeLength <= maxBytes
        && validRangeTotal
      : contentLength != null && contentLength <= maxBytes
    if (!boundedResponse) {
      try { await response.body?.cancel() } catch { /* React Native may already have buffered the body. */ }
      this.assertScopeActive(scope)
      return { text: '', truncated: true }
    }
    const text = await response.text()
    this.assertScopeActive(scope)
    const rangeTruncated = Boolean(
      contentRange
      && contentRange[3] !== '*'
      && Number(contentRange[2]) + 1 < Number(contentRange[3]),
    )
    return {
      text: text.slice(0, maxBytes),
      truncated: response.status === 206 && contentRange?.[3] === '*'
        ? true
        : rangeTruncated || text.length > maxBytes,
    }
  }
  private async getJsonWithProgress<T>(path: string, timeoutMs: number, options: RequestDownloadOptions): Promise<T> {
    const text = await this.getTextWithProgress(path, timeoutMs, options)
    return JSON.parse(text) as T
  }
  private async getTextWithProgress(path: string, timeoutMs: number, options: RequestDownloadOptions): Promise<string> {
    const scope = this.captureScope()
    const url = buildURL(scope.configuration.baseURL, path)
    const headers = authHeaders(scope.configuration.token)
    const speed = createDownloadSpeedTracker()
    speed.reset(0)
    const expectedBytes = typeof options.expectedBytes === 'number' && Number.isFinite(options.expectedBytes) && options.expectedBytes > 0
      ? options.expectedBytes
      : null
    let lastEmitAt = 0
    const emit = (loadedBytes: number, totalBytes: number | null, force = false) => {
      const now = Date.now()
      if (!force && now - lastEmitAt < 100) return
      lastEmitAt = now
      options.onProgress?.({
        loadedBytes,
        totalBytes,
        bytesPerSecond: speed.sample(loadedBytes, now),
        label: options.label,
      })
    }
    emit(0, expectedBytes, true)

    // React Native's fetch() buffers without download progress; XMLHttpRequest streams incremental chunks.
    // Fall back to fetch() in Node test environments where XMLHttpRequest is absent.
    if (typeof XMLHttpRequest !== 'function') {
      const response = await this.fetchWithTimeout(url, { headers, signal: options.signal }, timeoutMs, scope.signal)
      if (!response.ok) {
        const error = await this.serverError(response)
        this.assertScopeActive(scope)
        this.reportServerError(error)
        this.revokeForAuthorizationFailure(error)
        throw error
      }
      const uncompressed = parseContentLengthHeader(response.headers.get('x-uncompressed-length'))
      const encoded = Boolean(response.headers.get('content-encoding'))
      const headerLength = encoded ? null : parseContentLengthHeader(response.headers.get('content-length'))
      const totalBytes = uncompressed ?? headerLength ?? expectedBytes
      const reader = response.body?.getReader?.()
      if (reader) {
        const chunks: Uint8Array[] = []
        let received = 0
        try {
          for (;;) {
            const { done, value } = await reader.read()
            if (done) break
            if (value) {
              chunks.push(value)
              received += value.byteLength
              emit(received, totalBytes)
            }
          }
        } finally {
          reader.releaseLock()
        }
        emit(received, totalBytes ?? received, true)
        const merged = new Uint8Array(received)
        let offset = 0
        for (const chunk of chunks) { merged.set(chunk, offset); offset += chunk.byteLength }
        this.assertScopeActive(scope)
        return decodeUtf8(merged)
      }
      const text = await response.text()
      const total = utf8ByteLength(text)
      emit(total, totalBytes ?? total, true)
      this.assertScopeActive(scope)
      return text
    }

    const request = new XMLHttpRequest()
    request.open('GET', url)
    for (const [key, value] of Object.entries(headers)) request.setRequestHeader(key, value)
    request.timeout = timeoutMs
    let uncompressedHeader: number | null = null
    let plainContentLength: number | null = null
    let headersParsed = false
    let seenChars = 0
    let decodedBytes = 0
    const inspectHeaders = () => {
      if (headersParsed || request.readyState < 2) return
      headersParsed = true
      uncompressedHeader = parseContentLengthHeader(request.getResponseHeader('x-uncompressed-length'))
      const contentEncoding = request.getResponseHeader('content-encoding')
      plainContentLength = contentEncoding ? null : parseContentLengthHeader(request.getResponseHeader('content-length'))
    }
    const resolveTotal = (eventTotal: number, lengthComputable: boolean): number | null => (
      uncompressedHeader
      ?? plainContentLength
      ?? (lengthComputable && eventTotal > 0 ? eventTotal : null)
      ?? expectedBytes
    )
    const onScopeAbort = () => request.abort()
    const onCallerAbort = () => request.abort()
    let result: { status: number; body: string }
    try {
      result = await new Promise<{ status: number; body: string }>((resolve, reject) => {
        request.onreadystatechange = () => inspectHeaders()
        request.onprogress = event => {
          inspectHeaders()
          // load-bearing: Android NetworkingModule.readWithProgress reads totalBytesRead once before its
          // read loop (0 for plain text, -1 for gzipped text). Count incremental UTF-8 bytes of responseText
          // so progress and speed advance accurately on both Android and iOS.
          const currentText = request.responseText || ''
          if (currentText.length > seenChars) {
            decodedBytes += utf8ByteLength(currentText.slice(seenChars))
            seenChars = currentText.length
          }
          const reportedLoaded = typeof event.loaded === 'number' && event.loaded > 0 ? event.loaded : 0
          const loadedBytes = Math.max(reportedLoaded, decodedBytes)
          emit(loadedBytes, resolveTotal(event.total, event.lengthComputable))
        }
        request.onload = () => {
          inspectHeaders()
          const finalText = request.responseText || ''
          if (finalText.length > seenChars) {
            decodedBytes += utf8ByteLength(finalText.slice(seenChars))
            seenChars = finalText.length
          }
          emit(decodedBytes, resolveTotal(decodedBytes, decodedBytes > 0) ?? decodedBytes, true)
          resolve({ status: request.status, body: finalText })
        }
        request.onerror = () => reject(new Error(request.responseText || 'Network request failed'))
        request.ontimeout = () => reject(Object.assign(new Error('Request timed out.'), { name: 'TimeoutError' }))
        request.onabort = () => reject(Object.assign(new Error('Aborted'), { name: 'AbortError' }))
        if (scope.signal.aborted) onScopeAbort()
        else scope.signal.addEventListener('abort', onScopeAbort, { once: true })
        if (options.signal?.aborted) onCallerAbort()
        else options.signal?.addEventListener('abort', onCallerAbort, { once: true })
        request.send()
      })
    } catch (error) {
      if (scope.signal.aborted) this.throwScopeAbort(scope.signal)
      if (!options.signal?.aborted) this.reportConnectionLost()
      throw error
    } finally {
      scope.signal.removeEventListener('abort', onScopeAbort)
      options.signal?.removeEventListener('abort', onCallerAbort)
    }
    this.assertScopeActive(scope)
    if (result.status < 200 || result.status >= 300) {
      const error = await this.serverError(new Response(result.body, { status: result.status }))
      this.reportServerError(error)
      this.revokeForAuthorizationFailure(error)
      throw error
    }
    return result.body
  }

  private async request<T>(
    path: string,
    init: RequestInit = {},
    timeoutMs = 30_000,
    allowUnvalidated = false,
    authentication: 'standard' | 'team-network' | 'native-control' = 'standard',
    address: 'server' | 'hub' = 'server',
  ): Promise<T> {
    const scope = this.captureScope(allowUnvalidated)
    if (isDeferredDuringSync(path, init)) {
      await this.waitForSyncPriority(scope.signal, init.signal)
      this.assertScopeActive(scope)
    }
    // A hub-proxied profile (`{hub}/api/remote/{id}`) carries the hub's own token,
    // so it reaches the hub directly; any other server is its own hub.
    const baseURL = address === 'hub'
      ? hubProxyBaseURL(scope.configuration.baseURL) ?? scope.configuration.baseURL
      : scope.configuration.baseURL
    const headers = new Headers(init.headers)
    const credentials = authentication !== 'standard'
      ? teamNetworkAuthHeaders(scope.configuration.token)
      : authHeaders(scope.configuration.token)
    for (const [key, value] of Object.entries(credentials)) headers.set(key, value)
    if (init.body && !(init.body instanceof FormData)) headers.set('Content-Type', 'application/json')
    const response = await this.fetchWithTimeout(buildURL(baseURL, path), { ...init, headers }, timeoutMs, scope.signal)
    if (!response.ok) {
      const error = await this.serverError(response)
      this.assertScopeActive(scope)
      this.reportServerError(error)
      this.revokeForAuthorizationFailure(error)
      throw error
    }
    if (response.status === 204) {
      this.assertScopeActive(scope)
      return undefined as T
    }
    const value = await response.json() as T
    this.assertScopeActive(scope)
    return value
  }
  private async fetchWithTimeout(url: string, init: RequestInit, timeoutMs: number, scopeSignal: AbortSignal): Promise<Response> {
    const controller = new AbortController()
    const externalSignals = [scopeSignal, init.signal].filter((signal): signal is AbortSignal => Boolean(signal))
    const abortListeners: Array<{ signal: AbortSignal; listener: () => void }> = []
    for (const signal of externalSignals) {
      const listener = () => abortController(controller, signal)
      if (signal.aborted) listener()
      else {
        signal.addEventListener('abort', listener, { once: true })
        abortListeners.push({ signal, listener })
      }
    }
    let timedOut = false
    const timer = setTimeout(() => {
      timedOut = true
      controller.abort()
    }, timeoutMs)
    try {
      const response = await fetch(url, { ...init, signal: controller.signal })
      if (scopeSignal.aborted) this.throwScopeAbort(scopeSignal)
      return response
    } catch (error) {
      if (scopeSignal.aborted) this.throwScopeAbort(scopeSignal)
      this.reportConnectionLost()
      if (timedOut && !init.signal?.aborted) {
        throw Object.assign(new Error('Request timed out.'), { name: 'AbortError' })
      }
      throw error
    } finally {
      clearTimeout(timer)
      for (const { signal, listener } of abortListeners) signal.removeEventListener('abort', listener)
    }
  }
  private async serverError(response: Response): Promise<ServerError> {
    let detail = `${response.status} ${response.statusText}`
    let structuredDetail: unknown
    try {
      const body = await response.json() as { detail?: unknown }
      structuredDetail = body.detail ?? body
      detail = formatServerDetail(structuredDetail, detail)
    } catch { /* retain status */ }
    return new ServerError(response.status, detail, structuredDetail)
  }

  private assertActive(): void {
    if (this.disposed) throw new AgentServerClientDisposedError()
  }

  private assertValidated(): void {
    this.assertActive()
    if (!this.validated || !this.isAddressOpen) throw new AgentServerClientUnvalidatedError()
  }

  private captureScope(allowUnvalidated = false): ClientScope {
    if (allowUnvalidated) {
      this.assertActive()
      if (!this.isAddressOpen) throw new AgentServerClientUnvalidatedError()
    } else this.assertValidated()
    return { configuration: this.configuration, signal: this.scopeController.signal }
  }

  private assertScopeActive(scope: ClientScope): void {
    if (scope.signal.aborted) this.throwScopeAbort(scope.signal)
  }

  private revokeForAuthorizationFailure(error: ServerError): void {
    // AgentsServer uses 401 for bearer-token failures. A 403 is an authenticated
    // domain permission response (for example, a workspace file becoming
    // read-only) and must not tear down the validated client or discard UI state.
    if (error.status !== 401) return
    this.invalidateValidation(true)
    this.reportAuthorizationFailure(error)
  }

  private invalidateValidation(alwaysAdvance = false): void {
    if (!this.validationRequired || (!this.validated && !alwaysAdvance)) return
    this.validated = false
    this.validationRevisionValue += 1
    this.stopCurrentScope(new AgentServerClientUnvalidatedError())
    this.scopeController = new AbortController()
    this.reportValidationChange()
  }

  private reportValidationChange(): void {
    try { this.onValidationChange?.() } catch { /* preserve validation state transition */ }
  }

  private reportAuthorizationFailure(error: ServerError | WebSocketConnectionError): void {
    try { this.onAuthorizationFailure?.(error) } catch { /* validation remains revoked */ }
  }

  private reportConnectionLost(): void {
    try { this.onConnectionLost?.() } catch { /* the caller's retry decides what happens next */ }
  }

  private reportServerError(error: ServerError): void {
    try { this.onServerError?.(error) } catch { /* preserve the original server rejection */ }
  }

  private throwScopeAbort(signal: AbortSignal): never {
    if (this.disposed) throw new AgentServerClientDisposedError()
    if (signal.reason instanceof Error) throw signal.reason
    const error = new Error('Agent server client connection changed')
    error.name = 'AbortError'
    throw error
  }

  private flushSyncPriorityWaiters(): void {
    if (!this.syncPriorityWaiters.size) return
    const waiters = [...this.syncPriorityWaiters]
    this.syncPriorityWaiters.clear()
    for (const wake of waiters) wake()
  }

  private waitForSyncPriority(scopeSignal: AbortSignal, requestSignal?: AbortSignal | null): Promise<void> {
    if (this.syncPriorityCount === 0 || scopeSignal.aborted || requestSignal?.aborted) return Promise.resolve()
    return new Promise(resolve => {
      const done = () => {
        clearTimeout(timer)
        this.syncPriorityWaiters.delete(done)
        scopeSignal.removeEventListener('abort', done)
        requestSignal?.removeEventListener('abort', done)
        resolve()
      }
      const timer = setTimeout(done, SYNC_PRIORITY_MAX_WAIT_MS)
      ;(timer as { unref?: () => void }).unref?.()
      this.syncPriorityWaiters.add(done)
      scopeSignal.addEventListener('abort', done, { once: true })
      requestSignal?.addEventListener('abort', done, { once: true })
    })
  }

  private stopCurrentScope(reason?: unknown): void {
    this.syncPriorityCount = 0
    this.flushSyncPriorityWaiters()
    try { this.scopeController.abort(reason) } catch { this.scopeController.abort() }
    for (const stop of [...this.transportStops]) {
      try { stop() } catch { /* continue closing the remaining transports */ }
    }
    this.transportStops.clear()
    this.streamNudges.clear()
    this.blobCache.clear()
  }
}

function isDeferredDuringSync(path: string, init: RequestInit): boolean {
  const method = (init.method ?? 'GET').toUpperCase()
  if (method !== 'GET') return false
  if (path === '/api/runtime/catalog') return true
  if (DEFERRED_DURING_SYNC_PATH_RE.test(path)) return true
  if (path.startsWith('/api/sessions/') && /[?&]prefetch=true(?:&|$)/.test(path)) return true
  return false
}

function createConfiguration(baseURL: string, token: string): ClientConfiguration {
  return {
    baseURL: normalizeServerURL(baseURL),
    token,
    websocketSubprotocolAuth: false,
    sessionSummaryEvents: false,
    skeletonEventsSupported: false,
    semanticPagingSupported: null,
    adk2QuicAddr: null,
    adk2CertFingerprint: null,
    adk2ServerInstanceId: null,
    adk2ClientLsn: 0,
    adk2SessionCache: new Map(),
    adk2SyncChain: Promise.resolve(),
    adk2ConsecutiveFailures: 0,
    adk2BackoffUntilMs: 0,
    serverIdentity: null,
  }
}

function extractAdk2ServerInstanceId(delta: { server_instance_id?: string | null; health?: unknown }): string | null {
  if (typeof delta.server_instance_id === 'string' && delta.server_instance_id.length > 0) {
    return delta.server_instance_id
  }
  const health = delta.health as { server_instance_id?: unknown } | null | undefined
  if (health && typeof health === 'object' && typeof health.server_instance_id === 'string' && health.server_instance_id.length > 0) {
    return health.server_instance_id
  }
  return null
}

function compareAdk2Sessions(a: Session, b: Session): number {
  const archived = Number(Boolean(a.archived)) - Number(Boolean(b.archived))
  if (archived !== 0) return archived
  if (!a.archived && !b.archived) {
    const pinned = Number(!a.pinned) - Number(!b.pinned)
    if (pinned !== 0) return pinned
  }
  const folderA = a.archived || a.pinned ? '' : ((a.folder || 'General').trim() || 'General').toLowerCase()
  const folderB = b.archived || b.pinned ? '' : ((b.folder || 'General').trim() || 'General').toLowerCase()
  if (folderA !== folderB) return folderA < folderB ? -1 : 1
  const orderA = typeof a.sort_order === 'number' && Number.isFinite(a.sort_order) ? a.sort_order : 0
  const orderB = typeof b.sort_order === 'number' && Number.isFinite(b.sort_order) ? b.sort_order : 0
  if (orderA !== orderB) return orderA - orderB
  const createdA = String(a.created_at ?? '')
  const createdB = String(b.created_at ?? '')
  if (createdA !== createdB) return createdA < createdB ? -1 : 1
  const idA = String(a.id ?? '')
  const idB = String(b.id ?? '')
  return idA < idB ? -1 : idA > idB ? 1 : 0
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
    if (host === 'localhost' || host === '::1' || host === '[::1]') host = '127.0.0.1'
    if (host.includes(':') && !host.startsWith('[')) host = `[${host}]`
    return `${host}:${quicPort}`
  } catch {
    return null
  }
}

function buildURL(baseURL: string, path: string): string {
  return `${baseURL}${path.startsWith('/') ? path : `/${path}`}`
}

function authHeaders(token: string): Record<string, string> {
  return token ? { 'X-ZenithDock-Token': token } : {}
}

function teamNetworkAuthHeaders(token: string): Record<string, string> {
  return token ? { 'X-AgentsDock-Token': token } : {}
}

function abortController(controller: AbortController, source: AbortSignal): void {
  if (controller.signal.aborted) return
  try { controller.abort(source.reason) } catch { controller.abort() }
}

function isProviderUsageChanged(value: unknown): value is { type: 'provider_usage_changed'; session_id: string; backend: UsageBackend } {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false
  const packet = value as Record<string, unknown>
  return packet.type === 'provider_usage_changed'
    && packet.ephemeral === true
    && (packet.backend === 'codex' || packet.backend === 'claude')
    && typeof packet.session_id === 'string'
    && packet.session_id.length > 0
}

function isProviderRuntimeChanged(value: unknown): value is ProviderRuntimeChanged {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false
  const packet = value as Record<string, unknown>
  return packet.type === 'provider_runtime_changed'
    && packet.ephemeral === true
    && packet.runtime === 'context_usage'
    && packet.backend === 'claude'
    && typeof packet.session_id === 'string'
    && packet.session_id.length > 0
}

function isSideChatUpdated(value: unknown): value is { type: 'side_chat_updated'; session_id: string; revision: number } {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false
  const packet = value as Record<string, unknown>
  return packet.type === 'side_chat_updated' && typeof packet.session_id === 'string'
    && Number.isSafeInteger(packet.revision) && (packet.revision as number) >= 0
}

function isCanvasCommentsUpdated(value: unknown): value is { type: 'canvas_comments_updated'; session_id: string } {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false
  const packet = value as Record<string, unknown>
  return packet.type === 'canvas_comments_updated' && typeof packet.session_id === 'string'
}

function websocketCloseDetail(
  transport: 'timeline' | 'terminal',
  code: number,
  reason: string,
  fatal: boolean,
  retrying: boolean,
): WebSocketStateDetail {
  const resolvedReason = (typeof reason === 'string' ? reason.trim() : '') || fatalWebSocketReason(code)
  return {
    code,
    reason: resolvedReason,
    fatal,
    retrying,
    error: new WebSocketConnectionError(code, resolvedReason, fatal, transport),
  }
}

function websocketErrorDetail(transport: 'timeline' | 'terminal', error: unknown): WebSocketStateDetail {
  const reason = error instanceof Error ? error.message : String(error)
  return {
    code: 0,
    reason,
    fatal: false,
    retrying: true,
    error: new WebSocketConnectionError(0, reason, false, transport),
  }
}

function fatalWebSocketReason(code: number): string {
  if (code === 4401) return 'WebSocket authentication failed'
  if (code === 4404) return 'WebSocket resource was not found'
  if (code === 4409) return 'WebSocket connection conflict'
  return `WebSocket connection closed (${code})`
}

function formatServerDetail(detail: unknown, fallback: string): string {
  if (typeof detail === 'string') return detail
  if (Array.isArray(detail)) {
    const messages = detail.flatMap(value => {
      if (!value || typeof value !== 'object') return []
      const message = (value as { msg?: unknown }).msg
      return typeof message === 'string' && message.trim() ? [message.trim()] : []
    })
    if (messages.length) return [...new Set(messages)].join(' ')
  }
  if (detail && typeof detail === 'object') {
    const value = detail as { message?: unknown; action?: unknown }
    const message = typeof value.message === 'string' ? value.message.trim() : ''
    const action = typeof value.action === 'string' ? value.action.trim() : ''
    if (message || action) return [message, action].filter(Boolean).join(' ')
    try { return JSON.stringify(detail) } catch { return fallback }
  }
  return fallback
}
