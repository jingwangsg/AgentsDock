import { createReadStream, openAsBlob } from 'node:fs'
import { createDownloadSpeedTracker, responseExpectedTotalBytes, type DownloadProgress } from '../shared/download-progress'
import { parseProviderUsage, type ProviderUsageSnapshot, type UsageBackend } from '../shared/provider-usage'
import { parseCodexAuthStatus } from '../shared/codex-auth'
import type { BackgroundActivityItem, CanvasCommentAnchor, CanvasCommentInput, CanvasCommentThread, CanvasRecord, CanvasSummary, CodexKillWritersResult, CreateGroupChatInput, CreateSurfaceInput, CursorGoalInput, CursorRuntimeSnapshot, FolderOrder, GroupChat, GroupChatDetailSnapshot, GroupChatEvent, GroupChatListSnapshot, GroupChatMember, GroupChatMemberRef, GroupChatStreamPacket, HandoverTemplatePreference, RuntimeCliUpdate, SendGroupMessageInput, SessionExportFormat, Surface, UpdateGroupChatInput, UpdateSurfaceInput } from '../shared/types'
import { parseCodexProviderConfiguration, parseCodexProviderModels, parseCodexProviderTestResult, validateCodexProviderInput, validateCodexProviderModelTestInput, validateCodexProviderSelection } from '../shared/codex-provider'
import { randomUUID } from 'node:crypto'
import { request as httpRequest, type IncomingMessage } from 'node:http'
import { request as httpsRequest } from 'node:https'
import { basename } from 'node:path'
import { Readable } from 'node:stream'
import { compactTimelineEvent, compactTimelineEvents } from '../shared/event-compaction'
import { eventEndSeq, eventsEndSeq } from '../shared/history'
import { parseSyncedSideChat, type SyncedSideChat, parseSideQuestionAnswer, validateSideChatRewindInput, validateSideQuestionInput, type SideChatRewindInput, type SideQuestionAnswer, type SideQuestionCancellation, type SideQuestionInput } from '../shared/side-questions'
import { parseChatInboxDelete, parseChatInboxPage } from '../shared/chat-inbox'
import { parseWorkspaceGitStatus, validateWorkspaceGitAction, workspaceGitPath, workspaceGitSessionId,
  type WorkspaceGitAction, type WorkspaceGitDiff, type WorkspaceGitConflict, type WorkspaceGitView, WorkspaceGitRefs, WorkspaceGitCompare, WorkspaceGitCompareDiff, workspaceGitPointRef} from '../shared/workspace-git'
import { chatShareCreateBody, chatShareId, chatShareMode, parseChatShareList, parseChatSharePreview, parseCreatedChatShare,
  type ChatShareMode, type CreateChatShareInput } from '../shared/chat-shares'
import { inferredFileContentType } from '../shared/file-content-type'
import {
  LOCAL_SESSION_IMPORT_HARD_BATCH_LIMIT,
  LOCAL_SESSION_IMPORT_HARD_LIST_LIMIT,
  parseBulkImportSessionItems,
  parseBulkImportSessionResultsResponse,
  parseLocalSessionBackendFilter,
  parseLocalSessionCandidatesResponse
} from '../shared/local-session-import'
import type {
  AgentFile,
  Backend,
  AgentCrossChatRoute,
  AgentCrossChatRoutesSnapshot,
  AgentTeamMailRoutesSnapshot,
  BulkImportSessionItem,
  BulkImportSessionResult,
  ChatReference,
  TeamReference,
  ChatSearchSnapshot,
  CrossServerChatsSnapshot,
  CrossServerChatInput,
  CrossServerPairInput,
  CreateAgentCrossChatRouteInput,
  CrossChatExchange,
  CrossChatHandoff,
  CrossChatHandoffSummary,
  DeleteAgentCrossChatRouteResponse,
  ClaudeMcpControlInput,
  ClaudeMcpSnapshot,
  ClaudePendingInteraction,
  ProviderPendingInteraction,
  ClaudeRuntimeSnapshot,
  CodexBackgroundTerminalTerminateInput,
  CodexBackgroundTerminalsCleanInput,
  CodexBackgroundTerminalsSnapshot,
  CodexGoalInput,
  CodexGoalSnapshot,
  CodexGoalsConfiguration,
  CodexAuthStatus,
  CodexProviderConfiguration,
  CodexProviderModels,
  CodexProviderInput,
  CodexProviderModelTestInput,
  CodexProviderTestResult,
  CodexSubagentsConfiguration,
  CodexOperationAccepted,
  CodexPendingInteraction,
  CodexReviewInput,
  CodexRollbackInput,
  CodexRollbackResult,
  CodexRuntimeSnapshot,
  CodexShellInput,
  CreateJobInput,
  CreateSessionInput,
  Event,
  FilesPage,
  Health,
  Job,
  JobRunNowResult,
  JobRunHistoryPage,
  JsonValue,
  LocalSessionCandidate,
  PinnedItem,
  PinnedItemsSnapshot,
  ProcessSnapshot,
  ProviderCommandSelection,
  ProviderCommandsSnapshot,
  ProviderReloadResult,
  ProviderRuntimeChanged,
  ReasoningSummaryStreamSnapshot,
  QueuedCrossChatDeliveryIdentity,
  QueuedRunNowResponse,
  ClaudeSendNowResponse,
  DelegatedHubStatus,
  DelegatedHubSyncAuthResult,
  QueuedTurn,
  RemoteServer,
  RemoteServerDeployInput,
  RemoteServerDeployJob,
  RemoteServerMoveInput,
  ResumeSessionInput,
  RuntimeCatalog,
  ServerRestartRequest,
  ServerRestartStatus,
  ServerUpdateStatus,
  ServerUpdateTrack,
  Session,
  SessionHistoryReloadResult,
  SessionRewindResult,
  SubagentSnapshot,
  TerminalConnectOptions,
  TerminalStateEvent,
  TerminalWindowsSnapshot,
  TeamHubV1Capability,
  TimelineIndex,
  TimelinePage,
  TimelinePinsChanged,
  TimelineSearchResult,
  TimelineTracePage,
  TmuxPane,
  TurnStopResult,
  UpdateAgentCrossChatRouteInput,
  UpdateJobInput,
  UpdateSessionInput,
  WorkspaceEntriesPage,
  WorkspaceCreateResult,
  WorkspaceFile,
  WorkspaceInfo,
  WorkspaceRemoveResult,
  WorkspaceRenameResult,
  WorkspaceSearchPage,
  WorkingDirectoryCompletion
} from '../shared/types'
import { t } from '../shared/i18n'
import { normalizeServerURL } from '../shared/server-url'
import { isStandaloneTerminalId, TERMINAL_SHELL_EXITED_CLOSE_CODE } from '../shared/terminal'
import { teamNetworkValidationMessage } from '../shared/server-errors'
import { isReasoningSummaryStream } from '../shared/reasoning-stream'
import { deriveTeamHubBootstrapControlURL } from '../shared/team-hub-url'
import { parseAgentTeamMessagesCapability, parseTeamBulletinAliasCapability, parseTeamAllServersAliasCapability } from '../shared/team-network'
import { PinRevisionConflictError } from './pin-sync'
import { PORT_TUNNEL_SSH_PORT, PORT_TUNNEL_SUBPROTOCOL } from './port-tunnel-manager'
import { SecurePeerRequestAdmission } from './secure-peer-request-admission'
import { appLog } from './logger'
import { deriveQuicAddr, RustCoreBridge } from './rust-core-bridge'
import type { UploadFileRead } from './file-upload-grants'
import { networkErrorDetails } from './network-error'
import {
  parseMailHintPacket, TEAM_MAIL_HINTS_MAX_PACKET_CHARS, TEAM_MAIL_HINTS_PATH, TEAM_MAIL_HINTS_PROTOCOL,
  type MailboxCoverage, type MailHintMailbox, type MailHintPacket
} from '../shared/team-mail-hints'
import { parseTeamActivityHintPacket, TEAM_ACTIVITY_HINTS_PROTOCOL, emptyBulletinCursor,
  type BulletinChangeCursor, type TeamActivityHintPacket } from '../shared/team-bulletin-hints'

const DEFAULT_REQUEST_TIMEOUT_MS = 30_000
// A rewind forks the provider thread; over a remote hub tunnel that outlasts an
// ordinary request, and the server finishes it even after the client gives up.
const REWIND_REQUEST_TIMEOUT_MS = 120_000
const SESSION_EXPORT_TIMEOUT_MS = 120_000
// Snapshot scans have a server-side 30s deadline. Leave response/transport
// headroom without extending unrelated requests or retrying a creation.
const CHAT_SHARE_SNAPSHOT_TIMEOUT_MS = 40_000
// The server gives its one-shot digest summarizer 180 seconds to finish.
// Keep the client alive through that window plus response/network overhead.
const DIGEST_PREVIEW_REQUEST_TIMEOUT_MS = 210_000
const TIMELINE_REQUEST_TIMEOUT_MS = 120_000
const SUBAGENT_SNAPSHOT_REQUEST_TIMEOUT_MS = 15_000
// For a canvas's record, its source, a source save and the runtime. The record follows the server's compile of an
// edit. Measured 2026-11-17: the record of a 1.3 MiB report with its source, 0.65 MiB gzipped, took 12-37 s over a
// remote link; without the source it is half of that. 180 s is what the mobile client allows for the record.
const CANVAS_REQUEST_TIMEOUT_MS = 180_000
// Answers kept for revalidation (getRevalidated): the chat list, plus the subagent snapshots and files lists of the
// chats opened last. A subagent snapshot can reach about 0.5 MB of JSON.
const REVALIDATED_ANSWERS = 16
const LOCAL_SESSION_IMPORT_REQUEST_TIMEOUT_MS = 10 * 60_000
// Above the worst-case valid 500-item payload even when every bounded string
// is represented with six-byte JSON Unicode escapes.
export const LOCAL_SESSION_LIST_RESPONSE_MAX_BYTES = 64 * 1024 * 1024
export const LOCAL_SESSION_IMPORT_RESPONSE_MAX_BYTES = 1024 * 1024
const SERVER_UPDATE_REQUEST_TIMEOUT_MS = 120_000
const SERVER_RESTART_REQUEST_TIMEOUT_MS = 30_000
const CODEX_THREAD_LOAD_REQUEST_TIMEOUT_MS = 300_000
const UPLOAD_REQUEST_TIMEOUT_FLOOR_MS = 5 * 60_000
const UPLOAD_REQUEST_TIMEOUT_OVERHEAD_MS = 2 * 60_000
const UPLOAD_REQUEST_TIMEOUT_CAP_MS = 8 * 60 * 60_000
const UPLOAD_MINIMUM_BYTES_PER_SECOND = 1024 * 1024
// uploadRequestTimeoutMs assumes 1 MiB/s. Measured 2026-10-02 through a slow ssh
// relay: 27 KiB/s, so an 84 MB file needed about an hour and was cut off at five
// minutes. uploadOpened therefore aborts on stall, not on size: no body chunk
// taken for UPLOAD_STALL_TIMEOUT_MS, or no response UPLOAD_RESPONSE_TIMEOUT_MS
// after the last chunk was handed over. UPLOAD_REQUEST_TIMEOUT_CAP_MS stays as
// the only fixed deadline; renderer/profile aborts stay immediate.
const UPLOAD_STALL_TIMEOUT_MS = 2 * 60_000
const UPLOAD_RESPONSE_TIMEOUT_MS = 5 * 60_000
const TEAM_HUB_BOOTSTRAP_PROOF_TIMEOUT_MS = 15_000
const TEAM_HUB_BOOTSTRAP_PROOF_MAX_RESPONSE_BYTES = 64 * 1024
const SECURE_PEER_MAX_REQUEST_BYTES = 64 * 1024
const SECURE_PEER_BINARY_ERROR_MAX_BYTES = 64 * 1024
const PROVIDER_COMMAND_ID_PATTERN = /^pcmd_[0-9a-f]{32}$/
const PROVIDER_COMMAND_REVISION_PATTERN = /^pcmdrev_[0-9a-f]{32}$/

function providerCommandSelectionPayload(value: ProviderCommandSelection | undefined): ProviderCommandSelection | undefined {
  if (value === undefined) return undefined
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    throw new Error('Invalid provider command selection.')
  }
  const record = value as unknown as Record<string, unknown>
  const keys = Object.keys(record).sort()
  if (
    keys.length !== 2
    || keys[0] !== 'id'
    || keys[1] !== 'revision'
    || typeof record.id !== 'string'
    || !PROVIDER_COMMAND_ID_PATTERN.test(record.id)
    || typeof record.revision !== 'string'
    || !PROVIDER_COMMAND_REVISION_PATTERN.test(record.revision)
  ) throw new Error('Invalid provider command selection.')
  return { id: record.id, revision: record.revision }
}
const SECURE_PEER_MAX_RESPONSE_BYTES = 2 * 1024 * 1024
const TEAM_ATTACHMENT_CHUNK_MAX_BYTES = 8 * 1024 * 1024
const TEAM_ATTACHMENT_TRANSFER_TIMEOUT_MS = 120_000
const EMERGENCY_STREAM_MAX_PACKET_CHARS = 8 * 1024 * 1024
const EMERGENCY_STREAM_MAX_SESSIONS = 10_000
const EMERGENCY_STREAM_PROTOCOL = 'agentsdock-emergency-v1'
const SESSION_SUMMARY_STREAM_PROTOCOL = 'agentsdock-session-summaries-v1'
// v1 plus folder_order packets carrying the shared folder order (folder_order_v1). An older server accepts only
// v1 and sends chat rows alone.
const SESSION_SUMMARY_STREAM_PROTOCOL_V2 = 'agentsdock-session-summaries-v2'
// v2 plus group_chat_summary and group_chat_deleted packets (group_chats_v1).
const SESSION_SUMMARY_STREAM_PROTOCOL_V3 = 'agentsdock-session-summaries-v3'
// v3 plus session_deleted packets (with optional session_id; omitted ID requests full reconcile).
const SESSION_SUMMARY_STREAM_PROTOCOL_V4 = 'agentsdock-session-summaries-v4'
const SESSION_SUMMARY_STREAM_MAX_PACKET_CHARS = 256 * 1024
const EVENTS_STREAM_PROTOCOL = 'agentsdock-events-v1'
const TERMINAL_STREAM_PROTOCOL = 'agentsdock-terminal-v1'
// A terminal tab acknowledges output in batches of this size, and its replay as soon as it arrives (the
// server gives a viewer with an unacknowledged replay one more second per 8 KiB of it before closing it as
// stalled). The server pauses the shell while the active viewer has more than its window of live output
// (TERMINAL_OUTPUT_WINDOW_BYTES, which must stay well above this) unacknowledged.
const TERMINAL_ACK_BYTES = 16 * 1024
// The rest of a batch is acknowledged at most this long after its first byte arrived, even while output keeps
// trickling in: the server takes an active viewer whose acknowledgements stop advancing for a second as asleep
// (TERMINAL_UNRESPONSIVE_VIEWER_SECONDS), and a viewer that fell behind gets its resync only once it has
// acknowledged everything.
const TERMINAL_ACK_IDLE_MS = 200
// Input frames stay far below the 1 MiB frame limit of chat terminals and older servers
// (TERMINAL_INPUT_MAX_BYTES), and small enough that acknowledgements get through between the frames
// of a large paste on a slow link.
const TERMINAL_INPUT_FRAME_BYTES = 64 * 1024
// Input typed while the terminal (re)connects waits for `ready`, up to the 1 MiB an older server takes in
// one frame; beyond that it is dropped.
const TERMINAL_PENDING_INPUT_BYTES = 1024 * 1024
// Answers a terminal gives to a program's queries: cursor position and status, device attributes, mode,
// window and keyboard-flag reports, OSC colour replies, DCS replies. One written while the terminal is
// (re)connecting answers the old connection's query and would reach the program seconds later as typed
// text, so it is not kept. Shift/Ctrl/Alt+F3 (ESC[1;<mod>R) reads the same as a cursor position report.
const TERMINAL_REPORTS = /^(?:\x1b\[\??[\d;]*[Rn]|\x1b\[[?>=][\d;]*c|\x1b\[\??[\d;]*\$y|\x1b\[\?\d*u|\x1b\[[\d;]*t|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1bP[^\x1b]*\x1b\\)+$/

function agentTokenWebSocketProtocols(token: string): string[] {
  return token
    ? [`agentsdock-token.${Buffer.from(token, 'utf8').toString('base64url')}`]
    : []
}
const PINNED_ITEMS_MAX_ITEMS = 500
const PINNED_ITEMS_RESPONSE_MAX_BYTES = 128 * 1024 * 1024

export interface TeamHubBootstrapProofGrantRequest {
  request_id: string
  expected_server_identity: string
  expected_server_instance_id: string
  expected_hub_id: string
  expected_hub_url: string
  expected_transport?: 'tailscale_serve' | 'direct_ip'
  confirmed: true
  unsafe_direct_ip_confirmed?: true
  recipient_email: string
  display_name: string
  device_label: string
}

export interface TeamHubBootstrapProofGrantResponse {
  request_id: string
  server_identity: string
  server_instance_id: string
  hub_id: string
  tailnet_login: string
  expires_at: string
  bootstrap_proof: string
}

export interface ServerUpdateTarget {
  expected_server_identity: string
  expected_server_instance_id: string
}

export interface TeamHubHostRoleRequest {
  request_id: string
  expected_server_identity: string
  expected_server_instance_id: string
  confirmed: true
  server_name: string
  network_name?: string
  require_existing_host?: true
}

export type TeamHubHostEnableRequest = TeamHubHostRoleRequest
export type TeamHubHostDisableRequest = TeamHubHostRoleRequest

export interface TeamHubHostRoleResponse {
  phase: 'complete'
  request_id: string
  operation: 'create' | 'reactivate' | 'enable' | 'disable' | 'rename' | 'already_host' | 'already_member'
  server_identity: string
  server_instance_id: string
  server_name: string
  reconnect_required: false
  message: string
  team_hub: TeamHubV1Capability
}

interface SessionResponse {
  session: Session
  events: Event[]
  queued_turns?: QueuedTurn[]
  events_omitted_before?: number
  events_omitted_after?: number
  latest_seq?: number
  event_count?: number
  next_before?: number | null
  semantic_item_count?: number | null
  semantic_total?: number | null
  semantic_omitted_before?: number | null
  semantic_omitted_after?: number | null
  next_semantic_before?: number | null
}

export interface SessionPageOptions {
  after?: number
  before?: number
  limit?: number
  tail?: boolean
  visible?: boolean
  compact?: boolean
  pageMode?: 'semantic'
  /** A warming read for the cache, not an open: the server starts nothing an open would (session_prefetch_v1). */
  prefetch?: boolean
  /** Request skeleton tool outputs (`output_blob`) instead of rehydrating oversized outputs (`skeleton_events_v1`). */
  skeleton?: boolean
}

const ADK2_QUIC_BACKOFF_INITIAL_MS = 5_000
const ADK2_QUIC_BACKOFF_MAX_MS = 60_000
const ADK2_QUIC_MAX_SYNC_PAGES = 32

interface ClientConfiguration {
  baseURL: string
  token: string
  websocketSubprotocolAuth: boolean
  /** Learned from /api/health (`skeleton_events_v1`): enables skeleton=true event pages & WS streams. */
  skeletonEventsSupported: boolean
  adk2QuicAddr: string | null
  adk2CertFingerprint: string | null
  adk2ServerInstanceId: string | null
  adk2ClientLsn: number
  adk2SessionCache: Map<string, Session>
  adk2SyncChain: Promise<void>
  adk2ConsecutiveFailures: number
  adk2BackoffUntilMs: number
  abortController: AbortController
  transports: Set<() => void>
  securePeerAdmissions: Map<string, SecurePeerRequestAdmission>
}

export interface AgentServerClientOptions {
  /** Test seam; production derives upload()'s deadline from the file size and gives uploadOpened() only the hard ceiling. */
  uploadTimeoutMs?: number
  /** Test seams; production aborts an opened upload after these stall windows (UPLOAD_STALL_TIMEOUT_MS, UPLOAD_RESPONSE_TIMEOUT_MS). */
  uploadStallTimeoutMs?: number
  uploadResponseTimeoutMs?: number
  /** Test seam which avoids wall-clock waits when exercising upload expiry. */
  timeoutSignal?: (timeoutMs: number) => AbortSignal
}

export interface OpenedUploadSource {
  fd: number
  byteSize: number
  filename: string
  // The admission's read, which keeps the descriptor open until the reads in progress return.
  read: UploadFileRead
}

export interface TerminalConnection {
  write(data: string): void
  resize(columns: number, rows: number): void
  close(): void
}

export class ServerError extends Error {
  constructor(public readonly status: number, message: string, public readonly detail?: unknown) {
    super(message)
  }
}

/** No HTTP response was received, so an exact idempotent retry is safe. */
export class TeamHubBootstrapTransportError extends Error {
  constructor() {
    super('Teamspace setup could not reach the verified server.')
    this.name = 'TeamHubBootstrapTransportError'
  }
}

export class AgentServerClient {
  private configuration: ClientConfiguration
  /** The last tagged answer per path (getRevalidated), least recently used first. */
  private readonly revalidated = new Map<string, { etag: string; body: string }>()
  /** Bounded LRU cache for immutable on-demand `/api/blobs/:sha256` text payloads. */
  private readonly blobCache = new Map<string, { text: string; truncated: boolean }>()
  private readonly uploadTimeoutMs: number | null
  private readonly uploadStallTimeoutMs: number
  private readonly uploadResponseTimeoutMs: number
  private readonly timeoutSignal: (timeoutMs: number) => AbortSignal

  constructor(baseURL: string, token: string, options: AgentServerClientOptions = {}) {
    this.configuration = createConfiguration(baseURL, token)
    this.uploadTimeoutMs = options.uploadTimeoutMs === undefined ? null : positiveTimeout(options.uploadTimeoutMs)
    this.uploadStallTimeoutMs = positiveTimeout(options.uploadStallTimeoutMs ?? UPLOAD_STALL_TIMEOUT_MS)
    this.uploadResponseTimeoutMs = positiveTimeout(options.uploadResponseTimeoutMs ?? UPLOAD_RESPONSE_TIMEOUT_MS)
    this.timeoutSignal = options.timeoutSignal ?? (timeoutMs => AbortSignal.timeout(timeoutMs))
  }

  configure(baseURL: string, token: string): void {
    const previous = this.configuration
    this.configuration = createConfiguration(baseURL, token)
    this.revalidated.clear()
    this.blobCache.clear()
    cancelConfiguration(previous)
  }

  dispose(): void {
    cancelConfiguration(this.configuration)
  }

  url(path: string): string {
    return configurationURL(this.configuration, path)
  }

  async readSyncedSideChat(sessionId: string): Promise<SyncedSideChat> {
    return parseSyncedSideChat(await this.privilegedNativeRequest<unknown>(
      `/api/sessions/${encodeURIComponent(sessionId)}/side-chat`, {}, undefined, 200, 8 * 1024 * 1024), sessionId)
  }

  async submitSyncedSideChat(sessionId: string, input: SideQuestionInput): Promise<SyncedSideChat> {
    const body = validateSideQuestionInput(input)
    return parseSyncedSideChat(await this.privilegedNativeRequest<unknown>(
      `/api/sessions/${encodeURIComponent(sessionId)}/side-chat`, { method: 'POST', body: JSON.stringify(body) }, undefined, 202, 8 * 1024 * 1024), sessionId)
  }

  async stopSyncedSideChat(sessionId: string, requestId: string): Promise<SyncedSideChat> {
    return parseSyncedSideChat(await this.privilegedNativeRequest<unknown>(
      `/api/sessions/${encodeURIComponent(sessionId)}/side-chat/requests/${encodeURIComponent(requestId)}`, { method: 'DELETE' }, undefined, 200, 8 * 1024 * 1024), sessionId)
  }

  async clearSyncedSideChat(sessionId: string, sideChatId: string): Promise<SyncedSideChat> {
    return parseSyncedSideChat(await this.privilegedNativeRequest<unknown>(
      `/api/sessions/${encodeURIComponent(sessionId)}/side-chat/${encodeURIComponent(sideChatId)}`, { method: 'DELETE' }, undefined, 200, 8 * 1024 * 1024), sessionId)
  }

  async rewindSyncedSideChat(sessionId: string, input: SideChatRewindInput): Promise<SyncedSideChat> {
    const body = validateSideChatRewindInput(input)
    return parseSyncedSideChat(await this.privilegedNativeRequest<unknown>(
      `/api/sessions/${encodeURIComponent(sessionId)}/side-chat/rewind`, { method: 'POST', body: JSON.stringify(body) }, undefined, 200, 8 * 1024 * 1024), sessionId)
  }

  async askSideQuestion(sessionId: string, input: SideQuestionInput, signal?: AbortSignal): Promise<SideQuestionAnswer> {
    const body = validateSideQuestionInput(input)
    // A native side turn can keep thinking, using tools, or awaiting approval.
    // Its owner controls cancellation; elapsed time alone must not end it.
    const response = await this.privilegedNativeRequest<unknown>(`/api/sessions/${encodeURIComponent(sessionId)}/side-questions`, {
      method: 'POST', body: JSON.stringify(body), signal
    }, null, 200, 2 * 1024 * 1024)
    return parseSideQuestionAnswer(response, sessionId, body.request_id)
  }

  async cancelSideQuestion(sessionId: string, requestId: string): Promise<SideQuestionCancellation> {
    const response = await this.privilegedNativeRequest<SideQuestionCancellation>(
      `/api/sessions/${encodeURIComponent(sessionId)}/side-questions/${encodeURIComponent(requestId)}`,
      { method: 'DELETE' }
    )
    if (response?.request_id !== requestId || !['cancelled', 'not_found'].includes(response.status)) {
      throw new Error('side_question_invalid_response')
    }
    return response
  }

  async closeSideChat(sessionId: string, sideChatId: string): Promise<void> {
    const response = await this.privilegedNativeRequest<{ side_chat_id: string; status: string }>(
      `/api/sessions/${encodeURIComponent(sessionId)}/side-chats/${encodeURIComponent(sideChatId)}`, { method: 'DELETE' })
    if (response?.side_chat_id !== sideChatId || response.status !== 'closed') throw new Error('side_question_invalid_response')
  }

  async health(timeoutMs = DEFAULT_REQUEST_TIMEOUT_MS, redirect: 'follow' | 'error' = 'error'): Promise<Health> {
    const configuration = this.configuration
    const health = await this.request<Health>('/api/health', {
      redirect,
      signal: AbortSignal.timeout(timeoutMs)
    })
    if (this.configuration === configuration) {
      configuration.websocketSubprotocolAuth = (
        health.capabilities?.websocket_auth_v1?.available === true
      )
      configuration.skeletonEventsSupported = (
        health.capabilities?.skeleton_events_v1?.available === true
      )
      const adk2Cap = (health.capabilities as Record<string, { available?: boolean; quic_port?: number; cert_fingerprint_sha256?: string | null } | undefined> | undefined)?.adk2_quic_v1
      const qport = adk2Cap?.available ? (adk2Cap.quic_port ?? (health as unknown as { quic_port?: number }).quic_port) : undefined
      const nextQuicAddr = typeof qport === 'number' ? deriveQuicAddr(configuration.baseURL, qport) : null
      const nextCertFingerprint = typeof adk2Cap?.cert_fingerprint_sha256 === 'string' && adk2Cap.cert_fingerprint_sha256.length > 0
        ? adk2Cap.cert_fingerprint_sha256
        : null
      const nextInstanceId = typeof health.server_instance_id === 'string' && health.server_instance_id.length > 0
        ? health.server_instance_id
        : null
      const instanceChanged = Boolean(
        nextInstanceId
        && configuration.adk2ServerInstanceId
        && configuration.adk2ServerInstanceId !== nextInstanceId
      )
      const endpointChanged = (
        configuration.adk2QuicAddr !== nextQuicAddr
        || configuration.adk2CertFingerprint !== nextCertFingerprint
      )
      if (instanceChanged || endpointChanged) {
        for (const existingId of configuration.adk2SessionCache.keys()) {
          RustCoreBridge.fleetRemove(configuration.baseURL, existingId)
        }
        configuration.adk2SessionCache.clear()
        configuration.adk2ClientLsn = 0
        configuration.adk2ConsecutiveFailures = 0
        configuration.adk2BackoffUntilMs = 0
      }
      if (nextInstanceId) configuration.adk2ServerInstanceId = nextInstanceId
      configuration.adk2QuicAddr = nextQuicAddr
      configuration.adk2CertFingerprint = nextCertFingerprint
    }
    const agentTeamMessages = health.capabilities?.agent_team_messages_v1
    const teamBulletinAlias = health.capabilities?.team_bulletin_alias_v1
    const teamAllServersAlias = health.capabilities?.team_all_servers_alias_v1
    if (agentTeamMessages === undefined && teamBulletinAlias === undefined && teamAllServersAlias === undefined) return health
    return {
      ...health,
      capabilities: {
        ...health.capabilities,
        ...(agentTeamMessages === undefined
          ? {}
          : { agent_team_messages_v1: parseAgentTeamMessagesCapability(agentTeamMessages) }),
        ...(teamBulletinAlias === undefined
          ? {}
          : { team_bulletin_alias_v1: parseTeamBulletinAliasCapability(teamBulletinAlias) }),
        ...(teamAllServersAlias === undefined
          ? {}
          : { team_all_servers_alias_v1: parseTeamAllServersAliasCapability(teamAllServersAlias) })
      }
    }
  }
  async providerUsage(backend: UsageBackend, sessionId: string, refresh = false): Promise<ProviderUsageSnapshot> {
    const query = new URLSearchParams({ backend, session_id: sessionId })
    if (refresh) query.set('refresh', 'true')
    return parseProviderUsage(await this.privilegedNativeRequest<unknown>(`/api/runtime/usage?${query}`), backend)
  }

  async runtimeCatalog(refresh = false, handoff = false): Promise<RuntimeCatalog> {
    // handoff = the user's explicit recheck. The server retires its Codex
    // process for it, so automatic refreshes must never set it.
    return this.get(`/api/runtime/catalog${refresh ? '?refresh=true' : ''}${refresh && handoff ? '&handoff=true' : ''}`)
  }
  async serverUpdateStatus(target?: ServerUpdateTarget): Promise<ServerUpdateStatus> {
    const query = target ? `?${new URLSearchParams([
      ['expected_server_identity', target.expected_server_identity],
      ['expected_server_instance_id', target.expected_server_instance_id]
    ]).toString()}` : ''
    return this.privilegedNativeRequest<ServerUpdateStatus>(`/api/admin/update${query}`).then(normalizeServerUpdateStatus)
  }
  async checkServerUpdate(track?: ServerUpdateTrack, target?: ServerUpdateTarget): Promise<ServerUpdateStatus> {
    return this.privilegedNativeRequest<ServerUpdateStatus>(
      '/api/admin/update/check',
      { method: 'POST', body: JSON.stringify({ track: track || null, ...target }) },
      SERVER_UPDATE_REQUEST_TIMEOUT_MS
    ).then(normalizeServerUpdateStatus)
  }
  async startServerUpdate(
    version?: string,
    track?: ServerUpdateTrack,
    whenIdle = false,
    target?: ServerUpdateTarget
  ): Promise<ServerUpdateStatus> {
    const body: {
      version: string | null
      track: ServerUpdateTrack | null
      when_idle?: true
      expected_server_identity?: string
      expected_server_instance_id?: string
    } = {
      version: version || null,
      track: track || null,
      ...target
    }
    if (whenIdle) body.when_idle = true
    return this.privilegedNativeRequest<ServerUpdateStatus>(
      '/api/admin/update/start',
      { method: 'POST', body: JSON.stringify(body) },
      SERVER_UPDATE_REQUEST_TIMEOUT_MS
    ).then(normalizeServerUpdateStatus)
  }
  async ensureServerUpdate(
    envelope: { manifest_base64: string; signature_base64: string },
    target: ServerUpdateTarget
  ): Promise<ServerUpdateStatus> {
    return this.privilegedNativeRequest<ServerUpdateStatus>(
      '/api/admin/update/ensure',
      { method: 'POST', body: JSON.stringify({ ...envelope, ...target }) },
      SERVER_UPDATE_REQUEST_TIMEOUT_MS
    ).then(normalizeServerUpdateStatus)
  }
  async cancelServerUpdate(scheduleId: string, target?: ServerUpdateTarget): Promise<ServerUpdateStatus> {
    return this.privilegedNativeRequest<ServerUpdateStatus>(
      '/api/admin/update/cancel',
      { method: 'POST', body: JSON.stringify({ schedule_id: scheduleId, ...target }) },
      SERVER_UPDATE_REQUEST_TIMEOUT_MS
    ).then(normalizeServerUpdateStatus)
  }
  async enableTeamHubHost(input: TeamHubHostEnableRequest): Promise<TeamHubHostRoleResponse> {
    return this.privilegedNativeRequest<TeamHubHostRoleResponse>(
      '/api/admin/team-hub/host/enable',
      {
        method: 'POST',
        body: JSON.stringify({
          request_id: input.request_id,
          expected_server_identity: input.expected_server_identity,
          expected_server_instance_id: input.expected_server_instance_id,
          confirmed: true,
          server_name: input.server_name,
          ...(input.require_existing_host === true ? { require_existing_host: true } : {}),
          ...(input.network_name === undefined ? {} : { network_name: input.network_name })
        })
      },
      DEFAULT_REQUEST_TIMEOUT_MS,
      200
    )
  }
  async disableTeamHubHost(input: TeamHubHostDisableRequest): Promise<TeamHubHostRoleResponse> {
    return this.privilegedNativeRequest<TeamHubHostRoleResponse>(
      '/api/admin/team-hub/host/disable',
      {
        method: 'POST',
        body: JSON.stringify({
          request_id: input.request_id,
          expected_server_identity: input.expected_server_identity,
          expected_server_instance_id: input.expected_server_instance_id,
          confirmed: true,
          server_name: input.server_name
        })
      },
      DEFAULT_REQUEST_TIMEOUT_MS,
      200
    )
  }
  async serverRestartStatus(): Promise<ServerRestartStatus> {
    return this.request('/api/admin/restart', {
      redirect: 'error',
      signal: AbortSignal.timeout(SERVER_RESTART_REQUEST_TIMEOUT_MS)
    })
  }
  async restartServer(input: ServerRestartRequest): Promise<ServerRestartStatus> {
    return this.request('/api/admin/restart', {
      method: 'POST',
      body: JSON.stringify(input),
      redirect: 'error',
      signal: AbortSignal.timeout(SERVER_RESTART_REQUEST_TIMEOUT_MS)
    })
  }
  async securePeerStatus(signal?: AbortSignal): Promise<unknown> {
    return this.securePeerRequest('/api/admin/secure-peers/v1/status', { signal })
  }
  async securePeerHostPeers(input: {
    expected_server_identity: string
    expected_server_instance_id: string
    team_id: string
  }): Promise<unknown> {
    return this.securePeerRequest('/api/admin/secure-peers/v1/peers', {}, new URLSearchParams(input))
  }
  async configureSecurePeerHost(input: unknown): Promise<unknown> {
    return this.securePeerRequest('/api/admin/secure-peers/v1/host', { method: 'PUT', body: JSON.stringify(input) })
  }
  async requestSecurePeerPairing(input: unknown): Promise<unknown> {
    return this.securePeerRequest('/api/admin/secure-peers/v1/pairings', { method: 'POST', body: JSON.stringify(input) })
  }
  async securePeerPairing(pairingId: string): Promise<unknown> {
    return this.securePeerRequest(`/api/admin/secure-peers/v1/pairings/${securePeerSegment(pairingId)}`)
  }
  async securePeerPairingCompletion(pairingId: string, input: {
    expected_server_identity: string
    expected_server_instance_id: string
    expected_transcript_hash: string
  }, signal: AbortSignal): Promise<unknown> {
    return this.securePeerRequest(
      `/api/admin/secure-peers/v1/pairings/${securePeerSegment(pairingId)}/completion`,
      { signal }, new URLSearchParams(input), 610_000
    )
  }
  async cancelSecurePeerPairing(pairingId: string, input: unknown): Promise<unknown> {
    return this.securePeerRequest(`/api/admin/secure-peers/v1/pairings/${securePeerSegment(pairingId)}/cancel`, { method: 'POST', body: JSON.stringify(input) })
  }
  async approveSecurePeerPairing(pairingId: string, input: unknown): Promise<unknown> {
    return this.securePeerRequest(`/api/admin/secure-peers/v1/pairings/${securePeerSegment(pairingId)}/approve`, { method: 'POST', body: JSON.stringify(input) })
  }
  async rejectSecurePeerPairing(pairingId: string, input: unknown): Promise<unknown> {
    return this.securePeerRequest(`/api/admin/secure-peers/v1/pairings/${securePeerSegment(pairingId)}/reject`, { method: 'POST', body: JSON.stringify(input) })
  }
  async activateSecurePeerPairing(pairingId: string, input: unknown): Promise<unknown> {
    return this.securePeerRequest(`/api/admin/secure-peers/v1/pairings/${securePeerSegment(pairingId)}/activate`, { method: 'POST', body: JSON.stringify(input) })
  }
  async deactivateSecurePeerConnection(connectionId: string, input: unknown): Promise<unknown> {
    return this.securePeerRequest(`/api/admin/secure-peers/v1/connections/${securePeerSegment(connectionId)}/deactivate`, { method: 'POST', body: JSON.stringify(input) })
  }
  async forgetSecurePeerConnection(connectionId: string, input: unknown): Promise<unknown> {
    return this.securePeerRequest(`/api/admin/secure-peers/v1/connections/${securePeerSegment(connectionId)}/forget`, { method: 'POST', body: JSON.stringify(input) })
  }
  async updateSecurePeerConnectionEndpoint(connectionId: string, input: unknown): Promise<unknown> {
    return this.securePeerRequest(`/api/admin/secure-peers/v1/connections/${securePeerSegment(connectionId)}/endpoint`, { method: 'PUT', body: JSON.stringify(input) })
  }
  async revokeSecurePeerHostPeer(peerId: string, input: unknown): Promise<unknown> {
    return this.securePeerRequest(`/api/admin/secure-peers/v1/peers/${securePeerSegment(peerId)}/revoke`, { method: 'POST', body: JSON.stringify(input) })
  }
  async publishSecurePeerRoute(input: unknown): Promise<unknown> {
    return this.securePeerRequest('/api/admin/secure-peers/v1/routes', { method: 'POST', body: JSON.stringify(input) })
  }
  async revokeSecurePeerRoute(routeId: string, input: unknown): Promise<unknown> {
    return this.securePeerRequest(`/api/admin/secure-peers/v1/routes/${securePeerSegment(routeId)}/revoke`, { method: 'POST', body: JSON.stringify(input) })
  }

  /**
   * A narrowly bound fetch for the local secure-peer Hub proxy. Peer authority
   * comes from the gateway's mTLS connection, so any Hub bearer is stripped;
   * the distinct control credential is added only on the exact active origin
   * and connection path.
   */
  secureTeamHubProxyFetch(basePath: string): typeof fetch {
    if (!/^\/api\/team-hub-secure\/[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(basePath)) {
      throw new Error('AgentsServer advertised an invalid secure Teamspace proxy path.')
    }
    const configuration = this.configuration
    const exactBase = new URL(configurationURL(configuration, basePath))
    return (async (input: string | URL | Request, init: RequestInit = {}) => {
      if (this.configuration !== configuration || configuration.abortController.signal.aborted) {
        throw new Error('The active AgentsServer profile changed.')
      }
      const target = new URL(input instanceof Request ? input.url : input.toString())
      if (
        target.origin !== exactBase.origin
        || !target.pathname.startsWith(`${exactBase.pathname}/v1/`)
        || target.username || target.password || target.hash
      ) throw new Error('Secure Teamspace proxy request escaped the active AgentsServer route.')
      const rawBody = init.body ?? (input instanceof Request && input.body ? input.body : null)
      const callerSignal = init.signal ?? (input instanceof Request ? input.signal : undefined)
      const binaryLane = isSecurePeerTeamAttachmentContentPath(target, exactBase.pathname)
      const method = securePeerMethod(
        init.method ?? (input instanceof Request ? input.method : 'GET'),
        binaryLane ? ['GET', 'PUT', 'HEAD'] : ['GET', 'POST', 'DELETE']
      )
      const body = binaryLane
        ? boundedTeamAttachmentRequestBody(rawBody, method)
        : boundedJSONRequestBody(rawBody, method)
      const headers = binaryLane
        ? securePeerTeamAttachmentHeaders(
          configuration.token,
          mergedRequestHeaders(input, init),
          method,
          body
        )
        : securePeerTransportHeaders(configuration.token, body)
      // Preserve the existing total deadline, including time waiting for a
      // local slot. All closures for this immutable configuration/peer share
      // admission; ordinary Hub traffic and native control waits are separate.
      const signal = combineAbortSignals(
        configuration.abortController.signal,
        callerSignal,
        AbortSignal.timeout(binaryLane ? TEAM_ATTACHMENT_TRANSFER_TIMEOUT_MS : DEFAULT_REQUEST_TIMEOUT_MS)
      )
      let admission = configuration.securePeerAdmissions.get(basePath)
      if (!admission) {
        admission = new SecurePeerRequestAdmission()
        configuration.securePeerAdmissions.set(basePath, admission)
      }
      try {
        return await admission.run(binaryLane ? 'binary' : 'json', signal, () => securePeerNodeResponse(target, {
          method,
          headers,
          body,
          ...(binaryLane ? { responseMode: 'binary' as const, maxResponseBytes: TEAM_ATTACHMENT_CHUNK_MAX_BYTES } : {}),
          signal
        }))
      } finally {
        // Native transport settles only after the entire bounded response body
        // has been read (or destroyed), so no live transfer loses its slot.
        if (admission.idle && configuration.securePeerAdmissions.get(basePath) === admission) {
          configuration.securePeerAdmissions.delete(basePath)
        }
      }
    }) as typeof fetch
  }

  /**
   * A narrowly bound fetch for the designated host's server-scoped Team Hub
   * proxy. The caller's Hub bearer is discarded; AgentsServer supplies its
   * own profile credential only on this exact authenticated path.
   */
  serverTeamHubProxyFetch(basePath: string): typeof fetch {
    if (basePath !== '/api/team-hub-server') {
      throw new Error('AgentsServer advertised an invalid server Teamspace proxy path.')
    }
    const configuration = this.configuration
    const exactBase = new URL(configurationURL(configuration, basePath))
    return (async (input: string | URL | Request, init: RequestInit = {}) => {
      if (this.configuration !== configuration || configuration.abortController.signal.aborted) {
        throw new Error('The active AgentsServer profile changed.')
      }
      const target = new URL(input instanceof Request ? input.url : input.toString())
      if (
        target.origin !== exactBase.origin
        || !target.pathname.startsWith(`${exactBase.pathname}/v1/`)
        || target.username || target.password || target.hash
      ) throw new Error('Server Teamspace proxy request escaped the active AgentsServer route.')
      const rawBody = init.body ?? (input instanceof Request && input.body ? input.body : null)
      const callerSignal = init.signal ?? (input instanceof Request ? input.signal : undefined)
      const binaryLane = isSecurePeerTeamAttachmentContentPath(target, exactBase.pathname)
      const method = securePeerMethod(
        init.method ?? (input instanceof Request ? input.method : 'GET'),
        binaryLane ? ['GET', 'PUT', 'HEAD'] : ['GET', 'POST', 'DELETE']
      )
      const body = binaryLane
        ? boundedTeamAttachmentRequestBody(rawBody, method)
        : boundedJSONRequestBody(rawBody, method)
      const headers = binaryLane
        ? securePeerTeamAttachmentHeaders(
          configuration.token,
          mergedRequestHeaders(input, init),
          method,
          body
        )
        : securePeerTransportHeaders(configuration.token, body)
      return securePeerNodeResponse(target, {
        method,
        headers,
        body,
        ...(binaryLane ? { responseMode: 'binary' as const, maxResponseBytes: TEAM_ATTACHMENT_CHUNK_MAX_BYTES } : {}),
        signal: combineAbortSignals(
          configuration.abortController.signal,
          callerSignal,
          AbortSignal.timeout(binaryLane ? TEAM_ATTACHMENT_TRANSFER_TIMEOUT_MS : DEFAULT_REQUEST_TIMEOUT_MS)
        )
      })
    }) as typeof fetch
  }
  async teamHubBootstrapProof(
    hubURL: string,
    input: TeamHubBootstrapProofGrantRequest
  ): Promise<TeamHubBootstrapProofGrantResponse> {
    const configuration = this.configuration
    const token = configuration.token.trim()
    if (!token || /[\r\n]/.test(token)) throw new Error('The active AgentsServer administrator credential is unavailable.')
    const url = deriveTeamHubBootstrapControlURL(hubURL)
    if (new URL(url).protocol === 'http:' && new URL(url).origin !== new URL(configuration.baseURL).origin) {
      throw new Error('Direct-IP Teamspace setup must use the exact active AgentsServer origin.')
    }
    const body = JSON.stringify(input)
    if (Buffer.byteLength(body) > 64 * 1024) throw new Error('The Teamspace setup request is too large.')
    const headers = new Headers({
      Accept: 'application/json',
      Authorization: `Bearer ${token}`,
      'Content-Type': 'application/json',
      'Content-Length': String(Buffer.byteLength(body))
    })
    let response: Response
    try {
      response = await fetch(url, {
        method: 'POST',
        headers,
        body,
        redirect: 'manual',
        signal: combineAbortSignals(
          configuration.abortController.signal,
          AbortSignal.timeout(TEAM_HUB_BOOTSTRAP_PROOF_TIMEOUT_MS)
        )
      })
    } catch {
      throw new TeamHubBootstrapTransportError()
    }
    if (response.status >= 300 && response.status < 400) {
      throw new ServerError(response.status, 'Teamspace setup refused an unexpected redirect.')
    }
    const declaredLength = Number(response.headers.get('Content-Length'))
    if (Number.isFinite(declaredLength) && declaredLength > TEAM_HUB_BOOTSTRAP_PROOF_MAX_RESPONSE_BYTES) {
      throw new Error('Teamspace setup returned an oversized response.')
    }
    if (!isJSONContentType(response.headers.get('Content-Type'))) {
      throw new Error('Teamspace setup returned an invalid response.')
    }
    const text = await readBoundedText(response, TEAM_HUB_BOOTSTRAP_PROOF_MAX_RESPONSE_BYTES)
    let payload: unknown = {}
    if (text) {
      try { payload = JSON.parse(text) } catch { throw new Error('Teamspace setup returned an invalid response.') }
    }
    if (!response.ok) {
      const item = payload && typeof payload === 'object' && !Array.isArray(payload)
        ? payload as { detail?: unknown; error?: unknown }
        : {}
      const message = safeTeamHubBootstrapError(
        teamHubBootstrapErrorDetail(item, `Teamspace setup request failed (${response.status}).`),
        token
      )
      throw new ServerError(response.status, message)
    }
    return parseTeamHubBootstrapProofGrant(payload)
  }
  codexServerGoals(): Promise<CodexGoalsConfiguration> {
    return this.privilegedNativeRequest('/api/admin/codex/goals')
  }
  handoverTemplate(): Promise<HandoverTemplatePreference> {
    return this.get('/api/preferences/handover-template')
  }
  setHandoverTemplate(template: string | null): Promise<HandoverTemplatePreference> {
    return this.put('/api/preferences/handover-template', { template })
  }
  codexAuth(): Promise<CodexAuthStatus> {
    return this.codexAuthRequest('/api/admin/codex/auth')
  }
  private async codexAuthRequest(path: string, init: RequestInit = {}): Promise<CodexAuthStatus> {
    try {
      return parseCodexAuthStatus(await this.privilegedNativeRequest(path, init, 30_000, 200, 8192))
    } catch (error) {
      // Never pass a native provider/HTTP error body into IPC or log output:
      // even misconfigured servers may echo the submitted secret in an error.
      if (error instanceof ServerError) {
        const code = [401, 403].includes(error.status) ? 'ADMIN'
          : [404, 405, 501].includes(error.status) ? 'UPDATE'
            : error.status === 409 ? 'BUSY'
              : [400, 422].includes(error.status) ? 'INVALID_KEY' : 'FAILED'
        throw new Error(`CODEX_AUTH_${code}`)
      }
      if (error instanceof Error && error.message === 'CODEX_AUTH_RESPONSE') throw error
      throw new Error('CODEX_AUTH_CONNECTION')
    }
  }
  async setClaudeToken(token: string): Promise<void> {
    try {
      await this.privilegedNativeRequest('/api/admin/claude/token', {
        method: 'PUT', body: JSON.stringify({ token })
      }, 30_000, 200, 8192)
    } catch (error) {
      // load-bearing: never forward the server's error body; it may echo the submitted token.
      throw new Error(error instanceof ServerError && [400, 413].includes(error.status) ? 'CLAUDE_TOKEN_INVALID' : 'CLAUDE_TOKEN_FAILED')
    }
  }
  /** The server stops the CLI after 10 minutes; a download can take several. */
  async updateRuntimeCli(backend: 'claude' | 'codex' | 'cursor' | 'gemini'): Promise<RuntimeCliUpdate> {
    try {
      return await this.privilegedNativeRequest(`/api/admin/runtimes/${backend}/update`, { method: 'POST' }, 11 * 60_000, 200)
    } catch (error) {
      if ((backend === 'cursor' || backend === 'gemini') && error instanceof ServerError
        && (error.status === 422 || (error.status === 404 && error.detail === 'Not Found'))) {
        throw new Error(`Update this AgentsServer to enable ${backend === 'gemini' ? 'Antigravity' : 'Cursor'} CLI updates.`)
      }
      throw error
    }
  }
  codexServerSubagents(): Promise<CodexSubagentsConfiguration> {
    return this.privilegedNativeRequest('/api/admin/codex/subagents')
  }
  codexProvider(): Promise<CodexProviderConfiguration> {
    return this.codexProviderRequest('/api/admin/codex/provider', {}, parseCodexProviderConfiguration)
  }
  codexProviderModels(sessionId?: string): Promise<CodexProviderModels> {
    if (sessionId !== undefined && (typeof sessionId !== 'string' || !sessionId || sessionId.length > 256)) throw new Error('CODEX_PROVIDER_INVALID')
    const query = sessionId ? `?${new URLSearchParams({ session_id: sessionId })}` : ''
    return this.codexProviderRequest(`/api/admin/codex/provider/models${query}`, {}, parseCodexProviderModels, 30_000, 2 * 1024 * 1024)
  }
  testCodexProvider(input: CodexProviderInput): Promise<CodexProviderTestResult> {
    const checked = validateCodexProviderInput(input)
    return this.codexProviderRequest('/api/admin/codex/provider/test', {
      method: 'POST', body: JSON.stringify(checked)
    }, parseCodexProviderTestResult, 55_000, 2 * 1024 * 1024)
  }
  testCodexProviderModel(input: CodexProviderModelTestInput): Promise<CodexProviderTestResult> {
    const checked = validateCodexProviderModelTestInput(input)
    return this.codexProviderRequest('/api/admin/codex/provider/test', {
      method: 'POST', body: JSON.stringify(checked)
    }, parseCodexProviderTestResult, 55_000, 512_000)
  }
  setCodexProvider(input: CodexProviderInput): Promise<CodexProviderConfiguration> {
    const checked = validateCodexProviderInput(input)
    return this.codexProviderRequest('/api/admin/codex/provider', {
      method: 'PUT', body: JSON.stringify(checked)
    }, parseCodexProviderConfiguration)
  }
  resetCodexProvider(): Promise<CodexProviderConfiguration> {
    return this.codexProviderRequest('/api/admin/codex/provider', { method: 'DELETE' }, parseCodexProviderConfiguration)
  }
  private async codexProviderRequest<T>(path: string, init: RequestInit, parse: (value: unknown) => T, timeoutMs = 30_000, responseLimit = 8192): Promise<T> {
    try {
      return parse(await this.privilegedNativeRequest(path, init, timeoutMs, 200, responseLimit))
    } catch (error) {
      if (error instanceof ServerError) {
        const code = [401, 403].includes(error.status) ? 'ADMIN'
          : [404, 405, 501].includes(error.status) ? 'UPDATE'
            : error.status === 409 ? 'BUSY'
              : [400, 413, 422].includes(error.status) ? 'INVALID' : 'FAILED'
        throw new Error(`CODEX_PROVIDER_${code}`)
      }
      if (error instanceof Error && error.message === 'CODEX_PROVIDER_RESPONSE') throw error
      throw new Error('CODEX_PROVIDER_CONNECTION')
    }
  }
  setCodexServerSubagents(limit: number | null): Promise<CodexSubagentsConfiguration> {
    if (limit !== null && (!Number.isSafeInteger(limit) || limit < 1)) {
      throw new Error('Subagent limit must be a positive whole number or null for Codex default.')
    }
    return this.privilegedNativeRequest('/api/admin/codex/subagents', {
      method: 'PUT',
      body: JSON.stringify({ max_concurrent_threads_per_session: limit })
    })
  }
  setCodexServerGoals(enabled: boolean): Promise<CodexGoalsConfiguration> {
    return this.privilegedNativeRequest('/api/admin/codex/goals', {
      method: 'PUT',
      body: JSON.stringify({ enabled })
    })
  }
  // Hub for SSH-only remote servers (see server/remote_servers.py): this
  // server can deploy and proxy other AgentsServer installs it reaches by
  // SSH. Never returns a remote's own token; the client keeps using the hub's.
  /** `running_job_id`: the deploy or update-all job the hub runs now; a hub from before the field sends none. */
  listRemoteServers(): Promise<{ servers: RemoteServer[]; running_job_id?: string | null; delegated_hub?: DelegatedHubStatus }> {
    return this.privilegedNativeRequest('/api/admin/remote-servers')
  }
  getDelegatedHub(): Promise<{ delegated_hub: DelegatedHubStatus }> {
    return this.privilegedNativeRequest('/api/admin/remote-servers/delegated-hub')
  }
  setDelegatedHub(input: { remoteId: string; syncAuth?: boolean; reversePort?: number; proxyRemotes?: boolean; registerSelf?: boolean }): Promise<{ delegated_hub: DelegatedHubStatus; auth_sync?: DelegatedHubSyncAuthResult | null }> {
    return this.privilegedNativeRequest('/api/admin/remote-servers/delegated-hub', {
      method: 'PUT',
      body: JSON.stringify({
        remote_id: input.remoteId,
        sync_auth: input.syncAuth === true,
        ...(input.reversePort !== undefined ? { reverse_port: input.reversePort } : {}),
        ...(input.proxyRemotes !== undefined ? { proxy_remotes: input.proxyRemotes } : {}),
        ...(input.registerSelf !== undefined ? { register_self: input.registerSelf } : {})
      })
    })
  }
  clearDelegatedHub(): Promise<{ delegated_hub: DelegatedHubStatus }> {
    return this.privilegedNativeRequest('/api/admin/remote-servers/delegated-hub', { method: 'DELETE' })
  }
  syncDelegatedHubAuth(remoteId?: string): Promise<DelegatedHubSyncAuthResult> {
    return this.privilegedNativeRequest('/api/admin/remote-servers/delegated-hub/sync-auth', {
      method: 'POST',
      body: JSON.stringify(remoteId ? { remote_id: remoteId, promote_standalone_hub: true } : { promote_standalone_hub: true })
    })
  }
  startRemoteDeploy(input: RemoteServerDeployInput): Promise<{ job_id: string }> {
    return this.privilegedNativeRequest('/api/admin/remote-servers/deploy', {
      method: 'POST',
      body: JSON.stringify({ ssh_host: input.sshHost, install_dir: input.installDir, name: input.name, password: input.password })
    })
  }
  remoteDeployStatus(jobId: string): Promise<RemoteServerDeployJob> {
    return this.privilegedNativeRequest(`/api/admin/remote-servers/deploy/${encodeURIComponent(jobId)}`)
  }
  cancelRemoteDeploy(jobId: string): Promise<{ cancelled: boolean }> {
    return this.privilegedNativeRequest(`/api/admin/remote-servers/deploy/${encodeURIComponent(jobId)}/cancel`, { method: 'POST' })
  }
  removeRemoteServer(remoteId: string): Promise<void> {
    return this.privilegedNativeRequest(`/api/admin/remote-servers/${encodeURIComponent(remoteId)}`, { method: 'DELETE' }, undefined, 204)
  }
  reorderRemoteServers(ids: string[]): Promise<void> {
    return this.privilegedNativeRequest('/api/admin/remote-servers/order', { method: 'PUT', body: JSON.stringify({ ids }) }, undefined, 204)
  }
  /**
   * Update & redeploy all as one hub job that restarts the hub first (a hub with `update_all_hub_first`). Without
   * `force` the servers whose work it would stop come back instead of a job; `id` null and no name: the hub.
   */
  startHubUpdateAll(force: boolean): Promise<{ job_id: string } | { running: Array<{ id: string | null; name?: string; running: number | null }> }> {
    return this.privilegedNativeRequest('/api/admin/remote-servers/update-all', { method: 'POST', body: JSON.stringify({ force, hub_first: true }) })
  }
  /** The hub restarts itself through launchd; a Mac mirroring it cannot reach that Mac's launchctl. */
  restartHub(): Promise<{ restarting: boolean; job_id?: string }> {
    return this.privilegedNativeRequest('/api/admin/remote-servers/hub/restart', { method: 'POST' })
  }
  /**
   * One remote as the hub sees it: its health (null: it did not answer the hub) and `deploy_waits`, whether a deploy
   * nobody confirmed would wait for work there. A hub from before the field sends none.
   */
  remoteServerStatus(remoteId: string): Promise<{ health: Health | null; deploy_waits?: boolean | null }> {
    return this.privilegedNativeRequest(`/api/admin/remote-servers/${encodeURIComponent(remoteId)}/status`)
  }
  /** `force`: the user confirmed that the remote's running work stops. Without it the hub's deploy waits for that work. */
  startRemoteRedeploy(remoteId: string, force: boolean): Promise<{ job_id: string }> {
    return this.privilegedNativeRequest(`/api/admin/remote-servers/${encodeURIComponent(remoteId)}/redeploy`, { method: 'POST', body: JSON.stringify({ force }) })
  }
  setRemoteServerHidden(remoteId: string, hidden: boolean): Promise<{ server: RemoteServer }> {
    return this.privilegedNativeRequest(`/api/admin/remote-servers/${encodeURIComponent(remoteId)}`, {
      method: 'PATCH',
      body: JSON.stringify({ hidden })
    })
  }
  /** PATCH with only `name`: the hub keeps the tunnel and moves its ssh alias to the new name. */
  renameRemoteServer(remoteId: string, name: string): Promise<{ server: RemoteServer }> {
    return this.privilegedNativeRequest(`/api/admin/remote-servers/${encodeURIComponent(remoteId)}`, {
      method: 'PATCH',
      body: JSON.stringify({ name })
    })
  }
  /** Same id, new host or install dir: the hub deploys there and reports the job, or null when nothing moved. */
  moveRemoteServer(remoteId: string, input: RemoteServerMoveInput): Promise<{ job_id: string | null }> {
    return this.privilegedNativeRequest(`/api/admin/remote-servers/${encodeURIComponent(remoteId)}`, {
      method: 'PATCH',
      body: JSON.stringify({ ssh_host: input.sshHost, install_dir: input.installDir })
    })
  }
  async sessions(): Promise<Session[]> {
    const config = this.configuration
    this.assertConfigurationActive(config)
    if (config.adk2QuicAddr && RustCoreBridge.isAvailable() && Date.now() >= config.adk2BackoffUntilMs) {
      const synced = await this.syncSessionsViaAdk2Quic(config)
      this.assertConfigurationActive(config)
      if (synced !== null) return synced
    }
    this.assertConfigurationActive(config)
    return (await this.getRevalidated<{ sessions: Session[] }>('/api/sessions?summary=true')).sessions
  }

  private assertConfigurationActive(config: ClientConfiguration): void {
    if (this.configuration !== config || config.abortController.signal.aborted) {
      throw securePeerAbortReason(config.abortController.signal)
    }
  }

  private syncSessionsViaAdk2Quic(config: ClientConfiguration): Promise<Session[] | null> {
    const run = config.adk2SyncChain.then(async (): Promise<Session[] | null> => {
      let resetPerformed = false
      for (let page = 0; page < ADK2_QUIC_MAX_SYNC_PAGES; page += 1) {
        this.assertConfigurationActive(config)
        if (!config.adk2QuicAddr || Date.now() < config.adk2BackoffUntilMs) return null
        const sentClientLsn = config.adk2ClientLsn
        const delta = await RustCoreBridge.tryQuicSyncDeltaAsync({
          profileId: config.baseURL,
          baseURL: config.baseURL,
          quicAddr: config.adk2QuicAddr,
          certFingerprint: config.adk2CertFingerprint,
          token: config.token,
          clientLsn: sentClientLsn
        })
        this.assertConfigurationActive(config)
        if (!delta?.ok || !Array.isArray(delta.sessions)) {
          config.adk2ConsecutiveFailures += 1
          const delayMs = Math.min(
            ADK2_QUIC_BACKOFF_INITIAL_MS * 2 ** (config.adk2ConsecutiveFailures - 1),
            ADK2_QUIC_BACKOFF_MAX_MS
          )
          config.adk2BackoffUntilMs = Date.now() + delayMs
          return null
        }
        config.adk2ConsecutiveFailures = 0
        config.adk2BackoffUntilMs = 0

        const deltaInstanceId = extractAdk2ServerInstanceId(delta)
        const instanceChanged = Boolean(
          deltaInstanceId
          && config.adk2ServerInstanceId
          && config.adk2ServerInstanceId !== deltaInstanceId
        )
        const serverLsn = typeof delta.server_global_lsn === 'number' && Number.isFinite(delta.server_global_lsn)
          ? delta.server_global_lsn
          : null
        const lsnRegressed = serverLsn !== null && sentClientLsn > serverLsn

        if (instanceChanged || lsnRegressed) {
          for (const existingId of config.adk2SessionCache.keys()) {
            RustCoreBridge.fleetRemove(config.baseURL, existingId)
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

        for (const sess of delta.sessions) {
          config.adk2SessionCache.set(sess.id, sess)
        }
        for (const delId of delta.session_deletes ?? []) {
          config.adk2SessionCache.delete(delId)
          RustCoreBridge.fleetRemove(config.baseURL, delId)
        }
        if (serverLsn !== null) {
          config.adk2ClientLsn = serverLsn
        }

        if (delta.has_more === true) {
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
  /** Full rows carry each chat's provider IDs, which the summary list omits. */
  async sessionsWithProviderIds(): Promise<Session[]> { return (await this.get<{ sessions: Session[] }>('/api/sessions')).sessions }
  async surfaces(): Promise<Surface[]> { return (await this.get<{ surfaces: Surface[] }>('/api/surfaces')).surfaces }
  async createSurface(input: CreateSurfaceInput): Promise<Surface> { return (await this.post<{ surface: Surface }>('/api/surfaces', input)).surface }
  async updateSurface(surfaceId: string, patch: UpdateSurfaceInput): Promise<Surface> {
    return (await this.patch<{ surface: Surface }>(`/api/surfaces/${encodeURIComponent(surfaceId)}`, patch)).surface
  }
  async deleteSurface(surfaceId: string): Promise<void> { await this.delete(`/api/surfaces/${encodeURIComponent(surfaceId)}`) }
  async folderOrder(): Promise<FolderOrder> {
    const reply = await this.get<unknown>('/api/folders/order')
    if (!isFolderOrder(reply)) throw new Error('The server sent an invalid folder order.')
    return reply
  }
  /** Replaces the whole shared folder order; the server trims names and drops blank and repeated ones. */
  async putFolderOrder(order: string[]): Promise<FolderOrder> {
    const reply = await this.put<unknown>('/api/folders/order', { order })
    if (!isFolderOrder(reply)) throw new Error('The server sent an invalid folder order.')
    return reply
  }
  async jobs(): Promise<Job[]> { return (await this.get<{ jobs: Job[] }>('/api/jobs')).jobs }

  async pinnedItems(sessionId: string): Promise<PinnedItemsSnapshot> {
    const response = await this.get<unknown>(
      `/api/sessions/${encodeURIComponent(sessionId)}/pins`,
      this.configuration,
      DEFAULT_REQUEST_TIMEOUT_MS,
      PINNED_ITEMS_RESPONSE_MAX_BYTES
    )
    return parsePinnedItemsSnapshot(response, sessionId)
  }

  async putPinnedItem(item: PinnedItem, expectedRevision?: number): Promise<PinnedItemsSnapshot> {
    const normalized = normalizePinnedItemForSync(item, item.sessionId, true)
    const path = `/api/sessions/${encodeURIComponent(normalized.sessionId)}/pins/${encodeURIComponent(normalized.id)}`
    return this.pinnedItemsMutation(path, normalized, normalized.sessionId, expectedRevision)
  }

  async removePinnedItem(sessionId: string, itemId: string, expectedRevision?: number): Promise<PinnedItemsSnapshot> {
    requireBoundedIdentifier(sessionId, 'Pinned item chat', 128)
    requireBoundedIdentifier(itemId, 'Pinned item identifier', 264)
    const path = `/api/sessions/${encodeURIComponent(sessionId)}/pins/${encodeURIComponent(itemId)}`
    return this.pinnedItemsMutation(path, undefined, sessionId, expectedRevision)
  }

  private async pinnedItemsMutation(
    path: string,
    body: PinnedItem | undefined,
    sessionId: string,
    expectedRevision?: number
  ): Promise<PinnedItemsSnapshot> {
    const headers = new Headers()
    if (expectedRevision !== undefined) {
      if (!Number.isSafeInteger(expectedRevision) || expectedRevision < 0) throw new Error('Pinned item revision is invalid.')
      headers.set('If-Match', `"${expectedRevision}"`)
    }
    try {
      const response = await this.request<unknown>(path, {
        method: body ? 'PUT' : 'DELETE',
        headers,
        ...(body ? { body: JSON.stringify(body) } : {}),
        signal: AbortSignal.timeout(DEFAULT_REQUEST_TIMEOUT_MS)
      }, this.configuration, PINNED_ITEMS_RESPONSE_MAX_BYTES)
      return parsePinnedItemsSnapshot(response, sessionId)
    } catch (error) {
      if (error instanceof ServerError && error.status === 409) {
        const snapshot = parsePinnedItemsConflict(error.detail, sessionId)
        if (snapshot) throw new PinRevisionConflictError(snapshot)
      }
      throw error
    }
  }

  async createSession(input: CreateSessionInput | ResumeSessionInput): Promise<Session> {
    const codexProvider = validateCodexProviderSelection(input.codex_provider)
    if (codexProvider === 'custom' && input.backend !== 'codex') throw new Error('Custom endpoints require Codex.')
    const providerId = 'providerId' in input ? input.providerId : undefined
    if (providerId && input.backend === 'gemini' && !/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(providerId)) {
      throw new Error('Antigravity requires a canonical conversation UUID.')
    }
    if (providerId && input.backend === 'opencode') throw new Error(t('opencode.resumeUnavailable'))
    const response = await this.post<{ session: Session }>('/api/sessions', {
      title: input.title,
      folder: input.folder,
      cwd: input.cwd,
      backend: input.backend,
      ...(codexProvider !== undefined ? { codex_provider: codexProvider } : {}),
      model: input.model || null,
      effort: input.effort || null,
      system_prompt: input.system_prompt || null,
      ...(input.subagent_limit !== undefined ? { subagent_limit: input.subagent_limit } : {}),
      provider_session_id: providerId,
      // Keep legacy manual-ID resume compatible. Cursor text-snapshot import
      // uses the capability-gated local picker and bulk endpoint instead.
      import_history: Boolean(providerId) && input.backend !== 'cursor' && input.backend !== 'gemini'
    })
    return response.session
  }

  async listLocalSessions(
    limit = LOCAL_SESSION_IMPORT_HARD_LIST_LIMIT,
    includeCursor = false,
    includeGemini = false,
    backend?: Backend
  ): Promise<LocalSessionCandidate[]> {
    if (!Number.isInteger(limit) || limit < 1 || limit > LOCAL_SESSION_IMPORT_HARD_LIST_LIMIT) {
      throw new Error('Import Chat local session limit is invalid.')
    }
    const requestedBackend = parseLocalSessionBackendFilter(backend)
    const response = await this.get<unknown>(
      `/api/local-sessions?limit=${limit}${includeCursor ? '&include_cursor=true' : ''}${includeGemini ? '&include_gemini=true' : ''}${requestedBackend ? `&backend=${encodeURIComponent(requestedBackend)}` : ''}`,
      this.configuration,
      DEFAULT_REQUEST_TIMEOUT_MS,
      LOCAL_SESSION_LIST_RESPONSE_MAX_BYTES
    )
    return parseLocalSessionCandidatesResponse(response, limit)
  }

  async bulkImportSessions(items: BulkImportSessionItem[]): Promise<BulkImportSessionResult[]> {
    const normalized = parseBulkImportSessionItems(items, LOCAL_SESSION_IMPORT_HARD_BATCH_LIMIT)
    const response = await this.post<unknown>(
      '/api/sessions/bulk-import',
      { items: normalized },
      this.configuration,
      LOCAL_SESSION_IMPORT_REQUEST_TIMEOUT_MS,
      LOCAL_SESSION_IMPORT_RESPONSE_MAX_BYTES
    )
    return parseBulkImportSessionResultsResponse(response, normalized)
  }

  async updateSession(sessionId: string, patch: UpdateSessionInput): Promise<Session> {
    const codexProvider = validateCodexProviderSelection(patch.codex_provider)
    if (codexProvider === 'custom' && patch.backend !== undefined && patch.backend !== 'codex') throw new Error('Custom endpoints require Codex.')
    return (await this.patch<{ session: Session }>(`/api/sessions/${encodeURIComponent(sessionId)}`, patch)).session
  }

  async reloadProvider(sessionId: string): Promise<ProviderReloadResult> {
    try {
      return await this.post<ProviderReloadResult>(
        `/api/sessions/${encodeURIComponent(sessionId)}/provider/reload`,
        {}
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

  clearDeletedSessionCache(sessionId: string): void {
    const config = this.configuration
    config.adk2SessionCache.delete(sessionId)
    RustCoreBridge.fleetRemove(config.baseURL, sessionId)
  }

  async deleteSession(sessionId: string): Promise<boolean> {
    const config = this.configuration
    const response = await this.delete<{ ok?: boolean; deleted?: boolean }>(`/api/sessions/${encodeURIComponent(sessionId)}`)
    // Python returns ok:true, deleted:false when replaying a committed deletion.
    const deleted = response.ok === true || response.deleted !== false
    if (deleted && this.configuration === config) this.clearDeletedSessionCache(sessionId)
    return deleted
  }

  async forkSession(sessionId: string): Promise<{ session: Session; sessions?: Session[] }> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/fork`, {})
  }

  async rewindSession(sessionId: string, toRunId: string, expectedLatestSeq: number, toSeq?: number, options?: import('../shared/types').SessionRewindOptions): Promise<SessionRewindResult> {
    const rewind = (latestSeq: number) => this.post<SessionRewindResult>(`/api/sessions/${encodeURIComponent(sessionId)}/rewind`, {
      to_run_id: toRunId,
      to_seq: toSeq,
      expected_latest_seq: latestSeq,
      confirmed: true,
      ...(options?.restoreCheckpoint ? { restore_checkpoint: true } : {}),
      ...(options?.expectedGitRevision ? { expected_git_revision: options.expectedGitRevision } : {})
    }, this.configuration, REWIND_REQUEST_TIMEOUT_MS)
    try {
      return await rewind(expectedLatestSeq)
    } catch (error) {
      // Anything appended after the client's known tail also lies after the
      // target turn, so a stale guard is retried once with the server's value.
      const detail = error instanceof ServerError && error.status === 409
        ? error.detail as { code?: unknown; latest_seq?: unknown; latest_event_seq?: unknown } | undefined
        : undefined
      const latest = detail?.latest_seq ?? detail?.latest_event_seq
      if (detail?.code !== 'stale_latest_seq' || !Number.isSafeInteger(latest)) throw error
      return rewind(latest as number)
    }
  }

  async reorderSession(sessionId: string, targetId: string, placement: 'before' | 'after', targetFolder?: string): Promise<Session[]> {
    const path = `/api/sessions/${encodeURIComponent(sessionId)}/order`
    try {
      return (await this.post<{ sessions: Session[] }>(path, {
        target_id: targetId,
        placement,
        ...(targetFolder ? { target_folder: targetFolder } : {})
      })).sessions
    } catch (error) {
      const legacyCrossSectionRejection = Boolean(
        targetFolder
        && error instanceof ServerError
        && error.status === 400
        && /same section/i.test(error.message)
      )
      if (!legacyCrossSectionRejection) throw error
      await this.updateSession(sessionId, {
        folder: targetFolder,
        pinned: false,
        archived: false
      })
      return (await this.post<{ sessions: Session[] }>(path, {
        target_id: targetId,
        placement
      })).sessions
    }
  }

  async markRead(sessionId: string, seq?: number | null): Promise<Session> {
    return (await this.post<{ session: Session }>(`/api/sessions/${encodeURIComponent(sessionId)}/read`, {
      last_read_agent_event_seq: seq ?? null
    })).session
  }

  async markUnread(sessionId: string): Promise<Session> {
    return (await this.post<{ session: Session }>(`/api/sessions/${encodeURIComponent(sessionId)}/unread`, {})).session
  }

  async acknowledgeEmergency(sessionId: string, alertId: string): Promise<Session> {
    const response = await this.post<unknown>(`/api/sessions/${encodeURIComponent(sessionId)}/emergency/acknowledge`, {
      expected_alert_id: alertId
    })
    const session = response && typeof response === 'object' && !Array.isArray(response)
      ? (response as Record<string, unknown>).session
      : null
    if (!isEmergencySessionPacket(session) || session.id !== sessionId) {
      throw new Error('AgentsServer returned an invalid emergency acknowledgement.')
    }
    return session
  }

  async sessionPage(sessionId: string, options: SessionPageOptions = {}): Promise<TimelinePage> {
    return this.sessionPageWithConfiguration(this.configuration, sessionId, options)
  }

  private async sessionPageWithConfiguration(configuration: ClientConfiguration, sessionId: string, options: SessionPageOptions = {}): Promise<TimelinePage> {
    const query = new URLSearchParams()
    if (options.after !== undefined) query.set('after', String(options.after))
    if (options.before !== undefined) query.set('before', String(options.before))
    if (options.pageMode !== undefined) query.set('page_mode', options.pageMode)
    query.set('limit', String(options.limit ?? 120))
    query.set('tail', String(options.tail ?? true))
    query.set('visible', String(options.visible ?? true))
    if (options.compact !== undefined) query.set('compact', String(options.compact))
    if (options.prefetch) query.set('prefetch', 'true')
    if ((options.skeleton ?? configuration.skeletonEventsSupported) === true) {
      query.set('skeleton', 'true')
    }
    const response = await this.get<SessionResponse>(
      `/api/sessions/${encodeURIComponent(sessionId)}?${query}`,
      configuration,
      TIMELINE_REQUEST_TIMEOUT_MS
    )
    return {
      session: response.session,
      events: compactTimelineEvents(response.events),
      queued_turns: response.queued_turns ?? [],
      has_more: options.pageMode === 'semantic' && response.semantic_omitted_before != null
        ? response.semantic_omitted_before > 0
        : (response.events_omitted_before ?? 0) > 0,
      before: response.events[0]?.seq ?? null,
      next_before: response.next_before ?? null,
      total: response.event_count ?? null,
      latest_seq: response.latest_seq ?? (response.events.length ? eventsEndSeq(response.events) : null),
      events_omitted_before: response.events_omitted_before ?? 0,
      events_omitted_after: response.events_omitted_after ?? 0,
      semantic_item_count: response.semantic_item_count ?? null,
      semantic_total: response.semantic_total ?? null,
      semantic_omitted_before: response.semantic_omitted_before ?? null,
      semantic_omitted_after: response.semantic_omitted_after ?? null,
      next_semantic_before: response.next_semantic_before ?? null,
      semantic_paging: options.pageMode === 'semantic'
        ? response.semantic_item_count != null
        : null
    }
  }

  async timelineIndex(sessionId: string): Promise<TimelineIndex> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/timeline-index`)
  }

  async subagents(sessionId: string): Promise<SubagentSnapshot> {
    return this.getRevalidated(
      `/api/sessions/${encodeURIComponent(sessionId)}/subagents`,
      SUBAGENT_SNAPSHOT_REQUEST_TIMEOUT_MS
    )
  }

  async jobRuns(
    sessionId: string,
    jobId: string,
    beforeSeq?: number | null,
    limit = 20,
    timelineGroupId?: string | null
  ): Promise<JobRunHistoryPage> {
    const params = new URLSearchParams({ limit: String(limit) })
    if (beforeSeq != null) params.set('before_seq', String(beforeSeq))
    if (timelineGroupId) params.set('timeline_group_id', timelineGroupId)
    const response = await this.get<Omit<JobRunHistoryPage, 'supported'>>(
      `/api/sessions/${encodeURIComponent(sessionId)}/jobs/${encodeURIComponent(jobId)}/runs?${params}`,
      this.configuration,
      TIMELINE_REQUEST_TIMEOUT_MS
    )
    return {
      runs: compactTimelineEvents(response.runs),
      total: response.total,
      has_more: response.has_more,
      next_before: response.next_before,
      timeline_group_id: response.timeline_group_id,
      supported: true
    }
  }

  async runTrace(
    sessionId: string,
    runId: string,
    anchorSeq: number,
    afterSeq = 0,
    limit = 160
  ): Promise<TimelineTracePage> {
    const configuration = this.configuration
    const params = new URLSearchParams()
    const normalizedAnchor = Math.max(0, Math.floor(anchorSeq))
    if (normalizedAnchor > 0) params.set('anchor_seq', String(normalizedAnchor))
    params.set('after_seq', String(Math.max(0, Math.floor(afterSeq))))
    params.set('limit', String(limit))
    if (configuration.skeletonEventsSupported) params.set('skeleton', 'true')
    const response = await this.get<TimelineTracePage>(
      `/api/sessions/${encodeURIComponent(sessionId)}/runs/${encodeURIComponent(runId)}/trace?${params}`,
      configuration,
      TIMELINE_REQUEST_TIMEOUT_MS
    )
    return {
      ...response,
      events: compactTimelineEvents(response.events)
    }
  }

  async codeDiff(sessionId: string, runId: string): Promise<string> {
    return this.requestText(`/api/sessions/${encodeURIComponent(sessionId)}/diffs/${encodeURIComponent(runId)}`)
  }

  async blobText(sha256: string, maxBytes = 512 * 1024): Promise<{ text: string; truncated: boolean }> {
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
    const configuration = this.configuration
    const headers = new Headers({ Accept: 'text/plain' })
    this.applyAuth(headers, configuration)
    const response = await fetch(configurationURL(configuration, `/api/blobs/${normalized}`), {
      headers,
      redirect: 'manual',
      signal: combineAbortSignals(configuration.abortController.signal, this.timeoutSignal(TIMELINE_REQUEST_TIMEOUT_MS))
    })
    if (response.type === 'opaqueredirect' || response.status >= 300 && response.status < 400) {
      throw new Error('AgentsServer redirected a blob request unexpectedly.')
    }
    if (!response.ok) await throwServerError(response)
    const contentLengthHeader = response.headers.get('content-length')
    const contentLength = contentLengthHeader && /^\d+$/u.test(contentLengthHeader) ? Number(contentLengthHeader) : null
    if (contentLength != null && contentLength > maxBytes * 4) {
      try { await response.body?.cancel() } catch { /* ignore */ }
      return { text: '', truncated: true }
    }
    const raw = await response.text()
    const result = {
      text: raw.length > maxBytes ? raw.slice(0, maxBytes) : raw,
      truncated: raw.length > maxBytes
    }
    if (this.configuration === configuration) {
      this.blobCache.delete(normalized)
      this.blobCache.set(normalized, result)
      if (this.blobCache.size > 64) {
        const oldest = this.blobCache.keys().next().value
        if (oldest !== undefined) this.blobCache.delete(oldest)
      }
    }
    return result
  }

  async searchTimeline(sessionId: string, query: string, limit = 40): Promise<TimelineSearchResult[]> {
    const params = new URLSearchParams({ q: query, limit: String(limit) })
    const response = await this.get<{ results?: TimelineSearchResult[] }>(`/api/sessions/${encodeURIComponent(sessionId)}/search?${params}`)
    return response.results ?? []
  }

  async searchSessions(query: string, limit = 40): Promise<TimelineSearchResult[]> {
    const params = new URLSearchParams({ q: query, limit: String(limit) })
    const response = await this.get<{ results?: TimelineSearchResult[] }>(`/api/search?${params}`)
    return response.results ?? []
  }

  reloadHistory(sessionId: string): Promise<SessionHistoryReloadResult> {
    return this.post<SessionHistoryReloadResult>(`/api/sessions/${encodeURIComponent(sessionId)}/history/reload`, {})
  }

  async importHistory(sessionId: string, force = false): Promise<TimelinePage> {
    const configuration = this.configuration
    await this.post(`/api/sessions/${encodeURIComponent(sessionId)}/import-history`, { force }, configuration)
    return this.sessionPageWithConfiguration(configuration, sessionId, { pageMode: 'semantic' })
  }

  providerCommands(sessionId: string, refresh = false): Promise<ProviderCommandsSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/provider-commands?refresh=${refresh ? 'true' : 'false'}`)
  }

  async sendTurn(
    sessionId: string,
    prompt: string,
    fileIds: string[],
    model?: string | null,
    effort?: string | null,
    clientCapabilities: string[] = ['codex_interactive_v1'],
    chatReferences: ChatReference[] = [],
    teamReferences: TeamReference[] = [],
    skillSelection?: ProviderCommandSelection,
    clientRequestId?: string
  ): Promise<{ session: Session; event?: Event; queued?: boolean; queued_id?: string; position?: number }> {
    const selection = providerCommandSelectionPayload(skillSelection)
    const response = await this.post<{ session: Session; event?: Event; queued?: boolean; queued_id?: string; position?: number }>(`/api/sessions/${encodeURIComponent(sessionId)}/turns`, {
      prompt,
      file_ids: fileIds,
      model: model ?? '',
      effort: effort ?? '',
      client_capabilities: clientCapabilities,
      ...(chatReferences.length ? { chat_references: chatReferences } : {}),
      ...(teamReferences.length ? { team_references: teamReferences } : {}),
      ...(selection ? { skill_selection: selection } : {}),
      ...(clientRequestId ? { client_request_id: clientRequestId } : {})
    })
    return response.event ? { ...response, event: compactTimelineEvent(response.event) } : response
  }

  async stopTurn(sessionId: string): Promise<TurnStopResult> {
    const response = await this.post<Partial<TurnStopResult>>(`/api/sessions/${encodeURIComponent(sessionId)}/stop`, {})
    return {
      ...response,
      // Older servers returned only { ok: true }. Preserve that compatibility
      // while retaining all additive acknowledgement fields on newer servers.
      stopped: response.stopped ?? response.ok ?? true
    }
  }

  codexRuntime(sessionId: string): Promise<CodexRuntimeSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/codex/runtime`)
  }

  loadCodexThread(sessionId: string): Promise<CodexRuntimeSnapshot> {
    return this.post(
      `/api/sessions/${encodeURIComponent(sessionId)}/codex/load`,
      {},
      this.configuration,
      CODEX_THREAD_LOAD_REQUEST_TIMEOUT_MS
    )
  }

  async resolveCodexInteraction(
    sessionId: string,
    interactionId: string,
    response: Record<string, JsonValue>
  ): Promise<CodexPendingInteraction> {
    return (await this.post<{ interaction: CodexPendingInteraction }>(
      `/api/sessions/${encodeURIComponent(sessionId)}/codex/interactions/${encodeURIComponent(interactionId)}/resolve`,
      { response }
    )).interaction
  }

  claudeRuntime(sessionId: string): Promise<ClaudeRuntimeSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/claude/runtime`)
  }

  setClaudeGoal(sessionId: string, condition: string): Promise<ClaudeRuntimeSnapshot> {
    return this.privilegedNativeRequest(`/api/sessions/${encodeURIComponent(sessionId)}/claude/goal`, {
      method: 'PUT', body: JSON.stringify({ condition })
    })
  }

  clearClaudeGoal(sessionId: string): Promise<ClaudeRuntimeSnapshot> {
    return this.privilegedNativeRequest(`/api/sessions/${encodeURIComponent(sessionId)}/claude/goal`, {
      method: 'DELETE'
    })
  }

  setGeminiGoal(sessionId: string, objective: string): Promise<{ accepted: boolean }> {
    return this.privilegedNativeRequest(`/api/sessions/${encodeURIComponent(sessionId)}/gemini/goal`, {
      method: 'PUT', body: JSON.stringify({ objective })
    })
  }

  clearGeminiGoal(sessionId: string): Promise<{ accepted: boolean }> {
    return this.privilegedNativeRequest(`/api/sessions/${encodeURIComponent(sessionId)}/gemini/goal`, {
      method: 'DELETE'
    })
  }

  cursorRuntime(sessionId: string): Promise<CursorRuntimeSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/cursor/runtime`)
  }

  setCursorGoal(sessionId: string, input: CursorGoalInput): Promise<CursorRuntimeSnapshot> {
    return this.privilegedNativeRequest(`/api/sessions/${encodeURIComponent(sessionId)}/cursor/goal`, {
      method: 'PUT', body: JSON.stringify(input)
    })
  }

  clearCursorGoal(sessionId: string): Promise<CursorRuntimeSnapshot> {
    return this.privilegedNativeRequest(`/api/sessions/${encodeURIComponent(sessionId)}/cursor/goal`, {
      method: 'DELETE'
    })
  }

  refreshClaudeContextUsage(sessionId: string): Promise<ClaudeRuntimeSnapshot> {
    return this.post(
      `/api/sessions/${encodeURIComponent(sessionId)}/claude/context-usage/refresh`,
      {}
    )
  }

  compactClaudeContext(sessionId: string): Promise<CodexOperationAccepted> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/claude/compact`, {})
  }

  sendClaudeHeldNow(sessionId: string): Promise<ClaudeSendNowResponse> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/send-now`, {})
  }

  claudeMcp(sessionId: string): Promise<ClaudeMcpSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/claude/mcp`)
  }

  controlClaudeMcp(sessionId: string, input: ClaudeMcpControlInput): Promise<ClaudeMcpSnapshot> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/claude/mcp`, input)
  }

  async resolveClaudeInteraction(
    sessionId: string,
    interactionId: string,
    response: Record<string, JsonValue>
  ): Promise<ClaudePendingInteraction> {
    return (await this.post<{ interaction: ClaudePendingInteraction }>(
      `/api/sessions/${encodeURIComponent(sessionId)}/claude/interactions/${encodeURIComponent(interactionId)}/resolve`,
      { response }
    )).interaction
  }

  sessionInteractions(sessionId: string): Promise<{ pending_interactions: ProviderPendingInteraction[] }> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/interactions`)
  }

  async resolveSessionInteraction(
    sessionId: string,
    interactionId: string,
    response: Record<string, JsonValue>
  ): Promise<ProviderPendingInteraction> {
    return (await this.post<{ interaction: ProviderPendingInteraction }>(
      `/api/sessions/${encodeURIComponent(sessionId)}/interactions/${encodeURIComponent(interactionId)}/resolve`,
      { response }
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

  rollbackCodexThread(sessionId: string, input: CodexRollbackInput): Promise<CodexRollbackResult> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/codex/rollback`, input)
  }

  reviewCodexThread(sessionId: string, input: CodexReviewInput): Promise<CodexOperationAccepted> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/codex/review`, {
      target: input.target,
      delivery: input.delivery ?? 'inline'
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
    input: CodexBackgroundTerminalTerminateInput
  ): Promise<boolean> {
    return (await this.post<{ terminated: boolean }>(
      `/api/sessions/${encodeURIComponent(sessionId)}/codex/background-terminals/terminate`,
      input
    )).terminated
  }

  async cleanCodexBackgroundTerminals(
    sessionId: string,
    input: CodexBackgroundTerminalsCleanInput
  ): Promise<boolean> {
    return (await this.post<{ cleaned: boolean }>(
      `/api/sessions/${encodeURIComponent(sessionId)}/codex/background-terminals/clean`,
      input
    )).cleaned
  }

  async queue(sessionId: string): Promise<QueuedTurn[]> {
    return this.queueWithConfiguration(this.configuration, sessionId)
  }

  private async queueWithConfiguration(configuration: ClientConfiguration, sessionId: string): Promise<QueuedTurn[]> {
    return (await this.sessionPageWithConfiguration(configuration, sessionId, { limit: 1 })).queued_turns ?? []
  }

  async updateQueued(
    sessionId: string,
    queuedId: string,
    prompt: string,
    chatReferences?: ChatReference[],
    clientCapabilities?: string[],
    teamReferences?: TeamReference[],
    expectedMessageRevision?: number
  ): Promise<boolean> {
    await this.patch(`/api/sessions/${encodeURIComponent(sessionId)}/queue/${encodeURIComponent(queuedId)}`, {
      prompt,
      ...(chatReferences ? { chat_references: chatReferences } : {}),
      ...(clientCapabilities ? { client_capabilities: clientCapabilities } : {}),
      ...(teamReferences ? { team_references: teamReferences } : {}),
      ...(expectedMessageRevision !== undefined ? { expected_message_revision: expectedMessageRevision } : {})
    })
    return true
  }

  async agentHandoffRoutes(sessionId: string): Promise<AgentCrossChatRoutesSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/agent-handoff-routes?unlimited_routes=true`)
  }

  agentTeamMailRoutes(sessionId: string): Promise<AgentTeamMailRoutesSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/agent-team-mail-routes`)
  }

  deleteAgentTeamMailRoute(sessionId: string, routeId: string, expectedRevision: string): Promise<DeleteAgentCrossChatRouteResponse> {
    const params = new URLSearchParams({ expected_revision: expectedRevision })
    return this.delete(`/api/sessions/${encodeURIComponent(sessionId)}/agent-team-mail-routes/${encodeURIComponent(routeId)}?${params}`)
  }

  async searchAgentHandoffTargets(
    query: string,
    excludeSessionId: string,
    limit = 20
  ): Promise<ChatSearchSnapshot> {
    const params = new URLSearchParams({
      q: query,
      limit: String(limit),
      exclude_session_id: excludeSessionId
    })
    return this.get(`/api/chats/search?${params}`)
  }

  crossServerChats(): Promise<CrossServerChatsSnapshot> {
    return this.get('/api/cross-server/chats')
  }

  async createCrossServerChat(input: CrossServerChatInput): Promise<Session> {
    return (await this.post<{ session: Session }>('/api/cross-server/chats', input)).session
  }

  async createCrossServerPair(input: CrossServerPairInput): Promise<void> {
    await this.post('/api/cross-server/pairs', input)
  }

  listGroupChats(): Promise<GroupChatListSnapshot> {
    return this.get('/api/group-chats')
  }

  async createGroupChat(input: CreateGroupChatInput): Promise<GroupChat> {
    return (await this.post<{ group: GroupChat }>('/api/group-chats', input)).group
  }

  getGroupChat(
    groupId: string,
    options?: { after?: number; before?: number; limit?: number }
  ): Promise<GroupChatDetailSnapshot> {
    const params = new URLSearchParams()
    if (options?.after !== undefined) params.set('after', String(options.after))
    if (options?.before !== undefined) params.set('before', String(options.before))
    if (options?.limit !== undefined) params.set('limit', String(options.limit))
    const query = params.toString()
    return this.get(`/api/group-chats/${encodeURIComponent(groupId)}${query ? `?${query}` : ''}`)
  }

  async updateGroupChat(groupId: string, patch: UpdateGroupChatInput): Promise<GroupChat> {
    return (await this.patch<{ group: GroupChat }>(`/api/group-chats/${encodeURIComponent(groupId)}`, patch)).group
  }

  async deleteGroupChat(groupId: string): Promise<void> {
    await this.delete(`/api/group-chats/${encodeURIComponent(groupId)}`)
  }

  addGroupChatMembers(
    groupId: string,
    members: GroupChatMemberRef[]
  ): Promise<{ group: GroupChat; added: GroupChatMember[]; events: GroupChatEvent[] }> {
    return this.post(`/api/group-chats/${encodeURIComponent(groupId)}/members`, { members })
  }

  removeGroupChatMember(
    groupId: string,
    member: GroupChatMemberRef
  ): Promise<{ group: GroupChat; event: GroupChatEvent }> {
    return this.post(`/api/group-chats/${encodeURIComponent(groupId)}/members/remove`, member)
  }

  sendGroupChatMessage(
    groupId: string,
    input: SendGroupMessageInput
  ): Promise<{ group: GroupChat; event: GroupChatEvent; added_members: GroupChatMember[]; deduplicated: boolean }> {
    return this.post(`/api/group-chats/${encodeURIComponent(groupId)}/messages`, input)
  }

  stopGroupChat(
    groupId: string
  ): Promise<{ group: GroupChat; event: GroupChatEvent; cancelled_count: number }> {
    return this.post(`/api/group-chats/${encodeURIComponent(groupId)}/stop`, {})
  }

  async markGroupChatRead(groupId: string, seq?: number): Promise<GroupChat> {
    return (await this.post<{ group: GroupChat }>(`/api/group-chats/${encodeURIComponent(groupId)}/read`, seq !== undefined ? { seq } : {})).group
  }

  async createAgentHandoffRoute(
    sessionId: string,
    input: CreateAgentCrossChatRouteInput
  ): Promise<AgentCrossChatRoute> {
    return (await this.post<{ route: AgentCrossChatRoute }>(
      `/api/sessions/${encodeURIComponent(sessionId)}/agent-handoff-routes`,
      input
    )).route
  }

  async updateAgentHandoffRoute(
    sessionId: string,
    routeId: string,
    input: UpdateAgentCrossChatRouteInput
  ): Promise<AgentCrossChatRoute> {
    return (await this.patch<{ route: AgentCrossChatRoute }>(
      `/api/sessions/${encodeURIComponent(sessionId)}/agent-handoff-routes/${encodeURIComponent(routeId)}`,
      input
    )).route
  }

  deleteAgentHandoffRoute(
    sessionId: string,
    routeId: string,
    expectedRevision: string
  ): Promise<DeleteAgentCrossChatRouteResponse> {
    const params = new URLSearchParams({ expected_revision: expectedRevision })
    return this.delete(
      `/api/sessions/${encodeURIComponent(sessionId)}/agent-handoff-routes/${encodeURIComponent(routeId)}?${params}`
    )
  }

  async crossChatHandoff(envelopeId: string): Promise<CrossChatHandoff> {
    const response = await this.get<{ handoff: CrossChatHandoff }>(
      `/api/cross-chat/handoffs/${encodeURIComponent(envelopeId)}`
    )
    return response.handoff
  }

  async cancelCrossChatHandoff(envelopeId: string): Promise<CrossChatHandoffSummary> {
    const response = await this.post<{ handoff: CrossChatHandoffSummary }>(
      `/api/cross-chat/handoffs/${encodeURIComponent(envelopeId)}/cancel`,
      {}
    )
    return response.handoff
  }

  async chatInbox(sessionId: string, cursor: string | null = null, limit = 25) {
    if (!Number.isInteger(limit) || limit < 1 || limit > 25 || cursor !== null && !/^\d+$/.test(cursor)) throw new Error('Invalid inbox page request.')
    const query = new URLSearchParams({ limit: String(limit) })
    if (cursor !== null) query.set('cursor', cursor)
    return parseChatInboxPage(await this.get<unknown>(`/api/sessions/${encodeURIComponent(sessionId)}/inbox?${query}`), sessionId, limit)
  }

  async deleteChatInboxMessage(sessionId: string, messageId: string) {
    return parseChatInboxDelete(await this.delete<unknown>(`/api/sessions/${encodeURIComponent(sessionId)}/inbox/${encodeURIComponent(messageId)}`), sessionId, messageId)
  }

  async crossChatExchange(exchangeId: string): Promise<CrossChatExchange> {
    const response = await this.get<{ exchange: CrossChatExchange }>(
      `/api/cross-chat/exchanges/${encodeURIComponent(exchangeId)}`
    )
    return response.exchange
  }

  async cancelCrossChatExchange(exchangeId: string): Promise<CrossChatExchange> {
    const response = await this.post<{ exchange: CrossChatExchange }>(
      `/api/cross-chat/exchanges/${encodeURIComponent(exchangeId)}/cancel`,
      {}
    )
    return response.exchange
  }

  async removeQueued(sessionId: string, queuedId: string): Promise<boolean> {
    await this.delete(`/api/sessions/${encodeURIComponent(sessionId)}/queue/${encodeURIComponent(queuedId)}`)
    return true
  }

  async skipQueuedCrossChatDelivery(
    sessionId: string,
    queuedId: string,
    identity: QueuedCrossChatDeliveryIdentity
  ): Promise<boolean> {
    await this.post(
      `/api/sessions/${encodeURIComponent(sessionId)}/queue/${encodeURIComponent(queuedId)}/skip-cross-chat-delivery`,
      identity
    )
    return true
  }

  async moveQueued(sessionId: string, queuedId: string, direction: 'up' | 'down', expectedAdjacentQueuedId?: string): Promise<QueuedTurn[]> {
    const configuration = this.configuration
    await this.post(`/api/sessions/${encodeURIComponent(sessionId)}/queue/${encodeURIComponent(queuedId)}/move`, {
      direction,
      ...(expectedAdjacentQueuedId === undefined ? {} : { expected_adjacent_queued_id: expectedAdjacentQueuedId })
    }, configuration)
    // This later snapshot may include another durable mutation. Never overwrite
    // its positions with the older move response's ordering.
    return this.queueWithConfiguration(configuration, sessionId)
  }

  runQueuedNow(sessionId: string, queuedId: string): Promise<QueuedRunNowResponse> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/queue/${encodeURIComponent(queuedId)}/run-now`, {
      accept_deferred_queue_response: true
    })
  }

  async createJob(input: CreateJobInput): Promise<Job> {
    const payload: CreateJobInput = {
      session_id: input.session_id,
      title: input.title,
      prompt: input.prompt,
      chat_references: input.chat_references,
      team_references: input.team_references,
      interval_seconds: input.interval_seconds,
      schedule_kind: input.schedule_kind,
      cron_expression: input.cron_expression,
      rrule: input.rrule,
      timezone: input.timezone,
      first_run_at: input.first_run_at,
      loop: input.loop,
      max_runs: input.max_runs,
      enabled: input.enabled,
      context_mode: input.context_mode,
      archive_successful_runs: input.archive_successful_runs,
      backend: input.backend
    }
    return (await this.post<{ job: Job }>('/api/jobs', payload)).job
  }

  async updateJob(jobId: string, patch: UpdateJobInput): Promise<Job> {
    const payload: UpdateJobInput = {
      title: patch.title,
      prompt: patch.prompt,
      chat_references: patch.chat_references,
      team_references: patch.team_references,
      interval_seconds: patch.interval_seconds,
      schedule_kind: patch.schedule_kind,
      cron_expression: patch.cron_expression,
      rrule: patch.rrule,
      timezone: patch.timezone,
      next_run_at: patch.next_run_at,
      loop: patch.loop,
      max_runs: patch.max_runs,
      enabled: patch.enabled,
      context_mode: patch.context_mode,
      archive_successful_runs: patch.archive_successful_runs,
      backend: patch.backend
    }
    return (await this.patch<{ job: Job }>(`/api/jobs/${encodeURIComponent(jobId)}`, payload)).job
  }

  async deleteJob(jobId: string): Promise<boolean> {
    return (await this.delete<{ deleted: boolean }>(`/api/jobs/${encodeURIComponent(jobId)}`)).deleted
  }

  async runJob(jobId: string): Promise<JobRunNowResult> {
    return this.post<JobRunNowResult>(`/api/jobs/${encodeURIComponent(jobId)}/run`, {})
  }

  async files(sessionId: string, offset = 0, limit = 60, contentPrefix?: string): Promise<FilesPage> {
    const query = new URLSearchParams({ offset: String(offset), limit: String(limit) })
    if (contentPrefix) query.set('content_prefix', contentPrefix)
    return this.getRevalidated(`/api/sessions/${encodeURIComponent(sessionId)}/files?${query}`)
  }

  async upload(sessionId: string, path: string, callerSignal?: AbortSignal): Promise<AgentFile> {
    const configuration = this.configuration
    callerSignal?.throwIfAborted()
    const form = new FormData()
    const filename = basename(path) || 'upload'
    const blob = await openAsBlob(path, { type: inferredFileContentType(filename) })
    form.append('file', blob, filename)
    callerSignal?.throwIfAborted()
    // Session uploads may legitimately approach the server's multi-gigabyte
    // file limit over a remote profile. Give them a dedicated generous bound
    // instead of the generic 30-second JSON deadline, while retaining both
    // profile and renderer lifecycle cancellation.
    const response = await this.request<{ file: AgentFile }>(`/api/sessions/${encodeURIComponent(sessionId)}/files`, {
      method: 'POST',
      body: form,
      signal: combineAbortSignals(
        configuration.abortController.signal,
        callerSignal,
        this.timeoutSignal(uploadRequestTimeoutMs(blob.size, this.uploadTimeoutMs ?? undefined))
      )
    }, configuration)
    return response.file
  }

  async uploadOpened(
    sessionId: string,
    source: OpenedUploadSource,
    callerSignal?: AbortSignal
  ): Promise<AgentFile> {
    const configuration = this.configuration
    callerSignal?.throwIfAborted()
    if (
      !Number.isSafeInteger(source.fd)
      || source.fd < 0
      || !Number.isSafeInteger(source.byteSize)
      || source.byteSize < 0
    ) throw new Error('The admitted upload file is invalid.')
    const filename = boundedUploadFilename(source.filename)
    const contentType = inferredFileContentType(filename)
    const boundary = `----AgentsDock-${randomUUID().replaceAll('-', '')}`
    const prefix = Buffer.from(
      `--${boundary}\r\nContent-Disposition: form-data; name="file"; filename="${quotedUploadFilename(filename)}"; filename*=UTF-8''${encodeURIComponent(filename)}\r\nContent-Type: ${contentType}\r\n\r\n`,
      'utf8'
    )
    const suffix = Buffer.from(`\r\n--${boundary}--\r\n`, 'utf8')
    // Progress is the connection taking another body chunk. After the last chunk is
    // handed over, up to 2 MiB can still sit in the ssh channel window and drains at
    // link speed (about 80 s at 27 KiB/s) before the server sees the end of the body,
    // so the response window is the longer one.
    const watchdog = new AbortController()
    let stallTimer: ReturnType<typeof setTimeout> | null = null
    let settled = false
    const expectProgressWithin = (timeoutMs: number, failure: string): void => {
      // Undici may still take one chunk while a rejected request's last write drains.
      if (settled) return
      if (stallTimer !== null) clearTimeout(stallTimer)
      stallTimer = setTimeout(() => watchdog.abort(new DOMException(failure, 'TimeoutError')), timeoutMs)
    }
    const onChunk = (): void => expectProgressWithin(this.uploadStallTimeoutMs, 'The upload stalled.')
    const body = multipartFileBody(source, prefix, suffix, {
      onChunk,
      onEnd: () => expectProgressWithin(this.uploadResponseTimeoutMs, 'The server did not answer the upload.')
    })
    onChunk() // connecting and the first pull are the first wait
    const signal = combineAbortSignals(
      configuration.abortController.signal,
      callerSignal,
      watchdog.signal,
      this.timeoutSignal(this.uploadTimeoutMs ?? UPLOAD_REQUEST_TIMEOUT_CAP_MS)
    )
    try {
      const response = await this.request<{ file: AgentFile }>(
        `/api/sessions/${encodeURIComponent(sessionId)}/files`,
        {
          method: 'POST',
          body: body as unknown as BodyInit,
          headers: {
            'Content-Type': `multipart/form-data; boundary=${boundary}`,
            'Content-Length': String(prefix.byteLength + source.byteSize + suffix.byteLength)
          },
          signal,
          // Undici requires duplex for a streaming request body. Electron's
          // RequestInit declaration has not standardized this Node extension.
          ...({ duplex: 'half' } as Record<string, unknown>)
        } as RequestInit,
        configuration
      )
      return response.file
    } finally {
      settled = true
      if (stallTimer !== null) clearTimeout(stallTimer)
      // An answer before the whole body was sent, or an abort, leaves the body to Undici, which goes on
      // pulling it to discard it: stop reading the file.
      body.destroy()
    }
  }

  async fileEvent(sessionId: string, fileId: string): Promise<Event | null> {
    try {
      return compactTimelineEvent((await this.get<{ event: Event }>(`/api/sessions/${encodeURIComponent(sessionId)}/files/${encodeURIComponent(fileId)}/event`)).event)
    } catch (error) {
      if (error instanceof ServerError && error.status === 404) return null
      throw error
    }
  }

  workspaceInfo(sessionId: string): Promise<WorkspaceInfo> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/workspace`)
  }

  async workspaceGitStatus(sessionId: string) {
    return parseWorkspaceGitStatus(await this.privilegedNativeRequest(`/api/sessions/${workspaceGitSessionId(sessionId)}/workspace/git`, {}, 40_000, 200, 16 * 1024 * 1024))
  }

  async workspaceGitDiff(sessionId: string, path: string, view: WorkspaceGitView): Promise<WorkspaceGitDiff> {
    if (view !== 'staged' && view !== 'unstaged') throw new Error('Invalid Git diff view.')
    const query = new URLSearchParams({ path: workspaceGitPath(path), view })
    const result = await this.privilegedNativeRequest<WorkspaceGitDiff>(`/api/sessions/${workspaceGitSessionId(sessionId)}/workspace/git/diff?${query}`, {}, 40_000, 200, 16 * 1024 * 1024)
    if (result.path !== path || result.view !== view || typeof result.diff !== 'string' || typeof result.revision !== 'string'
      || typeof result.binary !== 'boolean' || typeof result.truncated !== 'boolean') throw new Error('Invalid Git diff response.')
    return result
  }

  async workspaceGitRefs(sessionId: string): Promise<WorkspaceGitRefs> {
    const result = await this.privilegedNativeRequest<WorkspaceGitRefs>(`/api/sessions/${workspaceGitSessionId(sessionId)}/workspace/git/refs`, {}, 40_000, 200, 16 * 1024 * 1024)
    if (!Array.isArray(result.commits) || !Array.isArray(result.branches) || !Array.isArray(result.tags)) throw new Error('Invalid Git refs response.')
    return result
  }

  async workspaceGitCompare(sessionId: string, base: string, target: string): Promise<WorkspaceGitCompare> {
    const query = new URLSearchParams({ base: workspaceGitPointRef(base), target: workspaceGitPointRef(target) })
    const result = await this.privilegedNativeRequest<WorkspaceGitCompare>(`/api/sessions/${workspaceGitSessionId(sessionId)}/workspace/git/compare?${query}`, {}, 40_000, 200, 16 * 1024 * 1024)
    if (!Array.isArray(result.files) || typeof result.truncated !== 'boolean' || result.base?.ref !== base || result.target?.ref !== target) throw new Error('Invalid Git compare response.')
    return result
  }

  async workspaceGitCompareDiff(sessionId: string, base: string, target: string, path: string): Promise<WorkspaceGitCompareDiff> {
    const query = new URLSearchParams({ base: workspaceGitPointRef(base), target: workspaceGitPointRef(target), path: workspaceGitPath(path) })
    const result = await this.privilegedNativeRequest<WorkspaceGitCompareDiff>(`/api/sessions/${workspaceGitSessionId(sessionId)}/workspace/git/compare/diff?${query}`, {}, 40_000, 200, 16 * 1024 * 1024)
    if (result.path !== path || result.base !== base || result.target !== target || typeof result.diff !== 'string'
      || typeof result.binary !== 'boolean' || typeof result.truncated !== 'boolean') throw new Error('Invalid Git compare diff response.')
    return result
  }

  async workspaceGitConflict(sessionId: string, path: string): Promise<WorkspaceGitConflict> {
    const query = new URLSearchParams({ path: workspaceGitPath(path) })
    const result = await this.privilegedNativeRequest<WorkspaceGitConflict>(`/api/sessions/${workspaceGitSessionId(sessionId)}/workspace/git/conflict?${query}`, {}, 40_000, 200, 16 * 1024 * 1024)
    if (result.path !== path || typeof result.result !== 'string' || typeof result.revision !== 'string'
      || typeof result.binary !== 'boolean' || !['base', 'ours', 'theirs'].every(key => result[key as 'base'] === null || typeof result[key as 'base'] === 'string')) {
      throw new Error('Invalid Git conflict response.')
    }
    return result
  }

  async workspaceGitAction(sessionId: string, input: WorkspaceGitAction) {
    const body = JSON.stringify(validateWorkspaceGitAction(input))
    return parseWorkspaceGitStatus(await this.privilegedNativeRequest(`/api/sessions/${workspaceGitSessionId(sessionId)}/workspace/git/action`, {
      method: 'POST', body
    }, 120_000, 200, 16 * 1024 * 1024))
  }

  async restoreCheckpoint(sessionId: string, runId: string, expectedRevision: string) {
    return parseWorkspaceGitStatus(await this.privilegedNativeRequest(`/api/sessions/${workspaceGitSessionId(sessionId)}/workspace/git/checkpoint/restore`, {
      method: 'POST', body: JSON.stringify({ run_id: runId, expected_revision: expectedRevision, confirmed: true })
    }, 120_000, 200, 16 * 1024 * 1024))
  }

  killCodexWriters(sessionId: string): Promise<CodexKillWritersResult> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/codex/kill-writers`, {})
  }

  workspaceEntries(sessionId: string, path = '', offset = 0, limit = 500): Promise<WorkspaceEntriesPage> {
    const query = new URLSearchParams({ path, offset: String(offset), limit: String(limit) })
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/entries?${query}`)
  }

  listCanvases(sessionId: string): Promise<{ canvases: CanvasSummary[]; capability?: { runtime_version?: string | null } }> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/canvases`)
  }

  /** The record without its source, about half of the download. A server without the `source` option sends the source too. */
  getCanvas(sessionId: string, name: string, onProgress?: (progress: DownloadProgress) => void): Promise<CanvasRecord> {
    const path = `/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}?source=false`
    return onProgress
      ? this.getJsonWithProgress(path, CANVAS_REQUEST_TIMEOUT_MS, onProgress)
      : this.get(path, this.configuration, CANVAS_REQUEST_TIMEOUT_MS)
  }

  /** The source, with the revision it belongs to, for a record that came without it. */
  getCanvasSource(sessionId: string, name: string, onProgress?: (progress: DownloadProgress) => void): Promise<{ source: string; revision: number }> {
    const path = `/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}/source`
    return onProgress
      ? this.getJsonWithProgress(path, CANVAS_REQUEST_TIMEOUT_MS, onProgress)
      : this.get(path, this.configuration, CANVAS_REQUEST_TIMEOUT_MS)
  }

  getCanvasState(sessionId: string, name: string): Promise<{ state: Record<string, unknown> }> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}/state`)
  }

  putCanvasState(sessionId: string, name: string, state: Record<string, unknown>): Promise<{ state: Record<string, unknown> }> {
    return this.put(`/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}/state`, { state })
  }

  /** Saves an edited source; the server answers 409 when the canvas changed after `baseRevision`. */
  putCanvasSource(sessionId: string, name: string, source: string, baseRevision: number): Promise<CanvasRecord> {
    return this.request(`/api/sessions/${encodeURIComponent(sessionId)}/canvases/${encodeURIComponent(name)}/source`, {
      method: 'PUT', body: JSON.stringify({ source, base_revision: baseRevision }), signal: AbortSignal.timeout(CANVAS_REQUEST_TIMEOUT_MS)
    })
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

  /** Static runtime files (shell.html, vendor.js) that frame the compiled Canvas bundle. */
  async canvasRuntimeAsset(
    asset: 'shell.html' | 'vendor.js' | 'vendor.js.LEGAL.txt',
    onProgress?: (progress: DownloadProgress) => void
  ): Promise<string> {
    const configuration = this.configuration
    const headers = new Headers()
    this.applyAuth(headers, configuration)
    const response = await fetch(configurationURL(configuration, `/api/canvas-runtime/${asset}`), {
      headers,
      redirect: 'error',
      // The runtime is downloaded once per runtime version, before a first canvas can show.
      signal: combineAbortSignals(configuration.abortController.signal, AbortSignal.timeout(CANVAS_REQUEST_TIMEOUT_MS))
    })
    if (!response.ok) throw new Error(`Canvas runtime asset ${asset} is unavailable (${response.status}).`)
    return readResponseTextWithProgress(response, onProgress)
  }

  workspaceSearch(sessionId: string, query = '', limit = 100): Promise<WorkspaceSearchPage> {
    const params = new URLSearchParams({ q: query, limit: String(limit) })
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/search?${params}`)
  }

  completeWorkingDirectory(path: string, limit = 24): Promise<WorkingDirectoryCompletion> {
    const query = new URLSearchParams({ path, limit: String(limit) })
    return this.get(`/api/working-directories/complete?${query}`)
  }

  workspaceFile(sessionId: string, path: string, onProgress?: (progress: DownloadProgress) => void): Promise<WorkspaceFile> {
    const query = new URLSearchParams({ path })
    const urlPath = `/api/sessions/${encodeURIComponent(sessionId)}/workspace/file?${query}`
    return onProgress ? this.getJsonWithProgress(urlPath, DEFAULT_REQUEST_TIMEOUT_MS, onProgress) : this.get(urlPath)
  }

  absoluteFile(sessionId: string, path: string, onProgress?: (progress: DownloadProgress) => void): Promise<WorkspaceFile> {
    const query = new URLSearchParams({ path })
    const urlPath = `/api/sessions/${encodeURIComponent(sessionId)}/workspace/absolute-file?${query}`
    return onProgress ? this.getJsonWithProgress(urlPath, DEFAULT_REQUEST_TIMEOUT_MS, onProgress) : this.get(urlPath)
  }

  writeAbsoluteFile(sessionId: string, path: string, content: string, expectedRevision: string): Promise<WorkspaceFile> {
    return this.put(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/absolute-file`, {
      path,
      content,
      expected_revision: expectedRevision
    })
  }

  workspacePreviewRequest(
    sessionId: string,
    path: string,
    request?: Request,
    callerSignal?: AbortSignal
  ): Promise<Response> {
    return this.previewRequest('preview', sessionId, path, request, callerSignal)
  }

  absolutePreviewRequest(
    sessionId: string,
    absolutePath: string,
    request?: Request,
    callerSignal?: AbortSignal
  ): Promise<Response> {
    return this.previewRequest('absolute-preview', sessionId, absolutePath, request, callerSignal)
  }

  private previewRequest(
    route: 'preview' | 'absolute-preview',
    sessionId: string,
    path: string,
    request?: Request,
    callerSignal?: AbortSignal
  ): Promise<Response> {
    const configuration = this.configuration
    const method = request?.method?.toUpperCase() ?? 'GET'
    if (method !== 'GET' && method !== 'HEAD') throw new TypeError('Workspace previews only support GET and HEAD')
    const headers = new Headers()
    const range = request?.headers.get('Range')
    if (range) headers.set('Range', range)
    this.applyAuth(headers, configuration)
    const query = new URLSearchParams({ path })
    return fetch(configurationURL(
      configuration,
      `/api/sessions/${encodeURIComponent(sessionId)}/workspace/${route}?${query}`
    ), {
      method,
      headers,
      redirect: 'error',
      signal: combineAbortSignals(configuration.abortController.signal, request?.signal, callerSignal)
    })
  }

  workspaceDownloadRequest(
    sessionId: string,
    path: string,
    callerSignal?: AbortSignal
  ): Promise<Response> {
    const configuration = this.configuration
    const headers = new Headers()
    this.applyAuth(headers, configuration)
    const query = new URLSearchParams({ path })
    const route = path.startsWith('/') ? 'absolute-download' : 'download'
    return fetch(configurationURL(
      configuration,
      `/api/sessions/${encodeURIComponent(sessionId)}/workspace/${route}?${query}`
    ), {
      method: 'GET',
      headers,
      redirect: 'error',
      signal: combineAbortSignals(configuration.abortController.signal, callerSignal)
    })
  }

  sessionExportRequest(sessionId: string, format: SessionExportFormat): Promise<Response> {
    const configuration = this.configuration
    const headers = new Headers()
    this.applyAuth(headers, configuration)
    return fetch(configurationURL(
      configuration,
      `/api/sessions/${encodeURIComponent(sessionId)}/export?${new URLSearchParams({ format })}`
    ), {
      method: 'GET',
      headers,
      redirect: 'error',
      // The timeout also covers reading the body; a long chat's event log is several MB.
      signal: combineAbortSignals(configuration.abortController.signal, AbortSignal.timeout(SESSION_EXPORT_TIMEOUT_MS))
    })
  }

  createWorkspaceEntry(
    sessionId: string,
    path: string,
    kind: 'file' | 'directory'
  ): Promise<WorkspaceCreateResult> {
    return this.post(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/entry`, {
      path,
      kind
    })
  }

  writeWorkspaceFile(sessionId: string, path: string, content: string, expectedRevision: string): Promise<WorkspaceFile> {
    return this.put(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/file`, {
      path,
      content,
      expected_revision: expectedRevision
    })
  }

  renameWorkspaceEntry(
    sessionId: string,
    path: string,
    newName: string,
    expectedRevision: string
  ): Promise<WorkspaceRenameResult> {
    return this.patch(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/entry`, {
      path,
      new_name: newName,
      expected_revision: expectedRevision
    })
  }

  removeWorkspaceEntry(
    sessionId: string,
    path: string,
    expectedRevision: string,
    recursive: boolean
  ): Promise<WorkspaceRemoveResult> {
    const query = new URLSearchParams({
      path,
      expected_revision: expectedRevision,
      recursive: String(recursive)
    })
    return this.delete(`/api/sessions/${encodeURIComponent(sessionId)}/workspace/entry?${query}`)
  }

  async processes(sessionId: string): Promise<ProcessSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/processes`)
  }

  async processLog(sessionId: string, path: string, lines = 200): Promise<string> {
    const query = new URLSearchParams({ path, lines: String(lines) })
    const response = await this.get<{ text?: string; output?: string }>(`/api/sessions/${encodeURIComponent(sessionId)}/processes/log?${query}`)
    return response.text ?? response.output ?? ''
  }

  async tmux(sessionId: string, includeAll = false): Promise<TmuxPane[]> {
    const response = await this.get<{ panes?: TmuxPane[] }>(`/api/sessions/${encodeURIComponent(sessionId)}/tmux?include_all=${includeAll}`)
    return response.panes ?? []
  }

  async captureTmux(sessionId: string, paneId: string, lines = 500): Promise<string> {
    const query = new URLSearchParams({ pane_id: paneId, lines: String(lines) })
    const response = await this.get<{ text?: string; output?: string }>(`/api/sessions/${encodeURIComponent(sessionId)}/tmux/capture?${query}`)
    return response.text ?? response.output ?? ''
  }

  terminal(
    sessionId: string,
    options: TerminalConnectOptions,
    onData: (data: string, replay: boolean) => void,
    onState: (state: TerminalStateEvent) => void
  ): TerminalConnection {
    const configuration = this.configuration
    const endpoint = new URL(configurationURL(configuration, `/api/sessions/${encodeURIComponent(sessionId)}/terminal/ws`))
    endpoint.protocol = endpoint.protocol === 'https:' ? 'wss:' : 'ws:'
    // A terminal tab's shell lives on the server, which replays its scrollback to every
    // (re)attaching viewer; the tmux-specific REST resize does not apply, and a 4404 means
    // the tab (not a chat) is gone.
    const standalone = isStandaloneTerminalId(sessionId)
    let resizeSync: NodeJS.Timeout | null = null
    let fatalError: string | null = null
    let columns = options.columns
    let rows = options.rows
    let decoder = new TextDecoder()
    // Per socket: input is sent once the server said `ready`; terminal tabs acknowledge output. The
    // next binary frame is a replay after `ready` or `resync` (an older server sends no replay length:
    // then its first frame is the replay).
    let ready = false
    let name: string | null = null
    let replayPending = false
    let unacknowledged = 0
    let acknowledgeLater: NodeJS.Timeout | undefined
    // Input typed while no socket is ready, carried across reconnects; so is a resize (the user showed the tab).
    const pendingInput: Uint8Array<ArrayBuffer>[] = []
    let pendingInputBytes = 0
    let pendingInputOverflowed = false
    let pendingResize = false
    const clearTimers = (): void => {
      clearTimeout(acknowledgeLater)
      acknowledgeLater = undefined
      if (resizeSync) clearTimeout(resizeSync)
      resizeSync = null
    }
    const acknowledge = (socket: WebSocket): void => {
      clearTimeout(acknowledgeLater)
      acknowledgeLater = undefined
      if (link.stopped || socket.readyState !== 1) return
      socket.send(JSON.stringify({ type: 'ack', bytes: unacknowledged }))
      unacknowledged = 0
    }
    const receive = (bytes: Uint8Array, socket: WebSocket): void => {
      if (!bytes.byteLength) return
      const replay = replayPending
      replayPending = false
      onData(decoder.decode(bytes, { stream: true }), replay)
      if (!standalone) return
      unacknowledged += bytes.byteLength
      if (unacknowledged >= TERMINAL_ACK_BYTES || replay) acknowledge(socket)
      else acknowledgeLater ??= setTimeout(() => acknowledge(socket), TERMINAL_ACK_IDLE_MS)
    }
    const link = reconnectingSocket(configuration, {
      connectTimeoutMs: 10_000,
      timedOutError: 'Terminal connection timed out',
      interruptedError: 'Terminal connection interrupted',
      open: attempt => {
        onState({ sessionId, state: attempt === 0 ? 'connecting' : 'reconnecting' })
        const url = new URL(endpoint)
        url.searchParams.set('columns', String(columns))
        url.searchParams.set('rows', String(rows))
        if (options.cwd) url.searchParams.set('cwd', options.cwd)
        if (standalone) url.searchParams.set('flow_control', '1')
        // Every attach is passive: the tab becomes the active viewer, at the size in this URL, when the user types
        // in it, or with a resize when the user shows it (TerminalSurface).
        if (standalone) url.searchParams.set('passive', '1')
        const protocols = authenticatedWebSocketProtocols(
          configuration,
          url,
          TERMINAL_STREAM_PROTOCOL
        )
        decoder = new TextDecoder()
        ready = false
        replayPending = false
        clearTimeout(acknowledgeLater)
        acknowledgeLater = undefined
        unacknowledged = 0
        const socket = new WebSocket(url, protocols)
        socket.binaryType = 'arraybuffer'
        return socket
      },
      onOpen: (_socket, link) => link.established(),
      onMessage: (message, socket, link) => {
        if (typeof message.data === 'string') {
          try {
            const control = JSON.parse(message.data) as { type?: string; name?: string; message?: string; replay_bytes?: unknown }
            const replayBytes = typeof control.replay_bytes === 'number' ? control.replay_bytes : null
            if (control.type === 'ready') {
              link.resetBackoff()
              ready = true
              name = control.name ?? null
              replayPending = replayBytes === null || replayBytes > 0
              for (const frame of pendingInput.splice(0)) socket.send(frame)
              pendingInputBytes = 0
              pendingInputOverflowed = false
              if (pendingResize) socket.send(JSON.stringify({ type: 'resize', columns, rows }))
              pendingResize = false
              onState({ sessionId, state: 'connected', name, ...(replayBytes === null ? {} : { replayBytes }) })
            } else if (control.type === 'resync' && replayBytes !== null) {
              // This viewer fell behind and the server stopped its live output; the replay that follows
              // rebuilds the screen. A character the last live frame left unfinished never completes.
              decoder = new TextDecoder()
              replayPending = replayBytes > 0
              onState({ sessionId, state: 'connected', name, replayBytes, resync: true })
            } else if (control.type === 'error') {
              // Unmarked server control errors can be transient (for example,
              // a tmux attach race during managed restart). Only the explicit
              // 44xx close codes below are durable/fatal. Retry this socket so
              // a recoverable validation or attach error cannot permanently
              // disable the terminal for the lifetime of the renderer.
              link.disconnect(control.message || 'Terminal connection failed')
              socket.close()
            }
          } catch { /* ignore malformed control packets */ }
          return
        }
        let bytes: Uint8Array | null = null
        if (message.data instanceof ArrayBuffer) bytes = new Uint8Array(message.data)
        else if (ArrayBuffer.isView(message.data)) bytes = new Uint8Array(message.data.buffer, message.data.byteOffset, message.data.byteLength)
        else if (message.data && typeof message.data === 'object' && 'byteLength' in message.data) bytes = new Uint8Array(message.data as ArrayBuffer)
        else if (message.data instanceof Blob) {
          void message.data.arrayBuffer().then(buffer => {
            if (link.stopped || link.socket !== socket) return
            receive(new Uint8Array(buffer), socket)
          })
          return
        }
        if (bytes) receive(bytes, socket)
      },
      onClose: (event, link) => {
        clearTimers()
        const tail = decoder.decode()
        if (tail) onData(tail, false)
        if (event.code === TERMINAL_SHELL_EXITED_CLOSE_CODE) {
          // The shell itself ended (for example `exit`); the next connect starts a new one.
          link.stop()
          onState({ sessionId, state: 'disconnected' })
          return
        }
        if (event.code === 4401 || event.code === 4404 || event.code === 4406 || event.code === 4409) {
          fatalError = event.code === 4401
            ? 'Terminal authorization failed'
            : event.code === 4404
              ? standalone ? 'This terminal tab is gone from the server, or the AgentsServer is too old for terminal tabs.' : 'Chat not found'
              : event.code === 4406
                ? 'Terminal protocol was rejected'
                : 'Unarchive this chat before opening its terminal.'
          link.stop()
          onState({ sessionId, state: 'error', error: fatalError })
          return
        }
        link.disconnect(event.reason)
      },
      onCloseAfterStop: () => {
        clearTimers()
        // load-bearing: a fatal close already reported state 'error'; 'disconnected' must not replace it.
        if (!fatalError) onState({ sessionId, state: 'disconnected' })
      },
      onDisconnect: error => {
        clearTimers()
        onState({ sessionId, state: 'reconnecting', error: error || null })
      }
    })
    const syncTerminalSize = (): void => {
      if (link.stopped || standalone) return
      if (resizeSync) clearTimeout(resizeSync)
      resizeSync = setTimeout(() => {
        resizeSync = null
        // configure()/dispose() stop the loop without reaching this timer; never post to a stale scope.
        if (link.stopped) return
        void this.post(`/api/sessions/${encodeURIComponent(sessionId)}/terminal/resize`, { columns, rows }, configuration).catch(() => undefined)
      }, 120)
    }
    return {
      write(data: string): void {
        if (link.stopped) return
        const open = ready && link.socket?.readyState === 1
        if (!open && TERMINAL_REPORTS.test(data)) return
        const bytes = new TextEncoder().encode(data)
        for (let start = 0; start < bytes.byteLength; start += TERMINAL_INPUT_FRAME_BYTES) {
          const frame = bytes.subarray(start, start + TERMINAL_INPUT_FRAME_BYTES)
          if (open) link.socket!.send(frame)
          else if (pendingInputOverflowed || pendingInputBytes + frame.byteLength > TERMINAL_PENDING_INPUT_BYTES) {
            pendingInputOverflowed = true
            break
          } else {
            pendingInput.push(frame)
            pendingInputBytes += frame.byteLength
          }
        }
      },
      resize(nextColumns: number, nextRows: number): void {
        if (link.stopped) return
        columns = nextColumns
        rows = nextRows
        pendingResize = !(ready && link.socket?.readyState === 1)
        if (!pendingResize) link.socket!.send(JSON.stringify({ type: 'resize', columns, rows }))
        syncTerminalSize()
      },
      close: () => {
        clearTimers()
        link.stop()
      }
    }
  }

  /**
   * Opens one authenticated proxy scoped to a chat or browser tab, to `remotePort` of the server's loopback. With
   * `host`, to that port of `host`, which the server resolves and dials: for a browser tab only, on a server with
   * browser_tunnel_hosts_v1.
   */
  portTunnelSocket(sessionId: string, remotePort: number, host?: string): WebSocket {
    const minimumPort = sessionId.startsWith('browser_') ? 1 : 1_024
    if (!Number.isSafeInteger(remotePort) || (remotePort < minimumPort && remotePort !== PORT_TUNNEL_SSH_PORT) || remotePort > 65_535) {
      throw new Error(`Remote port must be an integer from ${minimumPort} through 65535.`)
    }
    const configuration = this.configuration
    const endpoint = new URL(configurationURL(
      configuration,
      `/api/sessions/${encodeURIComponent(sessionId)}/ports/${remotePort}/tunnel/ws`
    ))
    if (host !== undefined) endpoint.searchParams.set('host', host)
    endpoint.protocol = endpoint.protocol === 'https:' ? 'wss:' : 'ws:'
    const socket = new WebSocket(endpoint, [
      PORT_TUNNEL_SUBPROTOCOL,
      ...agentTokenWebSocketProtocols(configuration.token)
    ])
    socket.binaryType = 'arraybuffer'
    let stopped = false
    const stop = (): void => {
      if (stopped) return
      stopped = true
      configuration.transports.delete(stop)
      if (socket.readyState < 2) socket.close(1000, 'AgentsServer client disposed')
    }
    configuration.transports.add(stop)
    socket.addEventListener('close', () => {
      stopped = true
      configuration.transports.delete(stop)
    })
    if (configuration.abortController.signal.aborted) stop()
    return socket
  }

  terminalWindows(sessionId: string): Promise<TerminalWindowsSnapshot> {
    return this.get(`/api/sessions/${encodeURIComponent(sessionId)}/terminal/windows`)
  }

  async sendDigest(sourceSessionId: string, targetSessionId: string, detail: string, userPrompt: string): Promise<boolean> {
    const response = await this.post<{ ok: boolean }>(`/api/sessions/${encodeURIComponent(sourceSessionId)}/digest/send`, {
      target_session_id: targetSessionId,
      detail,
      user_prompt: userPrompt || null
    })
    return response.ok
  }

  async previewDigest(sourceSessionId: string, targetSessionId: string, detail: string, userPrompt: string): Promise<string> {
    const response = await this.post<{ digest: string }>(`/api/sessions/${encodeURIComponent(sourceSessionId)}/digest`, {
      target_session_id: targetSessionId || null,
      detail,
      user_prompt: userPrompt || null
    }, this.configuration, DIGEST_PREVIEW_REQUEST_TIMEOUT_MS)
    return response.digest
  }

  fileRequest(sessionId: string, fileId: string, request?: Pick<RequestInit, 'method' | 'headers' | 'signal'>, callerSignal?: AbortSignal): Promise<Response> {
    const configuration = this.configuration
    const headers = new Headers(request?.headers)
    this.applyAuth(headers, configuration)
    return fetch(configurationURL(
      configuration,
      `/api/sessions/${encodeURIComponent(sessionId)}/files/${encodeURIComponent(fileId)}`
    ), {
      method: request?.method ?? 'GET',
      headers,
      redirect: 'error',
      signal: combineAbortSignals(configuration.abortController.signal, request?.signal, callerSignal)
    })
  }

  linkedFileRequest(sessionId: string, target: string): Promise<Response> {
    const configuration = this.configuration
    const headers = new Headers()
    this.applyAuth(headers, configuration)
    const query = new URLSearchParams({ target })
    return fetch(configurationURL(configuration, `/api/sessions/${encodeURIComponent(sessionId)}/links/file?${query}`), {
      method: 'GET',
      headers,
      redirect: 'error',
      signal: combineAbortSignals(configuration.abortController.signal, AbortSignal.timeout(30_000))
    })
  }

  stream(
    sessionId: string,
    after: number,
    onEvent: (event: Event) => void,
    onState: (connected: boolean, error?: string) => void,
    onProviderRuntime?: (event: ProviderRuntimeChanged) => void,
    onPinnedItemsChanged?: (event: TimelinePinsChanged) => void,
    onReasoningStream?: (snapshot: ReasoningSummaryStreamSnapshot) => void,
    onSideChatChanged?: (revision: number) => void,
    onProviderUsageChanged?: (backend: 'codex' | 'claude') => void,
    onCanvasCommentsChanged?: () => void
  ): () => void {
    const configuration = this.configuration
    const endpoint = new URL(configurationURL(configuration, `/api/sessions/${encodeURIComponent(sessionId)}/events`))
    endpoint.protocol = endpoint.protocol === 'https:' ? 'wss:' : 'ws:'
    let lastSeq = after
    let reasoningInstance = ''
    let reasoningRevision = -1
    return reconnectingSocket(configuration, {
      connectTimeoutMs: 10_000,
      timedOutError: 'Live updates timed out',
      interruptedError: 'Live updates disconnected',
      open: () => {
        const url = new URL(endpoint)
        url.searchParams.set('after', String(lastSeq))
        url.searchParams.set('visible', 'true')
        if (configuration.skeletonEventsSupported) {
          url.searchParams.set('skeleton', 'true')
        }
        if (onReasoningStream) {
          url.searchParams.set('reasoning_stream', 'true')
          url.searchParams.set('reasoning_text', 'true')
        }
        const protocols = authenticatedWebSocketProtocols(
          configuration,
          url,
          EVENTS_STREAM_PROTOCOL
        )
        reasoningInstance = ''
        reasoningRevision = -1
        return new WebSocket(url, protocols)
      },
      onOpen: (_socket, link) => {
        link.established()
        link.resetBackoff()
        onState(true)
      },
      onMessage: message => {
        try {
          const packet = JSON.parse(String(message.data)) as unknown
          if (packet && typeof packet === 'object' && 'type' in packet && packet.type === 'reasoning_summary_stream') {
            if (isReasoningSummaryStream(packet) && packet.session_id === sessionId
              && (!reasoningInstance || packet.instance_id === reasoningInstance)
              && packet.revision > reasoningRevision) {
              reasoningInstance = packet.instance_id
              reasoningRevision = packet.revision
              onReasoningStream?.(packet)
            }
            return
          }
          if (packet && typeof packet === 'object' && 'type' in packet && packet.type === 'side_chat_updated') {
            const notice = packet as { session_id?: string; revision?: number }
            if (notice.session_id === sessionId && Number.isSafeInteger(notice.revision) && notice.revision! >= 0) onSideChatChanged?.(notice.revision!)
            return
          }
          if (packet && typeof packet === 'object' && 'type' in packet && packet.type === 'provider_usage_changed') {
            const notice = packet as { session_id?: string; backend?: string }
            if (notice.session_id === sessionId && (notice.backend === 'codex' || notice.backend === 'claude')) onProviderUsageChanged?.(notice.backend)
            return
          }
          if (packet && typeof packet === 'object' && 'type' in packet && packet.type === 'canvas_comments_updated') {
            if ((packet as { session_id?: string }).session_id === sessionId) onCanvasCommentsChanged?.()
            return
          }
          if (isProviderRuntimeChanged(packet)) {
            if (packet.session_id === sessionId) onProviderRuntime?.(packet)
            return
          }
          if (isTimelinePinsChanged(packet)) {
            if (packet.session_id === sessionId) onPinnedItemsChanged?.(packet)
            return
          }
          const event = packet as Event
          const endSeq = eventEndSeq(event)
          if (!Number.isFinite(event.seq) || endSeq <= lastSeq) return
          lastSeq = endSeq
          onEvent(compactTimelineEvent(event))
        } catch { /* ignore malformed packets */ }
      },
      onClose: (_event, link) => link.disconnect(),
      onDisconnect: error => onState(false, error)
    }).stop
  }

  emergencyStream(
    expectedServerIdentity: string,
    onSessions: (sessions: Session[], snapshot: boolean, removedSessionId?: string) => void,
    onState: (connected: boolean, error?: string) => void
  ): () => void {
    const expectedIdentity = expectedServerIdentity.trim()
    if (!expectedIdentity || expectedIdentity.length > 240) {
      throw new Error('Emergency alert stream requires a verified server identity')
    }
    const configuration = this.configuration
    const endpoint = new URL(configurationURL(configuration, '/api/emergency-alerts/events'))
    endpoint.protocol = endpoint.protocol === 'https:' ? 'wss:' : 'ws:'
    return reconnectingSocket(configuration, {
      connectTimeoutMs: 10_000,
      timedOutError: 'Emergency alert stream timed out',
      interruptedError: 'Emergency alert stream disconnected',
      open: () => new WebSocket(endpoint, [
        EMERGENCY_STREAM_PROTOCOL,
        ...agentTokenWebSocketProtocols(configuration.token)
      ]),
      onOpen: (_socket, link) => {
        link.established()
        link.resetBackoff()
        onState(true)
      },
      onMessage: (message, socket, link) => {
        const rejectPacket = (reason: string): void => {
          socket.close(1008, 'Invalid emergency alert packet')
          link.disconnect(reason)
        }
        try {
          const raw = String(message.data)
          if (raw.length > EMERGENCY_STREAM_MAX_PACKET_CHARS) {
            rejectPacket('Emergency alert stream sent an oversized packet')
            return
          }
          const packet = JSON.parse(raw) as Record<string, unknown>
          if (packet.server_identity !== expectedIdentity) {
            rejectPacket('Emergency alert stream server identity changed')
            return
          }
          if (packet.type === 'emergency_snapshot' && Array.isArray(packet.sessions)) {
            if (packet.sessions.length > EMERGENCY_STREAM_MAX_SESSIONS) {
              rejectPacket('Emergency alert stream sent too many sessions')
              return
            }
            const sessions = packet.sessions.filter(isEmergencySessionPacket)
            if (sessions.length !== packet.sessions.length) {
              rejectPacket('Emergency alert stream sent an invalid snapshot')
              return
            }
            onSessions(sessions, true)
          } else if (packet.type === 'emergency_changed' && isEmergencySessionPacket(packet.session)) {
            onSessions([packet.session], false)
          } else if (
            packet.type === 'emergency_removed'
            && typeof packet.session_id === 'string'
            && packet.session_id.length > 0
            && packet.session_id.length <= 128
          ) {
            onSessions([], false, packet.session_id)
          } else {
            rejectPacket('Emergency alert stream sent an invalid update')
          }
        } catch {
          rejectPacket('Emergency alert stream sent malformed JSON')
        }
      },
      onClose: (event, link) => {
        const fatalError = event.code === 4401
          ? 'Emergency alert authorization failed'
          : event.code === 4406
            ? 'Emergency alert protocol was rejected'
            : null
        if (fatalError) {
          link.stop()
          onState(false, fatalError)
          return
        }
        link.disconnect(event.reason || undefined)
      },
      onDisconnect: error => onState(false, error)
    }).stop
  }

  /** Live chat list rows for chats without an open timeline: a turn starting or
   *  ending, a provider waiting for the user. The list poll stays as the fallback.
   *  A server that accepts v2 also pushes the shared folder order. */
  sessionSummaryStream(
    expectedServerIdentity: string,
    onSession: (session: Session) => void,
    onState: (connected: boolean, error?: string) => void,
    onFolderOrder: (order: string[], revision: number) => void,
    onGroupChatSummary: (group: GroupChat) => void = () => undefined,
    onGroupChatDeleted: (groupId: string) => void = () => undefined,
    onSessionDeleted: (sessionId?: string) => void = () => undefined
  ): () => void {
    const expectedIdentity = expectedServerIdentity.trim()
    if (!expectedIdentity || expectedIdentity.length > 240) {
      throw new Error('Session summary stream requires a verified server identity')
    }
    const configuration = this.configuration
    const endpoint = new URL(configurationURL(configuration, '/api/session-summaries/events'))
    endpoint.protocol = endpoint.protocol === 'https:' ? 'wss:' : 'ws:'
    return reconnectingSocket(configuration, {
      connectTimeoutMs: 10_000,
      timedOutError: 'Session summary stream timed out',
      interruptedError: 'Session summary stream disconnected',
      open: () => new WebSocket(endpoint, [
        SESSION_SUMMARY_STREAM_PROTOCOL_V4,
        SESSION_SUMMARY_STREAM_PROTOCOL_V3,
        SESSION_SUMMARY_STREAM_PROTOCOL_V2,
        SESSION_SUMMARY_STREAM_PROTOCOL,
        ...agentTokenWebSocketProtocols(configuration.token)
      ]),
      onOpen: (_socket, link) => {
        link.established()
        link.resetBackoff()
        onState(true)
      },
      onMessage: (message, socket, link) => {
        const rejectPacket = (reason: string): void => {
          socket.close()
          link.disconnect(reason)
        }
        try {
          const raw = String(message.data)
          if (raw.length > SESSION_SUMMARY_STREAM_MAX_PACKET_CHARS) {
            rejectPacket('Session summary stream sent an oversized packet')
            return
          }
          const packet = JSON.parse(raw) as Record<string, unknown>
          if (packet.server_identity !== expectedIdentity) {
            rejectPacket('Session summary stream server identity changed')
            return
          }
          if (packet.type === 'session_summary' && isSessionSummaryPacket(packet.session)) onSession(packet.session)
          else if (packet.type === 'session_deleted' && (packet.session_id === undefined || packet.session_id === null || typeof packet.session_id === 'string')) {
            const sid = typeof packet.session_id === 'string' && packet.session_id.trim() ? packet.session_id : undefined
            onSessionDeleted(sid)
          }
          else if (packet.type === 'folder_order' && isFolderOrder(packet)) {
            if (packet.order) onFolderOrder(packet.order, packet.revision)
          } else if (packet.type === 'group_chat_summary' && packet.group && typeof (packet.group as { id?: unknown }).id === 'string') {
            onGroupChatSummary(packet.group as GroupChat)
          } else if (packet.type === 'group_chat_deleted' && typeof packet.group_id === 'string') {
            onGroupChatDeleted(packet.group_id)
          } else rejectPacket('Session summary stream sent an invalid update')
        } catch {
          rejectPacket('Session summary stream sent malformed JSON')
        }
      },
      onClose: (event, link) => {
        const fatalError = event.code === 4401
          ? 'Session summary authorization failed'
          : event.code === 4406
            ? 'Session summary protocol was rejected'
            : null
        if (fatalError) {
          link.stop()
          onState(false, fatalError)
          return
        }
        link.disconnect(event.reason || undefined)
      },
      onDisconnect: error => onState(false, error)
    }).stop
  }

  groupChatEventStream(
    groupId: string,
    afterSeq: () => number | undefined,
    onPacket: (packet: GroupChatStreamPacket) => void,
    onState: (connected: boolean, error?: string) => void
  ): () => void {
    const configuration = this.configuration
    return reconnectingSocket(configuration, {
      connectTimeoutMs: 10_000,
      timedOutError: 'Group chat stream timed out',
      interruptedError: 'Group chat stream disconnected',
      open: () => {
        const endpoint = new URL(configurationURL(configuration, `/api/group-chats/${encodeURIComponent(groupId)}/events`))
        endpoint.protocol = endpoint.protocol === 'https:' ? 'wss:' : 'ws:'
        const after = afterSeq()
        if (after !== undefined) endpoint.searchParams.set('after', String(after))
        return new WebSocket(endpoint, [
          EVENTS_STREAM_PROTOCOL,
          ...agentTokenWebSocketProtocols(configuration.token)
        ])
      },
      onOpen: (_socket, link) => {
        link.established()
        link.resetBackoff()
        onState(true)
      },
      onMessage: (message, socket, link) => {
        try {
          const packet = JSON.parse(String(message.data)) as GroupChatStreamPacket
          if ((packet.type === 'group_event' || packet.type === 'group_state') && packet.group_id === groupId && packet.group) {
            onPacket(packet)
          }
        } catch {
          socket.close(1008, 'Malformed group chat event')
          link.disconnect('Malformed group chat event')
        }
      },
      onClose: (event, link) => {
        if (event.code === 4401 || event.code === 4404) {
          link.stop()
          onState(false, event.code === 4404 ? 'Group chat not found' : 'Group chat authorization failed')
          return
        }
        link.disconnect(event.reason || undefined)
      },
      onDisconnect: error => onState(false, error)
    }).stop
  }

  /** One metadata-only stream. Retries only follow transport failure, never idle polling. */
  mailHintStream(
    expectedServerIdentity: string,
    mailbox: MailHintMailbox,
    previousCursor: () => MailboxCoverage | null,
    onPacket: (packet: TeamActivityHintPacket) => void,
    onFatal: () => void,
    onDisconnect: () => void = () => {},
    activity?: { previousBulletin(): BulletinChangeCursor | null }
  ): () => void {
    const configuration = this.configuration
    const protocol = activity ? TEAM_ACTIVITY_HINTS_PROTOCOL : TEAM_MAIL_HINTS_PROTOCOL
    const endpoint = new URL(configurationURL(configuration, TEAM_MAIL_HINTS_PATH))
    endpoint.protocol = endpoint.protocol === 'https:' ? 'wss:' : 'ws:'
    let first: MailHintPacket | null = null
    let offered: MailboxCoverage | null = null
    const fatal = (link: ReconnectingSocketLink): void => { link.stop(); onFatal() }
    return reconnectingSocket(configuration, {
      // Includes the first authenticated snapshot, not merely TCP connection.
      // Member bootstrap may wait 15s for its feed, 10s for exact retained-
      // anchor proof and 5s for its first write; retain 5s scheduling margin.
      // This bounds bootstrap only, never idle.
      connectTimeoutMs: 35_000,
      open: () => {
        first = null
        offered = null
        return new WebSocket(endpoint, [protocol, ...agentTokenWebSocketProtocols(configuration.token)])
      },
      onOpen: (socket, link) => {
        try {
          if (socket.protocol !== protocol) throw new Error('Mail protocol was not negotiated')
          offered = previousCursor()
          const previous = activity && offered ? { version: 2,
            mail: { ...offered, reset: false },
            bulletin: { ...(activity.previousBulletin() ?? emptyBulletinCursor(mailbox.team_id)), reset: false }
          } : offered
          socket.send(JSON.stringify({ version: activity ? 2 : 1, team_id: mailbox.team_id, previous_cursor: previous }))
        } catch { fatal(link) }
      },
      onMessage: (message, _socket, link) => {
        try {
          if (typeof message.data !== 'string' || message.data.length > TEAM_MAIL_HINTS_MAX_PACKET_CHARS) throw new Error('Invalid packet')
          const packet = activity ? parseTeamActivityHintPacket(JSON.parse(message.data)) : parseMailHintPacket(JSON.parse(message.data))
          if (packet.server_identity !== expectedServerIdentity || packet.hub_id !== mailbox.hub_id
            || packet.cursor.team_id !== mailbox.team_id
            || (mailbox.recipient_server_id !== null && packet.cursor.recipient_server_id !== mailbox.recipient_server_id)) throw new Error('Scope changed')
          if (!first) {
            if (packet.type !== 'snapshot' || (offered && offered.recipient_server_id !== packet.cursor.recipient_server_id && !packet.cursor.reset)) throw new Error('Invalid snapshot')
            first = packet
            link.resetBackoff()
            link.established()
          } else if (packet.type !== 'hint' || packet.stream_id !== first.stream_id
            || packet.cursor.recipient_server_id !== first.cursor.recipient_server_id) throw new Error('Stream changed')
          onPacket(packet)
        } catch { fatal(link) }
      },
      onClose: (event, link) => {
        if ([1008, 4401, 4403, 4406].includes(event.code)) fatal(link)
        else link.disconnect()
      },
      onDisconnect: () => onDisconnect()
    }).stop
  }

  private get<T>(path: string, configuration = this.configuration, timeoutMs = DEFAULT_REQUEST_TIMEOUT_MS, maxResponseBytes?: number): Promise<T> {
    return this.request(path, { signal: AbortSignal.timeout(timeoutMs) }, configuration, maxResponseBytes)
  }
  private post<T>(path: string, body: unknown, configuration = this.configuration, timeoutMs = DEFAULT_REQUEST_TIMEOUT_MS, maxResponseBytes?: number): Promise<T> {
    return this.request(path, { method: 'POST', body: JSON.stringify(body), signal: AbortSignal.timeout(timeoutMs) }, configuration, maxResponseBytes)
  }
  private put<T>(path: string, body: unknown, configuration = this.configuration): Promise<T> { return this.request(path, { method: 'PUT', body: JSON.stringify(body) }, configuration) }
  private patch<T>(path: string, body: unknown, configuration = this.configuration): Promise<T> { return this.request(path, { method: 'PATCH', body: JSON.stringify(body) }, configuration) }
  private delete<T>(path: string, configuration = this.configuration): Promise<T> { return this.request(path, { method: 'DELETE' }, configuration) }

  private async securePeerRequest<T>(path: string, init: RequestInit = {}, query?: URLSearchParams, timeoutMs = DEFAULT_REQUEST_TIMEOUT_MS): Promise<T> {
    if (!isSecurePeerControlPath(path)) throw new Error('Secure peer control route is invalid.')
    const configuration = this.configuration
    const target = new URL(configurationURL(configuration, path))
    const server = new URL(configuration.baseURL)
    const serverPrefix = server.pathname === '/' ? '' : server.pathname
    if (
      target.origin !== server.origin
      || target.pathname !== `${serverPrefix}${path}`
      || target.search || target.hash || target.username || target.password
    ) {
      throw new Error('Secure peer control route is invalid.')
    }
    if (query) {
      const listQuery = path === '/api/admin/secure-peers/v1/peers' && isExactSecurePeerListQuery(query)
      const completionQuery = path.endsWith('/completion') && isExactSecurePeerCompletionQuery(query)
      if (!listQuery && !completionQuery) {
        throw new Error('Secure peer control route is invalid.')
      }
      target.search = query.toString()
    }
    const method = securePeerMethod(init.method ?? 'GET', ['GET', 'POST', 'PUT'])
    const body = boundedJSONRequestBody(init.body, method)
    const response = await securePeerNodeResponse(target, {
      method,
      headers: securePeerTransportHeaders(configuration.token, body),
      body,
      signal: combineAbortSignals(
        configuration.abortController.signal,
        init.signal,
        AbortSignal.timeout(timeoutMs)
      )
    })
    if (!response.ok) await throwServerError(response, { hubErrorEnvelope: true })
    if (response.status === 204) return undefined as T
    return response.json() as Promise<T>
  }

  private async privilegedNativeRequest<T>(
    path: string,
    init: RequestInit = {},
    timeoutMs: number | null = DEFAULT_REQUEST_TIMEOUT_MS,
    expectedStatus?: number,
    maxResponseBytes?: number
  ): Promise<T> {
    const configuration = this.configuration
    const target = new URL(configurationURL(configuration, path))
    const server = new URL(configuration.baseURL)
    const serverPrefix = server.pathname === '/' ? '' : server.pathname
    const method = securePeerMethod(init.method ?? 'GET', ['GET', 'POST', 'PUT', 'PATCH', 'DELETE'])
    if (!isPrivilegedNativeControlTarget(target, server, serverPrefix, method)) {
      throw new Error('Privileged native control route is invalid.')
    }
    // Conflict results are file contents, not a tiny control message. Keep this
    // larger bound exclusive to the validated Git action route.
    const gitAction = /^\/api\/sessions\/[A-Za-z0-9_-]{1,128}\/workspace\/git\/action$/.test(target.pathname.slice(serverPrefix.length))
    const body = boundedJSONRequestBody(init.body, method, gitAction ? 8 * 1024 * 1024 : SECURE_PEER_MAX_REQUEST_BYTES)
    const response = await securePeerNodeResponse(target, {
      method,
      headers: privilegedNativeTransportHeaders(configuration.token, body),
      body,
      maxResponseBytes,
      signal: combineAbortSignals(
        configuration.abortController.signal,
        init.signal,
        timeoutMs === null ? undefined : AbortSignal.timeout(timeoutMs)
      )
    })
    if (!response.ok || expectedStatus !== undefined && response.status !== expectedStatus) await throwServerError(response)
    if (response.status === 204) return undefined as T
    return response.json() as Promise<T>
  }

  private async requestText(path: string): Promise<string> {
    const configuration = this.configuration
    const headers = new Headers()
    this.applyAuth(headers, configuration)
    const response = await fetch(configurationURL(configuration, path), {
      headers,
      redirect: 'error',
      signal: combineAbortSignals(configuration.abortController.signal, AbortSignal.timeout(30_000))
    })
    if (!response.ok) await throwServerError(response)
    return response.text()
  }

  private chatSharePath(sessionId: string, mode: ChatShareMode): string {
    return `/api/admin/${chatShareMode(mode) === 'snapshot' ? 'chat-shares' : 'interactive-chat-shares'}/${chatShareId(sessionId)}`
  }

  async previewChatShare(sessionId: string) {
    return parseChatSharePreview(await this.privilegedNativeRequest(`${this.chatSharePath(sessionId, 'snapshot')}/preview`,
      { method: 'POST', body: '{}' }, CHAT_SHARE_SNAPSHOT_TIMEOUT_MS, 200, 4 * 1024 * 1024))
  }

  async listChatShares(sessionId: string, mode: ChatShareMode) {
    return parseChatShareList(await this.privilegedNativeRequest(this.chatSharePath(sessionId, mode), {}, DEFAULT_REQUEST_TIMEOUT_MS, 200, 256 * 1024), mode)
  }

  async createChatShare(sessionId: string, input: CreateChatShareInput) {
    // The operator may choose another address for the browser link (e.g. LAN
    // instead of VPN). It is body data only: management and native credentials
    // stay on the existing authenticated connection, with no alias probing.
    const requested = chatShareCreateBody(input)
    const body = { ...requested, base_url: requested.base_url ?? new URL(this.configuration.baseURL).origin }
    const created = parseCreatedChatShare(await this.privilegedNativeRequest(this.chatSharePath(sessionId, input.mode),
      { method: 'POST', body: JSON.stringify(body) }, input.mode === 'snapshot' ? CHAT_SHARE_SNAPSHOT_TIMEOUT_MS : DEFAULT_REQUEST_TIMEOUT_MS, 201, 32 * 1024), input.mode)
    if ((created.url === null && requested.base_url !== undefined)
      || (created.url !== null && new URL(created.url).origin !== body.base_url)) {
      throw new Error('The server did not confirm the selected share address. Check Existing shares before creating another link.')
    }
    return created
  }

  async revokeChatShare(sessionId: string, mode: ChatShareMode, shareId: string): Promise<void> {
    const value = await this.privilegedNativeRequest<{ revoked?: boolean }>(`${this.chatSharePath(sessionId, mode)}/${chatShareId(shareId)}`,
      { method: 'DELETE' }, DEFAULT_REQUEST_TIMEOUT_MS, 200, 8192)
    if (value?.revoked !== true) throw new Error('Share revocation was not confirmed.')
  }

  private async getJsonWithProgress<T>(
    path: string,
    timeoutMs: number,
    onProgress?: (progress: DownloadProgress) => void
  ): Promise<T> {
    const response = await this.fetchAuthorized(path, { signal: AbortSignal.timeout(timeoutMs) }, this.configuration)
    if (!response.ok) await throwServerError(response)
    const text = await readResponseTextWithProgress(response, onProgress)
    return JSON.parse(text) as T
  }

  private async request<T>(path: string, init: RequestInit = {}, configuration = this.configuration, maxResponseBytes?: number): Promise<T> {
    const response = await this.fetchAuthorized(path, init, configuration)
    if (!response.ok) await throwServerError(response, { maxResponseBytes })
    if (response.status === 204) return undefined as T
    if (maxResponseBytes != null) return await boundedJSONResponse(response, maxResponseBytes) as T
    return response.json() as Promise<T>
  }

  /**
   * A GET of a list the server tags with an ETag (the chat list, a chat's subagent snapshot or files list), sent with
   * the tag of the answer kept from last time: an unchanged list comes back as an empty 304 and that answer is
   * returned again. Node's fetch keeps no HTTP cache, so nothing else revalidates these polls.
   */
  private async getRevalidated<T>(path: string, timeoutMs = DEFAULT_REQUEST_TIMEOUT_MS): Promise<T> {
    const kept = this.revalidated.get(path)
    const response = await this.fetchAuthorized(path, {
      headers: kept ? { 'If-None-Match': kept.etag } : undefined,
      signal: AbortSignal.timeout(timeoutMs)
    })
    this.revalidated.delete(path)
    if (kept && response.status === 304) {
      this.revalidated.set(path, kept)
      return JSON.parse(kept.body) as T
    }
    if (!response.ok) await throwServerError(response)
    const body = await response.text()
    const value = JSON.parse(body) as T
    const etag = response.headers.get('etag')
    if (etag) {
      this.revalidated.set(path, { etag, body })
      if (this.revalidated.size > REVALIDATED_ANSWERS) this.revalidated.delete(this.revalidated.keys().next().value!)
    }
    return value
  }

  private async fetchAuthorized(path: string, init: RequestInit, configuration = this.configuration): Promise<Response> {
    const headers = new Headers(init.headers)
    this.applyAuth(headers, configuration)
    if (init.body && !(init.body instanceof FormData) && !headers.has('Content-Type')) headers.set('Content-Type', 'application/json')
    const target = new URL(configurationURL(configuration, path))
    const started = performance.now()
    try {
      return await fetch(target.toString(), {
        ...init,
        headers,
        // Never allow a profile credential to be replayed to a redirect target.
        // Even same-origin redirects are rejected so an intermediary cannot
        // silently rewrite the authenticated method or request body.
        redirect: 'error',
        signal: combineAbortSignals(configuration.abortController.signal, init.signal ?? AbortSignal.timeout(DEFAULT_REQUEST_TIMEOUT_MS))
      })
    } catch (error) {
      // Profile retirement is expected cancellation. Preserve unexpected socket
      // failures that otherwise become only "fetch failed" across Electron IPC.
      if (!configuration.abortController.signal.aborted) {
        appLog('transport', 'server request failed', {
          origin: target.origin,
          path: target.pathname,
          method: init.method ?? 'GET',
          durationMs: Math.round(performance.now() - started),
          error: networkErrorDetails(error)
        })
      }
      throw error
    }
  }

  private applyAuth(headers: Headers, configuration: ClientConfiguration): void {
    if (configuration.token) headers.set('X-AgentsDock-Token', configuration.token)
  }
}

const STREAM_PROGRESS_INTERVAL_MS = 100

async function readResponseTextWithProgress(
  response: Response,
  onProgress?: (progress: DownloadProgress) => void
): Promise<string> {
  if (!onProgress || !response.body) return response.text()
  const totalBytes = responseExpectedTotalBytes(response.headers)
  const speed = createDownloadSpeedTracker()
  speed.reset(0)
  let loadedBytes = 0
  let lastEmitAt = 0
  onProgress({ loadedBytes: 0, totalBytes, bytesPerSecond: null })
  const reader = response.body.getReader()
  const decoder = new TextDecoder('utf-8')
  let text = ''
  try {
    while (true) {
      const { done, value } = await reader.read()
      if (done) break
      loadedBytes += value.byteLength
      text += decoder.decode(value, { stream: true })
      const now = Date.now()
      const bytesPerSecond = speed.sample(loadedBytes, now)
      if (now - lastEmitAt >= STREAM_PROGRESS_INTERVAL_MS) {
        lastEmitAt = now
        onProgress({ loadedBytes, totalBytes, bytesPerSecond })
      }
    }
    text += decoder.decode()
    onProgress({ loadedBytes, totalBytes: totalBytes ?? loadedBytes, bytesPerSecond: speed.sample(loadedBytes) })
    return text
  } finally {
    reader.releaseLock()
  }
}

function normalizeServerUpdateStatus(status: ServerUpdateStatus): ServerUpdateStatus {
  const installedCurrent = status.installed_version !== undefined
    && status.current_version === status.installed_version
  const targetCurrent = status.target_version !== undefined
    && status.current_version === status.target_version
  if (
    status.phase !== 'current'
    && !(status.phase === 'complete' && (installedCurrent || targetCurrent))
  ) return status
  return status.update_available === false ? status : { ...status, update_available: false }
}

function securePeerSegment(value: string): string {
  const clean = value.trim()
  if (clean !== value || !/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(clean)) {
    throw new Error('Secure peer identifier is invalid.')
  }
  return clean
}

function isSecurePeerControlPath(path: string): boolean {
  const identifier = '[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}'
  return new RegExp(`^/api/admin/secure-peers/v1/(?:status|host|peers|pairings|routes|pairings/${identifier}(?:/(?:cancel|approve|reject|activate|completion))?|connections/${identifier}/(?:deactivate|forget|endpoint)|peers/${identifier}/revoke|routes/${identifier}/revoke)$`).test(path)
}

function isExactSecurePeerCompletionQuery(query: URLSearchParams): boolean {
  const keys = [...query.keys()]
  return keys.length === 3 && new Set(keys).size === 3
    && keys.every(key => ['expected_server_identity', 'expected_server_instance_id', 'expected_transcript_hash'].includes(key))
    && [...query.values()].every(value => Boolean(value) && value.length <= 240 && !/[\u0000-\u001f\u007f]/.test(value))
    && /^[0-9a-f]{64}$/.test(query.get('expected_transcript_hash') ?? '')
}

function isExactSecurePeerListQuery(query: URLSearchParams): boolean {
  const keys = [...query.keys()]
  return keys.length === 3
    && new Set(keys).size === 3
    && keys.every(key => ['expected_server_identity', 'expected_server_instance_id', 'team_id'].includes(key))
    && [...query.values()].every(value => Boolean(value) && value.length <= 240 && !/[\u0000-\u001f\u007f]/.test(value))
}

function isFolderOrder(value: unknown): value is FolderOrder {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false
  const { order, revision } = value as Record<string, unknown>
  return Number.isSafeInteger(revision) && (order === null || Array.isArray(order) && order.every(name => typeof name === 'string'))
}

function isSessionSummaryPacket(value: unknown): value is Session {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false
  const session = value as Record<string, unknown>
  return typeof session.id === 'string' && session.id.length > 0 && session.id.length <= 128
    && typeof session.title === 'string' && session.title.length <= 240
    && (session.backend === 'codex' || session.backend === 'claude' || session.backend === 'cursor' || session.backend === 'opencode' || session.backend === 'gemini')
}

function isEmergencySessionPacket(value: unknown): value is Session {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false
  const session = value as Record<string, unknown>
  if (
    typeof session.id !== 'string'
    || !session.id
    || session.id.length > 128
    || typeof session.title !== 'string'
    || !session.title
    || session.title.length > 240
    || (session.backend !== 'codex' && session.backend !== 'claude' && session.backend !== 'cursor' && session.backend !== 'opencode' && session.backend !== 'gemini')
    || typeof session.unacknowledged_emergency_count !== 'number'
    || !Number.isSafeInteger(session.unacknowledged_emergency_count)
    || session.unacknowledged_emergency_count < 0
  ) return false
  if (session.emergency_alert == null) return session.unacknowledged_emergency_count === 0
  if (typeof session.emergency_alert !== 'object' || Array.isArray(session.emergency_alert)) return false
  const alert = session.emergency_alert as Record<string, unknown>
  return session.unacknowledged_emergency_count > 0
    && typeof alert.id === 'string'
    && /^emergency_[0-9a-f]{32}$/.test(alert.id)
    && alert.status === 'active'
    && alert.severity === 'critical'
    && typeof alert.message === 'string'
    && alert.message.length > 0
    && alert.message.length <= 500
    && typeof alert.raised_at === 'string'
    && alert.raised_at.length > 0
    && alert.raised_at.length <= 80
    && (
      alert.source_run_id == null
      || (typeof alert.source_run_id === 'string' && alert.source_run_id.length <= 160)
    )
}

function isProviderRuntimeChanged(value: unknown): value is ProviderRuntimeChanged {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false
  const packet = value as Record<string, unknown>
  return packet.type === 'provider_runtime_changed'
    && packet.ephemeral === true
    && packet.runtime === 'context_usage'
    && (packet.backend === 'claude' || packet.backend === 'codex')
    && typeof packet.session_id === 'string'
    && packet.session_id.length > 0
}

function isTimelinePinsChanged(value: unknown): value is TimelinePinsChanged {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false
  const packet = value as Record<string, unknown>
  return packet.type === 'timeline_pins_changed'
    && typeof packet.session_id === 'string'
    && packet.session_id.length > 0
    && packet.session_id.length <= 128
    && Number.isSafeInteger(packet.revision)
    && Number(packet.revision) >= 0
    && typeof packet.updated_at === 'string'
    && packet.updated_at.length > 0
    && packet.updated_at.length <= 80
    && Number.isFinite(Date.parse(packet.updated_at))
}

function parsePinnedItemsConflict(value: unknown, sessionId: string): PinnedItemsSnapshot | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null
  const detail = value as Record<string, unknown>
  if (detail.code !== 'pin_revision_conflict') return null
  try { return parsePinnedItemsSnapshot(detail, sessionId) } catch { return null }
}

function parsePinnedItemsSnapshot(value: unknown, sessionId: string): PinnedItemsSnapshot {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    throw new Error('AgentsServer returned an invalid pinned-items response.')
  }
  const response = value as Record<string, unknown>
  if (!Array.isArray(response.pins) || response.pins.length > PINNED_ITEMS_MAX_ITEMS) {
    throw new Error('AgentsServer returned an invalid pinned-items response.')
  }
  const pins = response.pins.map(item => normalizePinnedItemForSync(item, sessionId, false))
  if (new Set(pins.map(item => item.id)).size !== pins.length) {
    throw new Error('AgentsServer returned duplicate pinned items.')
  }
  if (!Number.isSafeInteger(response.revision) || Number(response.revision) < 0) {
    throw new Error('AgentsServer returned an invalid pinned-items revision.')
  }
  const revision = Number(response.revision)
  const updatedAt = response.updatedAt === null && revision === 0
    ? null
    : typeof response.updatedAt === 'string'
      && response.updatedAt.length > 0
      && response.updatedAt.length <= 80
      && Number.isFinite(Date.parse(response.updatedAt))
      ? response.updatedAt
      : undefined
  if (updatedAt === undefined || response.capabilityVersion !== 1) {
    throw new Error('AgentsServer returned invalid pinned-items metadata.')
  }
  return {
    pins: pins.sort((left, right) => right.createdAt - left.createdAt),
    revision,
    updatedAt,
    capabilityVersion: 1
  }
}

export function normalizePinnedItemForSync(value: unknown, sessionId: string, truncateText = true): PinnedItem {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    throw new Error('Pinned item is invalid.')
  }
  const item = value as Record<string, unknown>
  const id = requireBoundedIdentifier(item.id, 'Pinned item identifier', 264)
  const itemSessionId = requireBoundedIdentifier(item.sessionId, 'Pinned item chat', 128)
  if (itemSessionId !== sessionId) throw new Error('Pinned item belongs to a different chat.')
  if (item.kind !== 'message' && item.kind !== 'file') throw new Error('Pinned item kind is invalid.')
  const eventId = optionalBoundedString(item.eventId, 256, false)
  const fileId = optionalBoundedString(item.fileId, 256, false)
  if (item.kind === 'message' && !eventId) throw new Error('Pinned message event is invalid.')
  if (item.kind === 'file' && !fileId) throw new Error('Pinned file identifier is invalid.')
  if (!Number.isSafeInteger(item.createdAt) || Number(item.createdAt) < 0) {
    throw new Error('Pinned item timestamp is invalid.')
  }
  const title = boundedString(item.title, 'Pinned item title', 1_000, truncateText)
  if (!title.trim()) throw new Error('Pinned item title is empty.')
  const normalized: PinnedItem = {
    id,
    sessionId: itemSessionId,
    kind: item.kind,
    title,
    createdAt: Number(item.createdAt)
  }
  assignOptional(normalized, 'eventId', eventId)
  assignOptional(normalized, 'fileId', fileId)
  assignOptional(normalized, 'fileSessionId', optionalBoundedString(item.fileSessionId, 128, false))
  assignOptional(normalized, 'filename', optionalBoundedString(item.filename, 4_096, truncateText))
  assignOptional(normalized, 'content_type', optionalBoundedString(item.content_type, 512, truncateText))
  assignOptional(normalized, 'path', optionalBoundedString(item.path, 4_096, truncateText))
  assignOptional(normalized, 'source_path', optionalBoundedString(item.source_path, 4_096, truncateText))
  assignOptional(normalized, 'subtitle', item.kind === 'file' && truncateText
    ? null
    : optionalBoundedString(item.subtitle, 2_000, truncateText))
  assignOptional(normalized, 'body', item.kind === 'file' && truncateText
    ? null
    : optionalBoundedString(item.body, 24_000, truncateText))
  return normalized
}

function requireBoundedIdentifier(value: unknown, label: string, maxLength: number): string {
  const result = boundedString(value, label, maxLength, false)
  if (!result || /[\u0000-\u001f\u007f]/.test(result)) throw new Error(`${label} is invalid.`)
  return result
}

function boundedString(value: unknown, label: string, maxLength: number, truncate: boolean): string {
  if (typeof value !== 'string') throw new Error(`${label} is invalid.`)
  if (value.length <= maxLength) return value
  if (!truncate) throw new Error(`${label} is too long.`)
  return value.slice(0, maxLength)
}

function optionalBoundedString(value: unknown, maxLength: number, truncate: boolean): string | null | undefined {
  if (value === undefined) return undefined
  if (value === null) return null
  return boundedString(value, 'Pinned item field', maxLength, truncate)
}

function assignOptional<K extends keyof PinnedItem>(
  item: PinnedItem,
  key: K,
  value: PinnedItem[K] | undefined
): void {
  if (value !== undefined) item[key] = value
}

function createConfiguration(baseURL: string, token: string): ClientConfiguration {
  return {
    baseURL: normalizeServerURL(baseURL),
    token,
    websocketSubprotocolAuth: false,
    skeletonEventsSupported: false,
    adk2QuicAddr: null,
    adk2CertFingerprint: null,
    adk2ServerInstanceId: null,
    adk2ClientLsn: 0,
    adk2SessionCache: new Map(),
    adk2SyncChain: Promise.resolve(),
    adk2ConsecutiveFailures: 0,
    adk2BackoffUntilMs: 0,
    abortController: new AbortController(),
    transports: new Set(),
    securePeerAdmissions: new Map()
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

function authenticatedWebSocketProtocols(
  configuration: ClientConfiguration,
  url: URL,
  endpointProtocol: string
): string[] | undefined {
  if (configuration.websocketSubprotocolAuth) {
    return [endpointProtocol, ...agentTokenWebSocketProtocols(configuration.token)]
  }
  // Preserve compatibility with servers that predate negotiated URL-free
  // authentication. beta.32+ advertises the capability in /api/health and
  // redacts this legacy query form before either Uvicorn logger sees it.
  if (configuration.token) url.searchParams.set('token', configuration.token)
  return undefined
}

function cancelConfiguration(configuration: ClientConfiguration): void {
  if (!configuration.abortController.signal.aborted) configuration.abortController.abort()
  for (const stop of [...configuration.transports]) stop()
  configuration.transports.clear()
}

/** Lifecycle handle of one reconnectingSocket() loop; the same object reaches every hook and the caller. */
interface ReconnectingSocketLink {
  readonly stopped: boolean
  /** The attempt in flight; null before the first attempt and between a drop and its retry. */
  readonly socket: WebSocket | null
  /** Ends the connect watchdog. Each protocol decides what counts as connected (open, `ready`, first snapshot). */
  established(): void
  /** The next drop waits 500 ms again instead of continuing the doubling. */
  resetBackoff(): void
  /** Drops the current socket and schedules the next attempt. The caller closes the socket. */
  disconnect(error?: string): void
  /** Ends the loop: no retry, no transports entry, no hook other than onCloseAfterStop. */
  stop(): void
}

interface ReconnectingSocketOptions {
  /** Builds one attempt's socket (attempt 0 is the first), so cursors and sizes carry over. */
  open(attempt: number): WebSocket
  /** Budget until established(); on expiry the socket is closed and disconnect(timedOutError) runs. */
  connectTimeoutMs: number
  timedOutError?: string
  /** disconnect() reason after a socket 'error' event. */
  interruptedError?: string
  onOpen?(socket: WebSocket, link: ReconnectingSocketLink): void
  onMessage(message: MessageEvent, socket: WebSocket, link: ReconnectingSocketLink): void
  /** The current socket closed while the loop was live; the hook picks stop() or disconnect(). */
  onClose(event: CloseEvent, link: ReconnectingSocketLink): void
  /** The current socket closed after stop(). */
  onCloseAfterStop?(): void
  /** One drop, before its retry is scheduled. */
  onDisconnect(error?: string): void
}

/**
 * One WebSocket loop: connect, retry with a doubling backoff (500 ms to 10 s, jitter below
 * min(250, delay / 3)), a connect watchdog, and a stop registered in configuration.transports
 * so configure()/dispose() end it. Hooks run only for the socket currently in flight, so a
 * replaced socket's late events never reach protocol code.
 */
function reconnectingSocket(configuration: ClientConfiguration, options: ReconnectingSocketOptions): ReconnectingSocketLink {
  let stopped = false
  let socket: WebSocket | null = null
  let retry: NodeJS.Timeout | null = null
  let watchdog: NodeJS.Timeout | null = null
  let retryDelay = 500
  let attempt = 0
  const clearWatchdog = (): void => { if (watchdog) clearTimeout(watchdog); watchdog = null }
  const stop = (): void => {
    if (stopped) return
    stopped = true
    if (retry) clearTimeout(retry)
    retry = null
    clearWatchdog()
    configuration.transports.delete(stop)
    socket?.close()
  }
  const disconnect = (error?: string): void => {
    if (stopped || !socket) return
    socket = null
    clearWatchdog()
    options.onDisconnect(error)
    const jitter = Math.floor(Math.random() * Math.min(250, retryDelay / 3))
    retry = setTimeout(connect, retryDelay + jitter)
    retryDelay = Math.min(10_000, retryDelay * 2)
  }
  const link: ReconnectingSocketLink = {
    get stopped() { return stopped },
    get socket() { return socket },
    established: clearWatchdog,
    resetBackoff() { retryDelay = 500 },
    disconnect,
    stop
  }
  const connect = (): void => {
    if (stopped) return
    retry = null
    const current = options.open(attempt++)
    socket = current
    watchdog = setTimeout(() => {
      if (stopped || socket !== current) return
      current.close()
      disconnect(options.timedOutError)
    }, options.connectTimeoutMs)
    current.addEventListener('open', () => {
      if (stopped || socket !== current) return
      options.onOpen?.(current, link)
    })
    current.addEventListener('message', message => {
      if (stopped || socket !== current) return
      options.onMessage(message, current, link)
    })
    current.addEventListener('close', event => {
      if (socket !== current) return
      if (stopped) { options.onCloseAfterStop?.(); return }
      options.onClose(event, link)
    })
    current.addEventListener('error', () => {
      if (stopped || socket !== current) return
      current.close()
      disconnect(options.interruptedError)
    })
  }
  configuration.transports.add(stop)
  if (configuration.abortController.signal.aborted) stop()
  else connect()
  return link
}

function configurationURL(configuration: ClientConfiguration, path: string): string {
  return `${configuration.baseURL}${path.startsWith('/') ? path : `/${path}`}`
}

async function boundedJSONResponse(response: Response, maxBytes: number): Promise<unknown> {
  const advertisedLength = response.headers.get('Content-Length')
  if (advertisedLength != null) {
    const normalized = advertisedLength.trim()
    const length = /^\d+$/.test(normalized) ? Number(normalized) : Number.NaN
    if (!Number.isSafeInteger(length) || length < 0) {
      await response.body?.cancel().catch(() => undefined)
      throw new Error('AgentsServer returned an invalid Content-Length header.')
    }
    if (length > maxBytes) {
      await response.body?.cancel().catch(() => undefined)
      throw new Error(`AgentsServer JSON response exceeds the ${maxBytes}-byte safety limit.`)
    }
  }

  if (!response.body) throw new Error('AgentsServer returned an empty JSON response.')
  const reader = response.body.getReader()
  const chunks: Uint8Array[] = []
  let total = 0
  try {
    while (true) {
      const { done, value } = await reader.read()
      if (done) break
      if (!value?.byteLength) continue
      total += value.byteLength
      if (total > maxBytes) {
        await reader.cancel().catch(() => undefined)
        throw new Error(`AgentsServer JSON response exceeds the ${maxBytes}-byte safety limit.`)
      }
      chunks.push(value)
    }
  } catch (error) {
    await reader.cancel().catch(() => undefined)
    throw error
  }

  const bytes = new Uint8Array(total)
  let offset = 0
  for (const chunk of chunks) {
    bytes.set(chunk, offset)
    offset += chunk.byteLength
  }
  let text: string
  try {
    text = new TextDecoder('utf-8', { fatal: true }).decode(bytes)
  } catch {
    throw new Error('AgentsServer returned invalid UTF-8 JSON.')
  }
  try {
    return JSON.parse(text) as unknown
  } catch {
    throw new Error('AgentsServer returned invalid JSON.')
  }
}

function combineAbortSignals(...signals: Array<AbortSignal | null | undefined>): AbortSignal {
  const active = signals.filter((signal): signal is AbortSignal => Boolean(signal))
  if (active.length === 1) return active[0]
  return AbortSignal.any(active)
}

function positiveTimeout(value: number): number {
  if (!Number.isSafeInteger(value) || value < 1) throw new Error('The upload timeout is invalid.')
  return value
}

/**
 * Allow the server's 25 GiB maximum at a conservative 1 MiB/s plus setup
 * overhead, while retaining a hard eight-hour ceiling for a permanently hung
 * multipart request. Renderer/profile abort signals remain immediate.
 */
export function uploadRequestTimeoutMs(byteSize: number, override?: number): number {
  if (override !== undefined) return positiveTimeout(override)
  if (!Number.isSafeInteger(byteSize) || byteSize < 0) throw new Error('The upload file size is invalid.')
  const transferMs = Math.ceil(byteSize / UPLOAD_MINIMUM_BYTES_PER_SECOND) * 1_000
  return Math.min(
    UPLOAD_REQUEST_TIMEOUT_CAP_MS,
    Math.max(UPLOAD_REQUEST_TIMEOUT_FLOOR_MS, UPLOAD_REQUEST_TIMEOUT_OVERHEAD_MS + transferMs)
  )
}

function boundedUploadFilename(value: string): string {
  const name = basename(value).trim()
  if (
    !name
    || name === '.'
    || name === '..'
    || Buffer.byteLength(name, 'utf8') > 255
    || /[\u0000-\u001f\u007f]/.test(name)
  ) throw new Error('The upload filename is invalid.')
  return name
}

/**
 * The quoted filename carries the UTF-8 name itself, escaped the way browsers
 * and React Native do, so a server that ignores filename* still stores a
 * non-ASCII name instead of underscores.
 */
function quotedUploadFilename(value: string): string {
  return value.replaceAll('\r', '%0D').replaceAll('\n', '%0A').replaceAll('"', '%22')
}

function multipartFileBody(
  source: Pick<OpenedUploadSource, 'fd' | 'byteSize' | 'read'>,
  prefix: Buffer,
  suffix: Buffer,
  progress: { onChunk: () => void; onEnd: () => void }
): Readable {
  // The generator resumes only when the stream wants the next piece (Readable.from
  // buffers one), so each resumption means the previous piece was taken.
  return Readable.from((async function * () {
    yield prefix
    if (source.byteSize > 0) {
      // load-bearing: the stream reads through the admission that opened the descriptor, and its no-op
      // `close` leaves closing to the admission. destroy() closes a stream's descriptor even with
      // autoClose off, and the admission's own close could then hit a reused number.
      const file = createReadStream('', {
        fd: source.fd, autoClose: false, start: 0, end: source.byteSize - 1,
        fs: {
          read: (_fd: number, ...args: Parameters<UploadFileRead>) => source.read(...args),
          close: (_fd: number, done: (error: null) => void) => done(null)
        }
      })
      try {
        for await (const chunk of file) {
          progress.onChunk()
          yield chunk
        }
      } finally {
        file.destroy()
      }
    }
    yield suffix
    progress.onEnd()
  })())
}

type SecurePeerMethod = 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE' | 'HEAD'

interface SecurePeerNodeRequest {
  method: SecurePeerMethod
  headers: Headers
  body: Buffer | null
  signal: AbortSignal
  responseMode?: 'json' | 'binary'
  maxResponseBytes?: number
}

function securePeerMethod(value: string, allowed: readonly SecurePeerMethod[]): SecurePeerMethod {
  const method = value.toUpperCase() as SecurePeerMethod
  if (!allowed.includes(method)) throw new TypeError('Secure peer transport rejected an unsupported request method.')
  return method
}

function boundedJSONRequestBody(body: BodyInit | null | undefined, method: SecurePeerMethod, maxBytes = SECURE_PEER_MAX_REQUEST_BYTES): Buffer | null {
  if (body === null || body === undefined) return null
  if (method === 'GET' || method === 'HEAD') throw new TypeError(`Secure peer ${method} requests cannot carry a body.`)
  if (typeof body !== 'string') throw new TypeError('Secure peer requests require a buffered JSON body.')
  const bytes = Buffer.from(body, 'utf8')
  if (bytes.byteLength > maxBytes) throw new Error(maxBytes === SECURE_PEER_MAX_REQUEST_BYTES
    ? 'Secure peer request body is too large.' : 'Git resolution request body is too large.')
  try { JSON.parse(body) } catch { throw new TypeError('Secure peer requests require a JSON body.') }
  return bytes
}

function boundedTeamAttachmentRequestBody(
  body: BodyInit | null | undefined,
  method: SecurePeerMethod
): Buffer | null {
  if (method === 'GET' || method === 'HEAD') {
    if (body !== null && body !== undefined) throw new TypeError(`Secure peer ${method} requests cannot carry a body.`)
    return null
  }
  if (method !== 'PUT' || !isUint8ArrayBody(body) || body.byteLength < 1) {
    throw new TypeError('Secure peer attachment uploads require one buffered binary chunk.')
  }
  if (body.byteLength > TEAM_ATTACHMENT_CHUNK_MAX_BYTES) {
    throw new Error('Secure peer attachment chunk is too large.')
  }
  return Buffer.from(body)
}

function isUint8ArrayBody(value: BodyInit | null | undefined): value is Uint8Array<ArrayBuffer> {
  return Boolean(value)
    && Object.prototype.toString.call(value) === '[object Uint8Array]'
    && typeof (value as Uint8Array).byteLength === 'number'
}

function securePeerTransportHeaders(token: string, body: Buffer | null): Headers {
  const headers = new Headers({ Accept: 'application/json' })
  if (body) {
    headers.set('Content-Type', 'application/json')
    headers.set('Content-Length', String(body.byteLength))
  }
  if (token) headers.set('X-AgentsDock-Token', token)
  return headers
}

function privilegedNativeTransportHeaders(token: string, body: Buffer | null): Headers {
  const headers = new Headers({ Accept: 'application/json' })
  if (body) {
    headers.set('Content-Type', 'application/json')
    headers.set('Content-Length', String(body.byteLength))
  }
  if (token) headers.set('X-AgentsDock-Token', token)
  return headers
}

function isPrivilegedNativeControlTarget(
  target: URL,
  server: URL,
  serverPrefix: string,
  method: SecurePeerMethod
): boolean {
  if (
    target.origin !== server.origin
    || target.hash
    || target.username
    || target.password
    || !target.pathname.startsWith(`${serverPrefix}/api/`)
  ) return false
  const path = target.pathname.slice(serverPrefix.length)
  if (/^\/api\/sessions\/[A-Za-z0-9_-]{1,128}\/(?:claude|cursor|gemini)\/goal$/.test(path)) {
    return !target.search && (method === 'PUT' || method === 'DELETE')
  }
  const workspaceGit = /^\/api\/sessions\/[A-Za-z0-9_-]{1,128}\/workspace\/git(?:\/(diff|conflict|action|checkpoint\/restore|refs|compare|compare\/diff))?$/.exec(path)
  if (workspaceGit) {
    const operation = workspaceGit[1]
    if (!operation || operation === 'action' || operation === 'checkpoint/restore' || operation === 'refs') return !target.search && method === (operation && operation !== 'refs' ? 'POST' : 'GET')
    const keys = [...target.searchParams.keys()].sort()
    // Each read names exactly its own query keys: diff (path, view), conflict (path),
    // compare (base, target), compare/diff (base, path, target).
    const expected = operation === 'diff' ? ['path', 'view'] : operation === 'conflict' ? ['path']
      : operation === 'compare' ? ['base', 'target'] : ['base', 'path', 'target']
    return method === 'GET' && keys.join(' ') === expected.join(' ')
  }
  if (/^\/api\/sessions\/[A-Za-z0-9_-]{1,128}\/side-chat\/rewind$/.test(path)) {
    return !target.search && method === 'POST'
  }
  const syncedSideChat = /^\/api\/sessions\/[A-Za-z0-9_-]{1,128}\/side-chat(?:\/(?:requests\/)?[A-Za-z0-9_-]{1,128})?$/.exec(path)
  if (syncedSideChat) return !target.search && (path.endsWith('/side-chat') ? method === 'GET' || method === 'POST' : method === 'DELETE')
  const sideQuestion = /^\/api\/sessions\/[A-Za-z0-9_-]{1,128}\/side-questions(?:\/([A-Za-z0-9_-]{1,128}))?$/.exec(path)
  if (sideQuestion) return !target.search && method === (sideQuestion[1] ? 'DELETE' : 'POST')
  if (/^\/api\/sessions\/[A-Za-z0-9_-]{1,128}\/side-chats\/[A-Za-z0-9_-]{1,128}$/.test(path)) {
    return !target.search && method === 'DELETE'
  }
  const share = /^\/api\/admin\/(chat-shares|interactive-chat-shares)\/[A-Za-z0-9_-]{1,128}(?:\/([A-Za-z0-9_-]{1,128}))?$/.exec(path)
  if (share) return !target.search && (!share[2] ? method === 'GET' || method === 'POST'
    : share[1] === 'chat-shares' && share[2] === 'preview' ? method === 'POST' : method === 'DELETE')
  if (path === '/api/admin/codex/goals' || path === '/api/admin/codex/subagents') {
    return !target.search && (method === 'GET' || method === 'PUT')
  }
  if (path === '/api/runtime/usage') {
    const keys = [...target.searchParams.keys()]
    return method === 'GET' && keys.length === new Set(keys).size
      && keys.every(key => ['backend', 'session_id', 'refresh'].includes(key))
      && ['codex', 'claude'].includes(target.searchParams.get('backend') ?? '')
      && /^[A-Za-z0-9_-]{1,128}$/.test(target.searchParams.get('session_id') ?? '')
      && (!target.searchParams.has('refresh') || target.searchParams.get('refresh') === 'true')
  }
  if (path === '/api/admin/codex/auth') return !target.search && method === 'GET'
  if (path === '/api/admin/claude/token') return !target.search && method === 'PUT'
  if (/^\/api\/admin\/runtimes\/(claude|codex|cursor|gemini)\/update$/.test(path)) return !target.search && method === 'POST'
  if (path === '/api/admin/codex/provider') return !target.search && ['GET', 'PUT', 'DELETE'].includes(method)
  if (path === '/api/admin/codex/provider/test') return !target.search && method === 'POST'
  if (path === '/api/admin/codex/provider/models') return method === 'GET' && (!target.search
    || [...target.searchParams.keys()].length === 1 && Boolean(target.searchParams.get('session_id')))
  if (path === '/api/admin/update') {
    if (method !== 'GET') return false
    const keys = [...target.searchParams.keys()]
    return keys.length === 0 || (
      keys.length === 2
      && keys.includes('expected_server_identity')
      && keys.includes('expected_server_instance_id')
    )
  }
  // Hub for SSH-only remote servers (server/remote_servers.py). Only the
  // routes this client actually calls are allowlisted; `add` is a server
  // capability this desktop client does not use.
  if (/^\/api\/admin\/remote-servers\/[A-Za-z0-9_-]{1,128}\/status$/.test(path)) return !target.search && method === 'GET'
  if (/^\/api\/admin\/remote-servers\/deploy\/[A-Za-z0-9_-]{1,128}\/cancel$/.test(path)) {
    return !target.search && method === 'POST'
  }
  if (/^\/api\/admin\/remote-servers\/deploy\/[A-Za-z0-9_-]{1,128}$/.test(path)) {
    return !target.search && method === 'GET'
  }
  if (path === '/api/admin/remote-servers/deploy') return !target.search && method === 'POST'
  if (path === '/api/admin/remote-servers/hub/restart') return !target.search && method === 'POST'
  if (path === '/api/admin/remote-servers/update-all') return !target.search && method === 'POST'
  if (path === '/api/admin/remote-servers/delegated-hub') {
    return !target.search && (method === 'GET' || method === 'PUT' || method === 'DELETE')
  }
  if (path === '/api/admin/remote-servers/delegated-hub/sync-auth') return !target.search && method === 'POST'
  if (path === '/api/admin/remote-servers/order') return !target.search && method === 'PUT'
  if (/^\/api\/admin\/remote-servers\/[A-Za-z0-9_-]{1,128}$/.test(path)) return !target.search && (method === 'DELETE' || method === 'PATCH')
  if (/^\/api\/admin\/remote-servers\/[A-Za-z0-9_-]{1,128}\/redeploy$/.test(path)) return !target.search && method === 'POST'
  if (path === '/api/admin/remote-servers') return !target.search && method === 'GET'
  return !target.search && method === 'POST' && (
    path === '/api/admin/update/check'
    || path === '/api/admin/update/start'
    || path === '/api/admin/update/ensure'
    || path === '/api/admin/update/cancel'
    || path === '/api/admin/team-hub/host/enable'
    || path === '/api/admin/team-hub/host/disable'
  )
}

function mergedRequestHeaders(input: string | URL | Request, init: RequestInit): Headers {
  const headers = new Headers(input instanceof Request ? input.headers : undefined)
  new Headers(init.headers).forEach((value, name) => headers.set(name, value))
  return headers
}

function isSecurePeerTeamAttachmentContentPath(target: URL, basePath: string): boolean {
  if (target.search) return false
  const relative = target.pathname.slice(basePath.length)
  return /^\/v1\/teams\/[^/]+\/network\/attachments\/[^/]+\/content$/.test(relative)
}

function securePeerTeamAttachmentHeaders(
  token: string,
  source: Headers,
  method: SecurePeerMethod,
  body: Buffer | null
): Headers {
  const headers = new Headers({ Accept: 'application/octet-stream, application/json' })
  const range = source.get('Range')
  if (range !== null) {
    if (method === 'PUT') throw new TypeError('Secure peer attachment uploads cannot carry a Range header.')
    const match = /^bytes=(\d+)-(\d+)$/.exec(range)
    if (!match) throw new TypeError('Secure peer attachment Range is invalid.')
    const start = Number(match[1])
    const end = Number(match[2])
    if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end) || end < start || end - start + 1 > TEAM_ATTACHMENT_CHUNK_MAX_BYTES) {
      throw new TypeError('Secure peer attachment Range is invalid.')
    }
    headers.set('Range', range)
  }
  if (method === 'PUT') {
    const contentRange = source.get('Content-Range')
    const match = contentRange ? /^bytes (\d+)-(\d+)\/(\d+)$/.exec(contentRange) : null
    if (!match || !body) throw new TypeError('Secure peer attachment Content-Range is invalid.')
    const start = Number(match[1])
    const end = Number(match[2])
    const total = Number(match[3])
    if (
      !Number.isSafeInteger(start)
      || !Number.isSafeInteger(end)
      || !Number.isSafeInteger(total)
      || start < 0
      || end < start
      || end >= total
      || end - start + 1 !== body.byteLength
    ) throw new TypeError('Secure peer attachment Content-Range is invalid.')
    const declaredLength = source.get('Content-Length')
    if (declaredLength !== null && declaredLength !== String(body.byteLength)) {
      throw new TypeError('Secure peer attachment Content-Length is invalid.')
    }
    headers.set('Content-Type', 'application/octet-stream')
    headers.set('Content-Length', String(body.byteLength))
    headers.set('Content-Range', contentRange!)
  } else if (method !== 'GET' && method !== 'HEAD') {
    throw new TypeError('Secure peer attachment method is invalid.')
  }
  if (token) headers.set('X-AgentsDock-Token', token)
  return headers
}

function securePeerAbortReason(signal: AbortSignal): Error {
  return signal.reason instanceof Error
    ? signal.reason
    : new DOMException('The operation was aborted.', 'AbortError')
}

function securePeerNodeResponse(url: URL, init: SecurePeerNodeRequest): Promise<Response> {
  if (url.protocol !== 'http:' && url.protocol !== 'https:') {
    return Promise.reject(new TypeError('Secure peer transport requires HTTP or HTTPS.'))
  }
  if (init.signal.aborted) return Promise.reject(securePeerAbortReason(init.signal))
  const outgoingHeaders: Record<string, string> = {}
  init.headers.forEach((value, name) => { outgoingHeaders[name] = value })
  const responseMode = init.responseMode ?? 'json'
  const maxResponseBytes = init.maxResponseBytes ?? SECURE_PEER_MAX_RESPONSE_BYTES
  const transport = url.protocol === 'https:' ? httpsRequest : httpRequest
  return new Promise<Response>((resolve, reject) => {
    let settled = false
    let response: IncomingMessage | null = null
    const cleanup = (): void => init.signal.removeEventListener('abort', onAbort)
    const fail = (cause: unknown): void => {
      if (settled) return
      settled = true
      cleanup()
      response?.destroy()
      request.destroy()
      reject(cause)
    }
    const succeed = (value: Response): void => {
      if (settled) return
      settled = true
      cleanup()
      resolve(value)
    }
    const request = transport(url, {
      method: init.method,
      headers: outgoingHeaders,
      agent: false
    }, incoming => {
      response = incoming
      const status = incoming.statusCode ?? 0
      if (status >= 300 && status < 400) {
        fail(new ServerError(status, `Secure peer transport refused an unexpected redirect (${status}).`))
        return
      }
      const contentType = Array.isArray(incoming.headers['content-type'])
        ? incoming.headers['content-type'][0]
        : incoming.headers['content-type']
      if (responseMode === 'json' && status !== 204 && status !== 205 && !isJSONContentType(contentType ?? null)) {
        fail(new Error('Secure peer transport returned an invalid response.'))
        return
      }
      const responseByteLimit = responseMode === 'binary' && (status < 200 || status >= 300)
        ? SECURE_PEER_BINARY_ERROR_MAX_BYTES
        : maxResponseBytes
      const declaredLength = incoming.headers['content-length']
      if (
        Array.isArray(declaredLength)
        || (typeof declaredLength === 'string' && (
          !/^\d+$/.test(declaredLength)
          || (init.method !== 'HEAD' && Number(declaredLength) > responseByteLimit)
        ))
      ) {
        fail(new Error('Secure peer response is too large.'))
        return
      }
      const chunks: Buffer[] = []
      let total = 0
      incoming.on('data', (chunk: Buffer) => {
        total += chunk.byteLength
        if (total > responseByteLimit) {
          fail(new Error('Secure peer response is too large.'))
          return
        }
        chunks.push(chunk)
      })
      incoming.once('aborted', () => fail(new Error('Secure peer response was interrupted.')))
      incoming.once('error', fail)
      incoming.once('end', () => {
        if (settled) return
        const headers = new Headers()
        for (let index = 0; index < incoming.rawHeaders.length; index += 2) {
          headers.append(incoming.rawHeaders[index], incoming.rawHeaders[index + 1])
        }
        const body = init.method === 'HEAD' || status === 204 || status === 205 || status === 304
          ? null
          : responseMode === 'json'
            ? Buffer.concat(chunks, total).toString('utf8')
            : Buffer.concat(chunks, total)
        succeed(new Response(body, {
          status,
          statusText: incoming.statusMessage,
          headers
        }))
      })
    })
    const onAbort = (): void => fail(securePeerAbortReason(init.signal))
    init.signal.addEventListener('abort', onAbort, { once: true })
    request.once('error', error => fail(init.signal.aborted ? securePeerAbortReason(init.signal) : error))
    if (init.signal.aborted) onAbort()
    else request.end(init.body ?? undefined)
  })
}

async function readBoundedText(response: Response, maxBytes: number): Promise<string> {
  if (!response.body) return ''
  const reader = response.body.getReader()
  const chunks: Uint8Array[] = []
  let total = 0
  try {
    while (true) {
      const { done, value } = await reader.read()
      if (done) break
      total += value.byteLength
      if (total > maxBytes) {
        await reader.cancel()
        throw new Error('Teamspace setup returned an oversized response.')
      }
      chunks.push(value)
    }
  } finally {
    reader.releaseLock()
  }
  const bytes = new Uint8Array(total)
  let offset = 0
  for (const chunk of chunks) { bytes.set(chunk, offset); offset += chunk.byteLength }
  return new TextDecoder('utf-8', { fatal: true }).decode(bytes)
}

function parseTeamHubBootstrapProofGrant(value: unknown): TeamHubBootstrapProofGrantResponse {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('Teamspace setup returned an invalid response.')
  const item = value as Record<string, unknown>
  const keys = Object.keys(item).sort()
  const expected = [
    'bootstrap_proof', 'expires_at', 'hub_id', 'request_id', 'server_identity',
    'server_instance_id', 'tailnet_login'
  ].sort()
  if (keys.length !== expected.length || keys.some((key, index) => key !== expected[index])) {
    throw new Error('Teamspace setup returned an invalid response.')
  }
  const bounded = (field: string, maxLength = 320): string => {
    const raw = item[field]
    if (typeof raw !== 'string' || !raw || raw.length > maxLength || /[\u0000-\u001f\u007f]/.test(raw)) {
      throw new Error('Teamspace setup returned an invalid response.')
    }
    return raw
  }
  const result = {
    request_id: bounded('request_id', 64),
    server_identity: bounded('server_identity', 240),
    server_instance_id: bounded('server_instance_id', 240),
    hub_id: bounded('hub_id', 240),
    tailnet_login: bounded('tailnet_login', 320),
    expires_at: bounded('expires_at', 80),
    bootstrap_proof: bounded('bootstrap_proof', 128)
  }
  if (!isUUID(result.request_id) || !/^bootstrap_remote\.[A-Za-z0-9_-]{43}$/.test(result.bootstrap_proof)) {
    throw new Error('Teamspace setup returned an invalid response.')
  }
  if (!Number.isFinite(Date.parse(result.expires_at))) throw new Error('Teamspace setup returned an invalid response.')
  return result
}

function isUUID(value: string): boolean {
  return /^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i.test(value)
}

function safeTeamHubBootstrapError(value: string, credential: string): string {
  const withoutExactCredential = credential ? value.split(credential).join('[redacted]') : value
  return withoutExactCredential
    .replace(/\bAuthorization\s*:\s*Bearer\s+[^\s,;"'}]+/gi, 'Authorization: Bearer [redacted]')
    .replace(/\bBearer\s+[^\s,;"'}]+/gi, 'Bearer [redacted]')
    .replace(/bootstrap_remote\.[A-Za-z0-9_-]+/g, '[redacted]')
    .replace(/[\u0000-\u001f\u007f]/g, ' ')
    .trim()
    .slice(0, 400) || 'Teamspace setup request failed.'
}

function teamHubBootstrapErrorDetail(
  item: { detail?: unknown; error?: unknown },
  fallback: string
): string {
  if (item.detail !== undefined) return formatServerDetail(item.detail, fallback)
  if (item.error && typeof item.error === 'object' && !Array.isArray(item.error)) {
    const message = (item.error as { message?: unknown }).message
    if (typeof message === 'string') return message
  }
  return fallback
}

function isJSONContentType(value: string | null): boolean {
  if (!value) return false
  return value.split(';', 1)[0].trim().toLowerCase() === 'application/json'
}

/** Falls back to the HTTP status line when the error body is not JSON or has no detail. */
async function throwServerError(
  response: Response,
  options: { maxResponseBytes?: number; hubErrorEnvelope?: boolean } = {}
): Promise<never> {
  let detail = `${response.status} ${response.statusText}`
  let rawDetail: unknown
  try {
    const payload = (options.maxResponseBytes == null
      ? await response.json()
      : await boundedJSONResponse(response, options.maxResponseBytes)) as { detail?: unknown; error?: unknown }
    // Secure-peer controls use the Hub-style `{ error: { code, message } }`
    // envelope while the rest of AgentsServer generally uses `detail`.
    // Preserve that authenticated structured error so callers can make a
    // narrowly typed recovery decision without matching public prose.
    rawDetail = options.hubErrorEnvelope && payload.detail === undefined ? payload.error : payload.detail
    detail = formatServerDetail(rawDetail, detail)
  } catch { /* keep HTTP status */ }
  throw new ServerError(response.status, detail, rawDetail)
}

export function isSessionNotFoundServerError(error: unknown): boolean {
  if (!(error instanceof ServerError) || error.status !== 404) return false
  const raw = error.detail
  if (raw && typeof raw === 'object' && !Array.isArray(raw)) {
    const record = raw as { code?: unknown; message?: unknown }
    if (typeof record.code === 'string') {
      const code = record.code.trim().toLowerCase()
      return code === 'session_not_found' || code === 'not_found'
    }
    if (typeof record.message === 'string') {
      return /^(?:not found|session not found)$/i.test(record.message.trim())
    }
    return false
  }
  if (typeof raw === 'string') {
    return /^(?:not found|session not found)$/i.test(raw.trim())
  }
  return /^(?:not found|session not found)$/i.test(error.message.trim())
}

function formatServerDetail(detail: unknown, fallback: string): string {
  const teamNetworkValidation = teamNetworkValidationMessage(detail)
  if (teamNetworkValidation) return teamNetworkValidation
  if (typeof detail === 'string') return detail
  if (detail && typeof detail === 'object') {
    const value = detail as { message?: unknown; action?: unknown }
    const message = typeof value.message === 'string' ? value.message.trim() : ''
    const action = typeof value.action === 'string' ? value.action.trim() : ''
    if (message || action) return [message, action].filter(Boolean).join(' ')
    try { return JSON.stringify(detail) } catch { return fallback }
  }
  return fallback
}
