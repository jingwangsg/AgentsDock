import type { ProviderUsageScope, ProviderUsageSnapshot, UsageBackend } from '../shared/provider-usage'
import { createDownloadSpeedTracker, responseExpectedTotalBytes, type DownloadProgress } from '../shared/download-progress'
import { app, BrowserWindow, clipboard, dialog, nativeImage, Notification, session, shell } from 'electron'
import { bannerDedupeKey, notificationBannerContent, type NotificationPopupController } from './notification-popup'
import { rememberedFolderOrder, sidebarFolders } from '../shared/folders'
import { applyOpenCodeSessionEvent } from '../shared/opencode'
import { applyGeminiGoalEvent } from '../shared/gemini-goal'
import { chmodSync, createWriteStream, existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { open, readdir, rename, rm, stat, writeFile } from 'node:fs/promises'
import { createHash, randomUUID } from 'node:crypto'
import { Readable } from 'node:stream'
import { pipeline } from 'node:stream/promises'
import { homedir } from 'node:os'
import { basename, dirname, isAbsolute, join, normalize } from 'node:path'
import { isImportedHistoryRecord, isImportedProviderControlMetadata, mergeProviderInterruptionEvent } from '../shared/provider-origin'
import { eventEndSeq, eventsEndSeq, rawEventSpan } from '../shared/history'
import type { ChatShareMode, CreateChatShareInput } from '../shared/chat-shares'
import type { WorkspaceGitAction, WorkspaceGitStatus, WorkspaceGitView } from '../shared/workspace-git'
import type { CanvasRecord, CanvasSummary, CodexKillWritersResult, CreateGroupChatInput, CreateSurfaceInput, CursorGoalInput, CursorRuntimeSnapshot, GroupChat, GroupChatDetailSnapshot, GroupChatEvent, GroupChatListSnapshot, GroupChatMember, GroupChatMemberRef, HandoverTemplatePreference, SendGroupMessageInput, SessionExportFormat, Surface, UpdateGroupChatInput, UpdateSurfaceInput } from '../shared/types'
import { buildCanvasPage, type CanvasHostTheme } from './canvas-protocol'
import { sameCanvasState } from '../shared/canvas'
import { CanvasCache } from './canvas-cache'
import { parseMailHintPageAcknowledgment, TEAM_MAIL_HINTS_ENABLED, type MailHintPageAcknowledgment, type MailHintScope } from '../shared/team-mail-hints'
import { TeamMailHintController } from './team-mail-hint-controller'
import { ActivityHealthProjection, type ActivityHealthRequest } from './activity-health'
import type { CoordinatedConnection, CoordinatedProfile } from './coordinated-updates'
import { SideQuestionRequests } from './side-question-requests'
import { sideChatAttachmentsAvailable, sideChatRewindAvailable, sideChatSyncAvailable, type SyncedSideChat, sideQuestionLimit, sideQuestionsAvailable, validateSideChatRewindInput, validateSideQuestionInput, type SideChatRewindInput, type SideQuestionAnswer, type SideQuestionCancellation, type SideQuestionInput, type SideQuestionScope } from '../shared/side-questions'
import { parseBulletinHintRefresh } from '../shared/team-bulletin-hints'
import {
  snapshotImportSupported,
  localSessionImportBackendFilterSupported,
  localSessionImportBatchLimit,
  localSessionImportListLimit,
  parseBulkImportSessionItems,
  parseLocalSessionBackendFilter,
  requireLocalSessionImportCapability
} from '../shared/local-session-import'
import type {
  AddServerProfileInput,
  AgentFile,
  Backend,
  AgentCrossChatRoute,
  AgentCrossChatRouteUpdateResult,
  AgentCrossChatRoutesSnapshot,
  AgentTeamMailRoutesSnapshot,
  AgentTextFile,
  AppEventMap,
  BackgroundActivityItem,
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
  DeleteAgentCrossChatRouteResult,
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
  CodexServerSettingsScope,
  CodexOperationAccepted,
  CodexPendingInteraction,
  CodexReviewInput,
  CodexRollbackInput,
  CodexRollbackResult,
  CodexRuntimeSnapshot,
  CodexShellInput,
  CreateJobInput,
  CreateSessionInput,
  DigestInput,
  Event,
  FilesPage,
  ForwardedPort,
  Health,
  MirrorHubInput,
  TeamHubHostControlCapability,
  Job,
  JobRunNowResult,
  JobRunHistoryPage,
  JsonValue,
  LocalSessionCandidate,
  NativeFileRef,
  PinnedItem,
  ProcessSnapshot,
  ProviderReloadResult,
  ProviderRuntimeChanged,
  ProfileBootstrapPayload,
  ProfileFolderOrderEvent,
  ProfileNotificationPayload,
  ProfileNotificationRoute,
  ProfileSessionSearchResult,
  ProviderCommandsSnapshot,
  PublicServerProfile,
  QueuedCrossChatDeliveryIdentity,
  QueuedRunNowResponse,
  ClaudeSendNowResponse,
  DelegatedHubInfo,
  DelegatedHubStatus,
  DelegatedHubSyncAuthResult,
  RemoteServerDeployInput,
  RemoteServerDeployJob,
  RemoteServerMoveInput,
  QueuedTurn,
  ResumeSessionInput,
  RuntimeCatalog,
  RuntimeCliUpdate,
  SendTurnInput,
  ServerConnectionState,
  ServerForceRestartConfirmation,
  ServerRestartRequest,
  ServerRestartStatus,
  ServerSetupProgress,
  ServerRunningChats,
  ServerUpdateAllProgress,
  ServerUpdateStatus,
  ServerUpdateTrack,
  Session,
  SessionHistoryReloadResult,
  SessionRewindResult,
  SessionSnapshot,
  SubagentSnapshot,
  TerminalConnectOptions,
  TerminalWindowsSnapshot,
  TimelineIndex,
  TimelinePage,
  TimelineTracePage,
  TimelineSearchResult,
  TmuxPane,
  TurnStopResult,
  UpdateAgentCrossChatRouteInput,
  UpdateSessionInput,
  UpdateServerProfilePatch,
  UpdateJobInput,
  ViewState,
  WorkspaceEntriesPage,
  WorkspaceCreateResult,
  WorkspaceFile,
  WorkspaceInfo,
  WorkspaceProfileScope,
  WorkspaceRemoveResult,
  WorkspaceRenameResult,
  WorkspaceSearchPage,
  WorkingDirectoryCompletion
} from '../shared/types'
import { updateQueuedTurns } from '../shared/queue'
import { geminiBackendSupported, runtimeCatalogHasSelectableModels } from '../shared/runtime-catalog'
import { incompleteLeadingRunId, isNativeSteerEvent, isNativeSteerTransitionStop } from '../shared/semantic-timeline'
import { DEFAULT_SERVER_URL, normalizeServerURL } from '../shared/server-url'
import { isStandaloneTerminalId } from '../shared/terminal'
import { t } from '../shared/i18n'
import { isLoopbackHostname, normalizeDirectIPTeamHubURL, normalizeTailscaleServeTeamHubURL } from '../shared/team-hub-url'
import { agentFileBelongsToSession, isolateSessionEvent } from '../shared/session-files'
import { collectChatOutputs, type ChatOutputsSummary } from '../shared/chat-outputs'
import { buildWorkspaceMediaURL, isValidMediaIdentifier } from '../shared/media-url'
import {
  CACHED_TIMELINE_MAX_RAW_EVENT_LIMIT,
  CacheNamespaceCollisionError,
  LocalCache,
  TIMELINE_PAGING_SCHEMA_VERSION
} from './persistence'
import {
  AgentServerClient,
  isSessionNotFoundServerError,
  normalizePinnedItemForSync,
  ServerError,
  TeamHubBootstrapTransportError,
  type TeamHubHostRoleResponse,
  type ServerUpdateTarget,
  type SessionPageOptions,
  type TerminalConnection
} from './server-client'
import { PinSyncCoordinator, type PinSyncContext } from './pin-sync'
import { PORT_TUNNEL_MAX_BRIDGES_PER_TUNNEL, PORT_TUNNEL_SSH_PORT, PortTunnelManager } from './port-tunnel-manager'
import { BrowserProxy } from './browser-proxy'
import { BROWSER_PARTITION_PREFIX, configureBrowserTabPermissions } from './webview-guards'
import { FileUploadGrantRegistry } from './file-upload-grants'
import { SettingsStore, type CheckedMirrorHub, type ServerProfileRuntimeState } from './settings'
import { appLog } from './logger'
import { readFileWithRetry } from './file-read-retry'
import { hubRemoteId, hubRemoteProfileOrder, hubRemotesKey, isHubRemoteUrl, localHubConfigDirs, localHubPairingUrl, planHubRemoteProfiles, readLocalHubToken, startLocalServerAgent } from './local-hub'
import { hubSshAliasHost, removeSshHost, writeSshHost } from './ssh-hosts'
import { openInZed as launchZed, readZedWorkspaceFolders } from './open-in-zed'
import { sshHostAlias, type OpenInZedRequest } from '../shared/ssh-host-alias'
import { clearStorageError, localStorageWasFull, observeStorageErrors, reportStorageError } from './storage-health'
import { SubagentEventProjector } from './subagent-projection'
import { DIRECT_WARMING_PACE, REMOTE_WARMING_PACE, nextWarmingPause, warmChatOrder, warmingBucketLevel, warmingBudgetWaitMs, type WarmingPace } from './chat-warming'
import { mergeTimelineSearchResults } from './search'
import type { TeamHubConfigureServerRoleInput, TeamHubDiscovery, TeamHubScope, TeamHubServerScope } from '../shared/team-hub'
import type { TeamHubBootstrapProof, TeamHubBootstrapProofInput } from './team-hub-service'
import type {
  SecurePeerActivateInput,
  SecurePeerApproveInput,
  SecurePeerConfigureHostInput,
  SecurePeerControlStatus,
  SecurePeerDeactivateInput,
  SecurePeerForgetConnectionInput,
  SecurePeerUpdateEndpointInput,
  SecurePeerJoinInput,
  SecurePeerPairing,
  SecurePeerPublishRouteInput,
  SecurePeerProfileScope,
  SecurePeerRejectInput,
  SecurePeerRevokeRouteInput,
  SecurePeerRevokeInput
} from '../shared/secure-peer'
import {
  normalizeSecurePeerJoinTarget,
  normalizeSecurePeerEndpoint,
  normalizeSecurePeerIPv4,
  normalizeSecurePeerPort,
  normalizeSecurePeerScopes,
  securePeerProfileScope
} from '../shared/secure-peer'
import {
  automaticPairingCompletionAvailable,
  securePeerEndpointUpdateAvailable,
  parseSecurePeerControlStatus,
  parseSecurePeerHostPeerRevocation,
  parseSecurePeerHostPeers,
  parseSecurePeerPairing
} from './secure-peer-contract'

/** A server's answer (409) to a CLI update while it runs another: it runs one at a time (server/remote_servers.py). */
const CLI_UPDATE_RUNNING = 'A CLI update is already running on this server.'
/** How long Update & redeploy all keeps asking a server that answers so: the server stops a CLI itself after 10 minutes. */
const CLI_UPDATE_RUNNING_WAIT_MS = 11 * 60_000
const CLI_UPDATE_RUNNING_RETRY_MS = 5_000
/**
 * How long a hub that does not answer is asked again: for a job's poll, and for the question which job it runs.
 * A hub that restarts for its Update & redeploy all goes on with the job when it is ready within 300 s of the
 * request (UPDATE_ALL_READY_SECONDS in server/remote_servers.py). This window begins with the first request that
 * got no answer, at the earliest 5 s after that request, so it covers every job the hub goes on with.
 */
const HUB_NO_ANSWER_MS = 300_000
const INITIAL_SEMANTIC_ITEM_LIMIT = 48
const DELTA_EVENT_LIMIT = 480
// Maximum known sequence lag (and unsuppressed live-event budget while HTTP reconcile is in flight)
// for racing a cached timeline WebSocket against HTTP. Larger gaps wait for the one-shot HTTP
// delta/tail so historical tool calls never visibly tick upward frame by frame.
const PARALLEL_STREAM_MAX_KNOWN_LAG = 8
const HISTORY_PAGE_SEMANTIC_ITEM_LIMIT = 120
const LEGACY_TIMELINE_EVENT_LIMIT = 480
const LEGACY_BOUNDARY_BACKFILL_EVENT_LIMIT = 1_000
const LEGACY_BOUNDARY_BACKFILL_MAX_PAGES = 4
const HISTORY_AROUND_EVENT_LIMIT = 1_200
// History older than the live tail only changes through a rewind, so pages of it are kept in memory:
// a saved reading position revisited after a server switch, or scrolling back over a window just
// read, costs no request. One 600-item page of a tool-heavy chat is about 1 MB; 24 pages hold a
// dozen return visits.
const HISTORICAL_PAGE_CACHE_ENTRIES = 24
const RUN_TERMINAL_EVENT_TYPES = new Set(['turn_finished', 'turn_stopped', 'turn_aborted', 'history_imported'])

function isAgentRouteRevisionConflict(error: unknown): boolean {
  if (!(error instanceof ServerError) || error.status !== 409) return false
  if (error.detail === 'route revision conflict') return true
  if (!error.detail || typeof error.detail !== 'object' || Array.isArray(error.detail)) return false
  return (error.detail as { code?: unknown }).code === 'route_revision_conflict'
}
const TRACE_DETAIL_EVENT_LIMIT = 240
const FILE_PAGE_LIMIT = 60
const MAX_AGENT_TEXT_PREVIEW_BYTES = 2 * 1024 * 1024
const AGENT_TEXT_FILE_TIMEOUT_MS = 30_000
// A save's body arrives in many chunks per second; the windows get its progress at most this often.
const SAVE_PROGRESS_INTERVAL_MS = 250
const WORKSPACE_PREVIEW_PROBE_TIMEOUT_MS = 30_000
const RUNTIME_CATALOG_CACHE_KEY = 'runtimeCatalog:v1'
// The revision of the shared folder order (folder_order_v1) the `folderOrder` preference holds; absent while
// that preference holds this device's own order.
const FOLDER_ORDER_REVISION_KEY = 'folderOrderRevision'
const SERVER_VERSION_CACHE_KEY = 'serverVersion:v1'
const SEMANTIC_TIMELINE_CAPABILITY_CACHE_KEY = 'semanticTimelineCapability:v1'
const RUNTIME_CATALOG_RETRY_MS = 30_000
const RUNTIME_CATALOG_REFRESH_MS = 15 * 60_000
const EVENT_CACHE_FLUSH_MS = 50
const SUBAGENT_POLL_INTERVAL_MS = 5_000
// Live events carry foreground chat changes. This is only a reconciliation
// sweep, so do not parse and publish every session in a large workspace every
// five seconds or treat a normal typing pause as idle time.
const BACKGROUND_REFRESH_INTERVAL_MS = 30_000
const FOREGROUND_INTERACTION_QUIET_MS = 3_000
// Warming (warmingStep) starts this long after a chat list poll, so a chat the app restores or reconnects after the
// same poll is read first.
const WARMING_START_MS = 3_000
// A chat just brought up to the server's newest row waits this long before it is read again, so a chat whose turn
// keeps running is caught up twice a minute, not on every new row, and the other chats get their turn.
const WARMING_CHAT_COOLDOWN_MS = 30_000
const INACTIVE_PROFILE_HEALTH_INTERVAL_MS = 30_000
const INACTIVE_PROFILE_HEALTH_TIMEOUT_MS = 5_000
// A hub remote answers through the hub's ssh relay; one request measured 3-8 s over a Sky-proxied link.
const INACTIVE_HUB_REMOTE_HEALTH_TIMEOUT_MS = 20_000
const INACTIVE_PROFILE_HEALTH_MAX_CONCURRENCY = 2
const INACTIVE_PROFILE_HEALTH_FRESH_MS = 75_000
const MAX_REMEMBERED_EMERGENCY_ALERT_IDS = 4_096
const MAX_PENDING_NOTIFICATION_ROUTES = 32
const MAX_DECIDED_TURN_ENDS = 200
const REMOTE_AGENT_ROUTE_UNAVAILABLE = 'Remote agent routes cannot be used from @Chat. Use @@ Team Network Inbox for cross-server messages.'
const SERVER_RESTART_RECONNECT_TIMEOUT_MS = 45_000
const SERVER_RESTART_POLL_DELAY_MS = 500
const SERVER_RESTART_HEALTH_TIMEOUT_MS = 3_000
const MAX_TIMELINE_SUBSCRIPTIONS = 2
const TRACE_DETAIL_EVENT_TYPES = new Set([
  'reasoning_summary',
  'reasoning_text',
  'tool_started',
  'tool_finished',
  'code_diff'
])

function assertLocalAgentChatReferences(references: readonly ChatReference[] | undefined): void {
  if (references?.some(reference => reference.target_kind === 'secure_peer')) {
    throw new Error(REMOTE_AGENT_ROUTE_UNAVAILABLE)
  }
}

const SEARCH_BACKFILL_BATCH_SIZE = 25
const SEARCH_BACKFILL_BATCH_DELAY_MS = 350
const JOB_REFRESH_EVENT_TYPES = new Set(['job_created', 'job_updated', 'job_deleted', 'turn_finished'])
const MAX_CLIPBOARD_IMAGE_BYTES = 32 * 1024 * 1024
const MAX_TEXT_ATTACHMENT_BYTES = 2 * 1024 * 1024
const MAX_CLIPBOARD_IMAGE_NAME_BYTES = 255
const STALE_CLIPBOARD_DIRECTORY_AGE_MS = 24 * 60 * 60_000
const CLIPBOARD_IMAGE_EXTENSIONS = new Map([
  ['image/png', 'png'],
  ['image/jpeg', 'jpg'],
  ['image/gif', 'gif'],
  ['image/webp', 'webp'],
  ['image/avif', 'avif'],
  ['image/bmp', 'bmp'],
  ['image/tiff', 'tiff']
])
const QUEUE_CACHE_EVENT_TYPES = new Set([
  'turn_queued', 'turn_unqueued', 'turn_started', 'turn_queue_run_now', 'turn_queue_updated',
  'turn_queue_paused', 'turn_queue_delivery_fenced'
])

function persistableSubagentSnapshotEvents(snapshot: SubagentSnapshot, sessionId: string): {
  events: Event[]
  dropped: number
} {
  const candidates: unknown[] = Array.isArray(snapshot.subagents) ? snapshot.subagents : []
  if (snapshot.session_id !== sessionId) return { events: [], dropped: candidates.length }
  const events = candidates.filter((candidate): candidate is Event => {
    if (!candidate || typeof candidate !== 'object' || Array.isArray(candidate)) return false
    const event = candidate as Partial<Event>
    return typeof event.id === 'string'
      && event.id.trim().length > 0
      && typeof event.seq === 'number'
      && Number.isSafeInteger(event.seq)
      && event.seq > 0
      && event.session_id === sessionId
      && event.type === 'subagent_state'
  })
  return { events, dropped: candidates.length - events.length }
}

interface ConnectionScope {
  readonly profileId: string
  readonly generation: number
  readonly serverUrl: string
  namespace: string
  readonly client: AgentServerClient
}

interface InactiveEmergencyStream {
  readonly client: AgentServerClient
  readonly stop: () => void
  readonly revision: number
  readonly serverIdentity: string
  readonly namespace: string
  readonly seenAlertIds: Set<string>
}

interface PendingEventBatch {
  readonly scope: ConnectionScope
  readonly sessionId: string
  readonly events: Event[]
}

interface TimelineSubscription {
  readonly lease: number
  stop: (() => void) | null
  connected: boolean
  initializing: boolean
}

interface StagedClipboardFile {
  readonly path: string
  readonly cleanupDir?: string
  activeUses: number
  cleanupRequested: boolean
}

interface SemanticTimelineCapability {
  serverVersion: string | null
  supported: boolean
}

export interface AppServiceOptions {
  /** Reconcile authorized updates on existing health observations, without another polling loop. */
  onServerReachable?: (profileId: string, health: Health) => void
  onServerUnavailable?: (profileId: string) => void
  /** Test seam only. Production remains disabled until full-path acceptance. */
  mailHintsEnabled?: boolean
  settings?: SettingsStore
  cache?: LocalCache
  clientFactory?: (serverUrl: string, accessToken: string) => AgentServerClient
  /** Test seam; production waits 45 seconds for a new server boot. */
  serverRestartReconnectTimeoutMs?: number
  /** Test seam; production probes twice per second while reconnecting. */
  serverRestartPollDelayMs?: number
  /** Test seam; each reconnect health probe remains independently bounded. */
  serverRestartHealthTimeoutMs?: number
  /** Test seam for loopback-only remote port forwarding. */
  portTunnelManager?: PortTunnelManager
  /** Remove profile-scoped Teamspace state before its parent server profile is deleted. */
  removeTeamHubProfile?: (profileId: string) => Promise<void | { rollback(): void; cleanupWarning?: string }>
  /** Test seam for main-owned native file capabilities. */
  fileUploadGrants?: FileUploadGrantRegistry
  /** Test seam for private clipboard staging/scavenging. */
  clipboardTempRoot?: string
  /** macOS completion banners; injected so tests observe the banner path without real windows. */
  notificationPopups?: NotificationPopupController
  /** Test seam; production keeps it in the user data directory. */
  canvasCache?: CanvasCache
}

/** Bundles and scripts that macOS would run, not merely open, when handed to openPath. */
const LAUNCHING_PATH_RE = /\.(?:app|command|tool|terminal|workflow|action|pkg|mpkg|jar|py|sh|zsh|bash|pl|rb)$/i

export class AppService {
  readonly settings: SettingsStore
  readonly cache: LocalCache
  private readonly canvasCache: CanvasCache
  client: AgentServerClient

  private serverId: string
  private activeProfileId: string
  private profileGeneration = 1
  private profileSelectionIntent = 0
  /** Switches in flight; a hub remote's automatic identity reset waits for them instead of superseding one. */
  private profileSwitchesInFlight = 0
  private shutdownEpoch = 0
  private validatedGeneration: number | null = null
  private scope: ConnectionScope
  private readonly sideQuestions = new SideQuestionRequests()
  private readonly clientFactory: (serverUrl: string, accessToken: string) => AgentServerClient
  private readonly serverRestartReconnectTimeoutMs: number
  private readonly serverRestartPollDelayMs: number
  private readonly serverRestartHealthTimeoutMs: number
  private profileRuntime = new Map<string, ServerProfileRuntimeState>()
  private profileHealthProbeInFlight = new Map<string, Promise<void>>()
  private profileHealthProbeClients = new Map<string, AgentServerClient>()
  private profileHealthAccessTokens = new Map<string, { revision: number; token: string }>()
  private profileHealthProbeRevision = new Map<string, number>()
  private inactiveEmergencyStreams = new Map<string, InactiveEmergencyStream>()
  private profileHealthSweepInFlight: Promise<void> | null = null
  private profileHealthSweepRescanRequested = false
  private profileHealthSweepEpoch = 0
  private profileHealthPollTimer: NodeJS.Timeout | null = null
  private profileRemovals = new Map<string, Promise<boolean>>()
  private profileAuthorityOperations = new Map<string, Promise<void>>()
  /** The hub deploy this client is currently polling, if any; lets Cancel reach both the poll loop and the server-side job. */
  private remoteDeploy: { client: AgentServerClient; jobId: string; cancelled: boolean } | null = null
  /** The one poll loop of `followRunningHubJob`, however often Settings → Servers opens while the hub's job runs. */
  private hubJobFollow: {
    listeners: Set<(value: ServerSetupProgress) => void>
    /** What a caller that joins gets first: the latest line about no single server, and each row's latest line or result. */
    latest: ServerSetupProgress | null
    rows: Map<string, ServerSetupProgress>
    result: Promise<{ failures: string | null } | null>
  } | null = null
  /** The renderer disables the button during a run, but another window, or this one after a reload, does not. */
  private updatingAll = false
  /** The hub's job of this app's own Update & redeploy all, on a hub that runs it as one job: a server list opened again follows it. */
  private updatingAllJobId: string | null = null
  /** Same reason as `updatingAll`: a second `kickstart -k` would stop the server the first one started. */
  private restartingHub = false
  private pendingProfileAuthorityNamespaces = new Map<string, string[]>()
  private windows = new Set<BrowserWindow>()
  private focusedSessionId: string | null = null
  private seenEmergencyAlertIds = new Set<string>()
  private notifiedEmergencyAlertIds = new Set<string>()
  /** `${sessionId}:${seq}` of turn ends already decided; the streamed terminal and the polled summary carry the same seq. */
  private decidedTurnEnds = new Set<string>()
  /** latest_agent_event_seq per chat from the previous sessions poll; null until the first poll of a scope. */
  private polledAgentSeq: Map<string, number> | null = null
  /** Newest latest_agent_event_at (server clock, ms) the previous poll had seen. */
  private polledAgentWatermark = 0
  private timelineSubscriptions = new Map<string, TimelineSubscription>()
  private emergencyStreamStop: (() => void) | null = null
  private emergencyStreamGeneration: number | null = null
  private emergencyStreamServerIdentity: string | null = null
  private sessionSummaryStreamStop: (() => void) | null = null
  private sessionSummaryStreamGeneration: number | null = null
  private sessionSummaryStreamServerIdentity: string | null = null
  // A list fetched before a live add/delete may evict a new chat's entire cached history.
  private sessionMembershipRevision = 0
  private pendingSummaryDeltas = new Map<string, Session>()
  private pendingSummaryFlushTimer: ReturnType<typeof setTimeout> | null = null
  private groupChatStreamStop: (() => void) | null = null
  private groupChatStreamClient: AgentServerClient | null = null
  private groupChatStreamGroupId: string | null = null
  private groupChatStreamGeneration: number | null = null
  private groupChatStreamLastSeq = 0
  private rendererReadyWindows = new WeakSet<BrowserWindow>()
  private rendererGrantEpochs = new Map<number, number>()
  private rendererFileOperations = new Map<number, Set<AbortController>>()
  private stagedClipboardFiles = new Map<string, StagedClipboardFile>()
  private clipboardStagingDirectory: string | null = null
  private clipboardStagingScavenged = false
  private pendingNotificationRoutes: ProfileNotificationRoute[] = []
  private timelineLeaseSequence = 0
  private timelineReconcileInFlight = new Set<string>()
  private subagentSnapshotInFlight = new Map<string, Promise<{ snapshot: SubagentSnapshot | null; seq: number }>>()
  private subagentSnapshotSeq = new Map<string, number>()
  private subagentSnapshotAppliedSeq = new Map<string, number>()
  private subagentPollTimers = new Map<string, ReturnType<typeof setInterval>>()
  private healthFailureCount = 0
  private readonly activityHealth = new ActivityHealthProjection()
  private readonly healthActivityRequests = new WeakMap<Health, ActivityHealthRequest>()
  private readonly adoptedHealthSnapshots = new WeakMap<Health, Health>()
  private pendingEventCache = new Map<string, PendingEventBatch>()
  private eventCacheTimer: NodeJS.Timeout | null = null
  private pollTimer: NodeJS.Timeout | null = null
  private deferredBackgroundRefreshTimer: NodeJS.Timeout | null = null
  private deferredBackgroundRefresh: ConnectionScope | null = null
  private lastForegroundInteractionAt = Number.NEGATIVE_INFINITY
  /** Cold opens, older pages, history seeks (timelineAround) and sends in flight (whileUserWaits); warming sends nothing meanwhile. */
  private userRequestsInFlight = 0
  private warmingTimer: NodeJS.Timeout | null = null
  private warmingRunning = false
  /** Warming's pause and byte budget (chat-warming.ts), for the connection generation they belong to. */
  private warming = { generation: -1, pauseMs: 0, budget: { level: 0, at: 0 } }
  /** What warming knows per `namespace\nchat`. */
  private warmedChats = new Map<string, {
    /** When a read last reached the server's newest row; the chat then waits WARMING_CHAT_COOLDOWN_MS. */
    caughtUpAt: number
    /** The list's latest_event_seq when a read failed or brought no rows; skipped until the list shows another. */
    stalledAtSeq: number | null
  }>()
  private backgroundApplyQuietWaiters = new Map<number, Set<(apply: boolean) => void>>()
  private foregroundSensitiveRefreshes = new Set<number>()
  private foregroundApplyBypassGenerations = new Set<number>()
  private searchBackfillTimer: NodeJS.Timeout | null = null
  private health: Health | null = null
  private readonly onServerReachable?: AppServiceOptions['onServerReachable']
  private readonly onServerUnavailable?: AppServiceOptions['onServerUnavailable']
  private readonly notificationPopups: NotificationPopupController | null
  private sessions: Session[] = []
  private jobs: Job[] = []
  private runtimeCatalog: RuntimeCatalog | null = null
  private runtimeRefreshInFlight = new Map<number, { task: Promise<void>; forceProbe: boolean; handoff: boolean }>()
  private runtimeRefreshNextAt = 0
  /** Last server process we fetched a runtime catalog from. A different
   * instance means the server was restarted or upgraded, so its CLI versions
   * and model list can have changed and the cached catalog is stale. */
  private runtimeCatalogInstanceId: string | null = null
  /** Set when the server instance changed, so the next refresh re-probes the
   * CLIs instead of trusting the server's own cached diagnostics. */
  private runtimeInstanceProbePending = false
  private refreshInFlight = new Map<number, Promise<void>>()
  private readStateMutations = new Map<string, Promise<void>>()
  private lastSyncState = ''
  private lastProfilesPayload = ''
  private lastConnectionPayload = ''
  private filesRefreshInFlight = new Set<string>()
  private filesRefreshedAt = new Map<string, number>()
  private fileDownloads = new Map<string, Promise<string>>()
  private codexThreadLoads = new Map<string, Promise<CodexRuntimeSnapshot>>()
  private timelineIndexes = new Map<string, TimelineIndex>()
  // Insertion order is recency: a hit re-inserts, eviction drops from the front.
  private historicalPages = new Map<string, TimelinePage>()
  private terminalConnections = new Map<string, TerminalConnection>()
  private terminalLeases = new Map<string, number>()
  private pendingTerminalInputs = new Map<string, {
    profileId: string
    profileGeneration: number
    lease: number
    writes: string[]
    pendingBytes: number
    overflowed: boolean
    resize?: { columns: number; rows: number }
  }>()
  private readonly portTunnels: PortTunnelManager
  /**
   * Tunnels to remote sshds for Zed, apart from the chats' tunnels: Zed's connection must survive a
   * profile switch and the chat's archive, so these close only with the app, and one tunnel per
   * server (its key) serves every chat opened there.
   */
  private readonly zedTunnels = new PortTunnelManager()
  /** Per server, the chat a Zed tunnel's connections name and the client they use; replaced on every Open in Zed. */
  private readonly zedTunnelTargets = new Map<string, { sessionId: string; client: AgentServerClient }>()
  private readonly zedTunnelClients = new Map<string, Set<AgentServerClient>>()
  private readonly browserProxies = new Map<string, { proxy: BrowserProxy; partition: string; ready: Promise<string> }>()
  private readonly preparedBrowserPartitions = new Set<string>()
  private browserProxySuspended = false
  private readonly openedBrowserPartitions = new Set<string>()
  private readonly removeTeamHubProfile: (profileId: string) => Promise<void | { rollback(): void; cleanupWarning?: string }>
  private readonly fileUploadGrants: FileUploadGrantRegistry
  private readonly clipboardTempRoot: string
  private subagentProjector = new SubagentEventProjector()
  private readonly pinSync: PinSyncCoordinator
  private readonly mailHints: TeamMailHintController
  private running = false
  private clientAvailable = true
  private profileTransitionWarning: string | null = null
  private profileResetPending: {
    profileId: string
    generation: number
    retiredNamespaces: string[]
  } | null = null

  constructor(options: AppServiceOptions = {}) {
    appLog('startup', 'loading settings')
    this.settings = options.settings ?? new SettingsStore()
    appLog('startup', 'settings loaded')
    appLog('startup', 'opening local cache')
    this.cache = options.cache ?? new LocalCache()
    this.canvasCache = options.canvasCache ?? new CanvasCache(join(app.getPath('userData'), 'canvas-cache'))
    this.mailHints = new TeamMailHintController(options.mailHintsEnabled ?? TEAM_MAIL_HINTS_ENABLED, this.cache,
      projection => this.emit('team:mail-hints', projection))
    this.pinSync = new PinSyncCoordinator(this.cache)
    this.portTunnels = options.portTunnelManager ?? new PortTunnelManager()
    this.removeTeamHubProfile = options.removeTeamHubProfile ?? (async () => undefined)
    this.fileUploadGrants = options.fileUploadGrants ?? new FileUploadGrantRegistry()
    this.clipboardTempRoot = options.clipboardTempRoot ?? app.getPath('temp')
    this.notificationPopups = options.notificationPopups ?? null
    this.portTunnels.setChangeListener?.(ports => this.emitForwardedPorts(ports))
    appLog('startup', 'local cache ready')
    this.clientFactory = options.clientFactory ?? ((serverUrl, accessToken) => new AgentServerClient(serverUrl, accessToken))
    this.onServerReachable = options.onServerReachable
    this.onServerUnavailable = options.onServerUnavailable
    this.serverRestartReconnectTimeoutMs = options.serverRestartReconnectTimeoutMs ?? SERVER_RESTART_RECONNECT_TIMEOUT_MS
    this.serverRestartPollDelayMs = options.serverRestartPollDelayMs ?? SERVER_RESTART_POLL_DELAY_MS
    this.serverRestartHealthTimeoutMs = options.serverRestartHealthTimeoutMs ?? SERVER_RESTART_HEALTH_TIMEOUT_MS
    for (const profile of this.settings.listProfiles()) {
      const retiredNamespaces = this.settings.retiredServerNamespaces(profile.id)
      if (retiredNamespaces.length) this.pendingProfileAuthorityNamespaces.set(profile.id, retiredNamespaces)
      if (!this.pendingProfileAuthorityNamespaces.has(profile.id)) this.reconcileStoredProfileCache(profile)
    }
    const active = this.settings.getActiveProfile()
    this.activeProfileId = active.id
    this.serverId = profileNamespace(active)
    const activeServerUrl = this.settings.serverUrl(active.id)
    this.client = this.clientFactory(activeServerUrl, this.settings.accessToken(active.id))
    this.scope = {
      profileId: active.id,
      generation: this.profileGeneration,
      serverUrl: activeServerUrl,
      namespace: this.serverId,
      client: this.client
    }
    const activeRetiredNamespaces = this.pendingProfileAuthorityNamespaces.get(active.id)
    if (activeRetiredNamespaces?.length) {
      this.profileResetPending = {
        profileId: active.id,
        generation: this.profileGeneration,
        retiredNamespaces: activeRetiredNamespaces
      }
      this.sessions = []
      this.jobs = []
      this.runtimeCatalog = null
      this.health = null
      this.focusedSessionId = null
    } else {
      this.loadScopeCache(this.scope)
    }
    this.setProfileRuntime(active.id, { connectionState: 'cached', lastConnectionCheckedAt: null })
    appLog('startup', 'server client ready', { profileId: active.id, generation: this.profileGeneration, serverId: this.serverId })
  }

  addWindow(window: BrowserWindow): void {
    this.windows.add(window)
    const stopStorageObserver = observeStorageErrors(() => {
      if (!window.isDestroyed() && !window.webContents.isDestroyed()) window.webContents.send('app:storage', { full: true })
    })
    const rendererId = window.webContents.id
    if (Number.isSafeInteger(rendererId) && rendererId > 0) {
      this.rendererGrantEpochs.set(rendererId, (this.rendererGrantEpochs.get(rendererId) ?? 0) + 1)
    }
    if (typeof window.webContents?.on === 'function') {
      window.webContents.on('before-input-event', (_event, input) => {
        if (input.type === 'rawKeyDown' || input.type === 'keyDown' || input.type === 'char') {
          this.noteForegroundInteraction()
        }
      })
      window.webContents.on('before-mouse-event', (_event, input) => {
        if (input.type === 'mouseDown' || input.type === 'mouseWheel') {
          this.noteForegroundInteraction()
        }
      })
      // Only a committed new main document replaces the page that holds file grants and
      // completed the readiness handshake: iframe loads (Canvas, previews) fire
      // did-start-loading, and blocked navigations still fire did-start-navigation.
      window.webContents.on('did-navigate', () => {
        this.rendererReadyWindows.delete(window)
        this.invalidateRendererFileGrants(rendererId, false)
        this.disconnectAllTerminalsSafely()
      })
      window.webContents.on('render-process-gone', () => {
        this.rendererReadyWindows.delete(window)
        this.invalidateRendererFileGrants(rendererId, false)
        this.disconnectAllTerminalsSafely()
      })
      window.webContents.on('destroyed', () => this.invalidateRendererFileGrants(rendererId, true))
    }
    window.on('closed', () => {
      stopStorageObserver()
      this.windows.delete(window)
      this.rendererReadyWindows.delete(window)
      this.invalidateRendererFileGrants(rendererId, true)
      if (this.windows.size === 0) this.disconnectAllTerminalsSafely()
    })
  }

  retryLocalStorage(): void {
    this.settings.retryStorageWrites()
    this.cache.retryStorageWrites()
    clearStorageError()
  }

  rendererReadyForNotificationRoutes(window: BrowserWindow | null): boolean {
    if (
      !window
      || window.isDestroyed()
      || window.webContents.isDestroyed()
      || window.webContents.isLoadingMainFrame()
    ) return false
    this.rendererReadyWindows.add(window)
    const pending = this.pendingNotificationRoutes
    this.pendingNotificationRoutes = []
    for (const route of pending) {
      if (this.notificationRouteIsCurrent(route)) {
        window.webContents.send('native:notification', route)
      }
    }
    return true
  }

  focusMainWindow(): BrowserWindow | null {
    const window = [...this.windows].find(candidate => !candidate.isDestroyed()) ?? null
    if (!window) return null
    if (window.isMinimized()) window.restore()
    window.show()
    window.focus()
    return window
  }

  start(): void {
    if (this.running) return
    if (!this.clientAvailable) this.activateProfile(this.activeProfileId, false, true)
    this.running = true
    void this.runBackgroundRefresh(this.captureScope())
    void this.refreshInactiveProfileHealth()
    this.pollTimer = setInterval(
      () => this.scheduleBackgroundRefresh(this.captureScope()),
      BACKGROUND_REFRESH_INTERVAL_MS
    )
    // Half a period out of phase with pollTimer: on a slow proxied link the
    // health/sessions/jobs requests and the inactive probes must not share one tick.
    this.profileHealthPollTimer = setTimeout(() => {
      this.profileHealthPollTimer = setInterval(() => void this.refreshInactiveProfileHealth(), INACTIVE_PROFILE_HEALTH_INTERVAL_MS)
      void this.refreshInactiveProfileHealth()
    }, INACTIVE_PROFILE_HEALTH_INTERVAL_MS / 2)
    this.scheduleSearchBackfill(1_000)
  }

  stop(): void {
    this.sideQuestions.cancelAll()
    this.profileSelectionIntent += 1
    this.shutdownEpoch += 1
    this.running = false
    this.cancelBackgroundApplyQuietWaiters()
    const stoppedScope = this.clientAvailable ? this.captureScope() : null
    if (stoppedScope) {
      this.profileGeneration += 1
      this.validatedGeneration = null
      this.scope = {
        profileId: stoppedScope.profileId,
        generation: this.profileGeneration,
        serverUrl: stoppedScope.serverUrl,
        namespace: stoppedScope.namespace,
        client: stoppedScope.client
      }
      this.clientAvailable = false
    }
    let cleanupError: unknown
    const cleanup = (operation: () => void): void => {
      cleanupError = attemptCleanup(cleanupError, operation)
    }
    if (this.pollTimer) clearInterval(this.pollTimer)
    if (this.deferredBackgroundRefreshTimer) clearTimeout(this.deferredBackgroundRefreshTimer)
    if (this.profileHealthPollTimer) clearInterval(this.profileHealthPollTimer)
    if (this.searchBackfillTimer) clearTimeout(this.searchBackfillTimer)
    if (this.warmingTimer) clearTimeout(this.warmingTimer)
    this.pollTimer = null
    this.warmingTimer = null
    this.deferredBackgroundRefreshTimer = null
    this.deferredBackgroundRefresh = null
    this.lastForegroundInteractionAt = Number.NEGATIVE_INFINITY
    this.profileHealthPollTimer = null
    this.searchBackfillTimer = null
    cleanup(() => this.closeAllTimelineSubscriptions())
    cleanup(() => this.stopEmergencyStream())
    cleanup(() => this.stopSessionSummaryStream())
    cleanup(() => this.stopGroupChatStream())
    cleanup(() => this.mailHints.retire())
    this.pendingNotificationRoutes = []
    this.rendererReadyWindows = new WeakSet<BrowserWindow>()
    cleanup(() => this.abortAllRendererFileOperations())
    this.rendererGrantEpochs.clear()
    cleanup(() => this.disconnectAllTerminals())
    this.terminalLeases.clear()
    cleanup(() => this.portTunnels.disposeAll())
    cleanup(() => this.disposeAllZedTunnels())
    cleanup(() => this.disposeBrowserProxies())
    cleanup(() => this.notificationPopups?.dispose())
    cleanup(() => this.fileUploadGrants.clear())
    cleanup(() => this.removeClipboardStagingDirectory())
    cleanup(() => this.flushEventCache())
    this.refreshInFlight.clear()
    this.runtimeRefreshInFlight.clear()
    this.subagentSnapshotInFlight.clear()
    this.subagentSnapshotSeq.clear()
    this.subagentSnapshotAppliedSeq.clear()
    cleanup(() => this.invalidateAllProfileHealthProbes())
    cleanup(() => this.stopAllInactiveEmergencyStreams())
    this.profileHealthAccessTokens.clear()
    if (stoppedScope) cleanup(() => stoppedScope.client.dispose())
    if (cleanupError) {
      appLog('shutdown', 'application service stopped with a cleanup error', {
        profileId: stoppedScope?.profileId ?? this.activeProfileId,
        error: errorText(cleanupError)
      })
    }
  }

  async bootstrap(): Promise<ProfileBootstrapPayload> {
    let scope = this.captureScope()
    const pending = this.pendingProfileAuthorityNamespaces.get(scope.profileId)
    if (pending?.length) {
      await this.withProfileAuthorityOperation(scope.profileId, async () => {
        const cleanupError = await this.cleanupRetiredProfileAuthority(scope.profileId, pending)
        this.assertCurrentScope(scope)
        if (cleanupError) {
          this.recordProfileTransitionWarning(
            `Some retired local server data still needs cleanup: ${cleanupError}`
          )
        } else if (this.profileResetIsPending(scope)) {
          this.profileResetPending = null
        }
      })
      scope = this.captureScope()
    }
    appLog('bootstrap', 'cache bootstrap started', { profileId: scope.profileId, generation: scope.generation, serverId: scope.namespace })
    const payload = this.loadCachedBootstrap(scope)
    appLog('bootstrap', 'cache bootstrap finished', { sessions: payload.sessions.length, jobs: payload.jobs.length })
    return payload
  }

  listServers(): PublicServerProfile[] {
    void this.refreshInactiveProfileHealth()
    return this.publicProfiles()
  }

  getActiveServer(): PublicServerProfile {
    return this.settings.getActiveProfile(this.runtimeForProfile(this.activeProfileId))
  }

  /** Main-process-only scope used to fence Team Hub discovery and requests. */
  teamHubServerScope(): TeamHubServerScope {
    const scope = this.captureScope()
    const profile = this.settings.getProfileMetadata(scope.profileId)
    if (!profile) throw new Error(`Unknown server profile: ${scope.profileId}`)
    return {
      profileId: scope.profileId,
      profileGeneration: scope.generation,
      serverIdentity: profile.serverIdentity?.trim() || null,
      serverUrl: this.settings.serverUrl(scope.profileId),
      serverName: this.health && this.health.server_identity === profile.serverIdentity && typeof this.health.server_name === 'string'
        ? teamHubServerName(this.health.server_name)
        : profile.name
    }
  }

  /** Current authenticated hint realm, without discovery or credential reads. */
  currentMailHintScope(expected: TeamHubServerScope): MailHintScope | null {
    if (!sameTeamHubServerScope(this.teamHubServerScope(), expected)) return null
    return this.mailHints.currentScope()
  }

  acknowledgeMailHintPage(input: MailHintPageAcknowledgment) {
    let checked: MailHintPageAcknowledgment
    try { checked = parseMailHintPageAcknowledgment(input) } catch { return null }
    return this.mailHints.acknowledgePage(checked)
  }

  acknowledgeBulletinHintRefresh(input: unknown) {
    try { return this.mailHints.acknowledgeBulletinRefresh(parseBulletinHintRefresh(input)) }
    catch { return null }
  }

  /**
   * Synchronously project the latest capability from the authenticated health
   * cache. Team Hub uses this before every credential-bearing request so a
   * same-profile Hub replacement cannot receive a token minted by the old Hub.
   */
  currentTeamHubDiscovery(expected: TeamHubServerScope): TeamHubDiscovery | null {
    let scope: ConnectionScope
    try {
      scope = this.requireWorkspaceScope(expected)
    } catch {
      return null
    }
    if (!this.isValidatedScope(scope) || this.settings.serverUrl(scope.profileId) !== expected.serverUrl) return null
    const current = this.teamHubServerScope()
    if (!sameTeamHubServerScope(current, expected) || !current.serverIdentity) return null
    const health = this.health
    if (!health || health.server_identity !== current.serverIdentity) return null
    try {
      return parseTeamHubDiscovery(health.capabilities?.team_hub_v1, current.serverIdentity)
    } catch {
      return null
    }
  }

  /**
   * Read the authenticated capability already returned by this exact active
   * AgentsServer. The server access token remains encapsulated by its client.
   */
  async discoverTeamHub(expected: TeamHubServerScope): Promise<TeamHubDiscovery> {
    const scope = this.requireWorkspaceScope(expected)
    if (this.settings.serverUrl(scope.profileId) !== expected.serverUrl) throw staleProfileError()
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    const current = this.teamHubServerScope()
    if (!sameTeamHubServerScope(current, expected) || !current.serverIdentity) throw staleProfileError()
    const health = this.health
    if (!health || health.server_identity !== current.serverIdentity) throw staleProfileError()
    return parseTeamHubDiscovery(health.capabilities?.team_hub_v1, current.serverIdentity)
  }

  /** Configure the Team Network role on the exact AgentsServer that opened the confirmation UI. */
  async configureTeamHubServerRole(
    expected: SecurePeerProfileScope,
    input: TeamHubConfigureServerRoleInput
  ): Promise<TeamHubDiscovery> {
    const context = await this.securePeerControlContext(expected)
    if (input?.role !== 'host' && input?.role !== 'member') throw new Error('Select a Team Network server role.')
    const serverName = teamHubServerName(input.serverName)
    const initialCapability = requireTeamHubHostControlCapability(
      this.health?.capabilities?.team_hub_host_control_v1
    )
    const networkName = input.networkName === undefined ? undefined : teamHubServerName(input.networkName)
    if (input.renameOnly !== undefined) {
      if (input.renameOnly !== true || input.role !== 'host' || networkName !== undefined) {
        throw new Error('Rename must preserve the existing Host role and Team Network name.')
      }
      if (initialCapability.rename_existing_host !== true) {
        throw new Error('Update this AgentsServer to support safe Host renaming, then reconnect. No server settings were changed.')
      }
      if (initialCapability.enabled !== true) throw new Error('This server is no longer the Team Network Host. Refresh before renaming.')
    }
    if (networkName !== undefined && (input.role !== 'host' || initialCapability.server_bootstrap !== true)) {
      throw new Error('Update this AgentsServer to create a Team Network with its server identity.')
    }
    const roleAvailable = input.role === 'host'
      ? initialCapability.enabled || initialCapability.can_enable
      : !initialCapability.enabled || initialCapability.can_disable
    if (!initialCapability.available || !roleAvailable) {
      throw new Error(initialCapability.message || 'This AgentsServer cannot change its Team Network role.')
    }

    const requestId = randomUUID()
    const request = {
      request_id: requestId,
      expected_server_identity: context.expected.serverIdentity,
      expected_server_instance_id: context.serverInstanceId,
      confirmed: true as const,
      server_name: serverName,
      ...(input.renameOnly === true ? { require_existing_host: true as const } : {}),
      ...(networkName === undefined ? {} : { network_name: networkName })
    }
    const receipt = input.role === 'host'
      ? await context.scope.client.enableTeamHubHost(request)
      : await context.scope.client.disableTeamHubHost(request)
    this.requireSecurePeerControlContext(context)
    requireExactTeamHubServerRoleReceipt(receipt, {
      requestId,
      serverIdentity: context.expected.serverIdentity,
      serverInstanceId: context.serverInstanceId,
      serverName,
      role: input.role
    })
    if (input.renameOnly === true && !['rename', 'already_host'].includes(receipt.operation)) {
      throw new Error('AgentsServer did not confirm an existing Host rename.')
    }

    const health = await this.readActivityHealth(context.scope, () => context.scope.client.health())
    this.assertCurrentScope(context.scope)
    const current = this.teamHubServerScope()
    if (
      current.profileId !== context.expected.profileId
      || current.profileGeneration !== context.expected.profileGeneration
      || current.serverIdentity !== context.expected.serverIdentity
      || health.ok !== true
      || health.server_identity !== context.expected.serverIdentity
      || health.server_instance_id !== context.serverInstanceId
    ) throw staleProfileError()
    const enabledCapability = requireTeamHubHostControlCapability(
      health.capabilities?.team_hub_host_control_v1
    )
    if (!enabledCapability.available || enabledCapability.enabled !== (input.role === 'host')) {
      throw new Error(enabledCapability.message || 'AgentsServer did not apply the Team Network role.')
    }
    const discovery = parseTeamHubDiscovery(
      health.capabilities?.team_hub_v1,
      context.expected.serverIdentity
    )
    if (discovery.designatedHost !== (input.role === 'host')) {
      throw new Error('AgentsServer did not apply the requested Team Network role.')
    }
    this.adoptHealth(context.scope, health)
    return discovery
  }

  /**
   * Request a recipient/body-bound bootstrap proof through the authenticated
   * parent control plane. The core credential and returned proof stay in main.
   */
  async requestTeamHubBootstrapProof(
    expected: TeamHubServerScope,
    input: TeamHubBootstrapProofInput
  ): Promise<TeamHubBootstrapProof> {
    const scope = this.requireWorkspaceScope(expected)
    if (this.settings.serverUrl(scope.profileId) !== expected.serverUrl) throw staleProfileError()
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    const current = this.teamHubServerScope()
    if (!sameTeamHubServerScope(current, expected) || !current.serverIdentity) throw staleProfileError()
    const context = requireTeamHubBootstrapContext(this.health, current, input)
    const requestId = randomUUID()
    const request = {
      request_id: requestId,
      expected_server_identity: current.serverIdentity,
      expected_server_instance_id: context.serverInstanceId,
      expected_hub_id: context.discovery.hubIdentity!,
      expected_hub_url: context.discovery.hubUrl!,
      confirmed: true as const,
      ...(context.discovery.transport === 'direct_ip' ? {
        expected_transport: 'direct_ip' as const,
        unsafe_direct_ip_confirmed: true as const
      } : {}),
      recipient_email: context.recipientEmail,
      display_name: context.displayName,
      device_label: context.deviceLabel
    }
    const requestProof = () => scope.client.teamHubBootstrapProof(context.discovery.hubUrl!, request)
    let result: Awaited<ReturnType<AgentServerClient['teamHubBootstrapProof']>>
    try {
      result = await requestProof()
    } catch (error) {
      if (!(error instanceof TeamHubBootstrapTransportError)) throw error
      // The server may have committed a one-time grant before the connection
      // failed. Retry exactly once with the same UUID/body, and only after the
      // active profile and advertised target are fenced again.
      this.assertCurrentScope(scope)
      const retryScope = this.teamHubServerScope()
      if (!sameTeamHubServerScope(retryScope, expected) || !retryScope.serverIdentity) throw staleProfileError()
      const retryContext = requireTeamHubBootstrapContext(this.health, retryScope, input)
      if (
        retryContext.serverInstanceId !== context.serverInstanceId
        || !sameTeamHubDiscovery(retryContext.discovery, context.discovery)
      ) throw staleProfileError()
      result = await requestProof()
    }
    this.assertCurrentScope(scope)
    const after = this.teamHubServerScope()
    if (!sameTeamHubServerScope(after, expected) || !after.serverIdentity) throw staleProfileError()
    const currentContext = requireTeamHubBootstrapContext(this.health, after, input)
    if (
      currentContext.serverInstanceId !== context.serverInstanceId
      || !sameTeamHubDiscovery(currentContext.discovery, context.discovery)
    ) throw staleProfileError()
    requireExactTeamHubBootstrapGrant(result, {
      requestId,
      serverIdentity: current.serverIdentity,
      serverInstanceId: context.serverInstanceId,
      hubIdentity: context.discovery.hubIdentity!
    })
    return { requestId, proof: result.bootstrap_proof }
  }

  async securePeerStatus(expected: SecurePeerProfileScope): Promise<SecurePeerControlStatus> {
    const context = await this.securePeerControlContext(expected)
    const raw = await context.scope.client.securePeerStatus()
    this.requireSecurePeerControlContext(context)
    return {
      ...parseSecurePeerControlStatus(raw, context.expected, context.serverInstanceId),
      endpointUpdateAvailable: securePeerEndpointUpdateAvailable(this.health?.capabilities?.secure_peer_v1),
      automaticPairingCompletionAvailable: automaticPairingCompletionAvailable(this.health?.capabilities?.automatic_pairing_completion_v1)
    }
  }

  async securePeerHostPeers(
    expected: SecurePeerProfileScope,
    teamId: string
  ): Promise<SecurePeerPairing[]> {
    const context = await this.securePeerControlContext(expected)
    const team = boundedTeamHubControlField(teamId, 'team', 128)
    const raw = await context.scope.client.securePeerHostPeers({
      expected_server_identity: context.expected.serverIdentity,
      expected_server_instance_id: context.serverInstanceId,
      team_id: team
    })
    this.requireSecurePeerControlContext(context)
    const peers = parseSecurePeerHostPeers(raw)
    if (peers.some(peer => peer.direction !== 'incoming' || peer.teamId !== team)) {
      throw new Error('AgentsServer returned secure peers outside the requested team.')
    }
    return peers
  }

  async revokeSecurePeerHostPeer(
    expected: SecurePeerProfileScope,
    teamId: string,
    input: SecurePeerRevokeInput
  ): Promise<SecurePeerPairing> {
    const context = await this.securePeerControlContext(expected)
    const team = boundedTeamHubControlField(teamId, 'team', 128)
    const peerId = securePeerV4ID(input?.peerId, 'peer')
    const idempotencyKey = securePeerV4ID(input?.idempotencyKey, 'idempotency key')
    const certificateFingerprint = securePeerCertificateFingerprint(input?.expectedCertificateFingerprint)
    const raw = await context.scope.client.revokeSecurePeerHostPeer(peerId, {
      request_id: idempotencyKey,
      expected_server_identity: context.expected.serverIdentity,
      expected_server_instance_id: context.serverInstanceId,
      team_id: team,
      expected_certificate_fingerprint: certificateFingerprint,
      confirmed: true
    })
    this.requireSecurePeerControlContext(context)
    const peer = parseSecurePeerHostPeerRevocation(raw)
    if (
      peer.connectionId !== peerId
      || peer.direction !== 'incoming'
      || peer.teamId !== team
      || peer.status !== 'revoked'
      || peer.trustState !== 'revoked'
      || peer.transportState !== 'revoked'
      || peer.certificateFingerprint !== certificateFingerprint
    ) {
      throw new Error('AgentsServer returned a mismatched secure peer revocation receipt.')
    }
    return peer
  }

  async configureSecurePeerHost(
    expected: SecurePeerProfileScope,
    input: SecurePeerConfigureHostInput
  ): Promise<SecurePeerControlStatus> {
    const context = await this.securePeerControlContext(expected)
    if (!input || typeof input !== 'object') throw new Error('Secure host settings are required.')
    const enabled = input.enabled === true
    if (input.enabled !== true && input.enabled !== false) throw new Error('Secure host setting is invalid.')
    const advertisedHost = enabled ? normalizeSecurePeerIPv4(input.advertisedHost) : null
    const listenPort = normalizeSecurePeerPort(input.listenPort ?? 7851)
    const raw = await context.scope.client.configureSecurePeerHost({
      request_id: randomUUID(),
      expected_server_identity: context.expected.serverIdentity,
      expected_server_instance_id: context.serverInstanceId,
      enabled,
      advertised_host: advertisedHost,
      listen_port: listenPort,
      confirmed: true
    })
    this.requireSecurePeerControlContext(context)
    return parseSecurePeerControlStatus(raw, context.expected, context.serverInstanceId)
  }

  async requestSecurePeerPairing(
    expected: SecurePeerProfileScope,
    input: SecurePeerJoinInput
  ): Promise<SecurePeerPairing> {
    const context = await this.securePeerControlContext(expected)
    const endpoint = normalizeSecurePeerJoinTarget(input?.host)
    const displayName = boundedTeamHubControlField(input?.displayName, 'peer display name', 160)
    const requestedScopes = normalizeSecurePeerScopes(input?.requestedScopes)
    if (input.completeOnApproval !== undefined && input.completeOnApproval !== true) {
      throw new Error('Automatic pairing completion consent is invalid.')
    }
    if (input.completeOnApproval === true && !automaticPairingCompletionAvailable(this.health?.capabilities?.automatic_pairing_completion_v1)) {
      throw new Error('Update this AgentsServer to complete pairing automatically after approval.')
    }
    const request = {
      request_id: randomUUID(),
      expected_server_identity: context.expected.serverIdentity,
      expected_server_instance_id: context.serverInstanceId,
      host: endpoint.host,
      port: endpoint.port,
      display_name: displayName,
      requested_scopes: requestedScopes,
      expected_ca_fingerprint: endpoint.expectedCaFingerprint,
      ...(input.completeOnApproval === true ? { complete_on_approval: true } : {})
    }
    let raw: unknown
    try {
      raw = await context.scope.client.requestSecurePeerPairing(request)
    } catch (error) {
      if (error instanceof ServerError) throw error
      // The server persists the signed request/key before reaching the remote
      // host. One exact same-UUID retry resolves an ambiguous lost response
      // without creating another pairing or another private key.
      this.requireSecurePeerControlContext(context)
      raw = await context.scope.client.requestSecurePeerPairing(request)
    }
    this.requireSecurePeerControlContext(context)
    return parseSecurePeerPairing(raw)
  }

  async refreshSecurePeerPairing(expected: SecurePeerProfileScope, pairingId: string): Promise<SecurePeerPairing> {
    const context = await this.securePeerControlContext(expected)
    const raw = await context.scope.client.securePeerPairing(pairingId)
    this.requireSecurePeerControlContext(context)
    return parseSecurePeerPairing(raw)
  }

  async waitForSecurePeerPairingCompletion(
    expected: SecurePeerProfileScope,
    input: { pairingId: string; expectedTranscriptHash: string },
    signal: AbortSignal
  ): Promise<SecurePeerControlStatus> {
    const context = await this.securePeerControlContext(expected)
    signal.throwIfAborted()
    if (!automaticPairingCompletionAvailable(this.health?.capabilities?.automatic_pairing_completion_v1)) {
      throw new Error('Update this AgentsServer to complete pairing automatically after approval.')
    }
    const pairingId = securePeerV4ID(input?.pairingId, 'pairing')
    if (!/^[0-9a-f]{64}$/.test(input?.expectedTranscriptHash ?? '')) throw new Error('Secure pairing transcript is invalid.')
    let receipt: Record<string, unknown>
    for (;;) {
      signal.throwIfAborted()
      this.requireSecurePeerControlContext(context)
      const observationStarted = performance.now()
      const raw = await context.scope.client.securePeerPairingCompletion(pairingId, {
        expected_server_identity: context.expected.serverIdentity,
        expected_server_instance_id: context.serverInstanceId,
        expected_transcript_hash: input.expectedTranscriptHash
      }, signal)
      signal.throwIfAborted()
      this.requireSecurePeerControlContext(context)
      if (!raw || typeof raw !== 'object' || Array.isArray(raw)) throw new Error('Invalid secure pairing completion response.')
      receipt = raw as Record<string, unknown>
      if (receipt.version !== 1) throw new Error('Invalid secure pairing completion response.')
      if (receipt.completion_state !== 'unavailable' || receipt.reason !== 'observation_window_elapsed') break
      const pending = parseSecurePeerPairing(receipt.pairing, true)
      const awaitingApproval = pending.trustState === 'pending' && ['requesting', 'pending_approval'].includes(pending.status)
      const awaitingActivation = pending.trustState === 'approved' && ['approved', 'connected'].includes(pending.status)
        && Boolean(pending.connectionId && pending.hubIdentity)
      // A durable Join outlives an HTTP observation window. Renew only the
      // same held read, never the Join or its consent. Requiring a real long
      // hold prevents an early/unrecognized response from becoming a hot poll.
      // Allow small clock/scheduler differences, but never an eager retry.
      if (performance.now() - observationStarted < 590_000
        || pending.id !== pairingId || pending.transcriptHash !== input.expectedTranscriptHash
        || pending.direction !== 'outgoing' || (!awaitingApproval && !awaitingActivation) || pending.error
        || !pending.completeOnApproval || (receipt.pairing as Record<string, unknown>).expires_at !== null) {
        throw new Error('Automatic pairing completion stopped. Check the current pairing status before trying again.')
      }
    }
    const completed = receipt.completion_state === 'completed'
    const terminalState = receipt.completion_state === 'expired' || receipt.completion_state === 'cancelled'
      ? receipt.completion_state : null
    if (!completed && !terminalState) {
      throw new Error('Automatic pairing completion stopped. Check the current pairing status before trying again.')
    }
    const pairing = parseSecurePeerPairing(receipt.pairing, true)
    if (pairing.id !== pairingId || pairing.transcriptHash !== input.expectedTranscriptHash
      || pairing.direction !== 'outgoing'
      || (completed ? pairing.trustState !== 'approved' || pairing.transportState !== 'online' || !pairing.completeOnApproval
        || !pairing.connectionId || !pairing.hubIdentity : false)) {
      throw new Error('AgentsServer returned a mismatched secure pairing completion receipt.')
    }
    const statusRaw = await context.scope.client.securePeerStatus(signal)
    signal.throwIfAborted()
    this.requireSecurePeerControlContext(context)
    const status = parseSecurePeerControlStatus(statusRaw, context.expected, context.serverInstanceId)
    const selected = status.pairings.find(item => item.id === pairing.id)
    if (!selected
      || selected.connectionId !== pairing.connectionId || selected.hubIdentity !== pairing.hubIdentity
      || selected.hostServerIdentity !== pairing.hostServerIdentity || selected.hostCaFingerprint !== pairing.hostCaFingerprint
      || selected.transcriptHash !== pairing.transcriptHash || selected.certificateFingerprint !== pairing.certificateFingerprint
      || selected.direction !== 'outgoing'
      || (completed ? status.activeConnectionId !== pairing.connectionId || selected.trustState !== 'approved'
        || selected.transportState !== 'online' || !selected.completeOnApproval
        : false)) {
      throw new Error('The approved secure connection changed before it could be adopted.')
    }
    if (completed) this.mailHints.retire()
    return { ...status, automaticPairingCompletionAvailable: true,
      ...(terminalState ? { pairingCompletion: { pairingId, transcriptHash: pairing.transcriptHash, state: terminalState } } : {}) }
  }

  async cancelSecurePeerPairing(expected: SecurePeerProfileScope, pairingId: string): Promise<SecurePeerControlStatus> {
    const context = await this.securePeerControlContext(expected)
    const raw = await context.scope.client.cancelSecurePeerPairing(pairingId, {
      request_id: randomUUID(),
      expected_server_identity: context.expected.serverIdentity,
      expected_server_instance_id: context.serverInstanceId,
      confirmed: true
    })
    this.requireSecurePeerControlContext(context)
    return parseSecurePeerControlStatus(raw, context.expected, context.serverInstanceId)
  }

  async approveSecurePeerPairing(
    expected: SecurePeerProfileScope,
    input: SecurePeerApproveInput
  ): Promise<SecurePeerControlStatus> {
    const context = await this.securePeerControlContext(expected)
    if (input?.sasConfirmed !== true) throw new Error('Confirm the six-word code before approving this server.')
    const pairingId = securePeerV4ID(input?.pairingId, 'pairing')
    const raw = await context.scope.client.approveSecurePeerPairing(pairingId, {
      request_id: randomUUID(),
      expected_server_identity: context.expected.serverIdentity,
      expected_server_instance_id: context.serverInstanceId,
      team_id: boundedTeamHubControlField(input?.teamId, 'team', 128),
      expected_peer_server_identity: boundedTeamHubControlField(input?.expectedPeerServerIdentity, 'peer server identity', 240),
      expected_transcript_hash: securePeerTranscriptHash(input?.expectedTranscriptHash),
      scopes: normalizeSecurePeerScopes(input?.scopes),
      sas_confirmed: true,
      confirmed: true
    })
    this.requireSecurePeerControlContext(context)
    return parseSecurePeerControlStatus(raw, context.expected, context.serverInstanceId)
  }

  async rejectSecurePeerPairing(
    expected: SecurePeerProfileScope,
    input: SecurePeerRejectInput
  ): Promise<SecurePeerControlStatus> {
    const context = await this.securePeerControlContext(expected)
    const pairingId = securePeerV4ID(input?.pairingId, 'pairing')
    const reason = input?.reason?.trim()
    if (reason && (reason.length > 160 || /[\u0000-\u001f\u007f]/.test(reason))) {
      throw new Error('Secure peer rejection reason is invalid.')
    }
    const raw = await context.scope.client.rejectSecurePeerPairing(pairingId, {
      request_id: randomUUID(),
      expected_server_identity: context.expected.serverIdentity,
      expected_server_instance_id: context.serverInstanceId,
      expected_peer_server_identity: boundedTeamHubControlField(input?.expectedPeerServerIdentity, 'peer server identity', 240),
      expected_transcript_hash: securePeerTranscriptHash(input?.expectedTranscriptHash),
      ...(reason ? { reason } : {}),
      confirmed: true
    })
    this.requireSecurePeerControlContext(context)
    return parseSecurePeerControlStatus(raw, context.expected, context.serverInstanceId)
  }

  async activateSecurePeerPairing(
    expected: SecurePeerProfileScope,
    input: SecurePeerActivateInput
  ): Promise<SecurePeerControlStatus> {
    const context = await this.securePeerControlContext(expected)
    const connectionId = securePeerV4ID(input?.expectedConnectionId, 'connection')
    const hostIdentity = boundedTeamHubControlField(input?.expectedHostServerIdentity, 'host server identity', 240)
    const hubIdentity = boundedTeamHubControlField(input?.expectedHubIdentity, 'Hub identity', 240)
    const raw = await context.scope.client.activateSecurePeerPairing(input?.pairingId, {
      request_id: randomUUID(),
      expected_server_identity: context.expected.serverIdentity,
      expected_server_instance_id: context.serverInstanceId,
      expected_connection_id: connectionId,
      expected_host_server_identity: hostIdentity,
      expected_hub_id: hubIdentity,
      confirmed: true
    })
    this.requireSecurePeerControlContext(context)
    this.mailHints.retire()
    return parseSecurePeerControlStatus(raw, context.expected, context.serverInstanceId)
  }

  async deactivateSecurePeerConnection(
    expected: SecurePeerProfileScope,
    input: SecurePeerDeactivateInput
  ): Promise<SecurePeerControlStatus> {
    const context = await this.securePeerControlContext(expected)
    const connectionId = securePeerV4ID(input?.connectionId, 'connection')
    const hostIdentity = boundedTeamHubControlField(input?.expectedHostServerIdentity, 'host server identity', 240)
    const hubIdentity = boundedTeamHubControlField(input?.expectedHubIdentity, 'Hub identity', 240)
    const raw = await context.scope.client.deactivateSecurePeerConnection(connectionId, {
      request_id: randomUUID(),
      expected_server_identity: context.expected.serverIdentity,
      expected_server_instance_id: context.serverInstanceId,
      expected_host_server_identity: hostIdentity,
      expected_hub_id: hubIdentity,
      confirmed: true
    })
    this.requireSecurePeerControlContext(context)
    this.mailHints.retire()
    return parseSecurePeerControlStatus(raw, context.expected, context.serverInstanceId)
  }

  async forgetSecurePeerConnection(
    expected: SecurePeerProfileScope,
    input: SecurePeerForgetConnectionInput
  ): Promise<SecurePeerControlStatus> {
    const context = await this.securePeerControlContext(expected)
    const connectionId = securePeerV4ID(input?.connectionId, 'connection')
    const hostIdentity = boundedTeamHubControlField(input?.expectedHostServerIdentity, 'host server identity', 240)
    const hubIdentity = boundedTeamHubControlField(input?.expectedHubIdentity, 'Hub identity', 240)
    const certificateFingerprint = securePeerCertificateFingerprint(input?.expectedCertificateFingerprint)
    const raw = await context.scope.client.forgetSecurePeerConnection(connectionId, {
      request_id: randomUUID(),
      expected_server_identity: context.expected.serverIdentity,
      expected_server_instance_id: context.serverInstanceId,
      expected_host_server_identity: hostIdentity,
      expected_hub_id: hubIdentity,
      expected_certificate_fingerprint: certificateFingerprint,
      confirmed: true
    })
    this.requireSecurePeerControlContext(context)
    this.mailHints.retire()
    return parseSecurePeerControlStatus(raw, context.expected, context.serverInstanceId)
  }

  async updateSecurePeerConnectionEndpoint(
    expected: SecurePeerProfileScope,
    input: SecurePeerUpdateEndpointInput,
    beforeWrite?: () => void
  ): Promise<SecurePeerControlStatus> {
    const context = await this.securePeerControlContext(expected)
    if (!securePeerEndpointUpdateAvailable(this.health?.capabilities?.secure_peer_v1)) {
      throw new Error('Update this AgentsServer to change a saved host address.')
    }
    if (input?.confirmed !== true) throw new Error('Confirm the saved host address change before continuing.')
    if (input.expectedServerInstanceId !== context.serverInstanceId) throw staleProfileError()
    const connectionId = securePeerV4ID(input.connectionId, 'connection')
    const hostIdentity = boundedTeamHubControlField(input.expectedHostServerIdentity, 'host server identity', 240)
    const hubIdentity = boundedTeamHubControlField(input.expectedHubIdentity, 'Hub identity', 240)
    const previousEndpoint = normalizeSecurePeerEndpoint(input.expectedRemoteEndpoint)
    const endpoint = normalizeSecurePeerEndpoint(input.host)
    if (endpoint.endpoint === previousEndpoint.endpoint) throw new Error('Enter a different host address or port.')

    // Read local authenticated state; recovery must not depend on the old
    // remote endpoint being reachable or currently selected.
    const beforeRaw = await context.scope.client.securePeerStatus()
    this.requireSecurePeerControlContext(context)
    const before = parseSecurePeerControlStatus(beforeRaw, context.expected, context.serverInstanceId)
    const matching = before.pairings.filter(pairing => pairing.connectionId === connectionId)
    const pairing = matching[0]
    if (matching.length !== 1 || !pairing || pairing.direction !== 'outgoing' || pairing.trustState !== 'approved'
      || pairing.hostServerIdentity !== hostIdentity || pairing.hubIdentity !== hubIdentity
      || pairing.remoteEndpoint !== previousEndpoint.endpoint) {
      throw new Error('The saved secure connection changed. Refresh Team Network and try again.')
    }
    beforeWrite?.()
    let raw: unknown
    try {
      raw = await context.scope.client.updateSecurePeerConnectionEndpoint(connectionId, {
        request_id: randomUUID(),
        expected_server_identity: context.expected.serverIdentity,
        expected_server_instance_id: context.serverInstanceId,
        expected_host_server_identity: hostIdentity,
        expected_hub_id: hubIdentity,
        expected_host_ip: previousEndpoint.host,
        expected_port: previousEndpoint.port,
        host_ip: endpoint.host,
        port: endpoint.port,
        confirmed: true
      })
    } catch (error) {
      if (error instanceof ServerError) throw error
      // Never repeat a potentially committed migration: one status read can
      // establish success after an interrupted response without another write.
      this.requireSecurePeerControlContext(context)
      try { raw = await context.scope.client.securePeerStatus() } catch { throw error }
      this.requireSecurePeerControlContext(context)
      const recovered = parseSecurePeerControlStatus(raw, context.expected, context.serverInstanceId)
      if (!recovered.pairings.some(item => item.connectionId === connectionId && item.remoteEndpoint === endpoint.endpoint)) throw error
    }
    this.requireSecurePeerControlContext(context)
    const result = parseSecurePeerControlStatus(raw, context.expected, context.serverInstanceId)
    const migrated = result.pairings.filter(item => item.connectionId === connectionId)
    if (result.activeConnectionId !== before.activeConnectionId || migrated.length !== 1
      || migrated[0].remoteEndpoint !== endpoint.endpoint
      || securePeerEndpointTrustKey(migrated[0]) !== securePeerEndpointTrustKey(pairing)) {
      throw new Error('AgentsServer returned a mismatched secure host address change.')
    }
    if (result.activeConnectionId === connectionId) this.mailHints.retire()
    return { ...result, endpointUpdateAvailable: true,
      automaticPairingCompletionAvailable: automaticPairingCompletionAvailable(this.health?.capabilities?.automatic_pairing_completion_v1) }
  }

  async publishSecurePeerRoute(
    expected: SecurePeerProfileScope,
    input: SecurePeerPublishRouteInput
  ): Promise<SecurePeerControlStatus> {
    const context = await this.securePeerControlContext(expected)
    const connectionId = securePeerV4ID(input?.connectionId, 'connection')
    const chatId = boundedTeamHubControlField(input?.chatId, 'chat', 128)
    const alias = boundedTeamHubControlField(input?.alias, 'route alias', 32)
    if (!/^[a-z][a-z0-9_-]{0,31}$/.test(alias)) throw new Error('Secure peer route alias is invalid.')
    const displayTitle = boundedTeamHubControlField(input?.displayTitle, 'route title', 240)
    const actions = securePeerRouteActions(input?.actions)
    const raw = await context.scope.client.publishSecurePeerRoute({
      request_id: randomUUID(),
      expected_server_identity: context.expected.serverIdentity,
      expected_server_instance_id: context.serverInstanceId,
      connection_id: connectionId,
      chat_id: chatId,
      alias,
      display_title: displayTitle,
      actions,
      confirmed: true
    })
    this.requireSecurePeerControlContext(context)
    return parseSecurePeerControlStatus(raw, context.expected, context.serverInstanceId)
  }

  async revokeSecurePeerRoute(
    expected: SecurePeerProfileScope,
    input: SecurePeerRevokeRouteInput
  ): Promise<SecurePeerControlStatus> {
    const context = await this.securePeerControlContext(expected)
    const routeId = securePeerV4ID(input?.routeId, 'route')
    const connectionId = securePeerV4ID(input?.expectedConnectionId, 'connection')
    if (typeof input?.expectedRevision !== 'string' || !/^rev_[0-9a-f]{32}$/.test(input.expectedRevision)) {
      throw new Error('Secure peer route revision is invalid.')
    }
    const raw = await context.scope.client.revokeSecurePeerRoute(routeId, {
      request_id: randomUUID(),
      expected_server_identity: context.expected.serverIdentity,
      expected_server_instance_id: context.serverInstanceId,
      expected_connection_id: connectionId,
      expected_revision: input.expectedRevision,
      confirmed: true
    })
    this.requireSecurePeerControlContext(context)
    return parseSecurePeerControlStatus(raw, context.expected, context.serverInstanceId)
  }

  secureTeamHubProxyFetch(expected: TeamHubServerScope, basePath: string): typeof fetch {
    const scope = this.requireWorkspaceScope(expected)
    if (!this.isValidatedScope(scope) || this.settings.serverUrl(scope.profileId) !== expected.serverUrl) throw staleProfileError()
    const current = this.teamHubServerScope()
    if (!sameTeamHubServerScope(current, expected) || !current.serverIdentity) throw staleProfileError()
    const health = this.health
    if (!health || health.ok !== true || health.server_identity !== current.serverIdentity) throw staleProfileError()
    const proxyFetch = scope.client.secureTeamHubProxyFetch(basePath)
    return (async (input: string | URL | Request, init?: RequestInit) => {
      this.assertCurrentScope(scope)
      const response = await proxyFetch(input, init)
      this.assertCurrentScope(scope)
      return response
    }) as typeof fetch
  }

  serverTeamHubProxyFetch(expected: TeamHubServerScope, basePath: string): typeof fetch {
    const scope = this.requireWorkspaceScope(expected)
    if (!this.isValidatedScope(scope) || this.settings.serverUrl(scope.profileId) !== expected.serverUrl) throw staleProfileError()
    const current = this.teamHubServerScope()
    if (!sameTeamHubServerScope(current, expected) || !current.serverIdentity) throw staleProfileError()
    const health = this.health
    if (!health || health.ok !== true || health.server_identity !== current.serverIdentity) throw staleProfileError()
    const discovery = parseTeamHubDiscovery(health.capabilities?.team_hub_v1, current.serverIdentity)
    if (!discovery.designatedHost || discovery.serverSessionBasePath !== basePath) throw staleProfileError()
    const proxyFetch = scope.client.serverTeamHubProxyFetch(basePath)
    return (async (input: string | URL | Request, init?: RequestInit) => {
      this.assertCurrentScope(scope)
      const response = await proxyFetch(input, init)
      this.assertCurrentScope(scope)
      return response
    }) as typeof fetch
  }

  private async securePeerControlContext(expectedValue: SecurePeerProfileScope): Promise<{
    expected: SecurePeerProfileScope
    scope: ConnectionScope
    serverInstanceId: string
  }> {
    const expected = securePeerProfileScope(expectedValue)
    const teamScope = this.teamHubServerScope()
    if (
      teamScope.profileId !== expected.profileId
      || teamScope.profileGeneration !== expected.profileGeneration
      || teamScope.serverIdentity !== expected.serverIdentity
    ) throw staleProfileError()
    const scope = this.requireWorkspaceScope(teamScope)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    const current = this.teamHubServerScope()
    if (!sameTeamHubServerScope(current, teamScope)) throw staleProfileError()
    const health = this.health
    if (!health || health.ok !== true || health.server_identity !== expected.serverIdentity) throw staleProfileError()
    const serverInstanceId = boundedTeamHubControlField(health.server_instance_id, 'server instance', 240)
    return { expected, scope, serverInstanceId }
  }

  private requireSecurePeerControlContext(context: {
    expected: SecurePeerProfileScope
    scope: ConnectionScope
    serverInstanceId: string
  }): void {
    this.assertCurrentScope(context.scope)
    const current = this.teamHubServerScope()
    if (
      current.profileId !== context.expected.profileId
      || current.profileGeneration !== context.expected.profileGeneration
      || current.serverIdentity !== context.expected.serverIdentity
    ) throw staleProfileError()
    const health = this.health
    if (
      !health || health.ok !== true
      || health.server_identity !== context.expected.serverIdentity
      || health.server_instance_id !== context.serverInstanceId
    ) throw staleProfileError()
  }

  addServer(input: AddServerProfileInput): PublicServerProfile {
    const profile = this.settings.addProfile(input)
    this.setProfileRuntime(profile.id, { connectionState: 'cached', lastConnectionCheckedAt: null })
    this.emitProfiles()
    return this.settings.getProfile(profile.id, this.runtimeForProfile(profile.id)) ?? profile
  }

  /** This Mac's server, or in mirror mode the other Mac's hub whose profiles are in use (settings.startMirror). */
  private hubUrl(): string { return this.settings.mirrorHubUrl() ?? DEFAULT_SERVER_URL }

  private hubProfile(): PublicServerProfile | undefined {
    const hubUrl = this.hubUrl()
    return this.settings.listProfiles().find(profile => profile.serverUrl === hubUrl)
  }

  /**
   * A remote the paired hub proxies. Moving or redeploying it installs a fresh server behind the same URL, so its
   * changed identity is accepted like the manual "new server identity" reset instead of waiting for confirmation.
   */
  private isHubRemoteProfile(serverUrl: string): boolean {
    const hub = this.hubProfile()
    return hub !== undefined && isHubRemoteUrl(hub.serverUrl, serverUrl)
  }

  /** The hub profile has no token yet: take the local server token the hub accepts. True when a token was adopted. */
  private async adoptLocalHubToken(): Promise<boolean> {
    const hub = this.hubProfile()
    if (!hub || hub.hasAccessToken) return false
    const token = await this.acceptedHubToken(hub.serverUrl, localHubConfigDirs().map(readLocalHubToken))
    if (!token) return false
    this.settings.updateProfile(hub.id, { accessToken: token, serverSetupComplete: true })
    appLog('hub', 'adopted the local server token', { profileId: hub.id })
    return true
  }

  /**
   * Onboarding Retry / after a local install: re-read the env files so a reinstalled server's rotated token is picked up.
   * A token pasted in onboarding is checked the same way.
   */
  async retryLocalHubToken(pastedToken?: string): Promise<boolean> {
    const hub = this.hubProfile()
    if (!hub) return false
    // load-bearing: this Mac's token files are for this Mac's server; a mirrored hub on another Mac never sees them.
    const localTokens = this.settings.mirrorHubUrl() ? [] : localHubConfigDirs().map(readLocalHubToken)
    const token = await this.acceptedHubToken(hub.serverUrl, pastedToken ? [pastedToken] : localTokens)
    if (!token) return hub.hasAccessToken
    const current = hub.hasAccessToken ? await this.settings.accessTokenForConnectionAsync(hub.id).catch(() => '') : ''
    if (token !== current) {
      this.settings.updateProfile(hub.id, { accessToken: token, serverSetupComplete: true })
      this.copyHubTokenToRemotes(token)
    }
    if (hub.id === this.activeProfileId) {
      const scope = this.activateProfile(hub.id, false, true)
      void this.runBackgroundRefresh(scope)
    } else this.invalidateProfileHealthProbe(hub.id)
    return true
  }

  /** The first of `tokens` the server at `serverUrl` accepts; '' when it takes none or does not answer. */
  private async acceptedHubToken(serverUrl: string, tokens: readonly string[]): Promise<string> {
    // A Mac can hold several installs (named instances, a source checkout); only the server's answer tells which one runs.
    for (const token of new Set(tokens.filter(Boolean))) {
      const client = this.clientFactory(serverUrl, token)
      try {
        if ((await client.health()).ok === true) return token
      } catch { /* rejected or unreachable: try the next token */ } finally { client.dispose() }
    }
    return ''
  }

  /** Settings → Server "Start": launchd starts the local server, then every profile re-checks now instead of on the next poll. */
  async startLocalHub(): Promise<void> {
    await startLocalServerAgent()
    appLog('hub', 'started the local server LaunchAgent')
    if (this.hubProfile()?.id === this.activeProfileId) await this.runBackgroundRefresh(this.captureScope())
    this.requestInactiveProfileHealthSweep()
  }

  /**
   * Settings → Server "Mirror another Mac": checks the hub at `input.hubUrl` (another Mac's) before it becomes this
   * Mac's hub, with its chats, terminals and remotes. Nothing changes yet: the caller applies it with startMirror
   * once the windows have closed, and AgentsDock starts again on that Mac's profiles.
   */
  async checkMirrorHub(input: MirrorHubInput): Promise<CheckedMirrorHub> {
    const hubUrl = normalizeServerURL(input.hubUrl)
    const { host, hostname } = new URL(hubUrl)
    if (isLoopbackHostname(hostname)) throw new Error(t('mirror.thisMac'))
    const token = typeof input.accessToken === 'string' ? input.accessToken.trim() : ''
    if (!token) throw new Error(t('mirror.tokenRequired'))
    const client = this.clientFactory(hubUrl, token)
    let identity: string | null
    try {
      const health = await client.health()
      if (health.ok !== true) throw new Error(t('mirror.notAgentsServer', { host }))
      identity = health.server_identity?.trim() || null
    } catch (error) {
      if (error instanceof ServerError && error.status === 401) throw new Error(t('mirror.tokenRejected', { host }))
      throw error
    } finally {
      client.dispose()
    }
    // A tailnet name can also lead back to this Mac.
    if (identity && identity === this.hubProfile()?.serverIdentity) throw new Error(t('mirror.thisMac'))
    // Zed opens that Mac's paths over ssh to the same host (zedTarget).
    return { hubUrl, serverIdentity: identity, accessToken: token, sshHost: hostname }
  }

  startMirror(hub: CheckedMirrorHub): void {
    this.settings.startMirror(hub)
    appLog('hub', 'mirroring another Mac', { host: new URL(hub.hubUrl).host })
  }

  /** Back to this Mac's own server and chats, applied like startMirror. */
  stopMirror(): void {
    const mirrored = this.settings.listProfiles()
    this.settings.stopMirror()
    // As removing a server does: a mirrored profile's Forward SSH alias goes, unless one of this Mac's profiles has it.
    const kept = new Set(this.settings.listProfiles().map(sshHostAlias))
    for (const alias of mirrored.map(sshHostAlias)) if (alias && !kept.has(alias)) removeSshHost(alias)
    appLog('hub', 'stopped mirroring')
  }

  /** The address a phone pairs with: the hub's, which in mirror mode is the other Mac's. */
  async hubPairingUrl(): Promise<string | null> {
    return this.settings.mirrorHubUrl() ?? await localHubPairingUrl()
  }

  /** Copies the hub token for pairing a phone; the token never crosses into the renderer. */
  async copyHubToken(): Promise<boolean> {
    const hub = this.hubProfile()
    const token = hub?.hasAccessToken ? await this.settings.accessTokenForConnectionAsync(hub.id).catch(() => '') : ''
    if (token) clipboard.writeText(token)
    return Boolean(token)
  }

  private lastHubRemotesKey: string | null = null
  private hubReconcile: Promise<PublicServerProfile[]> | null = null

  /**
   * The profile list mirrors the hub registry (server/remote_servers.py). `hub` is the active scope or the
   * throwaway client of an inactive-profile health probe; `stillValid` guards against a stale caller.
   * `healthKey` is the hubRemotesKey of the health report that started this pass, and the next report is compared
   * with it. A key built from the listed servers always holds their names, so it never equals the report of a hub
   * that predates `names`, which would then be listed again at every check. A pass started by an edit here has no
   * report, and records the key built from the list.
   */
  private reconcileHubRemotes(
    hub: { profileId: string; serverUrl: string; client: AgentServerClient },
    stillValid: () => boolean,
    healthKey?: string
  ): Promise<PublicServerProfile[]> {
    if (this.hubReconcile) return this.hubReconcile
    const run = (async () => {
      const { servers } = await hub.client.listRemoteServers()
      if (!stillValid()) throw staleProfileError()
      const plan = planHubRemoteProfiles(hub.serverUrl, servers, this.settings.listProfiles())
      // The active profile cannot be removed (`removeServer` throws); leave the count unset so the next pass retries.
      const removable = plan.remove.filter(id => id !== this.activeProfileId)
      for (const id of removable) await this.removeServer(id)
      for (const { id, name, sshHost, hidden } of plan.update) {
        const before = this.settings.getProfile(id)
        this.settings.updateProfile(id, { name, sshHost, hidden })
        // The hub moved, redeployed or renamed the remote: an alias this Mac keeps for it must follow. Hiding leaves it as it is.
        if (before?.sshHost !== sshHost || before?.name !== name) {
          void this.syncSshHostAlias(before, this.settings.getProfile(id)).catch(error => appLog('ssh-hosts', 'alias could not follow the remote', { id, error: errorText(error) }))
        }
      }
      if (plan.add.length) {
        const accessToken = await this.settings.accessTokenForConnectionAsync(hub.profileId)
        if (!stillValid()) throw staleProfileError()
        for (const add of plan.add) this.addServer({ ...add, accessToken, serverSetupComplete: true })
      }
      const order = hubRemoteProfileOrder(hub.serverUrl, servers, this.settings.listProfiles())
      if (order) this.settings.reorderProfiles(order)
      const listedKey = hubRemotesKey(servers.map(server => server.id), servers.filter(server => server.hidden).map(server => server.id), servers.map(server => server.name))
      this.lastHubRemotesKey = removable.length === plan.remove.length ? healthKey ?? listedKey : null
      this.emitProfiles()
      return this.publicProfiles()
    })()
    this.hubReconcile = run
    return run.finally(() => { if (this.hubReconcile === run) this.hubReconcile = null })
  }

  /**
   * Deploy a remote server over SSH through the local hub (server/remote_servers.py), whichever server is
   * active; the new `/api/remote/{id}` profile appears through the registry reconcile.
   */
  async deployRemoteServerViaHub(
    input: RemoteServerDeployInput,
    onProgress: (value: ServerSetupProgress) => void
  ): Promise<{ profile: PublicServerProfile; cliFailures?: string[] }> {
    const hub = this.hubProfile()
    if (!hub) throw new Error('Remote servers are added through the local server; add it first.')
    if (this.remoteDeploy) throw new Error('A remote server deployment is already running.')
    // The hub profile's own token: a rotated hub token is not copied into existing remote profiles.
    const client = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
    try {
      const state = { client, jobId: (await client.startRemoteDeploy(input)).job_id, cancelled: false }
      this.remoteDeploy = state
      const job = await this.followHubJob(client, state.jobId, onProgress)
      // load-bearing: only a job that failed. A cancel that arrives once the server is up ends the CLI step, and the
      // job then reports a deployed server.
      if (job.error) throw new Error(state.cancelled ? 'The deployment was cancelled.' : job.error)
      if (!job.server) throw new Error('The deployment finished without reporting the new server.')
      const serverUrl = normalizeServerURL(`${hub.serverUrl}${job.server.proxy_path}`)
      const profile = (await this.reconcileHubRemotes({ profileId: hub.id, serverUrl: hub.serverUrl, client }, () => true))
        .find(candidate => candidate.serverUrl === serverUrl)
      if (!profile) throw new Error('The deployment finished, but the hub did not list the new server.')
      return { profile, cliFailures: job.cli_failures }
    } finally {
      if (this.remoteDeploy?.client === client) this.remoteDeploy = null
      client.dispose()
    }
  }

  /** Follows a hub deploy job to its end, forwarding its log; `onPoll` gets every answer after its new lines. */
  private async followHubJob(
    client: AgentServerClient,
    jobId: string,
    onProgress: (value: ServerSetupProgress & { server?: string; label?: string }) => void,
    onPoll?: (job: RemoteServerDeployJob) => void
  ): Promise<RemoteServerDeployJob> {
    let seen = 0
    let unansweredUntil = 0
    for (;;) {
      const sent = Date.now()
      let job: RemoteServerDeployJob
      try {
        job = await client.remoteDeployStatus(jobId)
      } catch (error) {
        // A poll without an answer is not the job's end. A hub with `update_all_hub_first` restarts in the middle of
        // its Update & redeploy all, about 5 s after the request, and its new process goes on with the job under
        // this id; and any single request can be lost. The poll is repeated for HUB_NO_ANSWER_MS, in every phase.
        // Only the hub's 404 ends the follow at once: that hub does not have the job. The window ends when a poll
        // sent after it gets no answer either, so a Mac that slept through it asks once more.
        if (error instanceof ServerError && error.status === 404) throw error
        unansweredUntil ||= sent + HUB_NO_ANSWER_MS
        if (sent > unansweredUntil) throw new Error(t('hub.jobNoAnswer', { minutes: HUB_NO_ANSWER_MS / 60_000, error: errorText(error) }))
        await new Promise(resolve => setTimeout(resolve, 1_000))
        continue
      }
      unansweredUntil = 0
      for (const entry of job.log.slice(seen)) {
        onProgress({ phase: entry.phase as ServerSetupProgress['phase'], message: entry.message, server: entry.server, label: entry.label })
      }
      seen = job.log.length
      onPoll?.(job)
      if (job.done) return job
      await new Promise(resolve => setTimeout(resolve, 1_000))
    }
  }

  /**
   * Follows a hub job and reports its servers row by row. An Update & redeploy all names each line's server by its
   * remote id ("hub": the hub itself) and each finished server in the job's `results`: `onRow` gets a server's
   * lines, without the hub's label for it (the row shows the name), and its result as soon as the hub has it, so
   * the user sees which server still holds the job. A line about no single server, and every line of another
   * kind of job, goes to `onLine`. `ownRun`: the hub's row shows the update from its start.
   */
  private async followHubJobRows(
    hub: PublicServerProfile,
    client: AgentServerClient,
    jobId: string,
    ownRun: boolean,
    onRow: (row: ServerSetupProgress & { profileId: string }) => void,
    onLine: (line: ServerSetupProgress) => void = () => undefined
  ): Promise<RemoteServerDeployJob> {
    // Each row that showed a line, with the server it stands for in the job's results.
    const rows = new Map<string, string>(ownRun ? [[hub.id, 'hub']] : [])
    const cliResults = new Map<string, string[]>()
    const reported = new Set<string>()
    const job = await this.followHubJob(client, jobId, ({ server, label, ...line }) => {
      const profile = server === 'hub' ? hub : this.settings.listProfiles().find(candidate => hubRemoteId(hub.serverUrl, candidate.serverUrl) === server)
      // No profile: a remote this app has no row for (a hidden one, or one removed since).
      if (!server || !profile) return onLine(line)
      rows.set(profile.id, server)
      const message = label !== undefined && line.message.startsWith(`${label}: `) ? line.message.slice(label.length + 2) : line.message
      onRow({ ...line, message, profileId: profile.id })
      // "Updating Codex…" announces a CLI; the line after it is the CLI's version or its failure. The hub's
      // "cli" phase is not one of a setup's phases, which the progress type lists.
      const phase: string = line.phase
      if (phase === 'cli' && !message.endsWith('…')) cliResults.set(profile.id, [...cliResults.get(profile.id) ?? [], message])
    }, polled => {
      for (const [profileId, server] of rows) {
        const failures = polled.results?.[server]
        if (!failures || reported.has(server)) continue
        reported.add(server)
        onRow({ phase: 'complete', profileId, finished: { failed: failures.length > 0 }, message: (failures.length ? failures : cliResults.get(profileId) ?? []).join(' · ') })
      }
    })
    const shown = new Set(rows.values())
    const unshown = Object.entries(job.results ?? {}).some(([server, failures]) => failures.length && !shown.has(server))
    for (const [profileId, server] of rows) {
      // No result: the job ended before this server did (a cancelled update, a hub that did not restart). And a
      // failure on a remote without a row here shows on the hub's row, as the job's whole error.
      if (!reported.has(server) || (unshown && profileId === hub.id)) onRow({ phase: 'complete', profileId, finished: { failed: true }, message: job.error ?? '' })
    }
    return job
  }

  /** Stops the poll loop in `deployRemoteServerViaHub` and asks the hub to cancel the job. Silently a no-op with nothing running. */
  async cancelRemoteDeploy(): Promise<void> {
    const state = this.remoteDeploy
    if (!state) return
    state.cancelled = true
    await state.client.cancelRemoteDeploy(state.jobId).catch(() => {})
  }

  /**
   * Server list "Remove" for one of the hub's remotes, whichever other profile is active: unregisters it on
   * the hub (so the next reconcile does not recreate it), and the reconcile then drops its profile.
   */
  async removeHubRemote(profileId: string): Promise<void> {
    const hub = this.hubProfile()
    const serverUrl = this.settings.getProfileMetadata(profileId)?.serverUrl ?? ''
    if (!hub || !isHubRemoteUrl(hub.serverUrl, serverUrl)) throw new Error('Only servers the hub manages can be removed through it.')
    if (profileId === this.activeProfileId) throw new Error('Switch to another server before removing this one.')
    const client = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
    try {
      // Already gone from the hub (404) still leaves a stale profile to drop.
      await client.removeRemoteServer(serverUrl.slice(`${normalizeServerURL(hub.serverUrl)}/api/remote/`.length))
        .catch(error => { if (!(error instanceof ServerError && error.status === 404)) throw error })
      // A reconcile already in flight may have listed the hub before the DELETE; joining it would keep the profile.
      await this.hubReconcile?.catch(() => undefined)
      await this.reconcileHubRemotes({ profileId: hub.id, serverUrl: hub.serverUrl, client }, () => true)
    } finally {
      client.dispose()
    }
  }

  /**
   * Server list "Hide"/"Show" for one of the hub's remotes: the hub keeps the flag, so the server switcher on every
   * client follows it. The server, its chats and its ssh alias stay as they are.
   */
  async setHubRemoteHidden(profileId: string, hidden: boolean): Promise<void> {
    const hub = this.hubProfile()
    const serverUrl = this.settings.getProfileMetadata(profileId)?.serverUrl ?? ''
    const remoteId = hub ? hubRemoteId(hub.serverUrl, serverUrl) : null
    if (!hub || !remoteId) throw new Error('Only servers the hub manages can be hidden.')
    const client = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
    try {
      const { server } = await client.setRemoteServerHidden(remoteId, hidden)
      // A hub from before hiding ignores the field.
      if (server.hidden !== hidden) throw new Error('This hub cannot hide servers yet: restart it on a newer AgentsServer.')
      // A reconcile already in flight may have listed the hub before the PATCH; joining it would keep the old state.
      await this.hubReconcile?.catch(() => undefined)
      await this.reconcileHubRemotes({ profileId: hub.id, serverUrl: hub.serverUrl, client }, () => true)
    } finally {
      client.dispose()
    }
  }

  /**
   * Server list "Edit" with a new name for one of the hub's remotes: the hub keeps the name, so every client shows the
   * same one after its next reconcile. The profile here takes the name the hub saved; a refused name changes nothing.
   */
  async renameHubRemote(profileId: string, name: string): Promise<void> {
    const hub = this.hubProfile()
    const serverUrl = this.settings.getProfileMetadata(profileId)?.serverUrl ?? ''
    const remoteId = hub ? hubRemoteId(hub.serverUrl, serverUrl) : null
    if (!hub || !remoteId) throw new Error('Only servers the hub manages can be renamed.')
    const client = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
    try {
      await client.renameRemoteServer(remoteId, name)
      // A reconcile already in flight may have listed the hub before the PATCH; joining it would keep the old name.
      await this.hubReconcile?.catch(() => undefined)
      await this.reconcileHubRemotes({ profileId: hub.id, serverUrl: hub.serverUrl, client }, () => true)
    } finally {
      client.dispose()
    }
  }

  /** Always-on Delegated Hub status + which remote profiles are direct vs hosted behind the delegated hub. */
  async getDelegatedHub(): Promise<DelegatedHubInfo | null> {
    const hub = this.hubProfile()
    if (!hub) return null
    const client = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
    try {
      const listing = await client.listRemoteServers()
      const status = listing.delegated_hub ?? (await client.getDelegatedHub().catch(() => null))?.delegated_hub
      if (!status) return null
      const directRemoteIds: string[] = []
      const delegatedRemoteIds: string[] = []
      for (const server of listing.servers) {
        if (server.delegated_via) delegatedRemoteIds.push(server.id)
        else if (server.transport !== 'loopback') directRemoteIds.push(server.id)
      }
      return { status, directRemoteIds, delegatedRemoteIds }
    } catch {
      return null
    } finally {
      client.dispose()
    }
  }

  async setDelegatedHub(
    profileId: string,
    options?: { syncAuth?: boolean }
  ): Promise<{ delegated_hub: DelegatedHubStatus; auth_sync?: DelegatedHubSyncAuthResult | null }> {
    const hub = this.hubProfile()
    const serverUrl = this.settings.getProfileMetadata(profileId)?.serverUrl ?? ''
    const remoteId = hub ? hubRemoteId(hub.serverUrl, serverUrl) : null
    if (!hub || !remoteId) throw new Error('Only direct remote servers of the hub can be set as the Always-On Hub.')
    const client = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
    try {
      const result = await client.setDelegatedHub({ remoteId, syncAuth: options?.syncAuth === true })
      await this.hubReconcile?.catch(() => undefined)
      await this.reconcileHubRemotes({ profileId: hub.id, serverUrl: hub.serverUrl, client }, () => true)
      return result
    } finally {
      client.dispose()
    }
  }

  async clearDelegatedHub(): Promise<DelegatedHubStatus> {
    const hub = this.hubProfile()
    if (!hub) throw new Error('No hub profile is configured.')
    const client = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
    try {
      const { delegated_hub } = await client.clearDelegatedHub()
      await this.hubReconcile?.catch(() => undefined)
      await this.reconcileHubRemotes({ profileId: hub.id, serverUrl: hub.serverUrl, client }, () => true)
      return delegated_hub
    } finally {
      client.dispose()
    }
  }

  async syncDelegatedHubAuth(profileId?: string): Promise<DelegatedHubSyncAuthResult> {
    const hub = this.hubProfile()
    if (!hub) throw new Error('No hub profile is configured.')
    const serverUrl = profileId ? (this.settings.getProfileMetadata(profileId)?.serverUrl ?? '') : ''
    const remoteId = profileId ? hubRemoteId(hub.serverUrl, serverUrl) ?? undefined : undefined
    const client = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
    try {
      return await client.syncDelegatedHubAuth(remoteId)
    } finally {
      client.dispose()
    }
  }

  /** Server list "Update CLI": updates the selected CLI on any saved server, active or not. */
  async updateServerRuntimeCli(profileId: string, backend: 'claude' | 'codex' | 'cursor' | 'gemini'): Promise<RuntimeCliUpdate> {
    // An undefined id would fall back to the active profile in SettingsStore.
    const profile = typeof profileId === 'string' ? this.settings.getProfile(profileId) : undefined
    if (!profile) throw new Error('Unknown server profile.')
    const client = this.clientFactory(this.settings.serverUrl(profileId), await this.settings.accessTokenForConnectionAsync(profileId))
    try {
      // An admin action goes only to the server the profile pinned, as on the active connection.
      const pinned = profile.serverIdentity?.trim()
      const health = pinned || backend === 'gemini' ? await client.health() : null
      if (backend === 'gemini' && !geminiBackendSupported(health)) throw new Error(t('gemini.unsupportedServer'))
      if (pinned && health?.server_identity?.trim() !== pinned) {
        throw new Error('This server reports a different identity. Select it once to confirm the change, then update again.')
      }
      return await client.updateRuntimeCli(backend)
    } finally {
      client.dispose()
    }
  }

  /**
   * Server list "Redeploy": the hub uploads its server code to one of its remotes and restarts it there
   * (server/remote_servers.py), whichever profile is active. The restart stops the remote's running chats and
   * background work, so without `force` it stops at a remote with any and reports its running chats: a count
   * (0: background work only), or null when the remote could not be checked.
   * `confirmed`: the user accepted that they stop, so the hub's deploy does not wait for them. Update &
   * redeploy all skips this check with `force` and passes its own answer.
   */
  async redeployHubRemote(
    profileId: string,
    force: boolean,
    onProgress: (value: ServerSetupProgress) => void,
    confirmed = force
  ): Promise<{ redeployed: boolean; running: number | null; cliFailures?: string[] }> {
    const hub = this.hubProfile()
    // An undefined id would fall back to the active profile in SettingsStore.
    if (typeof profileId !== 'string' || !this.settings.getProfile(profileId)) throw new Error('Unknown server profile.')
    const serverUrl = this.settings.serverUrl(profileId)
    if (!hub || !isHubRemoteUrl(hub.serverUrl, serverUrl)) throw new Error('Only servers the hub deployed can be redeployed.')
    if (this.remoteDeploy) throw new Error('A remote server deployment is already running.')
    // The hub profile's own token: a rotated hub token is not copied into existing remote profiles.
    const client = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
    let cliFailures: string[] | undefined
    try {
      const remoteId = serverUrl.slice(`${normalizeServerURL(hub.serverUrl)}/api/remote/`.length)
      if (!force) {
        const { running, waits } = await this.remoteRunningWork(client, remoteId)
        if (waits) return { redeployed: false, running }
      }
      const job = await this.followHubJob(client, (await client.startRemoteRedeploy(remoteId, confirmed)).job_id, onProgress)
      if (job.error) throw new Error(job.error)
      cliFailures = job.cli_failures
    } finally {
      client.dispose()
    }
    this.requestInactiveProfileHealthSweep()
    return { redeployed: true, running: 0, cliFailures }
  }

  /**
   * What a redeploy of one of the hub's remotes would stop, as the hub reports it: the remote's running chats
   * (null: it did not answer the hub; for example the tunnel is down) and `waits`, whether the user is asked
   * first. The hub's `deploy_waits` is the test its deploy waits by, so it also counts background agents, shells
   * and queued messages without a running chat; a hub from before the field knows only the running chats.
   */
  private async remoteRunningWork(hub: AgentServerClient, remoteId: string): Promise<{ running: number | null; waits: boolean }> {
    const status = await hub.remoteServerStatus(remoteId).catch(() => null)
    const running = status?.health ? status.health.active?.length ?? 0 : null
    return { running, waits: running !== 0 || status?.deploy_waits === true }
  }

  /**
   * Settings → Servers opening: follows the deploy or Update & redeploy all the hub already runs (one a phone
   * started, or this app before its window reloaded) to its end, through the hub restart that begins or ends
   * an update-all. Null when the hub runs none or cannot be asked, and for a job this app is running itself.
   */
  async followRunningHubJob(onProgress: (value: ServerSetupProgress) => void): Promise<{ failures: string | null } | null> {
    const joined = this.hubJobFollow
    if (joined) {
      // Settings opened again while the job runs: no second poll loop (each answer carries the whole log); this
      // caller starts from the latest line and from each row as it is now.
      if (joined.latest) onProgress(joined.latest)
      for (const row of joined.rows.values()) onProgress(row)
      joined.listeners.add(onProgress)
      return joined.result
    }
    const follow: NonNullable<AppService['hubJobFollow']> = { listeners: new Set([onProgress]), latest: null, rows: new Map(), result: Promise.resolve(null) }
    // Set before the first await, so a second caller in the same tick joins.
    this.hubJobFollow = follow
    follow.result = (async () => {
      const hub = this.hubProfile()
      if (!hub) return null
      const client = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
      try {
        // A hub that does not answer may be in the restart that begins its Update & redeploy all, and the job
        // is there again when the hub is: the question is repeated for HUB_NO_ANSWER_MS, by the rule of the
        // job's polls (followHubJob). A hub that answers 404, or does not come back, has no job to follow.
        let jobId: string | null | undefined
        const askUntil = Date.now() + HUB_NO_ANSWER_MS
        for (;;) {
          try {
            jobId = (await client.listRemoteServers()).running_job_id
            break
          } catch (error) {
            if ((error instanceof ServerError && error.status === 404) || Date.now() > askUntil) return null
            await new Promise(resolve => setTimeout(resolve, 1_000))
          }
        }
        // This app's own add or move shows its job's lines in its own form, and its own Update & redeploy all
        // against a hub without the hub's job runs one hub job per remote: following one of those here too
        // would end the list's busy state with that job, mid-sequence. Its own update on a hub that runs it as
        // one job is followed like any other: the list that started it may have been closed since.
        if (!jobId || (this.updatingAll && this.updatingAllJobId !== jobId) || this.remoteDeploy?.jobId === jobId) return null
        const previous = await hubInstanceId(client)
        let lastPhase = ''
        let job: RemoteServerDeployJob | null = null
        const tell = (value: ServerSetupProgress): void => { for (const listener of follow.listeners) listener(value) }
        try {
          job = await this.followHubJobRows(hub, client, jobId, false, row => {
            follow.rows.set(row.profileId, row)
            tell(row)
          }, line => {
            lastPhase = line.phase
            follow.latest = line
            tell(line)
          })
        } catch (error) {
          // The hub restarts itself a few seconds after its update-all job finishes: the poll that would have read
          // the finished job can arrive after the stop. The restart line was already seen, so wait for the new hub.
          if (lastPhase !== 'restart') throw error
        }
        if (!job || job.restarting) await this.awaitNewHubInstance(client, previous)
        this.requestInactiveProfileHealthSweep()
        return { failures: job?.error ?? null }
      } finally {
        client.dispose()
      }
    })().finally(() => { if (this.hubJobFollow === follow) this.hubJobFollow = null })
    return follow.result
  }

  /**
   * Hub row "Restart": launchd restarts the hub on the server code on disk. The restart stops the chats running on
   * the hub, so without `force` it returns their count instead (null: could not be checked). Unlike the connection
   * panel's `restartServer`, which needs a managed-service install, this also restarts a LaunchAgent that runs a
   * source checkout.
   */
  async restartLocalHub(force: boolean): Promise<{ restarted: boolean; running: number | null }> {
    const hub = this.hubProfile()
    if (!hub) throw new Error('Restart needs the local server.')
    if (this.restartingHub) throw new Error('The local server is already restarting.')
    // The restart would end either of them.
    if (this.updatingAll) throw new Error('Update & redeploy all is already running.')
    if (this.remoteDeploy) throw new Error('A remote server deployment is already running.')
    this.restartingHub = true
    try {
      const probe = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
      try {
        // Another device's deploy or update may have every remote in the middle of its install. The hub knows;
        // the flags above do not, and this Mac's launchctl does not ask the hub. The sentence says what the hub
        // answers to a restart asked of it. A hub that does not answer runs no job.
        if (await probe.listRemoteServers().then(list => list.running_job_id, () => null)) throw new Error(t('hub.restartJobRunning'))
        if (!force) {
          const running = await probe.health().then(health => health.active?.length ?? 0, () => null)
          if (running !== 0) return { restarted: false, running }
        }
      } finally {
        probe.dispose()
      }
      await this.restartHubAndAwaitNewInstance(hub)
    } finally {
      this.restartingHub = false
    }
    appLog('hub', 'restarted the hub')
    // As after Start: every profile re-checks now instead of on the next poll.
    if (this.hubProfile()?.id === this.activeProfileId) await this.runBackgroundRefresh(this.captureScope())
    this.requestInactiveProfileHealthSweep()
    return { restarted: true, running: 0 }
  }

  private async restartHubAndAwaitNewInstance(hub: PublicServerProfile): Promise<void> {
    const client = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
    try {
      const health = await client.health().catch(() => null)
      const previous = health?.server_instance_id ?? null
      // load-bearing: a mirrored hub runs on the other Mac, out of reach of this Mac's launchctl; a local hub that
      // advertises `update_all_hub_first` also owns `/hub/restart` so it can rebuild Rust from the main worktree first.
      if (this.settings.mirrorHubUrl() || health?.capabilities?.remote_servers_v1?.update_all_hub_first) {
        const started = await client.restartHub()
        if (started.job_id) {
          const buildDeadline = Date.now() + 45 * 60_000
          let unansweredUntil = 0
          for (;;) {
            const sent = Date.now()
            let status: RemoteServerDeployJob
            try {
              status = await client.remoteDeployStatus(started.job_id)
            } catch (error) {
              // 404 means the hub/worker already restarted and cleared in-memory jobs.
              if (error instanceof ServerError && error.status === 404) break
              if (error instanceof ServerError && error.status < 500) throw error
              unansweredUntil ||= sent + HUB_NO_ANSWER_MS
              if (sent > unansweredUntil) throw new Error(t('hub.jobNoAnswer', { minutes: HUB_NO_ANSWER_MS / 60_000, error: errorText(error) }))
              await new Promise(resolve => setTimeout(resolve, 1_000))
              continue
            }
            unansweredUntil = 0
            if (status.error) throw new Error(status.error)
            if (status.restarting || status.done) break
            if (Date.now() > buildDeadline) throw new Error('Hub rebuild before restart timed out.')
            await new Promise(resolve => setTimeout(resolve, 1_000))
          }
        }
      } else {
        await startLocalServerAgent(true)
      }
      await this.awaitNewHubInstance(client, previous)
    } finally {
      client.dispose()
    }
  }

  /**
   * Only a new instance id proves a hub restart: the stopping process may still answer. Two minutes, as the hub
   * gives a redeployed remote.
   */
  private async awaitNewHubInstance(client: AgentServerClient, previous: string | null): Promise<void> {
    const deadline = Date.now() + 120_000
    for (;;) {
      const current = await hubInstanceId(client)
      if (current !== null && current !== previous) break
      if (Date.now() > deadline) throw new Error('The hub did not come back within 2 minutes of its restart.')
      await new Promise(resolve => setTimeout(resolve, 1_000))
    }
  }

  /**
   * Server list "Update & redeploy all": launchd restarts the hub on the server code on disk, the hub redeploys
   * its remotes from it, and the CLIs update on all of them. The restarts stop running chats and background
   * work, so without `force` it stops at the servers that have some and returns them with their running chats
   * (0: a remote with background work only; null: could not be checked).
   */
  async updateAndRedeployAll(
    force: boolean,
    onProgress: (value: ServerUpdateAllProgress) => void
  ): Promise<ServerRunningChats[]> {
    const hub = this.hubProfile()
    if (!hub) throw new Error('Update & redeploy all needs the local server.')
    if (this.updatingAll) throw new Error('Update & redeploy all is already running.')
    if (this.restartingHub) throw new Error('The local server is already restarting.')
    // The hub restart would end it.
    if (this.remoteDeploy) throw new Error('A remote server deployment is already running.')
    this.updatingAll = true
    try {
      const hubClient = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
      try {
        if ((await hubClient.health().catch(() => null))?.capabilities?.remote_servers_v1?.update_all_hub_first) {
          // The hub runs the whole update as one job: it restarts, and its new process redeploys the remotes
          // (those that cannot share a home at the same time) and updates the CLIs on all of them. The job also
          // ends when this app stops following it, and a server list opened again follows it. The steps below are
          // for a hub from before that job: this app restarts it and redeploys one remote at a time.
          const started = await hubClient.startHubUpdateAll(force)
          if ('running' in started) return started.running.map(server => ({ name: server.name ?? hub.name, running: server.running }))
          this.updatingAllJobId = started.job_id
          onProgress({ profileId: hub.id, step: 'restart' })
          await this.followHubJobRows(hub, hubClient, started.job_id, true, row => onProgress(row.finished
            ? { profileId: row.profileId, step: 'done', failed: row.finished.failed, message: row.message }
            : { profileId: row.profileId, step: 'redeploy', message: row.message }))
          this.requestInactiveProfileHealthSweep()
          return []
        }
      } finally {
        hubClient.dispose()
      }
      const remotes = this.settings.listProfiles().filter(profile => isHubRemoteUrl(hub.serverUrl, profile.serverUrl))
      if (!force) {
        const client = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
        try {
          const running = (await Promise.all([
            // The hub restarts without a wait, so it is asked about by its running chats. Unreachable says nothing about them.
            client.health().then(health => health.active?.length ?? 0, () => null).then(count => ({ name: hub.name, running: count, waits: count !== 0 })),
            ...remotes.map(async remote => ({ name: remote.name, ...await this.remoteRunningWork(client, hubRemoteId(hub.serverUrl, remote.serverUrl) ?? '') }))
          ])).filter(server => server.waits).map(({ name, running }) => ({ name, running }))
          if (running.length) return running
        } finally {
          client.dispose()
        }
      }

      onProgress({ profileId: hub.id, step: 'restart' })
      await this.restartHubAndAwaitNewInstance(hub)
      appLog('hub', 'restarted the hub for update & redeploy all')

      const updateClis = async (profile: PublicServerProfile, redeployError?: string, redeployCliFailures: string[] = []) => {
        const results = redeployError ? [`redeploy: ${redeployError}`] : []
        let failed = Boolean(redeployError)
        const backends: ('claude' | 'codex' | 'cursor' | 'gemini')[] = ['claude', 'codex', 'cursor']
        try {
          const probe = this.clientFactory(profile.serverUrl, await this.settings.accessTokenForConnectionAsync(profile.id))
          try { if (geminiBackendSupported(await probe.health())) backends.push('gemini') } finally { probe.dispose() }
        } catch (error) {
          failed = true
          results.push(`Antigravity capability: ${errorText(error)}`)
        }
        // A redeploy's own CLI step stops waiting for a slow CLI after 3 minutes, and the server, which runs one CLI
        // update at a time, still runs it: asked at once, every CLI here would be refused. The server stops a CLI
        // itself after 10 minutes, so the refusal ends within this wait.
        const refusedUntil = Date.now() + CLI_UPDATE_RUNNING_WAIT_MS
        let waitEndedAt: string | undefined
        for (const backend of backends) {
          onProgress({ profileId: profile.id, step: backend })
          for (;;) {
            try {
              results.push((await this.updateServerRuntimeCli(profile.id, backend)).diagnostic.version ?? backend)
            } catch (error) {
              if (error instanceof ServerError && error.status === 409 && error.message === CLI_UPDATE_RUNNING) {
                if (Date.now() < refusedUntil) {
                  await new Promise(resolve => setTimeout(resolve, CLI_UPDATE_RUNNING_RETRY_MS))
                  continue
                }
                waitEndedAt = backend
              }
              failed = true
              results.push(`${backend}: ${errorText(error)}`)
            }
            break
          }
          // The CLIs after this one would be refused the same way.
          if (waitEndedAt) break
        }
        // The redeploy's own CLI step asked for CLIs this loop asks for too, so this loop's outcome for a CLI replaces
        // what the redeploy reported about it: the row is this loop's results. Only a loop refused until its wait
        // ran out at the first CLI has no outcome to show (the usual case: the server still runs the update the
        // redeploy stopped waiting for), and then the redeploy's failures come first.
        if (waitEndedAt === backends[0]) results.unshift(...redeployCliFailures)
        onProgress({ profileId: profile.id, step: 'done', failed, message: results.join(' · ') })
      }
      // The hub deploys one remote at a time. A remote's CLIs update right after its redeploy, even a failed one:
      // every server's CLIs were asked for.
      const updates = [updateClis(hub)]
      for (const remote of remotes) {
        // `force` here is the user's answer: an update nobody confirmed (nothing ran at the check above) leaves a
        // remote whose work started since to the hub's wait.
        const redeploy = await this.redeployHubRemote(remote.id, true, value => onProgress({ profileId: remote.id, step: 'redeploy', message: value.message }), force)
          .then(result => ({ error: undefined, cliFailures: result.cliFailures }), error => ({ error: errorText(error), cliFailures: undefined }))
        updates.push(updateClis(remote, redeploy.error, redeploy.cliFailures))
      }
      await Promise.all(updates)
      return []
    } finally {
      this.updatingAll = false
      this.updatingAllJobId = null
    }
  }

  /**
   * Server list "Edit" with a new SSH host or install dir: the hub moves one of its remotes under the same id
   * and deploys there (server/remote_servers.py); chats stay with the previous install. The new install's
   * identity is adopted like any identity change behind the hub. Cancel stops it as it stops an add.
   */
  async moveHubRemote(
    profileId: string,
    input: RemoteServerMoveInput,
    onProgress: (value: ServerSetupProgress) => void
  ): Promise<string[]> {
    const hub = this.hubProfile()
    // An undefined id would fall back to the active profile in SettingsStore.
    if (typeof profileId !== 'string' || !this.settings.getProfile(profileId)) throw new Error('Unknown server profile.')
    const serverUrl = this.settings.serverUrl(profileId)
    if (!hub || !isHubRemoteUrl(hub.serverUrl, serverUrl)) throw new Error('Only servers the hub manages can be moved.')
    if (this.remoteDeploy) throw new Error('A remote server deployment is already running.')
    // The hub profile's own token: a rotated hub token is not copied into existing remote profiles.
    const client = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
    // What the CLI step of the move's deploy could not do.
    let cliFailures: string[] = []
    try {
      const remoteId = serverUrl.slice(`${normalizeServerURL(hub.serverUrl)}/api/remote/`.length)
      const { job_id: jobId } = await client.moveRemoteServer(remoteId, input)
      // No job: the hub already has this host and install dir.
      if (!jobId) return cliFailures
      this.remoteDeploy = { client, jobId, cancelled: false }
      const job = await this.followHubJob(client, jobId, onProgress)
      // The hub moved its entry before deploying, so the profile follows even a failed deploy. A reconcile
      // in flight may have listed the hub before the move; joining it would keep the old host.
      await this.hubReconcile?.catch(() => undefined)
      await this.reconcileHubRemotes({ profileId: hub.id, serverUrl: hub.serverUrl, client }, () => true)
      // Saving the same place again would change nothing on the hub.
      if (job.error) throw new Error(`${job.error} The hub already points this server at the new place; Redeploy retries the deploy there.`)
      cliFailures = job.cli_failures ?? []
    } finally {
      if (this.remoteDeploy?.client === client) this.remoteDeploy = null
      client.dispose()
    }
    this.requestInactiveProfileHealthSweep()
    return cliFailures
  }

  async updateServer(profileId: string, patch: UpdateServerProfilePatch): Promise<PublicServerProfile> {
    return patch.resetServerIdentity || this.profileAuthorityOperations.has(profileId)
      ? this.withProfileAuthorityOperation(profileId, () => this.updateServerOnce(profileId, patch))
      : this.updateServerOnce(profileId, patch)
  }

  private async updateServerOnce(profileId: string, patch: UpdateServerProfilePatch): Promise<PublicServerProfile> {
    this.requireProfileNotRemoving(profileId)
    const before = this.settings.getProfile(profileId)
    if (patch.resetServerIdentity && profileId === this.activeProfileId) {
      throw new Error('Reopen the active server while resetting its identity so the old connection can be retired safely.')
    }
    // Commit the durable trust reset before deleting any authority-owned data.
    // Once this succeeds, cleanup is deliberately irreversible: restoring the
    // old identity after a partial purge would recreate trust with missing data.
    const profile = this.persistServerUpdate(profileId, patch)
    if (patch.accessToken && patch.accessToken !== '__KEEP__' && profile.serverUrl === this.hubUrl()) this.copyHubTokenToRemotes(patch.accessToken)
    try {
      await this.syncSshHostAlias(before, this.settings.getProfile(profileId))
    } catch (error) {
      // Forward SSH could not resolve the host: leave it off rather than claim an alias that does not work.
      if (patch.sshForward) { this.settings.updateProfile(profileId, { sshForward: false }); this.emitProfiles() }
      throw error
    }
    if (before && profileConnectionChanged(before, patch)) {
      this.disposeZedTunnel(profileId)
      this.invalidateProfileHealthProbe(profileId)
      this.setProfileRuntime(profileId, {
        connectionState: 'cached',
        lastConnectionError: null,
        lastConnectionCheckedAt: null
      })
    }
    if (patch.resetServerIdentity) {
      const cleanupError = await this.cleanupRetiredProfileAuthority(profileId, [
        ...(this.pendingProfileAuthorityNamespaces.get(profileId) ?? []),
        fallbackNamespace(profileId),
        before?.serverIdentity?.trim() || ''
      ])
      if (cleanupError) {
        this.setProfileRuntime(profileId, {
          connectionState: 'cached',
          lastConnectionError: `The server identity was reset, but some retired local data could not be removed: ${cleanupError}`,
          lastConnectionCheckedAt: null
        })
      }
    }
    this.emitProfiles()
    return this.settings.getProfile(profileId, this.runtimeForProfile(profileId)) ?? profile
  }

  /** Keeps this Mac's SSH alias file in step with a profile: renamed, retargeted, turned off or removed. */
  private async syncSshHostAlias(before: PublicServerProfile | null | undefined, after: PublicServerProfile | null | undefined): Promise<void> {
    const was = before ? sshHostAlias(before) : null
    const now = after ? sshHostAlias(after) : null
    if (was && was !== now) removeSshHost(was)
    if (now && after?.sshHost) await writeSshHost(now, after.sshHost)
  }

  async updateServerAndSwitch(profileId: string, patch: UpdateServerProfilePatch): Promise<ProfileBootstrapPayload> {
    const intent = ++this.profileSelectionIntent
    this.profileSwitchesInFlight += 1
    try {
      return await (patch.resetServerIdentity
        || this.profileAuthorityOperations.has(profileId)
        || this.pendingProfileAuthorityNamespaces.has(profileId)
        ? this.withProfileAuthorityOperation(profileId, () => this.updateServerAndSwitchOnce(profileId, patch, intent))
        : this.updateServerAndSwitchOnce(profileId, patch, intent))
    } finally {
      this.profileSwitchesInFlight -= 1
    }
  }

  private async updateServerAndSwitchOnce(profileId: string, patch: UpdateServerProfilePatch, intent: number): Promise<ProfileBootstrapPayload> {
    this.requireProfileNotRemoving(profileId)
    let revision = this.settings.connectionRevision(profileId)
    this.assertProfileSelection(profileId, intent, revision)
    const before = this.settings.getProfile(profileId)
    if (!before) throw new Error(`Unknown server profile: ${profileId}`)
    const nextServerUrl = patch.serverUrl === undefined ? this.settings.serverUrl(profileId) : normalizeServerURL(patch.serverUrl)
    const nextAccessToken = patch.accessToken === undefined || patch.accessToken === '__KEEP__'
      ? await this.settings.accessTokenForConnectionAsync(profileId)
      : patch.accessToken ?? ''
    this.assertProfileSelection(profileId, intent, revision)
    const nextClient = this.clientFactory(nextServerUrl, nextAccessToken)
    const resettingIdentity = patch.resetServerIdentity === true
    const retryingRetiredCleanup = this.pendingProfileAuthorityNamespaces.has(profileId)
    const resettingActiveProfile = resettingIdentity && profileId === this.activeProfileId
    const retainedPendingNamespaces = this.profileResetPending?.profileId === profileId
      ? this.profileResetPending.retiredNamespaces
      : []
    const retiredNamespaces = [...new Set([
      ...(this.pendingProfileAuthorityNamespaces.get(profileId) ?? []),
      ...retainedPendingNamespaces,
      fallbackNamespace(profileId),
      before.serverIdentity?.trim() || ''
    ].filter(Boolean))]
    let preActivationCleanupError: string | null = null
    try {
      if (resettingActiveProfile) {
        const { resetServerIdentity: _resetServerIdentity, ...connectionPatch } = patch
        this.persistServerUpdate(profileId, connectionPatch)
        revision = this.settings.connectionRevision(profileId)
      } else {
        this.persistServerUpdate(profileId, patch)
        revision = this.settings.connectionRevision(profileId)
        if (resettingIdentity || retryingRetiredCleanup) {
          preActivationCleanupError = await this.cleanupRetiredProfileAuthority(profileId, retiredNamespaces)
        }
      }
      if (profileConnectionChanged(before, patch)) this.disposeZedTunnel(profileId)
      this.assertProfileSelection(profileId, intent, revision)
    } catch (error) {
      nextClient.dispose()
      throw error
    }
    const scope = this.activateProfile(
      profileId,
      true,
      true,
      nextClient,
      undefined,
      resettingIdentity || retryingRetiredCleanup ? fallbackNamespace(profileId) : undefined,
      resettingActiveProfile || preActivationCleanupError ? retiredNamespaces : undefined
    )
    // After the hub is active: copying earlier would reactivate an active remote and supersede this switch.
    if (patch.accessToken && patch.accessToken !== '__KEEP__' && this.settings.serverUrl(profileId) === this.hubUrl()) this.copyHubTokenToRemotes(patch.accessToken)
    if (resettingIdentity) {
      let authorityReset = !resettingActiveProfile
      try {
        if (resettingActiveProfile) {
          // The old generation is already fenced and its buffered events have
          // been flushed. Persist the trust reset before any irreversible
          // Teamspace or local-cache deletion.
          this.persistServerUpdate(profileId, { resetServerIdentity: true })
          authorityReset = true
        }
      } catch (error) {
        this.recordProfileTransitionWarning(
          `The server profile reopened, but its prior identity could not be reset safely: ${errorText(error)}`
        )
        this.sessions = []
        this.jobs = []
        this.runtimeCatalog = null
        this.health = null
        this.focusedSessionId = null
      }
      if (authorityReset) {
        const cleanupError = resettingActiveProfile
          ? await this.cleanupRetiredProfileAuthority(profileId, retiredNamespaces)
          : preActivationCleanupError
        this.assertCurrentScope(scope)
        if (cleanupError) {
          this.recordProfileTransitionWarning(
            `The server identity was reset, but some retired local data could not be removed: ${cleanupError}`
          )
          // Keep this exact replacement generation empty and validation-fenced.
          // An explicit retry can finish cleanup using the retained namespaces;
          // after restart, server-identity-bound cache keys keep any orphaned
          // bytes unreachable by a replacement authority.
          this.profileResetPending = {
            profileId: scope.profileId,
            generation: scope.generation,
            retiredNamespaces
          }
          this.sessions = []
          this.jobs = []
          this.runtimeCatalog = null
          this.health = null
          this.focusedSessionId = null
          return this.loadCachedBootstrap(scope)
        }
        try {
          this.replaceScopeNamespace(scope, fallbackNamespace(profileId))
        } catch (error) {
          // The durable identity and Teamspace authority are already reset.
          // Keep the fenced replacement scope on its fallback namespace and
          // return a coherent empty-cache payload instead of rolling trust back.
          this.serverId = fallbackNamespace(profileId)
          scope.namespace = this.serverId
          this.sessions = []
          this.jobs = []
          this.runtimeCatalog = null
          this.health = null
          this.focusedSessionId = null
          this.recordProfileTransitionWarning(
            `The server identity was reset, but its replacement local cache could not be loaded: ${errorText(error)}`
          )
        }
        this.validatedGeneration = null
        if (this.profileResetPending?.profileId === scope.profileId && this.profileResetPending.generation === scope.generation) {
          this.profileResetPending = null
        }
      }
    }
    return this.loadCachedBootstrap(scope)
  }

  async removeServer(profileId: string): Promise<boolean> {
    const current = this.profileRemovals.get(profileId)
    if (current) return current
    const removal = this.withProfileAuthorityOperation(profileId, () => this.removeServerOnce(profileId))
    this.profileRemovals.set(profileId, removal)
    try {
      return await removal
    } finally {
      if (this.profileRemovals.get(profileId) === removal) this.profileRemovals.delete(profileId)
    }
  }

  private async removeServerOnce(profileId: string): Promise<boolean> {
    if (profileId === this.activeProfileId) {
      throw new Error('Switch to another server before removing the active profile.')
    }
    if (!this.settings.getProfile(profileId)) throw new Error(`Unknown server profile: ${profileId}`)
    const teamHubCleanup = await this.removeTeamHubProfile(profileId)
    if (teamHubCleanup?.cleanupWarning) {
      throw new Error(`Teamspace authority was removed, but its private attachment cache could not be deleted. Retry removing this server profile. ${teamHubCleanup.cleanupWarning}`)
    }
    try {
      if (profileId === this.activeProfileId) {
        throw new Error('Switch to another server before removing the active profile.')
      }
      const profile = this.settings.getProfile(profileId)
      if (!profile) throw new Error(`Unknown server profile: ${profileId}`)
      const alias = sshHostAlias(profile)
      if (alias) removeSshHost(alias)
      const cacheNamespaces = [
        ...(this.pendingProfileAuthorityNamespaces.get(profileId) ?? []),
        fallbackNamespace(profileId),
        profile.serverIdentity?.trim() || ''
      ]
      // Cache authority is removed before the durable profile. If settings
      // persistence subsequently fails, safe cache loss is preferable to
      // retaining confidential rows for a profile the user chose to remove.
      this.cache.removeServerNamespaces(cacheNamespaces)
      this.canvasCache.removeServerNamespaces(cacheNamespaces)
      this.settings.removeProfile(profileId)
      this.disposeZedTunnel(profileId)
      this.sideQuestions.cancelProfile(profileId)
      await this.sweepProfileBrowserPartitions(profileId)
    } catch (error) { throw error }
    this.invalidateProfileHealthProbe(profileId)
    this.profileHealthAccessTokens.delete(profileId)
    this.profileRuntime.delete(profileId)
    this.pendingProfileAuthorityNamespaces.delete(profileId)
    this.emitProfiles()
    return true
  }

  async reorderServers(profileIds: string[]): Promise<PublicServerProfile[]> {
    // A reconcile already in flight listed the hub's previous order; joining it would undo this drag.
    await this.hubReconcile?.catch(() => undefined)
    // Every device lists the hub's remotes in the registry's order: the hub takes the one chosen here
    // first, so a failed write leaves this Mac showing the order the hub still has.
    const hub = this.hubProfile()
    if (hub) {
      const ids = profileIds.map(id => hubRemoteId(hub.serverUrl, this.settings.getProfileMetadata(id)?.serverUrl ?? '')).filter((id): id is string => id !== null)
      if (ids.length) {
        const client = this.clientFactory(hub.serverUrl, await this.settings.accessTokenForConnectionAsync(hub.id))
        try { await client.reorderRemoteServers(ids) } finally { client.dispose() }
      }
    }
    this.settings.reorderProfiles(profileIds)
    this.emitProfiles()
    return this.publicProfiles()
  }

  async switchServer(profileId: string, force = false): Promise<ProfileBootstrapPayload> {
    const intent = ++this.profileSelectionIntent
    this.requireProfileNotRemoving(profileId)
    this.profileSwitchesInFlight += 1
    try {
      return await (this.profileAuthorityOperations.has(profileId) || this.pendingProfileAuthorityNamespaces.has(profileId)
        ? this.withProfileAuthorityOperation(profileId, () => this.switchServerOnce(profileId, force, intent))
        : this.switchServerOnce(profileId, force, intent))
    } finally {
      this.profileSwitchesInFlight -= 1
    }
  }

  private async switchServerOnce(profileId: string, force: boolean, intent: number): Promise<ProfileBootstrapPayload> {
    this.requireProfileNotRemoving(profileId)
    const revision = this.settings.connectionRevision(profileId)
    this.assertProfileSelection(profileId, intent, revision)
    const token = await this.settings.accessTokenForConnectionAsync(profileId)
    this.assertProfileSelection(profileId, intent, revision)
    const pendingNamespaces = this.pendingProfileAuthorityNamespaces.get(profileId)
    const cleanupError = pendingNamespaces
      ? await this.cleanupRetiredProfileAuthority(profileId, pendingNamespaces)
      : null
    this.assertProfileSelection(profileId, intent, revision)
    const nextClient = force || pendingNamespaces || profileId !== this.activeProfileId
      ? this.clientFactory(this.settings.serverUrl(profileId), token)
      : undefined
    const scope = this.activateProfile(
      profileId,
      true,
      force || Boolean(pendingNamespaces),
      nextClient,
      undefined,
      cleanupError ? fallbackNamespace(profileId) : undefined,
      cleanupError ? pendingNamespaces : undefined
    )
    if (cleanupError) {
      this.recordProfileTransitionWarning(
        `The server identity was reset, but some retired local data could not be removed: ${cleanupError}`
      )
    }
    return this.loadCachedBootstrap(scope)
  }

  async refreshServer(profileId: string, profileGeneration: number): Promise<ProfileBootstrapPayload> {
    const scope = this.requireProfileScope(profileId, profileGeneration)
    if (this.profileResetIsPending(scope)) {
      throw new Error('This server profile is waiting for its prior identity reset to finish. Retry the identity reset before reconnecting.')
    }
    await this.refreshAll(false, true, scope)
    return this.loadCachedBootstrap(this.requireProfileScope(profileId, profileGeneration))
  }

  async previewChatShare(expected: WorkspaceProfileScope, sessionId: string) {
    return this.withWorkspaceScope(expected, client => client.previewChatShare(sessionId))
  }

  async listChatShares(expected: WorkspaceProfileScope, sessionId: string, mode: ChatShareMode) {
    return this.withWorkspaceScope(expected, client => client.listChatShares(sessionId, mode))
  }

  async createChatShare(expected: WorkspaceProfileScope, sessionId: string, input: CreateChatShareInput) {
    return this.withWorkspaceScope(expected, client => client.createChatShare(sessionId, input))
  }

  async revokeChatShare(expected: WorkspaceProfileScope, sessionId: string, mode: ChatShareMode, shareId: string) {
    await this.withWorkspaceScope(expected, client => client.revokeChatShare(sessionId, mode, shareId))
  }

  async serverRestartStatus(expected: WorkspaceProfileScope): Promise<ServerRestartStatus> {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    const status = await scope.client.serverRestartStatus()
    this.assertCurrentScope(scope)
    return status
  }

  async restartServer(
    expected: WorkspaceProfileScope,
    expectedServerInstanceId: string,
    forceConfirmation?: ServerForceRestartConfirmation
  ): Promise<ProfileBootstrapPayload> {
    const selectionIntent = ++this.profileSelectionIntent
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)

    const expectedIdentity = this.settings.serverIdentity(scope.profileId)
    const currentIdentity = this.health?.server_identity?.trim() || null
    const currentInstanceId = this.health?.server_instance_id?.trim() || null
    const requestedInstanceId = expectedServerInstanceId.trim()
    const expectedServerUrl = this.settings.serverUrl(scope.profileId)
    // Resolve the durable credential before the one-shot restart POST. An
    // unreadable Keychain item must stop here: posting with the already-active
    // client and then probing with an empty token would restart the server but
    // strand this profile offline afterward.
    const expectedCredentialRevision = this.settings.connectionRevision(scope.profileId)
    const expectedAccessToken = await this.settings.accessTokenForConnectionAsync(scope.profileId)
    this.assertCurrentScope(scope)
    const capability = this.health?.capabilities?.server_restart
    const capabilityVersion = capability && typeof capability === 'object' && !Array.isArray(capability)
      && typeof capability.version === 'number' && Number.isFinite(capability.version)
      ? capability.version
      : 0

    if (!expectedIdentity || expectedIdentity !== currentIdentity || (expected.serverIdentity ?? null) !== expectedIdentity) {
      throw staleProfileError()
    }
    if (!requestedInstanceId || requestedInstanceId !== currentInstanceId) {
      throw new Error('The active AgentsServer instance changed before the restart was confirmed. Refresh Settings and try again.')
    }
    if (!capability || capabilityVersion < 1 || capability.available !== true) {
      throw new Error(capability?.message || 'This AgentsServer version does not support managed restart.')
    }
    const forced = forceConfirmation !== undefined
    const expectedBlockerRevision = forceConfirmation?.expectedBlockerRevision?.trim() || ''
    const expectedUpdateScheduleId = forceConfirmation?.expectedUpdateScheduleId?.trim() || ''
    if (forced && (
      capabilityVersion < 2
      || capability.force_restart !== true
      || capability.force_confirmation_required !== true
    )) {
      throw new Error('This AgentsServer version does not support explicitly confirmed force restart.')
    }
    if (forced && (
      forceConfirmation?.force !== true
      || forceConfirmation.forceConfirmed !== true
    )) {
      throw new Error('Force restart requires an explicit confirmation.')
    }
    // The blocker revision is an audit hint, not a precondition: a wedged
    // server may not be able to serve a fresh snapshot, and that is exactly
    // when the operator needs force restart. An omitted revision is allowed
    // (the server audits the omission, 0.1.26-beta.30+); a malformed one is
    // still refused because it means the renderer did not review a snapshot.
    if (forced && expectedBlockerRevision && !/^[0-9a-f]{64}$/.test(expectedBlockerRevision)) {
      throw new Error('Force restart requires a fresh, explicitly confirmed blocker snapshot revision, or none when the server cannot provide one.')
    }
    if (forced && expectedUpdateScheduleId && !/^[0-9a-f]{32}$/.test(expectedUpdateScheduleId)) {
      throw new Error('Update-now restart requires the exact 32-character lowercase update schedule ID.')
    }
    if (forced && expectedUpdateScheduleId && serverCapabilityVersion(this.health?.capabilities?.server_updates) < 11) {
      throw new Error('Update or reconnect AgentsServer before forcing a queued update to install now.')
    }
    const blockerRevisionForRequest = expectedBlockerRevision || null
    const updateScheduleIdForRequest = expectedUpdateScheduleId || null
    const assertRestartScope = (): void => {
      this.assertCurrentScope(scope)
      if (
        this.profileSelectionIntent !== selectionIntent
        || this.settings.serverIdentity(scope.profileId) !== expectedIdentity
        || this.settings.serverUrl(scope.profileId) !== expectedServerUrl
        || this.settings.connectionRevision(scope.profileId) !== expectedCredentialRevision
      ) throw staleProfileError()
    }
    assertRestartScope()

    const requestId = randomUUID()
    const reconnectClient = this.clientFactory(
      expectedServerUrl,
      expectedAccessToken
    )
    let reconnectClientWasAdopted = false
    let ambiguousRequestError: unknown = null
    try {
      let accepted: ServerRestartStatus | null = null
      try {
        const restartRequest: ServerRestartRequest = {
          request_id: requestId,
          expected_server_identity: expectedIdentity,
          expected_server_instance_id: requestedInstanceId,
          confirmed: true,
          ...(forced ? {
            force: true as const,
            force_confirmed: true as const,
            ...(blockerRevisionForRequest ? { expected_blocker_revision: blockerRevisionForRequest } : {}),
            ...(updateScheduleIdForRequest ? { expected_update_schedule_id: updateScheduleIdForRequest } : {})
          } : {})
        }
        accepted = await scope.client.restartServer(restartRequest)
        assertRestartScope()
      } catch (error) {
        assertRestartScope()
        if (error instanceof ServerError) throw error
        // The server may close its listener before the accepted response reaches
        // Electron. The POST is deliberately never retried; only fresh health
        // reads are safe after an ambiguous transport failure. A schedule-bound
        // update is stricter: observing a new boot cannot prove that the server
        // atomically armed the exact reservation, so it must have the v11
        // acceptance receipt before this client can report success.
        ambiguousRequestError = error
      }

      if (updateScheduleIdForRequest && ambiguousRequestError) {
        throw new Error('AgentsServer did not return the required confirmation for the exact queued update reservation. The update may still be starting; refresh update status before trying again.')
      }

      if (accepted) {
        if (
          (updateScheduleIdForRequest && accepted.request_id !== requestId)
          || (accepted.request_id && accepted.request_id !== requestId)
        ) {
          throw new Error('AgentsServer returned a restart status for a different request.')
        }
        if (
          updateScheduleIdForRequest
          && (
            accepted.phase !== 'accepted'
            || accepted.forced !== true
            || accepted.update_schedule_id !== updateScheduleIdForRequest
          )
        ) {
          throw new Error('AgentsServer did not confirm the exact queued update reservation for this restart.')
        }
        if (accepted.phase === 'idle' || accepted.phase === 'failed') {
          throw new Error(accepted.message || 'AgentsServer did not accept the restart request.')
        }
      }

      const deadline = Date.now() + this.serverRestartReconnectTimeoutMs
      let oldServerWasReachable = false
      while (Date.now() <= deadline) {
        assertRestartScope()
        const probeBudgetMs = deadline - Date.now()
        if (probeBudgetMs <= 0) break
        let nextHealth: Health | null = null
        try {
          nextHealth = await this.readActivityHealth(scope, () => reconnectClient.health(
            Math.max(1, Math.min(this.serverRestartHealthTimeoutMs, probeBudgetMs)),
            'error'
          ))
        } catch { /* A disconnect is expected while the managed service restarts. */ }
        assertRestartScope()

        if (nextHealth?.ok === true) {
          const nextIdentity = nextHealth.server_identity?.trim() || null
          const nextInstanceId = nextHealth.server_instance_id?.trim() || null
          if (nextIdentity !== expectedIdentity) {
            throw new Error(`The endpoint came back as a different server (${nextIdentity || 'unverified identity'}). AgentsDock did not reconnect this profile.`)
          }
          if (nextInstanceId && nextInstanceId !== requestedInstanceId) {
            assertRestartScope()
            const restartedScope = this.activateProfile(scope.profileId, false, true, reconnectClient)
            reconnectClientWasAdopted = true
            const adoptedScope = this.adoptHealth(restartedScope, nextHealth)
            this.setProfileRuntime(adoptedScope.profileId, {
              connectionState: connectionStateForHealth(nextHealth),
              lastConnectionError: connectionWarningForHealth(nextHealth),
              lastConnectionCheckedAt: Date.now()
            })
            this.emitConnection(adoptedScope, true, nextHealth)
            this.assertCurrentScope(adoptedScope)
            const bootstrap = this.loadCachedBootstrap(adoptedScope)
            void this.refreshAll(false, true, adoptedScope)
            // A restart is the usual way a provider CLI upgrade takes effect,
            // so refresh the model list instead of leaving the pre-restart
            // cache in place for another 15 minutes.
            void this.refreshRuntime(true, true, adoptedScope)
            return bootstrap
          }
          oldServerWasReachable = true
        }

        const remainingMs = deadline - Date.now()
        if (remainingMs <= 0) break
        await restartDelay(Math.min(this.serverRestartPollDelayMs, remainingMs))
      }

      assertRestartScope()
      if (ambiguousRequestError) {
        throw new Error('The restart request was not confirmed, and AgentsDock could not verify a new server instance within 45 seconds. The server may still be restarting; check its service before retrying.')
      }
      if (oldServerWasReachable) {
        throw new Error('AgentsServer did not restart within 45 seconds. The same server instance is still reachable, and no second restart request was sent.')
      }
      throw new Error('Restart was requested, but AgentsDock could not reconnect to a new server instance within 45 seconds. Check the server service before retrying.')
    } finally {
      if (!reconnectClientWasAdopted) reconnectClient.dispose()
    }
  }

  async serverUpdateStatus(): Promise<ServerUpdateStatus> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const target = this.serverUpdateTarget(scope)
    const status = await scope.client.serverUpdateStatus(target)
    this.assertServerUpdateTarget(scope, target, status)
    return status
  }

  coordinatedUpdateProfiles(): CoordinatedProfile[] {
    return this.settings.listProfiles().map(profile => ({ id: profile.id, name: profile.name,
      serverIdentity: profile.serverIdentity ?? null, active: profile.id === this.activeProfileId }))
  }

  async coordinatedUpdateConnection(profile: CoordinatedProfile): Promise<CoordinatedConnection> {
    this.requireProfileNotRemoving(profile.id)
    const metadata = this.settings.getProfileMetadata(profile.id)
    if (!metadata || metadata.serverIdentity !== profile.serverIdentity
      || this.pendingProfileAuthorityNamespaces.has(profile.id)) throw staleProfileError()
    const revision = this.settings.connectionRevision(profile.id)
    const assertCurrent = (): void => {
      const current = this.settings.getProfileMetadata(profile.id)
      if (!current || current.serverUrl !== metadata.serverUrl || current.serverIdentity !== profile.serverIdentity
        || this.settings.connectionRevision(profile.id) !== revision
        || this.profileRemovals.has(profile.id) || this.pendingProfileAuthorityNamespaces.has(profile.id)) throw staleProfileError()
    }
    const token = await this.settings.accessTokenForConnectionAsync(profile.id)
    assertCurrent()
    const url = new URL(metadata.serverUrl)
    return { client: this.clientFactory(metadata.serverUrl, token), assertCurrent,
      loopback: url.protocol === 'http:' && isLoopbackHostname(url.hostname) }
  }

  async checkServerUpdate(track?: ServerUpdateTrack): Promise<ServerUpdateStatus> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const target = this.serverUpdateTarget(scope)
    const status = await scope.client.checkServerUpdate(track, target)
    this.assertServerUpdateTarget(scope, target, status)
    return status
  }

  async startServerUpdate(version?: string, track?: ServerUpdateTrack, whenIdle = false): Promise<ServerUpdateStatus> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const target = this.serverUpdateTarget(scope, true)
    let status: ServerUpdateStatus
    try {
      // Older signed updaters admit only an immediate, idle-checked request.
      // Keep their request shape intact; a busy response is returned to the UI.
      const supportsWhenIdle = serverCapabilityVersion(this.health?.capabilities?.server_updates) >= 7
      status = await scope.client.startServerUpdate(version, track, whenIdle && supportsWhenIdle, target)
    } catch (error) {
      // Electron IPC preserves the message but not ServerError.status. Retain
      // authoritative HTTP evidence without relabeling transport failures.
      if (error instanceof ServerError) throw new Error(`HTTP ${error.status}: ${error.message}`)
      throw error
    }
    this.assertServerUpdateTarget(scope, target, status)
    return status
  }

  async cancelServerUpdate(scheduleId: string): Promise<ServerUpdateStatus> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const target = this.serverUpdateTarget(scope, true)
    const status = await scope.client.cancelServerUpdate(scheduleId, target)
    this.assertServerUpdateTarget(scope, target, status)
    return status
  }

  private serverUpdateTarget(scope: ConnectionScope, required = false): ServerUpdateTarget | undefined {
    this.assertCurrentScope(scope)
    const capabilityVersion = serverCapabilityVersion(this.health?.capabilities?.server_updates)
    if (capabilityVersion < 9) {
      if (required && !this.legacyServerUpdateAllowed(scope, capabilityVersion)) {
        throw new Error('Update or reconnect AgentsServer before starting or canceling a managed update.')
      }
      return undefined
    }
    const profileIdentity = this.settings.getProfile(scope.profileId)?.serverIdentity?.trim() || null
    const healthIdentity = this.health?.server_identity?.trim() || null
    const serverInstanceId = this.health?.server_instance_id?.trim() || null
    if (!profileIdentity || profileIdentity !== healthIdentity || !serverInstanceId) throw staleProfileError()
    return {
      expected_server_identity: profileIdentity,
      expected_server_instance_id: serverInstanceId
    }
  }

  private legacyServerUpdateAllowed(scope: ConnectionScope, capabilityVersion: number): boolean {
    // v2-v8 can install signed channel releases but cannot bind the mutation
    // to a server identity/boot. Use their authenticated update route on the
    // exact connection captured when this scope was activated.
    if (capabilityVersion < 2 || capabilityVersion >= 9) return false
    const capability = this.health?.capabilities?.server_updates
    if (
      !capability
      || typeof capability !== 'object'
      || Array.isArray(capability)
      || (capability as { available?: unknown }).available !== true
    ) return false
    return this.settings.serverUrl(scope.profileId) === scope.serverUrl
  }

  private assertServerUpdateTarget(
    scope: ConnectionScope,
    target: ServerUpdateTarget | undefined,
    status: ServerUpdateStatus
  ): void {
    this.assertCurrentScope(scope)
    if (!target) return
    const profileIdentity = this.settings.getProfile(scope.profileId)?.serverIdentity?.trim() || null
    if (
      profileIdentity !== target.expected_server_identity
      || this.health?.server_identity?.trim() !== target.expected_server_identity
      || this.health?.server_instance_id?.trim() !== target.expected_server_instance_id
    ) throw staleProfileError()
    if (
      status.server_identity !== target.expected_server_identity
      || status.server_instance_id !== target.expected_server_instance_id
    ) {
      throw new Error('AgentsServer returned update state for a different server instance. Refresh Settings before retrying.')
    }
  }

  async handoverTemplate(): Promise<HandoverTemplatePreference> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    try {
      const result = await scope.client.handoverTemplate()
      this.assertCurrentScope(scope)
      return { ...result, supported: true }
    } catch (error) {
      if (error instanceof ServerError && [404, 405, 501].includes(error.status)) {
        return {
          template: null,
          default_template: '',
          placeholders: ['{{chat}}', '{{session_id}}'],
          updated_at: null,
          supported: false
        }
      }
      throw error
    }
  }

  async setHandoverTemplate(template: string | null): Promise<HandoverTemplatePreference> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const result = await scope.client.setHandoverTemplate(template)
    this.assertCurrentScope(scope)
    return { ...result, supported: true }
  }

  async codexServerGoals(): Promise<CodexGoalsConfiguration> {
    return this.codexRequest(async scope => {
      try {
        return await scope.client.codexServerGoals()
      } catch (error) {
        if (error instanceof ServerError && [404, 405, 501].includes(error.status)) {
          return unsupportedCodexGoalsConfiguration()
        }
        throw error
      }
    })
  }

  async providerUsage(expected: ProviderUsageScope, backend: UsageBackend, sessionId: string, refresh = false): Promise<ProviderUsageSnapshot> {
    const scope = this.requireProfileScope(expected?.profileId, expected?.profileGeneration)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    if (expected.serverIdentity && expected.serverIdentity !== this.settings.getProfile(scope.profileId)?.serverIdentity) throw staleProfileError()
    const session = this.sessions.find(candidate => candidate.id === sessionId)
    if (!session || session.backend !== backend || !['codex', 'claude'].includes(backend)) throw new Error('Provider usage is unavailable for this chat')
    const result = await scope.client.providerUsage(backend, sessionId, refresh)
    this.assertCurrentScope(scope)
    return result
  }

  async codexAuth(expected: CodexServerSettingsScope): Promise<CodexAuthStatus> {
    const scope = this.requireProfileScope(expected?.profileId, expected?.profileGeneration)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    const result = await scope.client.codexAuth()
    this.assertCurrentScope(scope)
    return result
  }

  async setClaudeToken(expected: Pick<WorkspaceProfileScope, 'profileId' | 'profileGeneration'>, token: string): Promise<void> {
    const scope = this.requireProfileScope(expected?.profileId, expected?.profileGeneration)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    await scope.client.setClaudeToken(token)
  }

  async codexProvider(expected: CodexServerSettingsScope): Promise<CodexProviderConfiguration> {
    const scope = this.requireProfileScope(expected?.profileId, expected?.profileGeneration)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    const result = await scope.client.codexProvider()
    this.assertCurrentScope(scope)
    return result
  }

  async testCodexProvider(expected: CodexServerSettingsScope, input: CodexProviderInput): Promise<CodexProviderTestResult> {
    const scope = this.requireProfileScope(expected?.profileId, expected?.profileGeneration)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    this.requireCodexProviderModels()
    const result = await scope.client.testCodexProvider(input)
    this.assertCurrentScope(scope)
    return result
  }

  async codexProviderModels(expected: CodexServerSettingsScope, sessionId?: string): Promise<CodexProviderModels> {
    const scope = this.requireProfileScope(expected?.profileId, expected?.profileGeneration)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    this.requireCodexProviderModels()
    const result = await scope.client.codexProviderModels(sessionId)
    this.assertCurrentScope(scope)
    if (sessionId) {
      const page = await scope.client.sessionPage(sessionId, { limit: 1 })
      this.assertCurrentScope(scope)
      this.upsertSession(scope, page.session)
    } else await this.refreshCodexProviderRuntime(scope)
    this.assertCurrentScope(scope)
    return result
  }

  async testCodexProviderModel(expected: CodexServerSettingsScope, input: CodexProviderModelTestInput): Promise<CodexProviderTestResult> {
    const scope = this.requireProfileScope(expected?.profileId, expected?.profileGeneration)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    if (this.health?.capabilities?.codex_provider_v1?.model_compatibility !== true) throw new Error('CODEX_PROVIDER_UPDATE')
    const result = await scope.client.testCodexProviderModel(input)
    this.assertCurrentScope(scope)
    if (input.session_id) {
      const page = await scope.client.sessionPage(input.session_id, { limit: 1 })
      this.assertCurrentScope(scope)
      this.upsertSession(scope, page.session)
    } else await this.refreshCodexProviderRuntime(scope)
    this.assertCurrentScope(scope)
    return result
  }

  async setCodexProvider(expected: CodexServerSettingsScope, input: CodexProviderInput): Promise<CodexProviderConfiguration> {
    const scope = this.requireProfileScope(expected?.profileId, expected?.profileGeneration)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    // Old endpoint implementations changed the process-wide default provider.
    // Never apply the per-chat settings UI to that incompatible contract.
    try { this.requirePerChatCodexProvider('custom') }
    catch { throw new Error('CODEX_PROVIDER_UPDATE') }
    this.requireCodexProviderModels()
    const result = await scope.client.setCodexProvider(input)
    this.assertCurrentScope(scope)
    await this.refreshCodexProviderRuntime(scope)
    // Save completes independently of endpoint reachability. This one explicit
    // discovery updates the picker when it arrives and cannot affect a new server.
    void this.codexProviderModels(expected).catch(() => undefined)
    return result
  }

  async resetCodexProvider(expected: CodexServerSettingsScope): Promise<CodexProviderConfiguration> {
    const scope = this.requireProfileScope(expected?.profileId, expected?.profileGeneration)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    const result = await scope.client.resetCodexProvider()
    this.assertCurrentScope(scope)
    await this.refreshCodexProviderRuntime(scope)
    return result
  }

  private async refreshCodexProviderRuntime(scope: ConnectionScope): Promise<void> {
    // One explicit reconciliation after Save/reset; Test and Get never refresh.
    const preceding = this.runtimeRefreshInFlight?.get(scope.generation)
    if (preceding) await preceding.task.catch(() => undefined)
    this.assertCurrentScope(scope)
    const priorCatalog = this.runtimeCatalog
    let refreshed = false
    try { await this.refreshRuntime(true, false, scope, true); refreshed = true }
    catch { /* Saved configuration stays saved even if readiness is offline. */ }
    this.assertCurrentScope(scope)
    const diagnostic = this.runtimeCatalog?.backends.codex?.diagnostic
    if (refreshed && this.runtimeCatalog !== priorCatalog && this.health && diagnostic) {
      this.health = { ...this.health, runtimes: { ...this.health.runtimes, codex: diagnostic } }
      this.emitConnection(scope, true, this.health)
    }
  }

  async codexServerSubagents(expected: CodexServerSettingsScope): Promise<CodexSubagentsConfiguration> {
    const scope = this.requireProfileScope(expected?.profileId, expected?.profileGeneration)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    const result = await scope.client.codexServerSubagents()
    this.assertCurrentScope(scope)
    return result
  }

  async setCodexServerSubagents(expected: CodexServerSettingsScope, limit: number | null): Promise<CodexSubagentsConfiguration> {
    const scope = this.requireProfileScope(expected?.profileId, expected?.profileGeneration)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    const result = await scope.client.setCodexServerSubagents(limit)
    this.assertCurrentScope(scope)
    return result
  }

  async setCodexServerGoals(enabled: boolean): Promise<CodexGoalsConfiguration> {
    return this.codexRequest(async scope => {
      try {
        return await scope.client.setCodexServerGoals(enabled)
      } catch (error) {
        if (error instanceof ServerError && [404, 405, 501].includes(error.status)) {
          return unsupportedCodexGoalsConfiguration()
        }
        throw error
      }
    })
  }

  async listSessions(): Promise<Session[]> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const revision = this.sessionMembershipRevision
    const rows = await scope.client.sessions()
    this.assertCurrentScope(scope)
    if (revision !== this.sessionMembershipRevision) return this.sessions
    const sessions = mergePolledSessionSummaries(this.sessions, rows)
    this.replaceSessionList(scope, sessions)
    this.cache.putSessions(scope.namespace, sessions)
    this.scheduleSearchBackfill()
    this.emitSessions(scope, sessions)
    this.refreshProfileUnread(scope)
    return sessions
  }

  async listSurfaces(expected?: Pick<WorkspaceProfileScope, 'profileId' | 'profileGeneration'>): Promise<Surface[]> {
    const scope = expected ? this.requireProfileScope(expected.profileId, expected.profileGeneration) : this.captureScope()
    await this.ensureValidatedScope(scope)
    // Snapshot existing browser proxies before the request so an older in-flight listSurfaces()
    // cannot prune a newer tab created or prepared while this request was running.
    const knownProxies = new Map(this.browserProxies)
    const surfaces = await scope.client.surfaces()
    this.assertCurrentScope(scope)
    const prunedPartitions: string[] = []
    for (const [id, entry] of knownProxies) {
      if (this.browserProxies.get(id) !== entry) continue
      if (surfaces.some(surface => surface.id === id && surface.kind === 'browser')) continue
      entry.proxy.dispose()
      this.browserProxies.delete(id)
      this.preparedBrowserPartitions.delete(entry.partition)
      prunedPartitions.push(entry.partition)
    }
    if (prunedPartitions.length) {
      await Promise.all(prunedPartitions.map(partition => this.clearBrowserPartition(partition, true)))
    }
    return surfaces
  }

  async createSurface(
    input: CreateSurfaceInput,
    expected?: Pick<WorkspaceProfileScope, 'profileId' | 'profileGeneration'>
  ): Promise<Surface> {
    const scope = expected ? this.requireProfileScope(expected.profileId, expected.profileGeneration) : this.captureScope()
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    const surface = await scope.client.createSurface(input)
    this.assertCurrentScope(scope)
    return surface
  }

  async updateSurface(
    surfaceId: string,
    patch: UpdateSurfaceInput,
    expected?: Pick<WorkspaceProfileScope, 'profileId' | 'profileGeneration'>
  ): Promise<Surface> {
    this.requireSurfaceId(surfaceId)
    const scope = expected ? this.requireProfileScope(expected.profileId, expected.profileGeneration) : this.captureScope()
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    const surface = await scope.client.updateSurface(surfaceId, patch)
    this.assertCurrentScope(scope)
    return surface
  }

  async removeSurface(
    surfaceId: string,
    expected?: Pick<WorkspaceProfileScope, 'profileId' | 'profileGeneration'>
  ): Promise<void> {
    this.requireSurfaceId(surfaceId)
    const scope = expected ? this.requireProfileScope(expected.profileId, expected.profileGeneration) : this.captureScope()
    await this.ensureValidatedScope(scope)
    if (isStandaloneTerminalId(surfaceId)) this.disconnectTerminal(surfaceId)
    await scope.client.deleteSurface(surfaceId)
    this.assertCurrentScope(scope)
    const existing = this.browserProxies.get(surfaceId)
    const hadProxy = existing !== undefined
    existing?.proxy.dispose()
    this.browserProxies.delete(surfaceId)
    const partition = existing?.partition ?? this.browserPartitionName(scope.profileId, scope.namespace, surfaceId)
    this.preparedBrowserPartitions.delete(partition)
    if (hadProxy || surfaceId.startsWith('browser_')) {
      await this.clearBrowserPartition(partition, hadProxy)
    }
  }

  isPreparedBrowserPartition(partition: string): boolean {
    return this.preparedBrowserPartitions.has(partition)
  }

  async prepareBrowser(
    surfaceId: string,
    expected?: Pick<WorkspaceProfileScope, 'profileId' | 'profileGeneration'>
  ): Promise<string> {
    this.requireSurfaceId(surfaceId)
    const scope = expected ? this.requireProfileScope(expected.profileId, expected.profileGeneration) : this.captureScope()
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    const existing = this.browserProxies.get(surfaceId)
    if (existing) {
      const partition = await existing.ready
      this.assertCurrentScope(scope)
      if (this.browserProxies.get(surfaceId) !== existing) throw new Error('Browser tab was closed.')
      return partition
    }
    const proxy = new BrowserProxy()
    const partition = this.browserPartitionName(scope.profileId, scope.namespace, surfaceId)
    // load-bearing: read once, here, where the scope has just passed its check. A failed health check clears
    // this.health until the next good one; read per connection, a tab's pages would load from this Mac in between.
    const allHosts = this.health?.capabilities?.browser_tunnel_hosts_v1?.available === true
    let entry!: { proxy: BrowserProxy; partition: string; ready: Promise<string> }
    let partitionConfigured = false
    const assertActiveEntry = (): void => {
      this.assertCurrentScope(scope)
      if (this.browserProxies.get(surfaceId) !== entry) throw new Error('Browser tab was closed.')
    }
    const ready = (async () => {
      const surfaces = await scope.client.surfaces()
      assertActiveEntry()
      if (!surfaces.some(surface => surface.id === surfaceId && surface.kind === 'browser')) {
        throw new Error('Browser tab was not found on this server.')
      }
      const config = await proxy.start(surfaceId, (port, host) => {
        this.assertCurrentScope(scope)
        if (this.browserProxySuspended) throw new Error('Browser proxy routing is unavailable on this server.')
        if (this.browserProxies.get(surfaceId) !== entry) throw new Error('Browser tab was closed.')
        return scope.client.portTunnelSocket(surfaceId, port, host)
      }, allHosts)
      assertActiveEntry()
      const browserSession = session.fromPartition(partition)
      this.openedBrowserPartitions.add(partition)
      partitionConfigured = true
      configureBrowserTabPermissions(browserSession)
      await browserSession.setProxy(config)
      assertActiveEntry()
      await browserSession.closeAllConnections()
      assertActiveEntry()
      this.preparedBrowserPartitions.add(partition)
      return partition
    })()
    entry = { proxy, partition, ready }
    this.browserProxies.set(surfaceId, entry)
    try { return await ready } catch (error) {
      proxy.dispose()
      this.preparedBrowserPartitions.delete(partition)
      if (this.browserProxies.get(surfaceId) === entry) this.browserProxies.delete(surfaceId)
      if (partitionConfigured) this.failCloseBrowserPartition(partition)
      throw error
    }
  }

  private requireSurfaceId(surfaceId: string): void {
    if (
      typeof surfaceId !== 'string'
      || !/^[A-Za-z0-9_.:-]{1,128}$/.test(surfaceId)
      || surfaceId.includes('..')
    ) {
      throw new Error('Invalid tab identifier.')
    }
  }

  private encodePartitionSegment(value: string): string {
    // Encode `-` so profileId and namespace segments never collide across the `-` delimiter.
    return encodeURIComponent(value).replace(/-/g, '%2D')
  }

  private browserPartitionName(profileId: string, namespace: string, surfaceId: string): string {
    this.requireSurfaceId(surfaceId)
    return `${BROWSER_PARTITION_PREFIX}${this.encodePartitionSegment(profileId)}-${this.encodePartitionSegment(namespace)}-${surfaceId}`
  }

  private failCloseBrowserPartition(partition: string): void {
    if (!partition.startsWith(BROWSER_PARTITION_PREFIX)) return
    try {
      const browserSession = session.fromPartition(partition)
      void browserSession.setProxy({
        mode: 'fixed_servers',
        proxyRules: 'socks5://127.0.0.1:0',
        proxyBypassRules: '<-loopback>'
      }).catch(() => undefined)
      void browserSession.closeAllConnections().catch(() => undefined)
    } catch {
      // Best-effort fail-closed teardown.
    }
  }

  private browserPartitionsDirectory(): string | null {
    try {
      const userData = app.getPath('userData')
      return userData ? join(userData, 'Partitions') : null
    } catch {
      return null
    }
  }

  private async matchingBrowserPartitionDirectories(
    partitionsDir: string,
    matches: (entry: string) => boolean
  ): Promise<string[]> {
    const dirPrefix = BROWSER_PARTITION_PREFIX.slice('persist:'.length)
    try {
      const entries = await readdir(partitionsDir)
      return entries.filter(entry =>
        basename(entry) === entry
        && entry.startsWith(dirPrefix)
        && !entry.includes('..')
        && matches(entry)
      )
    } catch {
      return []
    }
  }

  private async clearBrowserPartitionSession(partition: string): Promise<void> {
    if (!partition.startsWith(BROWSER_PARTITION_PREFIX)) return
    this.openedBrowserPartitions.delete(partition)
    this.preparedBrowserPartitions.delete(partition)
    const browserSession = session.fromPartition(partition)
    await browserSession.setProxy({
      mode: 'fixed_servers',
      proxyRules: 'socks5://127.0.0.1:0',
      proxyBypassRules: '<-loopback>'
    }).catch(() => undefined)
    await browserSession.closeAllConnections().catch(() => undefined)
    await browserSession.clearStorageData().catch(() => undefined)
    await browserSession.clearCache().catch(() => undefined)
  }

  private async clearBrowserPartition(partition: string, clearSession: boolean): Promise<void> {
    if (!partition.startsWith(BROWSER_PARTITION_PREFIX)) return
    const dirPrefix = BROWSER_PARTITION_PREFIX.slice('persist:'.length)
    const name = partition.slice('persist:'.length)
    if (!name.startsWith(dirPrefix) || basename(name) !== name || name.includes('..')) return
    const partitionsDir = this.browserPartitionsDirectory()
    const matchingDirs = partitionsDir
      ? await this.matchingBrowserPartitionDirectories(partitionsDir, entry => entry === name || safeDecode(entry) === name)
      : []
    if (clearSession || this.openedBrowserPartitions.has(partition)) {
      await this.clearBrowserPartitionSession(partition)
    }
    if (partitionsDir && matchingDirs.length > 0) {
      await Promise.all(matchingDirs.map(entry => rm(join(partitionsDir, entry), { recursive: true, force: true }).catch(() => undefined)))
    }
  }

  private async sweepProfileBrowserPartitions(profileId: string, namespaces?: readonly string[]): Promise<void> {
    const dirPrefix = BROWSER_PARTITION_PREFIX.slice('persist:'.length)
    const encodedProfile = this.encodePartitionSegment(profileId)
    const legacyProfile = encodeURIComponent(profileId)
    const profilePrefixes = encodedProfile === legacyProfile
      ? [`${dirPrefix}${encodedProfile}-`]
      : [`${dirPrefix}${encodedProfile}-`, `${dirPrefix}${legacyProfile}-`]
    const trimmedNamespaces = namespaces ? namespaces.map(value => value.trim()).filter(Boolean) : null
    if (trimmedNamespaces && trimmedNamespaces.length === 0) return
    const namespacePrefixes = trimmedNamespaces
      ? trimmedNamespaces.flatMap(ns => {
          const encodedNs = this.encodePartitionSegment(ns)
          const legacyNs = encodeURIComponent(ns)
          const nsVariants = encodedNs === legacyNs ? [encodedNs] : [encodedNs, legacyNs]
          return profilePrefixes.flatMap(prefix => nsVariants.map(variant => `${prefix}${variant}-`))
        })
      : null
    const matchesName = (name: string): boolean => {
      if (!name.startsWith(dirPrefix)) return false
      // Compare raw name (keeping `%2D` distinct from `-`) and a single `%25`->`%` unescape
      // so Chromium's percent-encoding of `%` on disk matches without re-introducing `-` collisions.
      const unescapedPercent = name.replace(/%25/gi, '%')
      const candidates = unescapedPercent === name ? [name] : [name, unescapedPercent]
      return namespacePrefixes
        ? candidates.some(candidate => namespacePrefixes.some(prefix => candidate.startsWith(prefix)))
        : candidates.some(candidate => profilePrefixes.some(prefix => candidate.startsWith(prefix)))
    }
    const partitionsToClear = new Set<string>()
    for (const partition of this.openedBrowserPartitions) {
      const name = partition.startsWith('persist:') ? partition.slice('persist:'.length) : ''
      if (matchesName(name)) partitionsToClear.add(partition)
    }
    const partitionsDir = this.browserPartitionsDirectory()
    const matchingDirs = partitionsDir
      ? await this.matchingBrowserPartitionDirectories(partitionsDir, matchesName)
      : []
    for (const partition of partitionsToClear) {
      await this.clearBrowserPartitionSession(partition)
    }
    if (partitionsDir && matchingDirs.length > 0) {
      await Promise.all(matchingDirs.map(entry => rm(join(partitionsDir, entry), { recursive: true, force: true }).catch(() => undefined)))
    }
  }

  private closeBrowserProxyConnections(): void {
    for (const { proxy } of this.browserProxies.values()) proxy.closeConnections()
  }

  private disposeBrowserProxies(): void {
    this.browserProxySuspended = false
    const partitionsToFailClose: string[] = []
    for (const { proxy, partition } of this.browserProxies.values()) {
      proxy.dispose()
      if (this.openedBrowserPartitions.has(partition)) partitionsToFailClose.push(partition)
    }
    this.browserProxies.clear()
    this.preparedBrowserPartitions.clear()
    for (const partition of partitionsToFailClose) this.failCloseBrowserPartition(partition)
  }

  async createSession(input: CreateSessionInput): Promise<Session> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    this.requirePerChatCodexProvider(input.codex_provider)
    this.requirePerChatSubagentLimit(input.subagent_limit)
    if (input.backend === 'gemini' && !geminiBackendSupported(this.health)) throw new Error(t('gemini.unsupportedServer'))
    const session = await scope.client.createSession(input)
    this.assertCurrentScope(scope)
    this.upsertSession(scope, session)
    return session
  }

  async resumeSession(input: ResumeSessionInput): Promise<Session> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    this.requirePerChatCodexProvider(input.codex_provider)
    this.requirePerChatSubagentLimit(input.subagent_limit)
    if (input.backend === 'gemini' && !geminiBackendSupported(this.health)) throw new Error(t('gemini.unsupportedServer'))
    if (input.backend === 'gemini' && this.health?.capabilities?.gemini_backend?.native_resume !== true) throw new Error(t('gemini.resumeUnsupported'))
    const session = await scope.client.createSession(input)
    this.assertCurrentScope(scope)
    this.upsertSession(scope, session)
    return session
  }

  /** Resume by ID matches an owner by provider ID; the sidebar's summary rows do not carry one. */
  async listSessionsWithProviderIds(): Promise<Session[]> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const sessions = await scope.client.sessionsWithProviderIds()
    this.assertCurrentScope(scope)
    return sessions
  }

  async listLocalSessions(backend?: Backend): Promise<LocalSessionCandidate[]> {
    const requestedBackend = parseLocalSessionBackendFilter(backend)
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const capability = requireLocalSessionImportCapability(this.health)
    const includeCursor = snapshotImportSupported(this.health, 'cursor')
    const includeGemini = snapshotImportSupported(this.health, 'gemini')
    const limit = localSessionImportListLimit(capability)
    const serverFilter = requestedBackend !== undefined && localSessionImportBackendFilterSupported(this.health)
    const candidates = serverFilter
      ? await scope.client.listLocalSessions(limit, includeCursor, includeGemini, requestedBackend)
      : await scope.client.listLocalSessions(limit, includeCursor, includeGemini)
    this.assertCurrentScope(scope)
    return requestedBackend !== undefined && !serverFilter
      ? candidates.filter(candidate => candidate.backend === requestedBackend)
      : candidates
  }

  async bulkImportSessions(items: BulkImportSessionItem[]): Promise<BulkImportSessionResult[]> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const capability = requireLocalSessionImportCapability(this.health)
    const normalized = parseBulkImportSessionItems(items, localSessionImportListLimit(capability))
    if (normalized.some(item => item.backend === 'cursor') && !snapshotImportSupported(this.health, 'cursor')) {
      throw new Error('Cursor Import Chat requires a server with Cursor local import support.')
    }
    if (normalized.some(item => item.backend === 'gemini') && !snapshotImportSupported(this.health, 'gemini')) {
      throw new Error('Antigravity Import Chat requires a server with Antigravity local import support.')
    }
    const batchLimit = localSessionImportBatchLimit(capability)
    const results: BulkImportSessionResult[] = []
    for (let offset = 0; offset < normalized.length; offset += batchLimit) {
      const batch = normalized.slice(offset, offset + batchLimit)
      try {
        results.push(...await scope.client.bulkImportSessions(batch))
        this.assertCurrentScope(scope)
      } catch (error) {
        this.assertCurrentScope(scope)
        const detail = errorText(error)
        results.push(...batch.map(item => ({
          provider_session_id: item.provider_session_id,
          backend: item.backend,
          session_id: null,
          ok: false,
          imported: 0,
          code: 'client_status_unknown',
          error: `Import status could not be confirmed: ${detail}. Re-scan local chats before retrying.`
        })))
        results.push(...normalized.slice(offset + batch.length).map(item => ({
          provider_session_id: item.provider_session_id,
          backend: item.backend,
          session_id: null,
          ok: false,
          imported: 0,
          code: 'client_not_attempted',
          error: 'Not attempted because the previous batch status could not be confirmed. Re-scan local chats, then retry this item.'
        })))
        break
      }
    }
    if (results.some(result => result.ok)) {
      try {
        await this.listSessions()
      } catch (error) {
        // The import acknowledgement is authoritative. A secondary cache
        // refresh failure must not turn durable per-item successes into a
        // failed import or invite an unsafe duplicate retry.
        this.assertCurrentScope(scope)
        appLog('local-session-import', 'session refresh failed after an import was acknowledged', {
          error: errorText(error)
        })
      }
    }
    return results
  }

  async updateSession(sessionId: string, patch: UpdateSessionInput, expectedScope?: WorkspaceProfileScope): Promise<Session> {
    const scope = expectedScope ? this.requireWorkspaceScope(expectedScope) : this.captureScope()
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    if ((patch.backend === 'gemini' || patch.gemini_permission_mode !== undefined) && !geminiBackendSupported(this.health)) throw new Error(t('gemini.unsupportedServer'))
    this.requirePerChatCodexProvider(patch.codex_provider)
    this.requirePerChatSubagentLimit(patch.subagent_limit)
    const session = await scope.client.updateSession(sessionId, patch)
    this.assertCurrentScope(scope)
    if (session.archived) {
      this.disconnectTerminal(sessionId)
      this.portTunnels.disposeSession(sessionId)
    }
    this.upsertSession(scope, session)
    return session
  }

  private requirePerChatSubagentLimit(limit: unknown): void {
    if (limit === undefined) return
    if (limit !== null && (!Number.isSafeInteger(limit) || (limit as number) < 1)) {
      throw new Error('Sub-agent limit must be a positive whole number or empty.')
    }
    if (this.health?.capabilities?.subagent_limit_v1?.version !== 1) {
      throw new Error('Update AgentsServer to set a per-chat sub-agent limit.')
    }
  }

  private requirePerChatCodexProvider(selection: unknown): void {
    if (selection === undefined || selection === 'default') return
    if (selection !== 'custom') throw new Error('Invalid Codex endpoint selection.')
    const capability = this.health?.capabilities?.codex_provider_v1
    if (!capability || typeof capability !== 'object' || Array.isArray(capability)
      || (capability as { per_chat?: unknown }).per_chat !== true) {
      throw new Error('Update AgentsServer to select a custom Codex endpoint for this chat.')
    }
  }

  private requireCodexProviderModels(): void {
    if (this.health?.capabilities?.codex_provider_v1?.per_chat_models !== true) throw new Error('CODEX_PROVIDER_UPDATE')
  }

  async reloadProvider(sessionId: string): Promise<ProviderReloadResult> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const result = await scope.client.reloadProvider(sessionId)
    this.assertCurrentScope(scope)
    this.upsertSession(scope, result.session)
    return result
  }

  async removeSession(sessionId: string): Promise<boolean> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    let removed: boolean
    try {
      removed = await scope.client.deleteSession(sessionId)
    } catch (error) {
      // Only treat explicit session-missing 404s as idempotent ghost deletions; proxy/route
      // 404s (such as `remote_not_found`) must surface as errors and preserve cached state.
      if (!isSessionNotFoundServerError(error)) throw error
      scope.client.clearDeletedSessionCache?.(sessionId)
      removed = true
    }
    this.assertCurrentScope(scope)
    if (removed) {
      this.sessionMembershipRevision++
      this.pendingSummaryDeltas?.delete(sessionId)
      this.portTunnels.disposeSession(sessionId)
      this.sessions = this.sessions.filter(session => session.id !== sessionId)
      this.cache.removeSession(scope.namespace, sessionId)
      this.emitSessions(scope, this.sessions)
      this.refreshProfileUnread(scope)
    }
    return removed
  }

  async forkSession(sessionId: string): Promise<Session> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const revision = this.sessionMembershipRevision
    const response = await scope.client.forkSession(sessionId)
    this.assertCurrentScope(scope)
    // The renderer refreshes the list after a fork before selecting the new chat.
    if (revision !== this.sessionMembershipRevision) return response.session
    this.replaceSessionList(scope, response.sessions ?? insertAfter(this.sessions, response.session, sessionId))
    this.cache.putSessions(scope.namespace, this.sessions)
    this.emitSessions(scope, this.sessions)
    return response.session
  }

  async rewindSession(sessionId: string, toRunId: string, expectedLatestSeq: number, toSeq?: number, options?: import('../shared/types').SessionRewindOptions): Promise<SessionRewindResult> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const response = await scope.client.rewindSession(sessionId, toRunId, expectedLatestSeq, toSeq, options)
    this.assertCurrentScope(scope)
    // The tombstone will also arrive on the socket; trim the local cache now so
    // a reload before it lands cannot resurrect the removed turns.
    this.applyHistoryRewind(scope, sessionId, response.from_seq, response.through_seq)
    this.upsertSession(scope, response.session)
    return response
  }

  async restoreCheckpoint(sessionId: string, runId: string, expectedRevision: string): Promise<WorkspaceGitStatus> {
    return this.withScope(client => client.restoreCheckpoint(sessionId, runId, expectedRevision))
  }

  async reorderSession(sessionId: string, relativeTo: string, placement: 'before' | 'after', targetFolder?: string): Promise<Session[]> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const revision = this.sessionMembershipRevision
    const sessions = await scope.client.reorderSession(sessionId, relativeTo, placement, targetFolder)
    this.assertCurrentScope(scope)
    if (revision !== this.sessionMembershipRevision) return this.sessions
    this.replaceSessionList(scope, sessions)
    this.cache.putSessions(scope.namespace, sessions)
    this.emitSessions(scope, this.sessions)
    return this.sessions
  }

  async markRead(sessionId: string, seq?: number | null): Promise<Session> {
    const scope = this.captureScope()
    return this.withSessionReadMutation(scope, sessionId, async () => {
      await this.ensureValidatedScope(scope)
      const receipt = await scope.client.markRead(sessionId, seq)
      this.assertCurrentScope(scope)
      return this.applyReadStateReceipt(scope, sessionId, receipt)
    })
  }

  async markUnread(sessionId: string): Promise<Session> {
    const scope = this.captureScope()
    return this.withSessionReadMutation(scope, sessionId, async () => {
      await this.ensureValidatedScope(scope)
      const receipt = await scope.client.markUnread(sessionId)
      this.assertCurrentScope(scope)
      return this.applyReadStateReceipt(scope, sessionId, receipt)
    })
  }

  async acknowledgeEmergency(sessionId: string, alertId: string): Promise<Session> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const session = await scope.client.acknowledgeEmergency(sessionId, alertId)
    this.assertCurrentScope(scope)
    this.upsertSession(scope, session)
    return session
  }

  /** Drops what history sync appended after the chat's first turn and syncs again; the cache drops the same rows. */
  async reloadHistory(sessionId: string): Promise<SessionHistoryReloadResult> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const result = await scope.client.reloadHistory(sessionId)
    this.assertCurrentScope(scope)
    for (const range of result.removed) this.applyHistoryRewind(scope, sessionId, range.from_seq, range.through_seq)
    this.upsertSession(scope, result.session)
    return result
  }

  async importHistory(sessionId: string, force = false): Promise<TimelinePage> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const page = await scope.client.importHistory(sessionId, force)
    this.assertCurrentScope(scope)
    this.cache.putSession(scope.namespace, page.session)
    this.ingestEventsIntoCache(scope, sessionId, page.events)
    this.cache.putQueuedTurns(scope.namespace, sessionId, page.queued_turns ?? [])
    this.cache.putTimelineState(
      scope.namespace,
      sessionId,
      Boolean(page.has_more),
      page.latest_seq,
      page.total,
      timelinePageNextBefore(page),
      semanticAttemptSucceeded(page)
    )
    return page
  }

  async openTimeline(sessionId: string, forceRemote = false): Promise<SessionSnapshot> {
    const scope = this.captureScope()
    const lease = this.beginTimelineSubscription(scope, sessionId)
    this.emitSync(scope, sessionId, 'syncing')
    const cached = this.cache.snapshot(scope.namespace, sessionId)
    const cachedLast = this.cache.latestEventSequence(scope.namespace, sessionId)
    if (cached && !forceRemote) {
      queueMicrotask(() => void this.reconcileTimelineAndStream(scope, sessionId, cachedLast, lease))
      return cached
    }
    try {
      return await this.whileUserWaits(this.fetchTimeline(scope, sessionId, lease))
    } catch (error) {
      this.finishTimelineInitialization(sessionId, lease)
      throw error
    }
  }

  cachedTimeline(sessionId: string): SessionSnapshot | null {
    const scope = this.captureScope()
    return this.cache.snapshot(scope.namespace, sessionId)
  }

  private async semanticTimelinePage(
    scope: ConnectionScope,
    sessionId: string,
    options: Omit<SessionPageOptions, 'pageMode'>
  ): Promise<TimelinePage> {
    const semantic = await scope.client.sessionPage(sessionId, {
      ...options,
      pageMode: 'semantic'
    })
    if (semanticAttemptSucceeded(semantic)) {
      this.recordSemanticTimelineCapability(scope, true)
      return semantic
    }
    const legacy = await scope.client.sessionPage(sessionId, {
      ...options,
      limit: Math.max(LEGACY_TIMELINE_EVENT_LIMIT, options.limit ?? 0)
    })
    this.recordSemanticTimelineCapability(scope, false)
    return {
      ...await this.restoreLegacyTurnBoundary(scope, sessionId, legacy, options),
      semantic_paging: false
    }
  }

  /** A semantic page outside the live tail, from memory when it was already read under the current history revision. */
  private async historicalSemanticPage(
    scope: ConnectionScope,
    sessionId: string,
    options: Omit<SessionPageOptions, 'pageMode'>
  ): Promise<TimelinePage> {
    // A rewind bumps the server's history revision; timeline reads and the live history_rewound
    // event record it in the cache, and the session list carries it too. Keyed by it, a page read
    // under an old revision is never returned again.
    const revision = Math.max(
      this.cache.timelineState(scope.namespace, sessionId)?.historyRevision ?? 0,
      this.sessions.find(candidate => candidate.id === sessionId)?.history_revision ?? 0
    )
    const key = `${scope.namespace}:${sessionId}:${revision}:${options.before ?? ''}:${options.after ?? ''}:${options.limit ?? ''}:${options.tail ? 'tail' : ''}`
    const cached = this.historicalPages.get(key)
    if (cached) {
      this.historicalPages.delete(key)
      this.historicalPages.set(key, cached)
      return cached
    }
    const page = await this.semanticTimelinePage(scope, sessionId, options)
    // Rows older than a given seq only change through a rewind, but the server collects each
    // selected turn to its current end: a page holding a run without its terminal event (still
    // running) grows, and so does a forward page that reached the live tail; one with rows omitted
    // beyond it will not.
    const ended = new Set(page.events.filter(event => RUN_TERMINAL_EVENT_TYPES.has(event.type)).map(event => event.run_id?.trim()))
    const settled = page.events.every(event => !event.run_id?.trim() || ended.has(event.run_id.trim()))
      && (options.after === undefined || (page.semantic_omitted_after ?? 0) > 0)
    if (!semanticAttemptSucceeded(page) || !settled) return page
    this.historicalPages.set(key, page)
    if (this.historicalPages.size > HISTORICAL_PAGE_CACHE_ENTRIES) this.historicalPages.delete(this.historicalPages.keys().next().value!)
    return page
  }

  private serverVersionForScope(scope: ConnectionScope): string | null {
    return this.cache.preference(scope.namespace, SERVER_VERSION_CACHE_KEY, null as string | null)
  }

  private absoluteFileWritesAvailable(): boolean {
    return Number(this.health?.capabilities?.workspace_files?.version ?? 0) >= 6
  }

  private recordSemanticTimelineCapability(scope: ConnectionScope, supported: boolean): void {
    this.cache.putPreference<SemanticTimelineCapability>(
      scope.namespace,
      SEMANTIC_TIMELINE_CAPABILITY_CACHE_KEY,
      { serverVersion: this.serverVersionForScope(scope), supported }
    )
  }

  private semanticTimelineCapabilityChanged(scope: ConnectionScope): boolean {
    const capability = this.cache.preference<SemanticTimelineCapability | null>(
      scope.namespace,
      SEMANTIC_TIMELINE_CAPABILITY_CACHE_KEY,
      null
    )
    return !capability || capability.serverVersion !== this.serverVersionForScope(scope)
  }

  private async restoreLegacyTurnBoundary(
    scope: ConnectionScope,
    sessionId: string,
    page: TimelinePage,
    options: Omit<SessionPageOptions, 'pageMode'>
  ): Promise<TimelinePage> {
    if (options.tail === false || (options.after ?? 0) > 0 || !page.has_more) return page
    const runId = incompleteLeadingRunId(page.events)
    let before = page.before ?? page.events[0]?.seq ?? null
    if (!runId || before == null) return page

    for (let attempt = 0; attempt < LEGACY_BOUNDARY_BACKFILL_MAX_PAGES; attempt += 1) {
      const older = await scope.client.sessionPage(sessionId, {
        before,
        limit: LEGACY_BOUNDARY_BACKFILL_EVENT_LIMIT,
        tail: true,
        visible: true,
        compact: true
      })
      const start = older.events.find(event => (
        event.type === 'turn_started'
        && event.run_id?.trim() === runId
      ))
      if (start) {
        appLog('timeline', 'restored legacy page turn boundary', {
          sessionId,
          runId,
          startSeq: start.seq,
          pageStartSeq: before
        })
        return { ...page, events: mergeEventsBySequence([start], page.events) }
      }

      const containsRun = older.events.some(event => event.run_id?.trim() === runId)
      const nextBefore = older.before ?? older.events[0]?.seq ?? null
      if (!containsRun || nextBefore == null || nextBefore >= before || !older.has_more) break
      before = nextBefore
    }
    return page
  }

  async historicalOlderTimeline(
    sessionId: string,
    before: number,
    limit = HISTORY_PAGE_SEMANTIC_ITEM_LIMIT
  ): Promise<TimelinePage> {
    return this.olderTimeline(sessionId, before, limit, false)
  }

  async olderTimeline(
    sessionId: string,
    before: number,
    limit = HISTORY_PAGE_SEMANTIC_ITEM_LIMIT,
    persistLiveCache = true
  ): Promise<TimelinePage> {
    const scope = this.captureScope()
    const timeline = this.cache.timelineState(scope.namespace, sessionId)
    try {
      await this.ensureValidatedScope(scope)
      const options = { before, limit, tail: true, visible: true }
      // Live-tail pages go to the disk cache below; historical pages are memoized in memory instead.
      const page = await this.whileUserWaits(persistLiveCache
        ? this.semanticTimelinePage(scope, sessionId, options)
        : this.historicalSemanticPage(scope, sessionId, options))
      this.assertCurrentScope(scope)
      const nextBefore = timelinePageNextBefore(page)
      if (persistLiveCache) {
        this.cache.putSession(scope.namespace, page.session)
        this.ingestEventsIntoCache(scope, sessionId, page.events)
        this.cache.putTimelineState(
          scope.namespace,
          sessionId,
          Boolean(page.has_more),
          page.latest_seq,
          undefined,
          nextBefore,
          page.semantic_paging === false ? false : semanticAttemptSucceeded(page)
        )
      }
      return {
        ...page,
        next_before: nextBefore,
        next_semantic_before: page.semantic_paging === false ? null : nextBefore,
        total: page.total ?? timeline?.knownTotal ?? null
      }
    } catch (error) {
      if (!this.isCurrentScope(scope)) throw error
      const localSession = this.sessions.find(session => session.id === sessionId)
        ?? this.cache.session(scope.namespace, sessionId)
      if (!localSession) throw error
      const raw = this.cache.rawEventsBefore(
        scope.namespace,
        sessionId,
        before,
        Math.max(LEGACY_TIMELINE_EVENT_LIMIT, limit)
      )
      if (raw.windowStartSeq == null) throw error
      const fallbackCursor = raw.nextBefore
        ?? (timeline?.hasMore ? raw.windowStartSeq : null)
      const fallbackHasMore = fallbackCursor != null
        && Boolean(raw.hasMore || timeline?.hasMore)
      return {
        session: localSession,
        events: raw.events,
        queued_turns: this.cache.queuedTurns(scope.namespace, sessionId),
        has_more: fallbackHasMore,
        before: raw.windowStartSeq,
        next_before: fallbackCursor,
        total: timeline?.knownTotal ?? null,
        latest_seq: timeline?.verifiedLatestSeq ?? null,
        semantic_paging: false
      }
    }
  }

  async timelineAround(sessionId: string, anchorSeq: number, limit = HISTORY_PAGE_SEMANTIC_ITEM_LIMIT): Promise<TimelinePage> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const boundedLimit = Math.max(40, Math.min(HISTORY_AROUND_EVENT_LIMIT, limit))
    const olderLimit = Math.floor(boundedLimit / 2)
    const newerLimit = boundedLimit - olderLimit
    const [older, newer] = await this.whileUserWaits(Promise.all([
      this.historicalSemanticPage(scope, sessionId, {
        before: anchorSeq, limit: olderLimit, tail: true, visible: true
      }),
      this.historicalSemanticPage(scope, sessionId, {
        after: Math.max(0, anchorSeq - 1), limit: newerLimit, tail: false, visible: true
      })
    ]))
    this.assertCurrentScope(scope)
    const events = mergeEventsBySequence(older.events, newer.events)
    const timeline = this.cache.timelineState(scope.namespace, sessionId)
    return {
      session: newer.session ?? older.session,
      events,
      queued_turns: newer.queued_turns ?? older.queued_turns ?? [],
      has_more: Boolean(older.has_more),
      before: events[0]?.seq ?? null,
      next_before: timelinePageNextBefore(older),
      total: timeline?.knownTotal ?? null,
      latest_seq: timeline?.verifiedLatestSeq ?? newer.latest_seq ?? older.latest_seq ?? null,
      events_omitted_before: older.events_omitted_before ?? 0,
      events_omitted_after: newer.events_omitted_after ?? 0,
      semantic_item_count: (older.semantic_item_count ?? older.events.length)
        + (newer.semantic_item_count ?? newer.events.length),
      semantic_total: Math.max(older.semantic_total ?? 0, newer.semantic_total ?? 0) || null,
      semantic_omitted_before: older.semantic_omitted_before ?? null,
      semantic_omitted_after: newer.semantic_omitted_after ?? null,
      next_semantic_before: timelinePageNextBefore(older),
      semantic_paging: older.semantic_paging !== false
        && newer.semantic_paging !== false
        && semanticAttemptSucceeded(older)
        && semanticAttemptSucceeded(newer)
    }
  }

  async timelineTrace(
    sessionId: string,
    runId: string,
    anchorSeq: number,
    after = 0,
    limit = TRACE_DETAIL_EVENT_LIMIT
  ): Promise<TimelineTracePage> {
    const normalizedRunId = String(runId ?? '').trim()
    if (!normalizedRunId) return { events: [], has_more: false, next_after: null }
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const normalizedAfter = Number.isFinite(after) ? Math.floor(after) : 0
    try {
      const direct = await scope.client.runTrace(
        sessionId,
        normalizedRunId,
        anchorSeq,
        normalizedAfter,
        limit
      )
      this.assertCurrentScope(scope)
      return direct
    } catch (error) {
      if (!this.isCurrentScope(scope)) throw staleProfileError()
      // The additive direct trace endpoint is required for scheduled runs,
      // whose turn landmarks are intentionally folded into one job landmark.
      // Older servers return 404; ordinary turns retain the established
      // landmark-based fallback below.
      if (!(error instanceof ServerError) || error.status !== 404) throw error
    }
    const refreshedInitially = normalizedAfter <= 0
    let index = refreshedInitially
      ? await scope.client.timelineIndex(sessionId)
      : await this.timelineIndex(sessionId)
    this.assertCurrentScope(scope)
    if (refreshedInitially) {
      this.timelineIndexes.set(`${scope.namespace}:${sessionId}`, index)
    }
    const baseKey = `turn:${normalizedRunId}`
    const normalizedAnchor = Number.isFinite(anchorSeq)
      ? Math.max(0, Math.floor(anchorSeq))
      : 0
    const matchingLandmarks = () => index.landmarks.filter(candidate => (
      candidate.key === baseKey || candidate.key.startsWith(`${baseKey}:start-`)
    ))
    const anchoredLandmark = (candidates: TimelineIndex['landmarks']) => (
      normalizedAnchor > 0
        ? candidates
            .filter(candidate => (
              candidate.start_seq <= normalizedAnchor
              && candidate.end_seq >= normalizedAnchor
            ))
            .sort((left, right) => (
              right.start_seq - left.start_seq
              || left.end_seq - right.end_seq
            ))[0]
        : undefined
    )
    let candidates = matchingLandmarks()
    let landmark = anchoredLandmark(candidates)
    if (
      !refreshedInitially
      && (!candidates.length || (normalizedAnchor > 0 && !landmark))
    ) {
      index = await scope.client.timelineIndex(sessionId)
      this.assertCurrentScope(scope)
      this.timelineIndexes.set(`${scope.namespace}:${sessionId}`, index)
      candidates = matchingLandmarks()
      landmark = anchoredLandmark(candidates)
    }
    landmark ??= candidates.find(candidate => candidate.key === baseKey) ?? candidates.at(-1)
    if (!landmark) throw new Error('The complete trace is not available in this chat history.')

    const start = Math.max(1, landmark.start_seq)
    const end = Math.max(start, landmark.end_seq)
    const cursor = Math.max(start - 1, Math.min(normalizedAfter, end))
    if (cursor >= end) return { events: [], has_more: false, next_after: cursor }
    const normalizedLimit = Number.isFinite(limit) ? Math.floor(limit) : TRACE_DETAIL_EVENT_LIMIT
    const boundedLimit = Math.max(20, Math.min(1_000, normalizedLimit))
    const page = await scope.client.sessionPage(sessionId, {
      after: cursor,
      before: end + 1,
      limit: boundedLimit,
      tail: false,
      visible: true,
      compact: false
    })
    this.assertCurrentScope(scope)
    const scannedThrough = Math.max(cursor, eventsEndSeq(page.events))
    const events = page.events.filter(event => (
      event.session_id === sessionId
      && event.run_id?.trim() === normalizedRunId
      && TRACE_DETAIL_EVENT_TYPES.has(event.type)
    ))
    const hasMore = scannedThrough > cursor
      && scannedThrough < end
      && (page.events_omitted_after ?? 0) > 0
    return {
      events,
      has_more: hasMore,
      next_after: scannedThrough
    }
  }

  async timelineIndex(sessionId: string): Promise<TimelineIndex> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const key = `${scope.namespace}:${sessionId}`
    const cached = this.timelineIndexes.get(key)
    const session = this.sessions.find(candidate => candidate.id === sessionId)
    const expectedLatest = session?.latest_event_seq ?? 0
    if (cached && cached.latest_seq >= expectedLatest) return cached
    const index = await scope.client.timelineIndex(sessionId)
    this.assertCurrentScope(scope)
    this.timelineIndexes.set(key, index)
    return index
  }

  async codeDiff(sessionId: string, runId: string): Promise<string> {
    return this.withScope(client => client.codeDiff(sessionId, runId))
  }

  async blobText(sha256: string): Promise<{ text: string; truncated: boolean }> {
    return this.withScope(client => client.blobText(sha256))
  }

  async searchTimeline(sessionId: string, query: string, limit = 40): Promise<TimelineSearchResult[]> {
    const clean = query.trim()
    if (clean.length < 2) return []
    const scope = this.captureScope()
    try {
      await this.ensureValidatedScope(scope)
      const remote = await scope.client.searchTimeline(sessionId, clean, limit)
      this.assertCurrentScope(scope)
      return mergeTimelineSearchResults(remote, [], limit, false)
    } catch (error) {
      if (!this.isCurrentScope(scope)) throw staleProfileError()
      appLog('search', 'server history search unavailable; using local cache', {
        sessionId,
        error: error instanceof Error ? error.message : String(error)
      })
      return this.cache.searchEvents(scope.namespace, sessionId, clean, limit)
    }
  }

  async searchSessions(query: string, limit = 40): Promise<TimelineSearchResult[]> {
    const clean = query.trim()
    if (clean.length < 2) return []
    const scope = this.captureScope()
    const activeSessionIds = new Set(this.sessions.filter(session => !session.archived).map(session => session.id))
    try {
      await this.ensureValidatedScope(scope)
      const remote = (await scope.client.searchSessions(clean, limit))
        .filter(result => activeSessionIds.has(result.session_id))
      this.assertCurrentScope(scope)
      return mergeTimelineSearchResults(remote, [], limit, true)
    } catch (error) {
      if (!this.isCurrentScope(scope)) throw staleProfileError()
      appLog('search', 'server-wide history search unavailable; using local cache', {
        error: error instanceof Error ? error.message : String(error)
      })
      return this.cache.searchSessions(scope.namespace, clean, limit)
        .filter(result => activeSessionIds.has(result.session_id))
    }
  }

  searchAllProfileSessions(query: string, limit = 100): ProfileSessionSearchResult[] {
    const clean = query.trim()
    if (clean.length < 2) return []
    const profiles = this.settings.listProfiles()
    const ordered = [
      ...profiles.filter(profile => profile.id === this.activeProfileId),
      ...profiles.filter(profile => profile.id !== this.activeProfileId)
    ]
    const profileByNamespace = new Map(ordered.map(profile => [profileNamespace(profile), profile]))
    return this.cache.searchAllSessions([...profileByNamespace.keys()], clean, limit).flatMap(result => {
      const profile = profileByNamespace.get(result.serverId)
      if (!profile) return []
      return [{
        profileId: profile.id,
        profileName: profile.name,
        serverIdentity: profile.serverIdentity,
        session: result.session,
        source: result.source,
        history: result.history
      }]
    })
  }

  private backfillSearchIndex(): void {
    this.searchBackfillTimer = null
    const started = Date.now()
    try {
      const processed = this.cache.backfillSearchIndexBatch(SEARCH_BACKFILL_BATCH_SIZE)
      const durationMs = Date.now() - started
      if (durationMs >= 50) appLog('performance', 'search backfill batch was slow', { durationMs, processed })
      if (processed > 0) this.scheduleSearchBackfill(SEARCH_BACKFILL_BATCH_DELAY_MS)
    } catch (error) {
      appLog('search', 'local history index backfill paused', {
        error: error instanceof Error ? error.message : String(error)
      })
      this.scheduleSearchBackfill(5_000)
    }
  }

  private scheduleSearchBackfill(delay = 25): void {
    if (this.searchBackfillTimer || this.cache.searchBackfillComplete()) return
    this.searchBackfillTimer = setTimeout(() => this.backfillSearchIndex(), delay)
  }

  private ensureEmergencyStream(scope: ConnectionScope, health: Health): void {
    const capability = health.capabilities?.agent_emergency_alerts_v1
    const serverIdentity = health.server_identity?.trim() || null
    const supported = Boolean(
      capability
      && typeof capability === 'object'
      && !Array.isArray(capability)
      && capability.available === true
      && typeof capability.version === 'number'
      && capability.version >= 1
      && serverIdentity
    )
    if (!supported) {
      this.stopEmergencyStream()
      return
    }
    if (
      this.emergencyStreamStop
      && this.emergencyStreamGeneration === scope.generation
      && this.emergencyStreamServerIdentity === serverIdentity
    ) return
    this.stopEmergencyStream()
    const stop = scope.client.emergencyStream(serverIdentity!, (incoming, snapshot, removedSessionId) => {
      if (!this.isCurrentScope(scope) || !this.isValidatedScope(scope)) return
      let sessions: Session[]
      if (removedSessionId) {
        sessions = this.sessions.filter(session => session.id !== removedSessionId)
      } else if (snapshot) {
        sessions = reconcileEmergencySnapshot(this.sessions, incoming)
      } else {
        const update = incoming[0]
        if (!update) return
        const existing = this.sessions.find(session => session.id === update.id)
        const merged = mergeSessionSummaries(existing ? [existing] : [], [update])[0]
        sessions = existing
          ? this.sessions.map(session => session.id === merged.id ? merged : session)
          : [...this.sessions, merged]
      }
      if (jsonEqual(this.sessions, sessions)) return
      this.replaceSessionList(scope, sessions)
      this.cache.putSessions(scope.namespace, sessions)
      this.emitSessions(scope, sessions)
      this.refreshProfileUnread(scope)
    }, (connected, error) => {
      if (!this.isCurrentScope(scope)) return
      if (!connected && error) appLog('emergency-alerts', 'live alert stream reconnecting', {
        profileId: scope.profileId,
        error
      })
    })
    if (!this.isCurrentScope(scope)) {
      stop()
      return
    }
    this.emergencyStreamStop = stop
    this.emergencyStreamGeneration = scope.generation
    this.emergencyStreamServerIdentity = serverIdentity
  }

  private stopEmergencyStream(): void {
    const stop = this.emergencyStreamStop
    this.emergencyStreamStop = null
    this.emergencyStreamGeneration = null
    this.emergencyStreamServerIdentity = null
    stop?.()
  }

  /** One live chat row per turn boundary or provider question, for every chat of
   *  the active profile; the 30 s poll stays as the fallback. A row merges like a
   *  polled list so the turn-end notification and the renderer's waiting notice
   *  follow at once instead of on the next poll. */
  private ensureSessionSummaryStream(scope: ConnectionScope, health: Health): void {
    const capability = health.capabilities?.session_summary_events_v1
    const serverIdentity = health.server_identity?.trim() || null
    const supported = Boolean(
      capability
      && typeof capability === 'object'
      && !Array.isArray(capability)
      && (capability as { available?: unknown }).available === true
      && serverIdentity
    )
    if (!supported) {
      this.stopSessionSummaryStream()
      return
    }
    if (
      this.sessionSummaryStreamStop
      && this.sessionSummaryStreamGeneration === scope.generation
      && this.sessionSummaryStreamServerIdentity === serverIdentity
    ) return
    this.stopSessionSummaryStream()
    const pending = (this.pendingSummaryDeltas ??= new Map<string, Session>())
    const flushSummaryDeltas = (): void => {
      if (this.pendingSummaryFlushTimer != null) {
        clearTimeout(this.pendingSummaryFlushTimer)
        this.pendingSummaryFlushTimer = null
      }
      if (!pending.size || !this.isCurrentScope(scope) || !this.isValidatedScope(scope)) {
        pending.clear()
        return
      }
      const batch = Array.from(pending.values())
      pending.clear()
      const byId = new Map(this.sessions.map(session => [session.id, session]))
      const changed: Session[] = []
      for (const incoming of batch) {
        const existing = byId.get(incoming.id)
        const merged = mergeSessionSummaries(existing ? [existing] : [], [incoming])[0]
        if (merged !== existing) {
          byId.set(merged.id, merged)
          changed.push(merged)
        }
      }
      if (!changed.length) return
      this.cache.putSessionDeltas(scope.namespace, changed)
      const sessions = Array.from(byId.values())
      if (sessions.length !== this.sessions.length) this.sessionMembershipRevision++
      this.sessions = sessions
      this.noticePolledTurnEnds(scope, sessions)
      this.emitSessions(scope, sessions)
      this.refreshProfileUnread(scope)
    }
    const stop = scope.client.sessionSummaryStream(serverIdentity!, incoming => {
      if (!this.isCurrentScope(scope) || !this.isValidatedScope(scope)) return
      pending.set(incoming.id, incoming)
      // Coalesce high-frequency bursts across large fleets (>=32 agents) into a
      // 40ms window while flushing small workspaces and terminal turn transitions at once.
      const isTerminal = incoming.latest_agent_event_type === 'turn_finished'
        || incoming.latest_agent_event_type === 'turn_stopped'
      const isStarted = incoming.latest_event_type === 'turn_started'
      if (this.sessions.length < 32 || isTerminal || isStarted) {
        flushSummaryDeltas()
        return
      }
      if (this.pendingSummaryFlushTimer == null) {
        this.pendingSummaryFlushTimer = setTimeout(flushSummaryDeltas, 40)
      }
    }, (connected, error) => {
      if (!this.isCurrentScope(scope)) return
      if (!connected && error) appLog('session-summaries', 'live chat row stream reconnecting', {
        profileId: scope.profileId,
        error
      })
    }, (order, revision) => {
      if (this.isValidatedScope(scope)) this.adoptFolderOrder(scope, order, revision)
    }, group => {
      if (!this.isCurrentScope(scope) || !this.isValidatedScope(scope)) return
      this.emit('group-chats:summary', {
        profileId: scope.profileId,
        profileGeneration: scope.generation,
        group
      })
    }, groupId => {
      if (!this.isCurrentScope(scope) || !this.isValidatedScope(scope)) return
      this.emit('group-chats:deleted', {
        profileId: scope.profileId,
        profileGeneration: scope.generation,
        groupId
      })
    }, deletedSessionId => {
      if (!this.isCurrentScope(scope) || !this.isValidatedScope(scope)) return
      if (deletedSessionId) {
        this.sessionMembershipRevision++
        this.pendingSummaryDeltas?.delete(deletedSessionId)
        this.portTunnels.disposeSession(deletedSessionId)
        scope.client.clearDeletedSessionCache?.(deletedSessionId)
        const next = this.sessions.filter(session => session.id !== deletedSessionId)
        this.cache.removeSession(scope.namespace, deletedSessionId)
        if (next.length !== this.sessions.length) {
          this.sessions = next
          this.emitSessions(scope, this.sessions)
          this.refreshProfileUnread(scope)
        }
        return
      }
      // Lagged deletion notice without a specific session ID: reconcile full authoritative list.
      flushSummaryDeltas()
      const revision = ++this.sessionMembershipRevision
      void scope.client.sessions().then(authoritative => {
        if (revision !== this.sessionMembershipRevision || !this.isCurrentScope(scope) || !this.isValidatedScope(scope)) return
        const sessions = mergePolledSessionSummaries(this.sessions, authoritative)
        this.replaceSessionList(scope, sessions)
        this.cache.putSessions(scope.namespace, sessions)
        this.emitSessions(scope, sessions)
        this.refreshProfileUnread(scope)
      }).catch(() => undefined)
    })
    if (!this.isCurrentScope(scope)) {
      stop()
      return
    }
    this.sessionSummaryStreamStop = stop
    this.sessionSummaryStreamGeneration = scope.generation
    this.sessionSummaryStreamServerIdentity = serverIdentity
  }

  private stopSessionSummaryStream(): void {
    if (this.pendingSummaryFlushTimer != null) {
      clearTimeout(this.pendingSummaryFlushTimer)
      this.pendingSummaryFlushTimer = null
    }
    this.pendingSummaryDeltas?.clear()
    const stop = this.sessionSummaryStreamStop
    this.sessionSummaryStreamStop = null
    this.sessionSummaryStreamGeneration = null
    this.sessionSummaryStreamServerIdentity = null
    stop?.()
  }

  private ensureInactiveEmergencyStream(
    profileId: string,
    revision: number,
    health: Health,
    serverIdentity: string,
    accessToken: string
  ): void {
    const capability = health.capabilities?.agent_emergency_alerts_v1
    const supported = Boolean(capability?.available === true && capability.version >= 1)
    const profile = this.settings.getProfile(profileId)
    if (
      !supported
      || !profile
      || profileId === this.activeProfileId
      || (this.profileHealthProbeRevision.get(profileId) ?? 0) !== revision
      || (profile.serverIdentity?.trim() || null) !== serverIdentity
    ) {
      this.stopInactiveEmergencyStream(profileId)
      return
    }
    const namespace = profileNamespace(profile)
    const existing = this.inactiveEmergencyStreams.get(profileId)
    if (
      existing
      && existing.revision === revision
      && existing.serverIdentity === serverIdentity
      && existing.namespace === namespace
    ) return
    this.stopInactiveEmergencyStream(profileId)

    const client = this.clientFactory(
      this.settings.serverUrl(profileId),
      accessToken,
    )
    const seenAlertIds = new Set<string>()
    for (const session of this.cache.sessions(namespace)) {
      const alertId = session.emergency_alert?.status === 'active'
        ? session.emergency_alert.id
        : ''
      if (alertId) rememberEmergencyAlertId(seenAlertIds, alertId)
    }
    let stopTransport = (): void => undefined
    const record: InactiveEmergencyStream = {
      client,
      revision,
      serverIdentity,
      namespace,
      seenAlertIds,
      stop: () => {
        stopTransport()
        client.dispose()
      }
    }
    this.inactiveEmergencyStreams.set(profileId, record)
    try {
      stopTransport = client.emergencyStream(serverIdentity, (incoming, snapshot, removedSessionId) => {
        if (this.inactiveEmergencyStreams.get(profileId) !== record) return
        const currentProfile = this.settings.getProfile(profileId)
        if (
          !currentProfile
          || profileId === this.activeProfileId
          || (this.profileHealthProbeRevision.get(profileId) ?? 0) !== revision
          || (currentProfile.serverIdentity?.trim() || null) !== serverIdentity
          || profileNamespace(currentProfile) !== namespace
        ) {
          this.stopInactiveEmergencyStream(profileId)
          return
        }
        const previous = this.cache.sessions(namespace)
        let sessions: Session[]
        if (removedSessionId) {
          sessions = previous.filter(session => session.id !== removedSessionId)
        } else if (snapshot) {
          sessions = reconcileEmergencySnapshot(previous, incoming)
        } else {
          const update = incoming[0]
          if (!update) return
          const current = previous.find(session => session.id === update.id)
          const merged = mergeSessionSummaries(current ? [current] : [], [update])[0]
          sessions = current
            ? previous.map(session => session.id === merged.id ? merged : session)
            : [...previous, merged]
        }
        if (!jsonEqual(previous, sessions)) this.cache.putSessions(namespace, sessions)
        for (const session of sessions) {
          const alert = session.emergency_alert
          if (
            !alert
            || alert.status !== 'active'
            || alert.severity !== 'critical'
            || !/^emergency_[0-9a-f]{32}$/.test(alert.id)
            || !alert.message.trim()
            || seenAlertIds.has(alert.id)
          ) continue
          rememberEmergencyAlertId(seenAlertIds, alert.id)
          this.showProfileNotification({
            title: `EMERGENCY · ${session.title}`,
            body: alert.message,
            profileId,
            serverIdentity,
            sessionId: session.id,
            emergencyAlertId: alert.id
          })
        }
        const unreadCount = this.cache.serverSummary(namespace).unreadCount
        this.setProfileRuntime(profileId, { cachedUnreadCount: unreadCount })
        this.emitProfiles()
      }, (connected, error) => {
        if (this.inactiveEmergencyStreams.get(profileId) !== record) return
        if (!connected && error === 'Emergency alert stream server identity changed') {
          this.stopInactiveEmergencyStream(profileId)
          this.setProfileRuntime(profileId, {
            connectionState: 'offline',
            lastConnectionError: error,
            lastConnectionCheckedAt: Date.now()
          })
          this.emitProfiles()
          return
        }
        if (!connected && error) appLog('emergency-alerts', 'inactive server alert stream reconnecting', {
          profileId,
          error
        })
      })
    } catch (error) {
      if (this.inactiveEmergencyStreams.get(profileId) === record) {
        this.inactiveEmergencyStreams.delete(profileId)
      }
      client.dispose()
      appLog('emergency-alerts', 'could not start inactive server alert stream', {
        profileId,
        error: errorText(error)
      })
    }
  }

  private stopInactiveEmergencyStream(profileId: string): void {
    const record = this.inactiveEmergencyStreams.get(profileId)
    if (!record) return
    this.inactiveEmergencyStreams.delete(profileId)
    record.stop()
  }

  private stopAllInactiveEmergencyStreams(): void {
    const records = [...this.inactiveEmergencyStreams.values()]
    this.inactiveEmergencyStreams.clear()
    let firstError: unknown
    for (const record of records) firstError = attemptCleanup(firstError, record.stop)
    if (firstError) throw firstError
  }

  async subscribeTimeline(sessionId: string, after: number): Promise<void> {
    const scope = this.captureScope()
    const lease = this.beginTimelineSubscription(scope, sessionId)
    this.emitSync(scope, sessionId, 'syncing')
    queueMicrotask(() => void this.reconcileTimelineAndStream(scope, sessionId, after, lease))
  }

  private beginTimelineSubscription(scope: ConnectionScope, sessionId: string): number {
    this.assertCurrentScope(scope)
    this.stopTimelineSubscription(sessionId)
    if (this.timelineSubscriptions.size >= MAX_TIMELINE_SUBSCRIPTIONS) {
      const oldestSessionId = this.timelineSubscriptions.keys().next().value as string | undefined
      if (oldestSessionId) {
        this.stopTimelineSubscription(oldestSessionId)
        this.emitSync(scope, oldestSessionId, 'idle')
      }
    }
    const lease = ++this.timelineLeaseSequence
    this.timelineSubscriptions.set(sessionId, { lease, stop: null, connected: false, initializing: true })
    return lease
  }

  private activateTimelineStream(scope: ConnectionScope, sessionId: string, after: number, lease: number, acceptReconcileEvent?: (event: Event) => boolean): void {
    if (!this.isCurrentTimeline(scope, sessionId, lease)) return
    const subscription = this.timelineSubscriptions.get(sessionId)
    if (!subscription) return
    const previousStop = subscription.stop
    subscription.stop = null
    subscription.connected = false
    subscription.initializing = false
    previousStop?.()
    this.stopSubagentPolling(sessionId)
    const stop = scope.client.stream(sessionId, after, event => {
      if (!this.isCurrentTimeline(scope, sessionId, lease)) return
      const subagentState = this.subagentProjector.project(event)
      if (event.type === 'raw_event') {
        if (subagentState) {
          if (acceptReconcileEvent && !acceptReconcileEvent(subagentState)) return
          this.emitAgentEvent(scope, subagentState)
          this.enqueueEventCache(scope, subagentState)
        }
        return
      }
      if (acceptReconcileEvent && !acceptReconcileEvent(event)) return
      this.emitAgentEvent(scope, event)
      this.enqueueEventCache(scope, event)
      // A rewind reaches the cache now rather than at the next flush, through the same ingestion path.
      if (event.type === 'history_rewound') this.flushEventCache()
      if (JOB_REFRESH_EVENT_TYPES.has(event.type) && !isImportedProviderControlMetadata(event)) void this.refreshJobs(scope)
      if (event.type === 'turn_started' || event.type === 'turn_finished' || event.type === 'turn_stopped') {
        this.syncSubagentPolling(scope, sessionId, lease)
        // A Cursor sub-agent's steps and answer are in no stream event: the poll that ends with the turn
        // leaves the last ones unread. Force a fresh request rather than reusing an in-flight pre-completion poll.
        if (event.type !== 'turn_started' && event.backend === 'cursor') {
          this.scheduleSubagentSnapshotRefresh(scope, sessionId, lease, { fresh: true })
        }
      }
    }, (connected, error) => {
      if (!this.isCurrentTimeline(scope, sessionId, lease)) return
      const current = this.timelineSubscriptions.get(sessionId)
      if (!current) return
      current.connected = connected
      if (!connected && !this.isValidatedScope(scope)) this.suspendTimelineSubscriptions(true)
      this.emitSync(scope, sessionId, connected ? 'live' : 'reconnecting', error)
      if (connected) void this.refreshPinsFromNotice(scope, sessionId)
    }, event => {
      if (!this.isCurrentTimeline(scope, sessionId, lease)) return
      this.emitProviderRuntimeChanged(scope, event)
    }, event => {
      if (!this.isCurrentTimeline(scope, sessionId, lease)) return
      void this.refreshPinsFromNotice(scope, sessionId, event.revision)
    }, snapshot => {
      if (!this.isCurrentTimeline(scope, sessionId, lease)) return
      this.emit('server:reasoning-stream', {
        profileId: scope.profileId,
        profileGeneration: scope.generation,
        sessionId,
        snapshot
      })
    }, revision => {
      if (!this.isCurrentTimeline(scope, sessionId, lease)) return
      this.emit('side-chat:changed', { profileId: scope.profileId, profileGeneration: scope.generation, sessionId, revision })
    }, backend => {
      if (!this.isCurrentTimeline(scope, sessionId, lease)) return
      this.emit('provider-usage:changed', { profileId: scope.profileId, profileGeneration: scope.generation, sessionId, backend,
        serverIdentity: this.settings.getProfile(scope.profileId)?.serverIdentity ?? null })
    }, () => {
      if (!this.isCurrentTimeline(scope, sessionId, lease)) return
      this.emit('canvas-comments:changed', { profileId: scope.profileId, profileGeneration: scope.generation, sessionId })
    })
    const current = this.timelineSubscriptions.get(sessionId)
    if (current?.lease === lease) current.stop = stop
    else stop()
    // A turn_started that predates `after` is never re-streamed; health is the
    // only signal that this reconnected chat is mid-run.
    this.syncSubagentPolling(scope, sessionId, lease)
  }

  unsubscribeTimeline(sessionId: string): void {
    this.stopTimelineSubscription(sessionId)
    this.emitSync(this.captureScope(), sessionId, 'idle')
  }

  private stopTimelineSubscription(sessionId: string): boolean {
    const subscription = this.timelineSubscriptions.get(sessionId)
    if (!subscription) return false
    this.timelineSubscriptions.delete(sessionId)
    this.stopSubagentPolling(sessionId)
    subscription.stop?.()
    return true
  }

  private closeAllTimelineSubscriptions(): void {
    const subscriptions = [...this.timelineSubscriptions.values()]
    this.timelineSubscriptions.clear()
    for (const sessionId of [...this.subagentPollTimers.keys()]) this.stopSubagentPolling(sessionId)
    let firstError: unknown
    for (const subscription of subscriptions) {
      try { subscription.stop?.() }
      catch (error) { firstError ??= error }
    }
    if (firstError) throw firstError
  }

  private suspendTimelineSubscriptions(preserveConnected = false): void {
    const subscriptions = [...this.timelineSubscriptions]
    for (const [sessionId, subscription] of subscriptions) {
      if (preserveConnected && subscription.connected) continue
      this.timelineSubscriptions.set(sessionId, {
        lease: ++this.timelineLeaseSequence,
        stop: null,
        connected: false,
        initializing: false
      })
      subscription.stop?.()
    }
  }

  private renewTimelineSubscription(sessionId: string): number | null {
    const subscription = this.timelineSubscriptions.get(sessionId)
    if (!subscription) return null
    const lease = ++this.timelineLeaseSequence
    this.timelineSubscriptions.set(sessionId, { lease, stop: null, connected: false, initializing: true })
    subscription.stop?.()
    return lease
  }

  private finishTimelineInitialization(sessionId: string, lease: number): void {
    const subscription = this.timelineSubscriptions.get(sessionId)
    if (subscription?.lease === lease) subscription.initializing = false
  }

  private hasConnectedTimelineSubscription(): boolean {
    return [...this.timelineSubscriptions.values()].some(subscription => subscription.connected)
  }

  viewState(expected: WorkspaceProfileScope, sessionId: string): ViewState | null { return this.cache.viewState(this.requireWorkspaceScope(expected).namespace, sessionId) }
  saveViewState(expected: WorkspaceProfileScope, state: ViewState): void { this.cache.putViewState(this.requireWorkspaceScope(expected).namespace, state) }

  private async syncedSideChatOperation(expected: SideQuestionScope, sessionId: string,
    operation: (client: AgentServerClient) => Promise<SyncedSideChat>): Promise<SyncedSideChat> {
    const scope = this.requireProfileScope(expected?.profileId, expected?.profileGeneration)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    if (expected.serverIdentity !== undefined
      && expected.serverIdentity !== (this.settings.getProfile(scope.profileId)?.serverIdentity ?? null)) throw staleProfileError()
    const session = this.sessions.find(candidate => candidate.id === sessionId)
    if (!session || !sideQuestionsAvailable(this.health, session.backend) || !sideChatSyncAvailable(this.health)) throw new Error('side_question_unsupported')
    try {
      // This is an acknowledgement/read transport only. The server owns the
      // native conversation and answer even if the desktop disconnects.
      const result = await operation(scope.client)
      this.assertCurrentScope(scope)
      return result
    } catch (error) {
      if (error instanceof ServerError) throw new Error(`side_question_http_${error.status}: ${error.message}`)
      throw error
    }
  }

  readSyncedSideChat(scope: SideQuestionScope, sessionId: string): Promise<SyncedSideChat> {
    return this.syncedSideChatOperation(scope, sessionId, client => client.readSyncedSideChat(sessionId))
  }
  submitSyncedSideChat(scope: SideQuestionScope, sessionId: string, input: SideQuestionInput): Promise<SyncedSideChat> {
    const question = validateSideQuestionInput(input, sideQuestionLimit(this.health))
    if (!question.side_chat_id || question.history !== undefined) return Promise.reject(new Error('side_question_invalid_request'))
    return this.syncedSideChatOperation(scope, sessionId, client => {
      if (question.file_ids?.length && !sideChatAttachmentsAvailable(this.health)) throw new Error('side_question_unsupported')
      return client.submitSyncedSideChat(sessionId, question)
    })
  }
  stopSyncedSideChat(scope: SideQuestionScope, sessionId: string, requestId: string): Promise<SyncedSideChat> {
    return this.syncedSideChatOperation(scope, sessionId, client => client.stopSyncedSideChat(sessionId, requestId))
  }
  clearSyncedSideChat(scope: SideQuestionScope, sessionId: string, sideChatId: string): Promise<SyncedSideChat> {
    return this.syncedSideChatOperation(scope, sessionId, client => client.clearSyncedSideChat(sessionId, sideChatId))
  }
  rewindSyncedSideChat(scope: SideQuestionScope, sessionId: string, input: SideChatRewindInput): Promise<SyncedSideChat> {
    const body = validateSideChatRewindInput(input)
    return this.syncedSideChatOperation(scope, sessionId, client => {
      if (!sideChatRewindAvailable(this.health)) throw new Error('side_question_unsupported')
      return client.rewindSyncedSideChat(sessionId, body)
    })
  }

  async askSideQuestion(expected: SideQuestionScope, sessionId: string, input: SideQuestionInput): Promise<SideQuestionAnswer> {
    const scope = this.requireProfileScope(expected?.profileId, expected?.profileGeneration)
    const question = validateSideQuestionInput(input, sideQuestionLimit(this.health))
    if (!question.side_chat_id || question.history !== undefined) throw new Error('side_question_invalid_request')
    return this.sideQuestions.ask(expected, sessionId, question, async () => {
      await this.ensureValidatedScope(scope)
      this.assertCurrentScope(scope)
      if (expected.serverIdentity !== undefined
        && expected.serverIdentity !== (this.settings.getProfile(scope.profileId)?.serverIdentity ?? null)) throw staleProfileError()
      const session = this.sessions.find(candidate => candidate.id === sessionId)
      if (!session || !sideQuestionsAvailable(this.health, session.backend)) throw new Error('side_question_unsupported')
      validateSideQuestionInput(question, sideQuestionLimit(this.health))
      // A dedicated transport preserves native follow-ups and cancellation
      // ownership even while another server is selected.
      return this.clientFactory(scope.serverUrl, this.settings.accessToken(scope.profileId))
    }, () => this.isCurrentScope(scope)).catch(error => {
      if (error instanceof ServerError) throw new Error(`side_question_http_${error.status}: ${error.message}`)
      if (error instanceof Error && error.name === 'TimeoutError') throw new Error('side_question_timeout')
      throw error
    })
  }

  cancelSideQuestion(expected: SideQuestionScope, sessionId: string, requestId: string): Promise<SideQuestionCancellation> {
    // An old scope can cancel only its already-owned request, never a request
    // on the newly selected server or the main conversation turn.
    return this.sideQuestions.cancel(expected, sessionId, requestId)
  }

  closeSideChat(expected: SideQuestionScope, sessionId: string, sideChatId: string): Promise<void> {
    return this.sideQuestions.close(expected, sessionId, sideChatId)
  }

  async sendTurn(input: SendTurnInput): Promise<{ session: Session; event?: Event; queued?: boolean; queued_id?: string; position?: number }> {
    assertLocalAgentChatReferences(input.chatReferences)
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const response = await this.whileUserWaits(scope.client.sendTurn(
      input.sessionId,
      input.prompt,
      input.fileIds,
      input.model,
      input.effort,
      input.clientCapabilities ?? ['codex_interactive_v1'],
      input.chatReferences ?? [],
      input.teamReferences ?? [],
      input.skillSelection,
      input.clientRequestId
    ))
    this.assertCurrentScope(scope)
    this.upsertSession(scope, response.session)
    if (response.event) {
      this.ingestEventsIntoCache(scope, input.sessionId, [response.event])
    }
    return response
  }

  async providerCommands(sessionId: string, refresh = false): Promise<ProviderCommandsSnapshot> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    try {
      const snapshot = await scope.client.providerCommands(sessionId, refresh)
      this.assertCurrentScope(scope)
      return snapshot
    } catch (error) {
      this.assertCurrentScope(scope)
      if (error instanceof ServerError && [404, 405, 501].includes(error.status)) {
        const backend = this.sessions.find(session => session.id === sessionId)?.backend ?? 'codex'
        return {
          backend,
          revision: 'unsupported',
          support: { available: false, mode: 'unsupported' },
          commands: []
        }
      }
      throw error
    }
  }

  async stopTurn(sessionId: string): Promise<TurnStopResult> {
    return this.withScope(client => client.stopTurn(sessionId))
  }

  async codexRuntime(sessionId: string): Promise<CodexRuntimeSnapshot> {
    return this.codexRequest(scope => scope.client.codexRuntime(sessionId))
  }

  async loadCodexThread(sessionId: string): Promise<CodexRuntimeSnapshot> {
    const scope = this.captureScope()
    const key = `${scope.namespace}:${scope.generation}:${sessionId}`
    const existing = this.codexThreadLoads.get(key)
    if (existing) return existing
    const request = this.codexRequest(async requestScope => {
      try {
        return await requestScope.client.loadCodexThread(sessionId)
      } catch (error) {
        // Loading is an additive API. Older API-v9 servers can still provide
        // the observational snapshot and will lazily resume on the next turn.
        if (error instanceof ServerError && [404, 405, 501].includes(error.status)) {
          return requestScope.client.codexRuntime(sessionId)
        }
        throw error
      }
    })
    this.codexThreadLoads.set(key, request)
    void request.finally(() => {
      if (this.codexThreadLoads.get(key) === request) this.codexThreadLoads.delete(key)
    }).catch(() => undefined)
    return request
  }

  async resolveCodexInteraction(
    sessionId: string,
    interactionId: string,
    response: Record<string, JsonValue>
  ): Promise<CodexPendingInteraction> {
    return this.codexRequest(scope => scope.client.resolveCodexInteraction(
      sessionId,
      interactionId,
      response
    ))
  }

  async claudeRuntime(sessionId: string): Promise<ClaudeRuntimeSnapshot> {
    return this.providerRequest(scope => scope.client.claudeRuntime(sessionId))
  }

  async setClaudeGoal(sessionId: string, condition: string): Promise<ClaudeRuntimeSnapshot> {
    return this.providerRequest(scope => scope.client.setClaudeGoal(sessionId, condition))
  }

  async clearClaudeGoal(sessionId: string): Promise<ClaudeRuntimeSnapshot> {
    return this.providerRequest(scope => scope.client.clearClaudeGoal(sessionId))
  }

  async setGeminiGoal(sessionId: string, objective: string): Promise<{ accepted: boolean }> {
    return this.providerRequest(scope => scope.client.setGeminiGoal(sessionId, objective))
  }

  async clearGeminiGoal(sessionId: string): Promise<{ accepted: boolean }> {
    return this.providerRequest(scope => scope.client.clearGeminiGoal(sessionId))
  }

  async cursorRuntime(sessionId: string): Promise<CursorRuntimeSnapshot> {
    return this.providerRequest(scope => scope.client.cursorRuntime(sessionId))
  }

  async setCursorGoal(sessionId: string, input: CursorGoalInput): Promise<CursorRuntimeSnapshot> {
    return this.providerRequest(scope => scope.client.setCursorGoal(sessionId, input))
  }

  async clearCursorGoal(sessionId: string): Promise<CursorRuntimeSnapshot> {
    return this.providerRequest(scope => scope.client.clearCursorGoal(sessionId))
  }

  async refreshClaudeContextUsage(sessionId: string): Promise<ClaudeRuntimeSnapshot> {
    return this.providerRequest(scope => scope.client.refreshClaudeContextUsage(sessionId))
  }

  async compactClaudeContext(sessionId: string): Promise<CodexOperationAccepted> {
    return this.providerRequest(scope => scope.client.compactClaudeContext(sessionId))
  }

  async sendClaudeHeldNow(sessionId: string): Promise<ClaudeSendNowResponse> {
    return this.providerRequest(scope => scope.client.sendClaudeHeldNow(sessionId))
  }

  async claudeMcp(sessionId: string): Promise<ClaudeMcpSnapshot> {
    return this.providerRequest(scope => scope.client.claudeMcp(sessionId))
  }

  async controlClaudeMcp(sessionId: string, input: ClaudeMcpControlInput): Promise<ClaudeMcpSnapshot> {
    return this.providerRequest(scope => scope.client.controlClaudeMcp(sessionId, input))
  }

  async resolveClaudeInteraction(
    sessionId: string,
    interactionId: string,
    response: Record<string, JsonValue>
  ): Promise<ClaudePendingInteraction> {
    return this.providerRequest(scope => scope.client.resolveClaudeInteraction(
      sessionId,
      interactionId,
      response
    ))
  }

  async sessionInteractions(sessionId: string): Promise<{ pending_interactions: ProviderPendingInteraction[] }> {
    return this.providerRequest(scope => scope.client.sessionInteractions(sessionId))
  }

  async resolveSessionInteraction(
    sessionId: string,
    interactionId: string,
    response: Record<string, JsonValue>
  ): Promise<ProviderPendingInteraction> {
    return this.providerRequest(scope => scope.client.resolveSessionInteraction(
      sessionId,
      interactionId,
      response
    ))
  }

  async codexGoal(sessionId: string): Promise<CodexGoalSnapshot> {
    return this.codexRequest(scope => scope.client.codexGoal(sessionId))
  }

  async setCodexGoal(sessionId: string, input: CodexGoalInput): Promise<CodexGoalSnapshot> {
    return this.codexRequest(scope => scope.client.setCodexGoal(sessionId, input))
  }

  async clearCodexGoal(sessionId: string): Promise<CodexGoalSnapshot> {
    return this.codexRequest(scope => scope.client.clearCodexGoal(sessionId))
  }

  async compactCodexThread(sessionId: string): Promise<CodexOperationAccepted> {
    return this.codexRequest(scope => scope.client.compactCodexThread(sessionId))
  }

  async rollbackCodexThread(sessionId: string, input: CodexRollbackInput): Promise<CodexRollbackResult> {
    return this.codexRequest(scope => scope.client.rollbackCodexThread(sessionId, input))
  }

  async reviewCodexThread(sessionId: string, input: CodexReviewInput): Promise<CodexOperationAccepted> {
    return this.codexRequest(scope => scope.client.reviewCodexThread(sessionId, input))
  }

  async shellCodexThread(sessionId: string, input: CodexShellInput): Promise<CodexOperationAccepted> {
    return this.codexRequest(scope => scope.client.shellCodexThread(sessionId, input))
  }

  async codexBackgroundTerminals(sessionId: string): Promise<CodexBackgroundTerminalsSnapshot> {
    return this.codexRequest(scope => scope.client.codexBackgroundTerminals(sessionId))
  }

  async terminateCodexBackgroundTerminal(
    sessionId: string,
    input: CodexBackgroundTerminalTerminateInput
  ): Promise<boolean> {
    return this.codexRequest(scope => scope.client.terminateCodexBackgroundTerminal(sessionId, input))
  }

  async cleanCodexBackgroundTerminals(
    sessionId: string,
    input: CodexBackgroundTerminalsCleanInput
  ): Promise<boolean> {
    return this.codexRequest(scope => scope.client.cleanCodexBackgroundTerminals(sessionId, input))
  }

  async queue(sessionId: string): Promise<QueuedTurn[]> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const turns = await scope.client.queue(sessionId)
    this.assertCurrentScope(scope)
    this.cache.putQueuedTurns(scope.namespace, sessionId, turns)
    return turns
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
    assertLocalAgentChatReferences(chatReferences)
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const result = await scope.client.updateQueued(
      sessionId,
      queuedId,
      prompt,
      chatReferences,
      clientCapabilities,
      teamReferences,
      ...(expectedMessageRevision !== undefined ? [expectedMessageRevision] : [])
    )
    this.assertCurrentScope(scope)
    // PATCH is the durable commit point. Do not turn a successful edit into a
    // visible failure by requiring a second network round trip before IPC can
    // resolve. The server event stream will also reconcile this cache; this
    // local projection makes the committed edit immediately available offline.
    try {
      const turns = this.cache.queuedTurns(scope.namespace, sessionId)
      if (turns.some(turn => turn.queued_id === queuedId)) {
        this.cache.putQueuedTurns(scope.namespace, sessionId, turns.map(turn => turn.queued_id === queuedId
          && !(expectedMessageRevision !== undefined && (turn.message_revision ?? 0) > expectedMessageRevision + 1) ? {
          ...turn,
          // Reference offsets use JavaScript UTF-16 indices into this exact
          // string. Do not normalize whitespace independently of the refs.
          prompt,
          display_prompt: prompt,
          ...(expectedMessageRevision !== undefined && turn.purpose === 'cross_chat_handoff_delivery'
            && turn.conversation_mode === 'async_route_v1' ? {
              message_body: prompt,
              message_edited_by_user: true,
              message_revision: expectedMessageRevision + 1
            } : {}),
          ...(chatReferences !== undefined ? { chat_references: chatReferences } : {}),
          ...(teamReferences !== undefined ? { team_references: teamReferences } : {})
        } : turn))
      }
    } catch (error) {
      appLog('queue', 'could not project committed queue edit into local cache', {
        sessionId,
        queuedId,
        error: error instanceof Error ? error.message : String(error)
      })
    }
    return result
  }

  async agentHandoffRoutes(expected: WorkspaceProfileScope, sessionId: string): Promise<AgentCrossChatRoutesSnapshot> {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    const snapshot = await scope.client.agentHandoffRoutes(sessionId)
    this.assertCurrentScope(scope)
    return snapshot
  }

  async agentTeamMailRoutes(expected: WorkspaceProfileScope, sessionId: string): Promise<AgentTeamMailRoutesSnapshot> {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    const snapshot = await scope.client.agentTeamMailRoutes(sessionId)
    this.assertCurrentScope(scope)
    return snapshot
  }

  async deleteAgentTeamMailRoute(expected: WorkspaceProfileScope, sessionId: string, routeId: string, expectedRevision: string): Promise<DeleteAgentCrossChatRouteResult> {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    try {
      const result = await scope.client.deleteAgentTeamMailRoute(sessionId, routeId, expectedRevision)
      this.assertCurrentScope(scope)
      return { status: 'deleted', deleted: result.deleted, route_id: result.route_id }
    } catch (error) {
      this.assertCurrentScope(scope)
      if (isAgentRouteRevisionConflict(error)) return { status: 'revision_conflict' }
      throw error
    }
  }

  async searchAgentHandoffTargets(
    expected: WorkspaceProfileScope,
    query: string,
    excludeSessionId: string,
    limit = 20
  ): Promise<ChatSearchSnapshot> {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    const snapshot = await scope.client.searchAgentHandoffTargets(query, excludeSessionId, limit)
    this.assertCurrentScope(scope)
    return snapshot
  }

  /**
   * Calls the server that relays mail between the active server and its siblings: for a
   * `<hub>/api/remote/<id>` profile the hub, with that profile's token (a hub remote's profile
   * carries the hub token); else the active server, which is then its own hub.
   */
  private async withCrossServerClient<T>(expected: WorkspaceProfileScope, call: (client: AgentServerClient) => Promise<T>): Promise<T> {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    const hubUrl = /^(.*)\/api\/remote\/[^/]+$/.exec(normalizeServerURL(scope.serverUrl))?.[1]
    const client = hubUrl ? this.clientFactory(hubUrl, await this.settings.accessTokenForConnectionAsync(scope.profileId)) : scope.client
    try {
      const result = await call(client)
      this.assertCurrentScope(scope)
      return result
    } finally {
      if (client !== scope.client) client.dispose()
    }
  }

  crossServerChats(expected: WorkspaceProfileScope): Promise<CrossServerChatsSnapshot> {
    return this.withCrossServerClient(expected, client => client.crossServerChats())
  }

  createCrossServerPair(expected: WorkspaceProfileScope, input: CrossServerPairInput): Promise<void> {
    return this.withCrossServerClient(expected, client => client.createCrossServerPair(input))
  }

  createCrossServerChat(expected: WorkspaceProfileScope, input: CrossServerChatInput): Promise<Session> {
    return this.withCrossServerClient(expected, client => client.createCrossServerChat(input))
  }

  listGroupChats(expected: WorkspaceProfileScope): Promise<GroupChatListSnapshot> {
    return this.withCrossServerClient(expected, client => client.listGroupChats())
  }

  async createGroupChat(expected: WorkspaceProfileScope, input: CreateGroupChatInput): Promise<GroupChat> {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    const entryIdentity = input.entry_server_identity
      ?? this.settings.serverIdentity(scope.profileId)?.trim()
      ?? this.health?.server_identity?.trim()
      ?? undefined
    return this.withCrossServerClient(expected, client => client.createGroupChat({
      ...input,
      ...(entryIdentity ? { entry_server_identity: entryIdentity } : {})
    }))
  }

  getGroupChat(
    expected: WorkspaceProfileScope,
    groupId: string,
    options?: { after?: number; before?: number; limit?: number }
  ): Promise<GroupChatDetailSnapshot> {
    return this.withCrossServerClient(expected, client => client.getGroupChat(groupId, options))
  }

  updateGroupChat(expected: WorkspaceProfileScope, groupId: string, patch: UpdateGroupChatInput): Promise<GroupChat> {
    return this.withCrossServerClient(expected, client => client.updateGroupChat(groupId, patch))
  }

  async deleteGroupChat(expected: WorkspaceProfileScope, groupId: string): Promise<void> {
    await this.withCrossServerClient(expected, client => client.deleteGroupChat(groupId))
    if (this.groupChatStreamGroupId === groupId) this.stopGroupChatStream()
  }

  addGroupChatMembers(
    expected: WorkspaceProfileScope,
    groupId: string,
    members: GroupChatMemberRef[]
  ): Promise<{ group: GroupChat; added: GroupChatMember[]; events: GroupChatEvent[] }> {
    return this.withCrossServerClient(expected, client => client.addGroupChatMembers(groupId, members))
  }

  removeGroupChatMember(
    expected: WorkspaceProfileScope,
    groupId: string,
    member: GroupChatMemberRef
  ): Promise<{ group: GroupChat; event: GroupChatEvent }> {
    return this.withCrossServerClient(expected, client => client.removeGroupChatMember(groupId, member))
  }

  sendGroupChatMessage(
    expected: WorkspaceProfileScope,
    groupId: string,
    input: SendGroupMessageInput
  ): Promise<{ group: GroupChat; event: GroupChatEvent; added_members: GroupChatMember[]; deduplicated: boolean }> {
    return this.withCrossServerClient(expected, client => client.sendGroupChatMessage(groupId, input))
  }

  stopGroupChat(
    expected: WorkspaceProfileScope,
    groupId: string
  ): Promise<{ group: GroupChat; event: GroupChatEvent; cancelled_count: number }> {
    return this.withCrossServerClient(expected, client => client.stopGroupChat(groupId))
  }

  markGroupChatRead(expected: WorkspaceProfileScope, groupId: string, seq?: number): Promise<GroupChat> {
    return this.withCrossServerClient(expected, client => client.markGroupChatRead(groupId, seq))
  }

  async subscribeGroupChat(expected: WorkspaceProfileScope, groupId: string, afterSeq?: number): Promise<void> {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    if (
      this.groupChatStreamStop
      && this.groupChatStreamGroupId === groupId
      && this.groupChatStreamGeneration === scope.generation
    ) {
      if (afterSeq !== undefined && afterSeq > this.groupChatStreamLastSeq) {
        this.groupChatStreamLastSeq = afterSeq
      }
      return
    }
    this.stopGroupChatStream()
    const hubUrl = /^(.*)\/api\/remote\/[^/]+$/.exec(normalizeServerURL(scope.serverUrl))?.[1]
    const streamClient = hubUrl
      ? this.clientFactory(hubUrl, await this.settings.accessTokenForConnectionAsync(scope.profileId))
      : scope.client
    if (!this.isCurrentScope(scope)) {
      if (streamClient !== scope.client) streamClient.dispose()
      return
    }
    this.groupChatStreamGroupId = groupId
    this.groupChatStreamGeneration = scope.generation
    this.groupChatStreamLastSeq = Math.max(0, afterSeq ?? 0)
    this.groupChatStreamClient = streamClient !== scope.client ? streamClient : null
    const stop = streamClient.groupChatEventStream(
      groupId,
      () => (this.groupChatStreamLastSeq > 0 ? this.groupChatStreamLastSeq : undefined),
      packet => {
        if (!this.isCurrentScope(scope) || this.groupChatStreamGroupId !== groupId) return
        if (packet.event && packet.event.seq > this.groupChatStreamLastSeq) {
          this.groupChatStreamLastSeq = packet.event.seq
        }
        this.emit('group-chats:event', {
          profileId: scope.profileId,
          profileGeneration: scope.generation,
          packet
        })
      },
      (connected, error) => {
        if (!this.isCurrentScope(scope)) return
        if (!connected && error) appLog('group-chats', 'group chat stream reconnecting', {
          profileId: scope.profileId,
          groupId,
          error
        })
      }
    )
    if (!this.isCurrentScope(scope) || this.groupChatStreamGroupId !== groupId) {
      stop()
      if (streamClient !== scope.client) streamClient.dispose()
      return
    }
    this.groupChatStreamStop = stop
  }

  unsubscribeGroupChat(groupId?: string): void {
    if (groupId && this.groupChatStreamGroupId !== groupId) return
    this.stopGroupChatStream()
  }

  private stopGroupChatStream(): void {
    const stop = this.groupChatStreamStop
    const ownedClient = this.groupChatStreamClient
    this.groupChatStreamStop = null
    this.groupChatStreamClient = null
    this.groupChatStreamGroupId = null
    this.groupChatStreamGeneration = null
    this.groupChatStreamLastSeq = 0
    stop?.()
    ownedClient?.dispose()
  }

  async createAgentHandoffRoute(
    expected: WorkspaceProfileScope,
    sessionId: string,
    input: CreateAgentCrossChatRouteInput
  ): Promise<AgentCrossChatRoute> {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    const route = await scope.client.createAgentHandoffRoute(sessionId, input)
    this.assertCurrentScope(scope)
    return route
  }

  async updateAgentHandoffRoute(
    expected: WorkspaceProfileScope,
    sessionId: string,
    routeId: string,
    input: UpdateAgentCrossChatRouteInput
  ): Promise<AgentCrossChatRouteUpdateResult> {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    try {
      const route = await scope.client.updateAgentHandoffRoute(sessionId, routeId, input)
      this.assertCurrentScope(scope)
      return { status: 'updated', route }
    } catch (error) {
      this.assertCurrentScope(scope)
      if (isAgentRouteRevisionConflict(error)) return { status: 'revision_conflict' }
      throw error
    }
  }

  async deleteAgentHandoffRoute(
    expected: WorkspaceProfileScope,
    sessionId: string,
    routeId: string,
    expectedRevision: string
  ): Promise<DeleteAgentCrossChatRouteResult> {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    try {
      const result = await scope.client.deleteAgentHandoffRoute(sessionId, routeId, expectedRevision)
      this.assertCurrentScope(scope)
      return { status: 'deleted', deleted: result.deleted, route_id: result.route_id }
    } catch (error) {
      this.assertCurrentScope(scope)
      if (isAgentRouteRevisionConflict(error)) return { status: 'revision_conflict' }
      throw error
    }
  }

  async crossChatHandoff(envelopeId: string): Promise<CrossChatHandoff> {
    return this.withScope(client => client.crossChatHandoff(envelopeId))
  }

  async chatInbox(expected: WorkspaceProfileScope, sessionId: string, cursor: string | null = null, limit = 25) {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    const page = await scope.client.chatInbox(sessionId, cursor, limit)
    this.assertCurrentScope(scope)
    return page
  }

  async deleteChatInboxMessage(expected: WorkspaceProfileScope, sessionId: string, messageId: string) {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    const receipt = await scope.client.deleteChatInboxMessage(sessionId, messageId)
    this.assertCurrentScope(scope)
    return receipt
  }

  async cancelCrossChatHandoff(envelopeId: string): Promise<CrossChatHandoffSummary> {
    return this.withScope(client => client.cancelCrossChatHandoff(envelopeId))
  }

  async crossChatExchange(exchangeId: string): Promise<CrossChatExchange> {
    return this.withScope(client => client.crossChatExchange(exchangeId))
  }

  async cancelCrossChatExchange(exchangeId: string): Promise<CrossChatExchange> {
    return this.withScope(client => client.cancelCrossChatExchange(exchangeId))
  }

  async removeQueued(sessionId: string, queuedId: string): Promise<boolean> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const result = await scope.client.removeQueued(sessionId, queuedId)
    this.assertCurrentScope(scope)
    const turns = await scope.client.queue(sessionId)
    this.assertCurrentScope(scope)
    this.cache.putQueuedTurns(scope.namespace, sessionId, turns)
    return result
  }

  async skipQueuedCrossChatDelivery(
    sessionId: string,
    queuedId: string,
    identity: QueuedCrossChatDeliveryIdentity
  ): Promise<boolean> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const result = await scope.client.skipQueuedCrossChatDelivery(sessionId, queuedId, identity)
    this.assertCurrentScope(scope)
    let turns: QueuedTurn[]
    try {
      turns = await scope.client.queue(sessionId)
    } catch {
      // The skip is already committed. A best-effort cache refresh must not
      // turn that successful, non-idempotent mutation into a false failure.
      this.assertCurrentScope(scope)
      return result
    }
    this.assertCurrentScope(scope)
    this.cache.putQueuedTurns(scope.namespace, sessionId, turns)
    return result
  }

  async moveQueued(sessionId: string, queuedId: string, direction: 'up' | 'down', expectedAdjacentQueuedId?: string): Promise<QueuedTurn[]> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const turns = await scope.client.moveQueued(sessionId, queuedId, direction, expectedAdjacentQueuedId)
    this.assertCurrentScope(scope)
    this.cache.putQueuedTurns(scope.namespace, sessionId, turns)
    return turns
  }

  async runQueuedNow(sessionId: string, queuedId: string): Promise<QueuedRunNowResponse> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const result = await scope.client.runQueuedNow(sessionId, queuedId)
    this.assertCurrentScope(scope)
    const refreshed = await scope.client.queue(sessionId)
    this.assertCurrentScope(scope)
    const turns = result.deferred === true
      ? refreshed
      : refreshed.filter(turn => turn.queued_id !== queuedId || turn.promoted === true)
    this.cache.putQueuedTurns(scope.namespace, sessionId, turns)
    return result
  }

  async listJobs(): Promise<Job[]> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const jobs = await scope.client.jobs()
    this.assertCurrentScope(scope)
    this.jobs = jobs
    this.cache.putJobs(scope.namespace, jobs)
    this.emitJobs(scope, jobs)
    return jobs
  }
  async jobRuns(
    sessionId: string,
    jobId: string,
    beforeSeq?: number | null,
    limit = 20,
    timelineGroupId?: string | null
  ): Promise<JobRunHistoryPage> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    try {
      const page = await scope.client.jobRuns(
        sessionId,
        jobId,
        beforeSeq,
        limit,
        timelineGroupId
      )
      this.assertCurrentScope(scope)
      return page
    } catch (error) {
      if (!this.isCurrentScope(scope)) throw staleProfileError()
      if (error instanceof ServerError && error.status === 404) {
        return {
          runs: [],
          total: 0,
          has_more: false,
          next_before: null,
          supported: false
        }
      }
      throw error
    }
  }
  async createJob(input: CreateJobInput): Promise<Job> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const job = await scope.client.createJob(input)
    this.assertCurrentScope(scope)
    await this.refreshJobs(scope, true)
    return job
  }
  async updateJob(jobId: string, patch: UpdateJobInput): Promise<Job> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const job = await scope.client.updateJob(jobId, patch)
    this.assertCurrentScope(scope)
    await this.refreshJobs(scope, true)
    return job
  }
  async removeJob(jobId: string): Promise<boolean> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const removed = await scope.client.deleteJob(jobId)
    this.assertCurrentScope(scope)
    await this.refreshJobs(scope, true)
    return removed
  }
  async runJob(jobId: string): Promise<JobRunNowResult> {
    return this.withScope(client => client.runJob(jobId))
  }

  async chooseFiles(rendererId: number): Promise<NativeFileRef[]> {
    const scope = this.captureScope()
    const rendererEpoch = this.captureRendererGrantEpoch(rendererId)
    const result = await dialog.showOpenDialog({ properties: ['openFile', 'multiSelections'] })
    if (result.canceled) return []
    const files = await Promise.all(result.filePaths.map(async path => {
      const info = await stat(path)
      if (!info.isFile()) throw new Error('Only regular files can be attached.')
      return { path, name: basename(path), size: info.size }
    }))
    this.assertCurrentScope(scope)
    this.assertRendererGrantEpoch(rendererId, rendererEpoch)
    this.fileUploadGrants.registerFreshSelection(files.map(file => file.path), uploadGrantScope(scope, rendererId))
    return files
  }

  async stageNativeFile(rendererId: number, path: string): Promise<NativeFileRef> {
    return (await this.stageNativeFiles(rendererId, [path]))[0]
  }

  async stageNativeFiles(rendererId: number, paths: string[]): Promise<NativeFileRef[]> {
    const scope = this.captureScope()
    const rendererEpoch = this.captureRendererGrantEpoch(rendererId)
    const files = await Promise.all(paths.map(async path => {
      const info = await stat(path)
      if (!info.isFile()) throw new Error('Only regular files can be attached.')
      return { path, name: basename(path), size: info.size }
    }))
    this.assertCurrentScope(scope)
    this.assertRendererGrantEpoch(rendererId, rendererEpoch)
    // The isolated preload admits this batch only after a fresh trusted drop
    // or paste gesture and consumes that gesture once. The registry validates
    // and replaces the entire idle selection atomically.
    this.fileUploadGrants.registerFreshSelection(paths, uploadGrantScope(scope, rendererId))
    return files
  }

  stageClipboardImage(rendererId: number, data: ArrayBuffer, name: string, type: string): NativeFileRef {
    const scope = this.captureScope()
    const rendererEpoch = this.captureRendererGrantEpoch(rendererId)
    const contentType = exactClipboardImageType(type)
    const extension = CLIPBOARD_IMAGE_EXTENSIONS.get(contentType)!
    const safeName = safeClipboardImageName(name, extension)
    if (!(data instanceof ArrayBuffer) || data.byteLength <= 0 || data.byteLength > MAX_CLIPBOARD_IMAGE_BYTES) {
      throw new Error(`Clipboard images must be between 1 byte and ${MAX_CLIPBOARD_IMAGE_BYTES} bytes.`)
    }
    const directory = this.ensureClipboardStagingDirectory()
    const path = join(directory, `${randomUUID()}-${safeName}`)
    writeFileSync(path, Buffer.from(data), { flag: 'wx', mode: 0o600 })
    chmodSync(path, 0o600)
    try {
      this.assertCurrentScope(scope)
      this.assertRendererGrantEpoch(rendererId, rendererEpoch)
      this.stagedClipboardFiles.set(path, { path, activeUses: 0, cleanupRequested: false })
      this.fileUploadGrants.registerManaged(
        path,
        uploadGrantScope(scope, rendererId),
        () => this.requestStagedClipboardCleanup(path)
      )
      return { path, name: safeName, size: data.byteLength, type: contentType }
    } catch (error) {
      this.stagedClipboardFiles.delete(path)
      rmSync(path, { force: true })
      throw error
    }
  }

  stageTextAttachment(rendererId: number, content: string, name: string): NativeFileRef {
    const scope = this.captureScope()
    const rendererEpoch = this.captureRendererGrantEpoch(rendererId)
    if (typeof content !== 'string') {
      throw new Error('The attachment content must be text.')
    }
    const bytes = Buffer.from(content, 'utf8')
    if (bytes.byteLength <= 0 || bytes.byteLength > MAX_TEXT_ATTACHMENT_BYTES) {
      throw new Error(`Text attachments must be between 1 byte and ${MAX_TEXT_ATTACHMENT_BYTES} bytes.`)
    }
    const safeName = safeClipboardImageName(name, 'md')
    const directory = this.ensureClipboardStagingDirectory()
    const cleanupDir = join(directory, randomUUID())
    mkdirSync(cleanupDir, { mode: 0o700 })
    const path = join(cleanupDir, safeName)
    writeFileSync(path, bytes, { flag: 'wx', mode: 0o600 })
    chmodSync(path, 0o600)
    try {
      this.assertCurrentScope(scope)
      this.assertRendererGrantEpoch(rendererId, rendererEpoch)
      this.stagedClipboardFiles.set(path, { path, cleanupDir, activeUses: 0, cleanupRequested: false })
      this.fileUploadGrants.registerManaged(
        path,
        uploadGrantScope(scope, rendererId),
        () => this.requestStagedClipboardCleanup(path)
      )
      return { path, name: safeName, size: bytes.byteLength, type: 'text/markdown' }
    } catch (error) {
      this.stagedClipboardFiles.delete(path)
      rmSync(cleanupDir, { recursive: true, force: true })
      throw error
    }
  }

  async uploadFiles(rendererId: number, sessionId: string, paths: string[]): Promise<AgentFile[]> {
    const scope = this.captureScope()
    const rendererEpoch = this.captureRendererGrantEpoch(rendererId)
    const grantScope = uploadGrantScope(scope, rendererId)
    const operation = this.beginRendererFileOperation(rendererId, rendererEpoch)
    const stagedReleases: Array<() => void> = []
    let admittedFiles: ReturnType<FileUploadGrantRegistry['admit']> = []
    try {
      // Capture the exact main-owned selections before asynchronous profile
      // validation. If another trusted gesture replaces one while validation
      // is pending, this upload must fail instead of stealing the new grant.
      const selectionIds = this.fileUploadGrants.captureAdmission(paths, grantScope, sessionId)
      // Do not consume a chooser grant merely because the profile is offline
      // or its pinned identity cannot be validated. Admission is the boundary
      // for a real upload attempt, after authority validation succeeds.
      await this.ensureValidatedScope(scope)
      this.assertRendererGrantEpoch(rendererId, rendererEpoch)
      admittedFiles = this.fileUploadGrants.admit(paths, grantScope, sessionId, undefined, selectionIds)
      stagedReleases.push(...paths.map(path => this.retainStagedClipboardFile(path)))
      const files: AgentFile[] = []
      for (const [index, admitted] of admittedFiles.entries()) {
        this.assertCurrentScope(scope)
        this.assertRendererGrantEpoch(rendererId, rendererEpoch)
        let file: AgentFile
        try {
          file = await scope.client.uploadOpened(sessionId, {
            fd: admitted.fd,
            byteSize: admitted.byteSize,
            filename: basename(admitted.requestedPath),
            read: admitted.read
          }, operation.signal)
          this.assertCurrentScope(scope)
          this.assertRendererGrantEpoch(rendererId, rendererEpoch)
          if (!agentFileBelongsToSession(file, sessionId)) {
            throw new Error('The server returned an upload owned by another chat.')
          }
        } catch (error) {
          this.fileUploadGrants.releaseManagedIfExhausted(paths[index], grantScope)
          throw error
        }
        files.push(file)
      }
      this.assertCurrentScope(scope)
      this.assertRendererGrantEpoch(rendererId, rendererEpoch)
      for (const path of paths) this.fileUploadGrants.releaseManaged(path, grantScope)
      this.cache.putFiles(scope.namespace, sessionId, files)
      return files
    } finally {
      for (const admitted of admittedFiles) admitted.close()
      for (const release of stagedReleases) release()
      operation.release()
    }
  }

  admitTeamAttachmentFile(
    rendererId: number,
    expected: TeamHubScope,
    teamId: string,
    path: string,
    attachmentId?: string
  ): ReturnType<FileUploadGrantRegistry['admit']>[number] {
    const scope = this.requireProfileScope(expected.profileId, expected.profileGeneration)
    const rendererEpoch = this.captureRendererGrantEpoch(rendererId)
    this.assertRendererGrantEpoch(rendererId, rendererEpoch)
    const grantScope = uploadGrantScope(scope, rendererId)
    if (attachmentId === undefined) {
      return this.fileUploadGrants.reserveDeclaration(path, grantScope, `team:${teamId}`)
    }
    return this.fileUploadGrants.admit([path], grantScope, `team:${teamId}`, attachmentId)[0]
  }

  beginTeamAttachmentOperation(rendererId: number): {
    signal: AbortSignal
    assertCurrent: () => void
    release: () => void
  } {
    const rendererEpoch = this.captureRendererGrantEpoch(rendererId)
    const operation = this.beginRendererFileOperation(rendererId, rendererEpoch)
    return {
      signal: operation.signal,
      assertCurrent: () => this.assertRendererGrantEpoch(rendererId, rendererEpoch),
      release: operation.release
    }
  }

  bindTeamAttachmentDeclaration(
    rendererId: number,
    expected: TeamHubScope,
    teamId: string,
    path: string,
    attachmentId: string
  ): void {
    const scope = this.requireProfileScope(expected.profileId, expected.profileGeneration)
    const rendererEpoch = this.captureRendererGrantEpoch(rendererId)
    this.assertRendererGrantEpoch(rendererId, rendererEpoch)
    this.fileUploadGrants.bindDeclaration(
      path,
      uploadGrantScope(scope, rendererId),
      `team:${teamId}`,
      attachmentId
    )
  }

  abandonTeamAttachmentDeclaration(
    rendererId: number,
    expected: TeamHubScope,
    teamId: string,
    path: string
  ): void {
    this.fileUploadGrants.abandonDeclaration(
      path,
      {
        profileId: expected.profileId,
        profileGeneration: expected.profileGeneration,
        rendererId
      },
      `team:${teamId}`
    )
  }

  async listFiles(sessionId: string, offset = 0, limit = FILE_PAGE_LIMIT, contentPrefix?: string): Promise<FilesPage> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const page = sessionOwnedFilesPage(
      await scope.client.files(sessionId, offset, limit, contentPrefix),
      sessionId
    )
    this.assertCurrentScope(scope)
    this.cache.putFiles(scope.namespace, sessionId, page.files)
    return page
  }

  async fileEvent(sessionId: string, fileId: string): Promise<Event | null> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const event = await scope.client.fileEvent(sessionId, fileId)
    this.assertCurrentScope(scope)
    if (!event) return null
    const safe = isolateSessionEvent(event, sessionId)
    return safe && (event.file || event.artifact) && !safe.file && !safe.artifact ? null : safe
  }

  async workspaceInfo(sessionId: string): Promise<WorkspaceInfo> {
    return this.withScope(client => client.workspaceInfo(sessionId))
  }

  async backgroundActivity(expected: WorkspaceProfileScope, sessionId: string): Promise<BackgroundActivityItem[]> {
    return this.withWorkspaceScope(expected, client => client.backgroundActivity(sessionId))
  }

  async stopBackgroundActivity(expected: WorkspaceProfileScope, sessionId: string, id: string): Promise<boolean> {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    return scope.client.stopBackgroundActivity(sessionId, id)
  }

  async workspaceGitStatus(expected: WorkspaceProfileScope, sessionId: string) {
    return this.withWorkspaceScope(expected, client => client.workspaceGitStatus(sessionId))
  }

  async workspaceGitDiff(expected: WorkspaceProfileScope, sessionId: string, path: string, view: WorkspaceGitView) {
    return this.withWorkspaceScope(expected, client => client.workspaceGitDiff(sessionId, path, view))
  }

  async workspaceGitRefs(expected: WorkspaceProfileScope, sessionId: string) {
    return this.withWorkspaceScope(expected, client => client.workspaceGitRefs(sessionId))
  }

  async workspaceGitCompare(expected: WorkspaceProfileScope, sessionId: string, base: string, target: string) {
    return this.withWorkspaceScope(expected, client => client.workspaceGitCompare(sessionId, base, target))
  }

  async workspaceGitCompareDiff(expected: WorkspaceProfileScope, sessionId: string, base: string, target: string, path: string) {
    return this.withWorkspaceScope(expected, client => client.workspaceGitCompareDiff(sessionId, base, target, path))
  }

  async workspaceGitConflict(expected: WorkspaceProfileScope, sessionId: string, path: string) {
    return this.withWorkspaceScope(expected, client => client.workspaceGitConflict(sessionId, path))
  }

  async workspaceGitAction(expected: WorkspaceProfileScope, sessionId: string, input: WorkspaceGitAction) {
    return this.withWorkspaceScope(expected, client => client.workspaceGitAction(sessionId, input))
  }

  async workspaceEntries(sessionId: string, path = '', offset = 0, limit = 500): Promise<WorkspaceEntriesPage> {
    return this.withScope(client => client.workspaceEntries(sessionId, path, offset, limit))
  }

  async killCodexWriters(sessionId: string): Promise<CodexKillWritersResult> {
    return this.withScope(client => client.killCodexWriters(sessionId))
  }

  /**
   * Always a new request: a turn's events re-list to find an edit, which an earlier list may predate. getCanvas, which
   * the pane calls together with this, checks its cached copy against the same response.
   */
  async listCanvases(sessionId: string): Promise<{ canvases: CanvasSummary[] }> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const key = `${scope.generation}:${sessionId}`
    const list = scope.client.listCanvases(sessionId).finally(() => {
      if (this.canvasListsInFlight.get(key) === list) this.canvasListsInFlight.delete(key)
    })
    this.canvasListsInFlight.set(key, list)
    const result = await list
    this.assertCurrentScope(scope)
    return result
  }

  private readonly canvasListsInFlight = new Map<string, ReturnType<AgentServerClient['listCanvases']>>()
  private readonly canvasDownloads = new Map<string, Promise<CanvasRecord>>()
  private readonly canvasRuntimePrefetches = new Map<string, Promise<{ shell: string; vendor: string }>>()

  private emitPreviewProgress(key: string, progress: DownloadProgress | { done: true }): void {
    if (!this.windows?.size) return
    if ('done' in progress) {
      this.emit('preview:download-progress', { key, loadedBytes: 0, totalBytes: null, bytesPerSecond: null, done: true })
      return
    }
    this.emit('preview:download-progress', { key, ...progress })
  }

  private prefetchCanvasRuntime(
    scope: ReturnType<AppService['captureScope']>,
    version: string | null | undefined,
    progressKey?: string
  ): Promise<{ shell: string; vendor: string }> | null {
    if (!version || typeof scope.client.canvasRuntimeAsset !== 'function') return null
    const prefetchKey = `${scope.generation}:${version}`
    const existing = this.canvasRuntimePrefetches.get(prefetchKey)
    if (existing) return existing
    const speed = createDownloadSpeedTracker()
    speed.reset(0)
    const parts: Record<'shell' | 'vendor', { loaded: number; total: number | null }> = {
      shell: { loaded: 0, total: null },
      vendor: { loaded: 0, total: null }
    }
    let lastEmitAt = 0
    const reportAsset = (asset: 'shell' | 'vendor', next: DownloadProgress): void => {
      if (!progressKey) return
      parts[asset] = { loaded: next.loadedBytes, total: next.totalBytes }
      const loadedBytes = parts.shell.loaded + parts.vendor.loaded
      const totalBytes = parts.vendor.total != null ? (parts.shell.total ?? 0) + parts.vendor.total : null
      const now = Date.now()
      const bytesPerSecond = speed.sample(loadedBytes, now)
      if (now - lastEmitAt >= 100 || (totalBytes != null && loadedBytes >= totalBytes)) {
        lastEmitAt = now
        this.emitPreviewProgress(progressKey, { loadedBytes, totalBytes, bytesPerSecond })
      }
    }
    const promise = Promise.all([
      scope.client.canvasRuntimeAsset('shell.html', progress => reportAsset('shell', progress)),
      scope.client.canvasRuntimeAsset('vendor.js', progress => reportAsset('vendor', progress))
    ]).then(([shell, vendor]) => ({ shell, vendor }))
    promise.catch(() => {
      if (this.canvasRuntimePrefetches.get(prefetchKey) === promise) this.canvasRuntimePrefetches.delete(prefetchKey)
    })
    this.canvasRuntimePrefetches.set(prefetchKey, promise)
    return promise
  }

  /** The cached copy from an earlier open, without asking the server; null when there is none. */
  cachedCanvas(sessionId: string, name: string): Promise<CanvasRecord | null> {
    return this.canvasCache.record(this.captureScope().namespace, sessionId, name)
  }

  /**
   * The canvas as the server has it now. A cached copy whose revision, size and runtime version the server still
   * lists has the current bundle: then only the list and the state, which the page saves without a new revision,
   * are fetched.
   */
  async getCanvas(sessionId: string, name: string): Promise<CanvasRecord> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const cached = await this.canvasCache.record(scope.namespace, sessionId, name)
    let record: CanvasRecord | null = null
    let listed: CanvasSummary | undefined
    let bundleCurrent = false
    if (cached) {
      const [list, { state }] = await Promise.all([
        this.canvasListsInFlight.get(`${scope.generation}:${sessionId}`) ?? scope.client.listCanvases(sessionId),
        scope.client.getCanvasState(sessionId, name)
      ])
      listed = list.canvases.find(canvas => canvas.name === name)
      // The revision is the file's mtime, which some file systems keep in whole seconds: the size catches most
      // edits within one second. A copy from a server without the `source` option is measured by its source;
      // there a source with CRLF line ends never matches and is downloaded each time.
      bundleCurrent = listed?.revision === cached.revision && listed.size === (cached.size ?? Buffer.byteLength(cached.source ?? ''))
        && list.capability?.runtime_version === cached.runtime_version
      if (bundleCurrent) record = sameCanvasState(state, cached.state) ? cached : { ...cached, state }
    }
    if (!record) {
      // A turn's start and end each reload the pane, often while the first download still runs: the second joins
      // it, unless the list it was checked against names a newer revision than the download brought.
      const key = `${scope.generation}:${sessionId}:${name}`
      const progressKey = `canvas:${sessionId}:${name}`
      let download = this.canvasDownloads.get(key)
      if (!download) {
        // Insert into canvasDownloads synchronously before any await so concurrent getCanvas
        // callers always join the single in-flight download.
        download = scope.client.getCanvas(sessionId, name, progress => {
          this.emitPreviewProgress(progressKey, progress)
        }).finally(() => {
          this.emitPreviewProgress(progressKey, { done: true })
          if (this.canvasDownloads.get(key) === download) this.canvasDownloads.delete(key)
        })
        this.canvasDownloads.set(key, download)
        const advertisedRuntime = this.health?.capabilities?.canvas_v1?.runtime_version
        if (advertisedRuntime) {
          // Prefetch runtime assets in parallel with the canvas bundle without writing to the
          // persistent disk cache until canvasPageResponse validates and consumes the version.
          void this.canvasCache.runtime(scope.namespace, advertisedRuntime).then(cachedRuntime => {
            if (!cachedRuntime) void this.prefetchCanvasRuntime(scope, advertisedRuntime)?.catch(() => undefined)
          }).catch(() => undefined)
        }
      }
      record = await download
      if (listed && record.revision !== listed.revision) {
        try {
          record = await scope.client.getCanvas(sessionId, name, progress => {
            this.emitPreviewProgress(progressKey, progress)
          })
        } finally {
          this.emitPreviewProgress(progressKey, { done: true })
        }
      }
    }
    this.assertCurrentScope(scope)
    // The same object comes back only when the cached copy is current, state included: nothing to write.
    if (record !== cached) {
      if (bundleCurrent) await this.canvasCache.putState(scope.namespace, sessionId, name, record.state)
      else await this.canvasCache.putRecord(scope.namespace, sessionId, name, record)
    }
    return record
  }

  /** The source of a canvas whose record came without it. The cached copy of the same revision keeps it. */
  async getCanvasSource(sessionId: string, name: string): Promise<{ source: string; revision: number }> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const progressKey = `canvas-source:${sessionId}:${name}`
    let loaded: { source: string; revision: number }
    try {
      loaded = await scope.client.getCanvasSource(sessionId, name, progress => {
        this.emitPreviewProgress(progressKey, progress)
      })
    } finally {
      this.emitPreviewProgress(progressKey, { done: true })
    }
    this.assertCurrentScope(scope)
    const cached = await this.canvasCache.record(scope.namespace, sessionId, name)
    if (cached?.revision === loaded.revision) await this.canvasCache.putRecord(scope.namespace, sessionId, name, { ...cached, source: loaded.source })
    return loaded
  }

  /** Aggregates the whole cached history so the panel is not limited to the renderer's event window. */
  async chatOutputs(sessionId: string): Promise<ChatOutputsSummary> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    let canvases: CanvasSummary[] = []
    try {
      canvases = (await scope.client.listCanvases(sessionId)).canvases
    } catch (error) {
      // Servers without the canvas endpoint return 404; the other rows must still render.
      appLog('canvas', 'canvas list unavailable for chat outputs', { sessionId, error: errorText(error) })
    }
    this.assertCurrentScope(scope)
    return collectChatOutputs(this.cache.events(scope.namespace, sessionId, CACHED_TIMELINE_MAX_RAW_EVENT_LIMIT), canvases)
  }

  async putCanvasState(sessionId: string, name: string, state: Record<string, unknown>): Promise<{ state: Record<string, unknown> }> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const saved = await scope.client.putCanvasState(sessionId, name, state)
    this.assertCurrentScope(scope)
    // The next open shows the cached copy before it asks the server, so the copy carries the state the page saved.
    await this.canvasCache.putState(scope.namespace, sessionId, name, saved.state)
    return saved
  }

  /** Saves an edited source and caches the record the server compiled from it: the pane's next page is built from it. */
  async putCanvasSource(sessionId: string, name: string, source: string, baseRevision: number): Promise<CanvasRecord> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const record = await scope.client.putCanvasSource(sessionId, name, source, baseRevision)
    this.assertCurrentScope(scope)
    await this.canvasCache.putRecord(scope.namespace, sessionId, name, record)
    return record
  }

  /** Canvas comment threads: one scoped call each; the Canvas cache does not hold them. */
  async canvasCall<T>(call: (client: AgentServerClient) => Promise<T>): Promise<T> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const result = await call(scope.client)
    this.assertCurrentScope(scope)
    return result
  }

  /** Document for an agentsdock-canvas:// frame: the compiled report wrapped in the server's runtime. */
  async canvasPageResponse(
    profileId: string,
    profileGeneration: number,
    sessionId: string,
    name: string,
    theme: CanvasHostTheme
  ): Promise<Response> {
    const scope = this.captureScope()
    if (scope.profileId !== profileId || scope.generation !== profileGeneration) throw staleProfileError()
    // The pane gives the frame its address once it holds a record, from the cache or cached by getCanvas or the
    // source save. The page is built from that copy without a second download, and before the profile's first
    // health check; only a missing record or runtime goes to the server.
    let record = await this.canvasCache.record(scope.namespace, sessionId, name)
    if (!record) {
      await this.ensureValidatedScope(scope)
      record = await scope.client.getCanvas(sessionId, name)
    }
    this.assertCurrentScope(scope)
    if (record.diagnostics || !record.javascript) {
      throw new Error(`The Canvas did not compile: ${record.diagnostics ?? 'the compiled bundle is empty.'}`)
    }
    const version = record.runtime_version ?? ''
    const progressKey = `canvas:${sessionId}:${name}`
    let runtime = await this.canvasCache.runtime(scope.namespace, version)
    if (!runtime) {
      await this.ensureValidatedScope(scope)
      const prefetchKey = `${scope.generation}:${version}`
      const prefetched = version ? this.canvasRuntimePrefetches.get(prefetchKey) : undefined
      if (prefetched) this.canvasRuntimePrefetches.delete(prefetchKey)
      try {
        if (prefetched) {
          runtime = await prefetched
        } else {
          const speed = createDownloadSpeedTracker()
          speed.reset(0)
          const parts: Record<'shell' | 'vendor', { loaded: number; total: number | null }> = {
            shell: { loaded: 0, total: null },
            vendor: { loaded: 0, total: null }
          }
          let lastEmitAt = 0
          const reportAsset = (asset: 'shell' | 'vendor', next: DownloadProgress): void => {
            parts[asset] = { loaded: next.loadedBytes, total: next.totalBytes }
            const loadedBytes = parts.shell.loaded + parts.vendor.loaded
            const totalBytes = parts.vendor.total != null ? (parts.shell.total ?? 0) + parts.vendor.total : null
            const now = Date.now()
            const bytesPerSecond = speed.sample(loadedBytes, now)
            if (now - lastEmitAt >= 100 || (totalBytes != null && loadedBytes >= totalBytes)) {
              lastEmitAt = now
              this.emitPreviewProgress(progressKey, { loadedBytes, totalBytes, bytesPerSecond })
            }
          }
          const [shell, vendor] = await Promise.all([
            scope.client.canvasRuntimeAsset('shell.html', progress => reportAsset('shell', progress)),
            scope.client.canvasRuntimeAsset('vendor.js', progress => reportAsset('vendor', progress))
          ])
          runtime = { shell, vendor }
        }
      } finally {
        this.emitPreviewProgress(progressKey, { done: true })
      }
      this.assertCurrentScope(scope)
      // The route serves the server's current runtime, which a cached record from before a server update predates.
      if (version === this.health?.capabilities?.canvas_v1?.runtime_version) await this.canvasCache.putRuntime(scope.namespace, version, runtime)
    }
    return new Response(buildCanvasPage({ shell: runtime.shell, vendor: runtime.vendor, javascript: record.javascript, state: record.state ?? {}, theme }), {
      status: 200, headers: { 'Content-Type': 'text/html; charset=utf-8', 'Cache-Control': 'no-store' }
    })
  }

  async workspaceSearch(sessionId: string, query = '', limit = 100): Promise<WorkspaceSearchPage> {
    return this.withScope(client => client.workspaceSearch(sessionId, query, limit))
  }

  async completeWorkingDirectory(path: string, limit = 24): Promise<WorkingDirectoryCompletion> {
    return this.withScope(client => client.completeWorkingDirectory(path, limit))
  }

  async workspaceFile(sessionId: string, path: string): Promise<WorkspaceFile> {
    if (!this.windows?.size) return this.withScope(client => client.workspaceFile(sessionId, path))
    const progressKey = `workspace:${sessionId}:${path}`
    try {
      return await this.withScope(client => client.workspaceFile(sessionId, path, progress => {
        this.emitPreviewProgress(progressKey, progress)
      }))
    } finally {
      this.emitPreviewProgress(progressKey, { done: true })
    }
  }

  async absoluteFile(sessionId: string, path: string): Promise<WorkspaceFile> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    let file: WorkspaceFile
    if (!this.windows?.size) {
      file = await scope.client.absoluteFile(sessionId, path)
    } else {
      const progressKey = `absolute:${sessionId}:${path}`
      try {
        file = await scope.client.absoluteFile(sessionId, path, progress => {
          this.emitPreviewProgress(progressKey, progress)
        })
      } finally {
        this.emitPreviewProgress(progressKey, { done: true })
      }
    }
    this.assertCurrentScope(scope)
    return {
      ...file,
      writable: this.absoluteFileWritesAvailable() && file.writable === true,
      scope: 'absolute'
    }
  }

  async writeAbsoluteFile(sessionId: string, path: string, content: string, expectedRevision: string): Promise<WorkspaceFile> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    if (!this.absoluteFileWritesAvailable()) {
      throw new Error('Update AgentsServer to edit explicit absolute file paths.')
    }
    const file = await scope.client.writeAbsoluteFile(sessionId, path, content, expectedRevision)
    this.assertCurrentScope(scope)
    return { ...file, writable: file.writable === true, scope: 'absolute' }
  }

  async overwriteAbsoluteFile(sessionId: string, path: string, content: string): Promise<WorkspaceFile> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    if (!this.absoluteFileWritesAvailable()) {
      throw new Error('Update AgentsServer to edit explicit absolute file paths.')
    }
    const disk = await scope.client.absoluteFile(sessionId, path)
    this.assertCurrentScope(scope)
    const file = await scope.client.writeAbsoluteFile(sessionId, path, content, disk.revision)
    this.assertCurrentScope(scope)
    return { ...file, writable: file.writable === true, scope: 'absolute' }
  }

  async createWorkspaceEntry(
    sessionId: string,
    path: string,
    kind: 'file' | 'directory'
  ): Promise<WorkspaceCreateResult> {
    return this.withScope(client => client.createWorkspaceEntry(sessionId, path, kind))
  }

  async writeWorkspaceFile(sessionId: string, path: string, content: string, expectedRevision: string): Promise<WorkspaceFile> {
    return this.withScope(client => client.writeWorkspaceFile(sessionId, path, content, expectedRevision))
  }

  async overwriteWorkspaceFile(sessionId: string, path: string, content: string): Promise<WorkspaceFile> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const disk = await scope.client.workspaceFile(sessionId, path)
    this.assertCurrentScope(scope)
    const file = await scope.client.writeWorkspaceFile(sessionId, path, content, disk.revision)
    this.assertCurrentScope(scope)
    return file
  }

  async exportSession(sessionId: string, format: SessionExportFormat): Promise<string | null> {
    const [extension, filterName] = { markdown: ['md', 'Markdown'], html: ['html', 'HTML'], jsonl: ['jsonl', 'JSON Lines'] }[format]
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const response = await scope.client.sessionExportRequest(sessionId, format)
    this.assertCurrentScope(scope)
    if (!response.ok) {
      const detail = (await response.text().catch(() => '')).trim().slice(0, 500)
      // FastAPI's generic 404: an AgentsServer from before chat downloads has no export route.
      if (response.status === 404 && detail === '{"detail":"Not Found"}') {
        throw new Error('This server cannot export chats yet. Update its AgentsServer, then try again.')
      }
      // ...and its 422 for an unknown format: one from before HTML export.
      if (response.status === 422 && format === 'html') {
        throw new Error('This server cannot export chats as HTML yet. Update its AgentsServer, then try again.')
      }
      throw new Error(`Conversation download failed (${response.status})${detail ? `: ${detail}` : ''}`)
    }
    // Read before the dialog: the suggested name comes from the server, and a
    // slow user choice must not hold a streaming response open.
    const body = Buffer.from(await response.arrayBuffer())
    const filename = linkedFilename(response, `conversation.${extension}`)
    const result = await dialog.showSaveDialog({
      defaultPath: join(app.getPath('downloads'), filename),
      filters: [{ name: filterName, extensions: [extension] }]
    })
    if (result.canceled || !result.filePath) return null
    await writeFile(result.filePath, body)
    appLog('session-export', 'conversation saved', { sessionId, format, destination: result.filePath })
    return result.filePath
  }

  /** Saves the Canvas page itself: runtime, code, state and theme are inlined, so it stays interactive in a browser. */
  async exportCanvasHtml(sessionId: string, name: string, theme: CanvasHostTheme): Promise<string | null> {
    const scope = this.captureScope()
    const page = await (await this.canvasPageResponse(scope.profileId, scope.generation, sessionId, name, theme)).text()
    // The page inlines the React runtime; a standalone copy must carry its license notices.
    // Servers from before this asset was served export without them.
    const notices = await scope.client.canvasRuntimeAsset('vendor.js.LEGAL.txt').catch(() => '')
    const result = await dialog.showSaveDialog({
      defaultPath: join(app.getPath('downloads'), `${name}.html`),
      filters: [{ name: 'HTML', extensions: ['html'] }]
    })
    if (result.canceled || !result.filePath) return null
    await writeFile(result.filePath, notices ? `${page}\n<!--\n${notices.replaceAll('-->', '- ->')}\n-->\n` : page)
    appLog('canvas', 'html saved', { sessionId, name, destination: result.filePath })
    return result.filePath
  }

  async downloadWorkspaceFile(sessionId: string, path: string): Promise<string | null> {
    const scope = this.captureScope()
    const filename = basename(path) || 'download'
    const result = await dialog.showSaveDialog({ defaultPath: filename })
    if (result.canceled || !result.filePath) return null
    this.assertCurrentScope(scope)
    appLog('workspace-file', 'download requested', {
      sessionId,
      path,
      destination: result.filePath
    })
    try {
      await this.ensureValidatedScope(scope)
      let response = await scope.client.workspaceDownloadRequest(sessionId, path)
      try {
        this.assertCurrentScope(scope)
      } catch (error) {
        await response.body?.cancel().catch(() => undefined)
        throw error
      }
      const isAbsolutePath = path.startsWith('/')
      if (response.status === 404) {
        await response.body?.cancel().catch(() => undefined)
        response = isAbsolutePath
          ? await scope.client.absolutePreviewRequest(sessionId, path)
          : await scope.client.workspacePreviewRequest(sessionId, path)
        try {
          this.assertCurrentScope(scope)
        } catch (error) {
          await response.body?.cancel().catch(() => undefined)
          throw error
        }
      }
      if (response.status === 404 || response.status === 415) {
        await response.body?.cancel().catch(() => undefined)
        const file = isAbsolutePath
          ? await scope.client.absoluteFile(sessionId, path)
          : await scope.client.workspaceFile(sessionId, path)
        this.assertCurrentScope(scope)
        response = new Response(file.content, {
          status: 200,
          headers: { 'Content-Type': 'text/plain; charset=utf-8' }
        })
      }
      if (!response.ok) {
        const detail = (await response.text().catch(() => '')).trim().slice(0, 500)
        const status = `${response.status}${response.statusText ? ` ${response.statusText}` : ''}`
        throw new Error(`Workspace download failed (${status})${detail ? `: ${detail}` : ''}`)
      }
      if (!response.body) throw new Error('Workspace download failed: server returned an empty response')
      await this.downloadResponse(response, result.filePath)
      this.assertCurrentScope(scope)
      appLog('workspace-file', 'download completed', {
        sessionId,
        path,
        destination: result.filePath
      })
      return result.filePath
    } catch (error) {
      appLog('workspace-file', 'download failed', {
        sessionId,
        path,
        destination: result.filePath,
        error: errorText(error)
      })
      throw error
    }
  }

  async renameWorkspaceEntry(
    sessionId: string,
    path: string,
    newName: string,
    expectedRevision: string
  ): Promise<WorkspaceRenameResult> {
    return this.withScope(client => client.renameWorkspaceEntry(sessionId, path, newName, expectedRevision))
  }

  async removeWorkspaceEntry(
    sessionId: string,
    path: string,
    expectedRevision: string,
    recursive: boolean
  ): Promise<WorkspaceRemoveResult> {
    return this.withScope(client => client.removeWorkspaceEntry(sessionId, path, expectedRevision, recursive))
  }

  async saveFile(sessionId: string, file: AgentFile): Promise<string | null> {
    requireSessionFile(sessionId, file)
    const scope = this.captureScope()
    const result = await dialog.showSaveDialog({ defaultPath: file.filename })
    if (result.canceled || !result.filePath) return null
    this.assertCurrentScope(scope)
    appLog('files', 'save requested', { fileId: file.id, filename: file.filename, destination: result.filePath })
    const saveId = randomUUID()
    let reportedAt = 0
    const speed = createDownloadSpeedTracker()
    speed.reset(0)
    const report = (written: number, total: number | null): void => {
      const now = Date.now()
      const bytesPerSecond = speed.sample(written, now)
      if (now - reportedAt < SAVE_PROGRESS_INTERVAL_MS) return
      reportedAt = now
      this.emit('files:save-progress', {
        saveId,
        name: file.title || file.filename,
        written,
        total,
        ...(bytesPerSecond != null ? { bytesPerSecond } : {})
      })
    }
    report(0, file.size ?? null)
    try {
      await this.ensureValidatedScope(scope)
      // The file goes to the path the user chose and nothing of it enters the profile's state, so
      // from here the save continues when the user switches servers. A switch disposes
      // scope.client, which aborts its requests; this client belongs to the save alone.
      const client = this.clientFactory(scope.serverUrl, await this.settings.accessTokenForConnectionAsync(scope.profileId))
      try {
        await this.downloadFile(sessionId, file, result.filePath, resume => client.fileRequest(sessionId, file.id, resume), report)
      } finally { client.dispose() }
      appLog('files', 'save completed', { fileId: file.id, filename: file.filename, destination: result.filePath })
      return result.filePath
    } catch (error) {
      appLog('files', 'save failed', { fileId: file.id, filename: file.filename, destination: result.filePath, error: errorText(error) })
      throw error
    } finally {
      this.emit('files:save-progress', { saveId, done: true })
    }
  }

  async readTextFile(sessionId: string, file: AgentFile, callerSignal?: AbortSignal): Promise<AgentTextFile> {
    requireSessionFile(sessionId, file)
    const scope = this.captureScope()
    const path = this.localFilePath(scope, sessionId, file)
    const timeoutController = new AbortController()
    let timedOut = false
    const timeout = setTimeout(() => {
      timedOut = true
      timeoutController.abort()
    }, AGENT_TEXT_FILE_TIMEOUT_MS)
    timeout.unref?.()
    const signal = AbortSignal.any([timeoutController.signal, ...(callerSignal ? [callerSignal] : [])])
    try {
      throwIfArtifactReadAborted(signal)
      let downloaded = false
      let preview: ArtifactTextPreview
      if (existsSync(path)) {
        preview = await readArtifactTextPreviewFromFile(path, MAX_AGENT_TEXT_PREVIEW_BYTES, signal)
        this.assertCurrentScope(scope)
      } else {
        const progressKey = `artifact:${sessionId}:${file.id}`
        try {
          await abortable(this.ensureValidatedScope(scope), signal)
          preview = await readFileWithRetry(async () => {
            this.assertCurrentScope(scope)
            const response = await scope.client.fileRequest(sessionId, file.id, undefined, signal)
            this.assertCurrentScope(scope)
            return response
          }, async response => {
            if (!response.ok) {
              await response.body?.cancel().catch(() => undefined)
              const status = `${response.status}${response.statusText ? ` ${response.statusText}` : ''}`
              throw new Error(`Artifact download failed (${status}).`)
            }
            return readArtifactTextPreviewFromResponse(
              response,
              MAX_AGENT_TEXT_PREVIEW_BYTES,
              file.size ?? undefined,
              signal,
              progress => this.emitPreviewProgress(progressKey, progress)
            )
          }, signal)
        } finally {
          this.emitPreviewProgress(progressKey, { done: true })
        }
        this.assertCurrentScope(scope)
        downloaded = true
      }
      throwIfArtifactReadAborted(signal)
      const { bytes } = preview
      if (bytes.includes(0)) throw new Error('Artifact appears to be binary and cannot be viewed as text.')

      let content: string
      try {
        const decoder = new TextDecoder('utf-8', { fatal: true })
        content = decoder.decode(bytes, preview.truncated ? { stream: true } : undefined)
      } catch {
        throw new Error('Artifact is not valid UTF-8 text.')
      }
      if (hasBinaryControlCharacters(content)) {
        throw new Error('Artifact appears to be binary and cannot be viewed as text.')
      }
      throwIfArtifactReadAborted(signal)
      if (downloaded && !preview.truncated) {
        await cacheArtifactBytes(path, bytes).catch(error => {
          appLog('files', 'artifact text cache write failed', {
            fileId: file.id,
            filename: file.filename,
            error: errorText(error)
          })
        })
        this.assertCurrentScope(scope)
      }
      throwIfArtifactReadAborted(signal)

      return {
        id: file.id,
        filename: file.filename,
        content,
        content_type: file.content_type,
        size: preview.totalSize,
        ...(preview.truncated ? { preview_size: bytes.byteLength, truncated: true } : {}),
        revision: createHash('sha256').update(bytes).digest('hex')
      }
    } catch (error) {
      if (timedOut) throw new Error('Artifact loading timed out after 30 seconds.')
      if (callerSignal?.aborted) throw new Error('Artifact loading was canceled.')
      throw error
    } finally {
      clearTimeout(timeout)
    }
  }

  async openFile(sessionId: string, file: AgentFile): Promise<void> {
    const error = await shell.openPath(await this.ensureLocalFile(sessionId, file))
    if (error) throw new Error(error)
  }
  async openLinkedFile(sessionId: string, target: string): Promise<void> {
    const scope = this.captureScope()
    const cleanTarget = target.trim()
    if (!cleanTarget) return
    await this.ensureValidatedScope(scope)
    const response = await scope.client.linkedFileRequest(sessionId, cleanTarget)
    this.assertCurrentScope(scope)
    if (!response.ok || !response.body) throw new Error(`Linked file failed: ${response.status}`)
    const filename = linkedFilename(response, cleanTarget)
    const digest = createHash('sha256').update(`${scope.profileId}\0${scope.namespace}\0${sessionId}\0${cleanTarget}`).digest('hex').slice(0, 20)
    const path = join(app.getPath('temp'), 'AgentsDockLinkedFiles', digest, filename)
    if (!existsSync(path)) await this.downloadResponse(response, path)
    this.assertCurrentScope(scope)
    const error = await shell.openPath(path)
    if (error) throw new Error(error)
  }
  /**
   * Only the local hub's server runs on this computer, so only its chats' paths
   * name local files. A remote chat's path would open an unrelated same-named
   * local path; the renderer shows those in the workspace editor instead.
   */
  async openLocalPath(sessionId: string, target: string): Promise<void> {
    if (this.captureScope().serverUrl !== DEFAULT_SERVER_URL) throw new Error(t('files.localPath.remoteChat'))
    const expandHome = (value: string) => value === '~' || value.startsWith('~/') ? join(homedir(), value.slice(1)) : value
    const clean = expandHome(target.trim())
    const cwd = expandHome(this.sessions.find(session => session.id === sessionId)?.cwd?.trim() ?? '')
    const path = isAbsolute(clean) ? normalize(clean) : join(cwd, clean)
    // join() stays relative when the chat has no absolute cwd; the app's own cwd must never stand in for it.
    if (!isAbsolute(path)) throw new Error(t('files.localPath.noWorkingDirectory'))
    if (!existsSync(path)) throw new Error(t('files.localPath.notFound', { path }))
    // Agent-written links are trusted less than a Finder double-click: apps, scripts and other
    // executables are revealed rather than launched. Folders open in Finder, documents in their app.
    if (LAUNCHING_PATH_RE.test(path) || (!statSync(path).isDirectory() && (statSync(path).mode & 0o111) !== 0)) {
      shell.showItemInFolder(path)
      return
    }
    const error = await shell.openPath(path)
    if (error) throw new Error(error)
  }
  async revealFile(sessionId: string, file: AgentFile): Promise<void> {
    shell.showItemInFolder(await this.ensureLocalFile(sessionId, file))
  }

  async beginDrag(sessionId: string, file: AgentFile, window: BrowserWindow): Promise<boolean> {
    appLog('files', 'preparing native file drag', { fileId: file.id, filename: file.filename })
    const path = await this.ensureLocalFile(sessionId, file)
    if (window.isDestroyed() || window.webContents.isDestroyed()) return false
    const icon = await app.getFileIcon(path, { size: 'normal' }).catch(() =>
      nativeImage.createFromDataURL('data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScL8WQAAAABJRU5ErkJggg==')
    )
    window.webContents.startDrag({ file: path, icon })
    appLog('files', 'native file drag started', { fileId: file.id, filename: file.filename, path })
    return true
  }

  async previewDigest(input: DigestInput): Promise<string> {
    return this.withScope(client => client.previewDigest(input.sourceSessionId, input.targetSessionId, input.detail, input.userPrompt))
  }

  async sendDigest(input: DigestInput): Promise<boolean> {
    return this.withScope(client => client.sendDigest(input.sourceSessionId, input.targetSessionId, input.detail, input.userPrompt))
  }
  async runtime(refresh = false, handoff = false): Promise<RuntimeCatalog> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    await this.refreshRuntime(true, refresh, scope, refresh, handoff)
    this.assertCurrentScope(scope)
    if (!this.runtimeCatalog) throw new Error('The server runtime catalog is unavailable. Check the server version and connection, then retry.')
    return this.runtimeCatalog
  }
  async processes(sessionId: string): Promise<ProcessSnapshot> {
    return this.withScope(client => client.processes(sessionId))
  }

  async processLog(sessionId: string, path: string, lines?: number): Promise<string> {
    return this.withScope(client => client.processLog(sessionId, path, lines))
  }

  async tmux(sessionId: string, includeAll?: boolean): Promise<TmuxPane[]> {
    return this.withScope(client => client.tmux(sessionId, includeAll))
  }

  async captureTmux(sessionId: string, paneId: string, lines?: number): Promise<string> {
    return this.withScope(client => client.captureTmux(sessionId, paneId, lines))
  }
  async connectTerminal(profileId: string, profileGeneration: number, sessionId: string, options: TerminalConnectOptions): Promise<void> {
    const scope = this.requireProfileScope(profileId, profileGeneration)
    // Closes the connection this one replaces and takes a new lease.
    this.disconnectTerminal(sessionId)
    const lease = this.terminalLeases.get(sessionId)!
    const pending = {
      profileId: scope.profileId,
      profileGeneration: scope.generation,
      lease,
      writes: [] as string[],
      pendingBytes: 0,
      overflowed: false,
      resize: undefined as { columns: number; rows: number } | undefined
    }
    this.pendingTerminalInputs.set(sessionId, pending)
    try {
      await this.ensureValidatedScope(scope)
      // A disconnect or a newer connect for this tab arrived during the wait; it owns the tab now.
      if (this.terminalLeases.get(sessionId) !== lease) return
      const tmux = this.health?.capabilities?.tmux
      if (!isStandaloneTerminalId(sessionId) && tmux?.available === false) throw new Error(tmux.action || tmux.message || 'tmux is required for terminal sessions.')
      const connection = scope.client.terminal(
        sessionId,
        options,
        (data, replay) => {
          if (this.isCurrentScope(scope) && this.terminalLeases.get(sessionId) === lease) {
            this.emit('terminal:data', { sessionId, data, ...(replay ? { replay: true } : {}), profileId: scope.profileId, profileGeneration: scope.generation })
          }
        },
        state => {
          if (this.isCurrentScope(scope) && this.terminalLeases.get(sessionId) === lease) {
            this.emit('terminal:state', { ...state, profileId: scope.profileId, profileGeneration: scope.generation })
          }
        }
      )
      this.assertCurrentScope(scope)
      if (this.terminalLeases.get(sessionId) !== lease) {
        connection.close()
        return
      }
      this.terminalConnections.set(sessionId, connection)
      if (this.pendingTerminalInputs.get(sessionId) === pending) {
        this.pendingTerminalInputs.delete(sessionId)
        for (const chunk of pending.writes) connection.write(chunk)
        if (pending.resize) connection.resize(pending.resize.columns, pending.resize.rows)
      }
    } finally {
      if (this.pendingTerminalInputs.get(sessionId) === pending) this.pendingTerminalInputs.delete(sessionId)
    }
  }
  writeTerminal(profileId: string, profileGeneration: number, sessionId: string, data: string): void {
    if (!this.profileScopeMatches(profileId, profileGeneration)) return
    const connection = this.terminalConnections.get(sessionId)
    if (connection) {
      connection.write(data)
      return
    }
    const pending = this.pendingTerminalInputs.get(sessionId)
    if (
      pending
      && pending.profileId === profileId
      && pending.profileGeneration === profileGeneration
      && this.terminalLeases.get(sessionId) === pending.lease
    ) {
      const byteLength = Buffer.byteLength(data, 'utf8')
      if (pending.overflowed || pending.pendingBytes + byteLength > 1024 * 1024) {
        pending.overflowed = true
      } else {
        pending.writes.push(data)
        pending.pendingBytes += byteLength
      }
    }
  }
  resizeTerminal(profileId: string, profileGeneration: number, sessionId: string, columns: number, rows: number): void {
    if (!this.profileScopeMatches(profileId, profileGeneration)) return
    const connection = this.terminalConnections.get(sessionId)
    if (connection) {
      connection.resize(columns, rows)
      return
    }
    const pending = this.pendingTerminalInputs.get(sessionId)
    if (
      pending
      && pending.profileId === profileId
      && pending.profileGeneration === profileGeneration
      && this.terminalLeases.get(sessionId) === pending.lease
    ) {
      pending.resize = { columns, rows }
    }
  }
  disconnectTerminalForProfile(profileId: string, profileGeneration: number, sessionId: string): void {
    this.requireProfileScope(profileId, profileGeneration)
    this.disconnectTerminal(sessionId)
  }
  disconnectTerminal(sessionId: string): void {
    this.terminalLeases.set(sessionId, (this.terminalLeases.get(sessionId) ?? 0) + 1)
    this.pendingTerminalInputs.delete(sessionId)
    this.terminalConnections.get(sessionId)?.close()
    this.terminalConnections.delete(sessionId)
  }
  async terminalWindows(profileId: string, profileGeneration: number, sessionId: string): Promise<TerminalWindowsSnapshot> {
    const scope = this.requireProfileScope(profileId, profileGeneration)
    await this.ensureValidatedScope(scope)
    const windows = await scope.client.terminalWindows(sessionId)
    this.assertCurrentScope(scope)
    return windows
  }
  listForwardedPorts(profileId: string, profileGeneration: number): ForwardedPort[] {
    this.requireProfileScope(profileId, profileGeneration)
    return this.portTunnels.list()
  }
  async startForwardedPort(
    profileId: string,
    profileGeneration: number,
    sessionId: string,
    remotePort: number,
    preferredLocalPort?: number
  ): Promise<ForwardedPort> {
    const scope = this.requireProfileScope(profileId, profileGeneration)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    this.requirePortForwardingCapability()
    this.requireActivePortTunnelSession(sessionId)
    const createRemoteSocket = (): WebSocket => {
      if (!this.isValidatedScope(scope)) {
        throw new Error('The server profile has not passed its identity check.')
      }
      this.requirePortForwardingCapability()
      this.requireActivePortTunnelSession(sessionId)
      return scope.client.portTunnelSocket(sessionId, remotePort)
    }
    const forwarded = await this.portTunnels.start(
      sessionId,
      remotePort,
      preferredLocalPort,
      createRemoteSocket,
      portForwardingSessionBridgeLimit(this.health)
    )
    try {
      this.assertCurrentScope(scope)
      if (!this.isValidatedScope(scope)) throw new Error('The server profile has not passed its identity check.')
      this.requirePortForwardingCapability()
      this.requireActivePortTunnelSession(sessionId)
      return forwarded
    } catch (error) {
      this.portTunnels.disposeIfOwned(sessionId, remotePort, createRemoteSocket)
      throw error
    }
  }
  async stopForwardedPort(
    profileId: string,
    profileGeneration: number,
    sessionId: string,
    remotePort: number
  ): Promise<void> {
    const scope = this.requireProfileScope(profileId, profileGeneration)
    await this.portTunnels.stop(sessionId, remotePort)
    this.assertCurrentScope(scope)
  }
  async openForwardedPort(
    profileId: string,
    profileGeneration: number,
    sessionId: string,
    remotePort: number
  ): Promise<void> {
    const scope = this.requireProfileScope(profileId, profileGeneration)
    const url = this.portTunnels.url(sessionId, remotePort)
    this.assertCurrentScope(scope)
    await shell.openExternal(url)
    this.assertCurrentScope(scope)
  }
  /** Opens a chat's directory in Zed; a remote's sshd comes through `zedTunnels` (see that field for why it is a separate manager). */
  async openInZed(request: OpenInZedRequest): Promise<void> {
    const sshHost = request.sshHost?.trim()
    const hubAliasHost = request.hostAlias?.trim() ? hubSshAliasHost(request.hostAlias.trim()) : null
    if (sshHost && hubAliasHost !== null && hubAliasHost !== sshHost) {
      throw new Error(`The SSH alias "${request.hostAlias?.trim()}" belongs to another server the hub keeps; rename this server on this Mac to open it in Zed.`)
    }
    // A chat on this Mac, a plain ssh host, or a remote whose profile name cannot be an ssh alias (no hostAlias, see
    // openInZedInput): Zed gets the path or the raw host directly.
    // A remote whose alias the hub keeps is reached through that alias, with no tunnel from this app.
    if (!sshHost || !request.hostAlias?.trim() || hubAliasHost === sshHost) return launchZed(request)
    const scope = this.requireProfileScope(request.profileId, request.profileGeneration)
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    if (this.health?.capabilities?.port_forwarding_v1?.ssh_port !== PORT_TUNNEL_SSH_PORT) {
      // A server from before the ssh port tunnel: the alias copies the host's own ssh entry, as before.
      if (sshHost.startsWith('osmo@')) throw new Error('Opening an osmo@ workflow in Zed needs a newer AgentsServer on it: update the remote server.')
      return launchZed(request)
    }
    this.requirePortForwardingCapability()
    this.requireActivePortTunnelSession(request.sessionId)
    const token = await this.settings.accessTokenForConnectionAsync(scope.profileId)
    this.assertCurrentScope(scope)
    // Each connection reads the latest target: a reused tunnel must name a chat the server still
    // lists (the first one may be archived by now), and it needs a client that outlives the scope,
    // whose client closes its sockets when the profile switches. Keep earlier clients tracked so
    // already-open Zed SSH connections stay alive until the profile is updated, removed, or stopped.
    const target = { sessionId: request.sessionId, client: this.clientFactory(scope.serverUrl, token) }
    this.zedTunnelTargets.set(scope.profileId, target)
    let trackedClients = this.zedTunnelClients.get(scope.profileId)
    if (!trackedClients) {
      trackedClients = new Set()
      this.zedTunnelClients.set(scope.profileId, trackedClients)
    }
    trackedClients.add(target.client)
    // The manager's chat key is the server here: one tunnel serves every chat opened on it.
    const forwarded = await this.zedTunnels.start(scope.profileId, PORT_TUNNEL_SSH_PORT, undefined, () => {
      const current = this.zedTunnelTargets.get(scope.profileId) ?? target
      return current.client.portTunnelSocket(current.sessionId, PORT_TUNNEL_SSH_PORT)
    })
    this.assertCurrentScope(scope)
    // launchZed rewrites the alias with the tunnel's port, then runs the CLI.
    await launchZed(request, forwarded.localPort)
  }

  private disposeZedTunnel(profileId: string): void {
    const existing = this.zedTunnelTargets.get(profileId)
    this.zedTunnelTargets.delete(profileId)
    const tracked = this.zedTunnelClients.get(profileId)
    this.zedTunnelClients.delete(profileId)
    this.zedTunnels.disposeSession?.(profileId)
    const clients = new Set<AgentServerClient>(tracked ?? [])
    if (existing) clients.add(existing.client)
    for (const client of clients) client.dispose?.()
  }

  private disposeAllZedTunnels(): void {
    const clients = new Set<AgentServerClient>()
    for (const entry of this.zedTunnelTargets.values()) clients.add(entry.client)
    for (const set of this.zedTunnelClients.values()) {
      for (const client of set) clients.add(client)
    }
    this.zedTunnelTargets.clear()
    this.zedTunnelClients.clear()
    this.zedTunnels.disposeAll?.()
    for (const client of clients) client.dispose?.()
  }
  zedWorkspaceFolders(request: Pick<OpenInZedRequest, 'sshHost' | 'hostAlias'>): Promise<string[]> {
    return readZedWorkspaceFolders(request)
  }
  async pins(expected: WorkspaceProfileScope, sessionId: string): Promise<PinnedItem[]> {
    const scope = this.requireWorkspaceScope(expected)
    return this.pinSync.list(this.pinSyncContext(scope, sessionId))
  }

  async putPin(expected: WorkspaceProfileScope, item: PinnedItem): Promise<PinnedItem[]> {
    const scope = this.requireWorkspaceScope(expected)
    const sessionId = item && typeof item.sessionId === 'string' ? item.sessionId : ''
    const normalized = normalizePinnedItemForSync(item, sessionId)
    return this.pinSync.put(this.pinSyncContext(scope, normalized.sessionId), normalized)
  }

  async removePin(expected: WorkspaceProfileScope, sessionId: string, itemId: string): Promise<PinnedItem[]> {
    const scope = this.requireWorkspaceScope(expected)
    if (typeof sessionId !== 'string' || !sessionId || sessionId.length > 128) throw new Error('Pinned item chat is invalid.')
    if (typeof itemId !== 'string' || !itemId || itemId.length > 264) throw new Error('Pinned item identifier is invalid.')
    return this.pinSync.remove(this.pinSyncContext(scope, sessionId), itemId)
  }
  preference<T>(key: string, fallback: T): T { return this.cache.preference(this.captureScope().namespace, key, fallback) }
  putPreference<T>(key: string, value: T): void {
    this.cache.putPreference(this.captureScope().namespace, key, value)
    if (key === 'selectedSessionId') this.focusedSessionId = typeof value === 'string' ? value : null
  }
  scopedPreference<T>(expected: WorkspaceProfileScope, key: string, fallback: T): T {
    return this.cache.preference(this.requireWorkspaceScope(expected).namespace, key, fallback)
  }
  putScopedPreference<T>(expected: WorkspaceProfileScope, key: string, value: T): void {
    const namespace = this.requireWorkspaceScope(expected).namespace
    // load-bearing: a renderer that has not yet heard of the shared folder order (its first read can land
    // between a reorder and this write) must not replace it in the cache with this device's own order.
    if (key === 'folderOrder' && this.sharedFolderOrderRevision(namespace) !== null) return
    this.cache.putPreference(namespace, key, value)
    if (key === 'selectedSessionId') this.focusedSessionId = typeof value === 'string' ? value : null
  }

  /** A folder change the user made (reorder, new folder, rename, delete) to the shared folder order: the sidebar's
   *  folder list, without tab-only folders the order does not list, replaces it. When that fails, the shared
   *  folder order the server last sent replaces the one the renderer already shows. */
  async setFolderOrder(expected: WorkspaceProfileScope, order: string[]): Promise<void> {
    const scope = this.requireWorkspaceScope(expected)
    try {
      await this.ensureValidatedScope(scope)
      this.assertCurrentScope(scope)
      const saved = await scope.client.putFolderOrder(order)
      if (saved.order) this.adoptFolderOrder(scope, saved.order, saved.revision)
    } catch (error) {
      if (this.isCurrentScope(scope)) this.emitFolderOrder(scope, this.folderOrderProjection(scope.namespace))
      throw error
    }
  }
  async workspacePreviewAvailable(
    expected: WorkspaceProfileScope,
    sessionId: string,
    path: string
  ): Promise<boolean> {
    const scope = this.requireWorkspaceScope(expected)
    // Reuse the canonical custom-protocol identity builder as the IPC trust
    // boundary. Invalid session IDs and workspace paths must be rejected before
    // validation or any authenticated server request begins.
    const previewURL = buildWorkspaceMediaURL(
      scope.profileId,
      scope.generation,
      sessionId,
      path
    )
    await this.ensureValidatedScope(scope)
    this.assertCurrentScope(scope)
    this.requireWorkspaceScope(expected)
    let response: Response | undefined
    try {
      // The renderer chooses only the resource identity. Main owns the method,
      // headers, authenticated client, response, and lifecycle fences.
      response = await scope.client.workspacePreviewRequest(
        sessionId,
        path,
        new Request(previewURL, { method: 'HEAD' }),
        AbortSignal.timeout(WORKSPACE_PREVIEW_PROBE_TIMEOUT_MS)
      )
      this.assertCurrentScope(scope)
      this.requireWorkspaceScope(expected)
      return response.ok
    } finally {
      await response?.body?.cancel().catch(() => undefined)
      this.assertCurrentScope(scope)
      this.requireWorkspaceScope(expected)
    }
  }
  private wrapResponseWithPreviewProgress(key: string, response: Response, method: string): Response {
    const hasContentEncoding = Boolean(response.headers.get('content-encoding')?.trim())
    if (method !== 'GET' || !response.ok || !response.body) return response
    const totalBytes = responseExpectedTotalBytes(response.headers)
    const speed = createDownloadSpeedTracker()
    speed.reset(0)
    let loadedBytes = 0
    let lastEmitAt = 0
    let finished = false
    const finish = (): void => {
      if (finished) return
      finished = true
      this.emitPreviewProgress(key, { done: true })
    }
    this.emitPreviewProgress(key, { loadedBytes: 0, totalBytes, bytesPerSecond: null })
    const meter = new TransformStream<Uint8Array, Uint8Array>({
      transform: (chunk, controller) => {
        loadedBytes += chunk.byteLength
        const now = Date.now()
        const bytesPerSecond = speed.sample(loadedBytes, now)
        if (now - lastEmitAt >= 100 || (totalBytes != null && loadedBytes >= totalBytes)) {
          lastEmitAt = now
          this.emitPreviewProgress(key, { loadedBytes, totalBytes, bytesPerSecond })
        }
        controller.enqueue(chunk)
      },
      flush: () => finish()
    })
    const meteredBody = response.body.pipeThrough(meter)
    const headers = new Headers(response.headers)
    if (hasContentEncoding) {
      headers.delete('content-encoding')
      headers.delete('content-length')
      if (totalBytes != null) headers.set('content-length', String(totalBytes))
    }
    // Emit done if the consumer cancels the stream early.
    const originalCancel = meteredBody.cancel.bind(meteredBody)
    meteredBody.cancel = reason => {
      finish()
      return originalCancel(reason)
    }
    return new Response(meteredBody, { status: response.status, statusText: response.statusText, headers })
  }

  async mediaResponse(
    profileId: string,
    profileGeneration: number,
    sessionId: string,
    fileId: string,
    request: Request
  ): Promise<Response> {
    requireSessionFile(sessionId, { id: fileId, filename: fileId })
    const scope = this.captureScope()
    if (scope.profileId !== profileId || scope.generation !== profileGeneration) throw staleProfileError()
    await this.ensureValidatedScope(scope)
    const response = await readFileWithRetry(async () => {
      this.assertCurrentScope(scope)
      const response = await scope.client.fileRequest(sessionId, fileId, request)
      this.assertCurrentScope(scope)
      return response
    }, response => response, request.signal)
    return this.wrapResponseWithPreviewProgress(`media:${request.url}`, response, request.method)
  }

  async workspaceMediaResponse(
    profileId: string,
    profileGeneration: number,
    sessionId: string,
    path: string,
    request: Request
  ): Promise<Response> {
    const scope = this.captureScope()
    if (scope.profileId !== profileId || scope.generation !== profileGeneration) throw staleProfileError()
    await this.ensureValidatedScope(scope)
    const response = await readFileWithRetry(async () => {
      this.assertCurrentScope(scope)
      const response = await scope.client.workspacePreviewRequest(sessionId, path, request)
      this.assertCurrentScope(scope)
      return response
    }, response => response, request.signal)
    return this.wrapResponseWithPreviewProgress(`media:${request.url}`, response, request.method)
  }

  async absoluteMediaResponse(
    profileId: string,
    profileGeneration: number,
    sessionId: string,
    absolutePath: string,
    request: Request
  ): Promise<Response> {
    const scope = this.captureScope()
    if (scope.profileId !== profileId || scope.generation !== profileGeneration) throw staleProfileError()
    await this.ensureValidatedScope(scope)
    const response = await readFileWithRetry(async () => {
      this.assertCurrentScope(scope)
      const response = await scope.client.absolutePreviewRequest(sessionId, absolutePath, request)
      this.assertCurrentScope(scope)
      return response
    }, response => response, request.signal)
    return this.wrapResponseWithPreviewProgress(`media:${request.url}`, response, request.method)
  }

  async notify(payload: ProfileNotificationPayload): Promise<void> {
    const scope = this.captureScope()
    if (payload.profileId !== scope.profileId) {
      appLog('notify', 'dropped: renderer profile is not the active scope', { payloadProfileId: payload.profileId, scopeProfileId: scope.profileId, sessionId: payload.sessionId })
      return
    }
    this.showProfileNotification(payload)
  }

  private showProfileNotification(payload: ProfileNotificationPayload): void {
    if (!Notification.isSupported()) { appLog('notify', 'dropped: Notification.isSupported() is false', { sessionId: payload.sessionId }); return }
    const profile = this.settings.getProfile(payload.profileId)
    if (!profile || (profile.serverIdentity ?? null) !== payload.serverIdentity) {
      appLog('notify', 'dropped: profile/serverIdentity mismatch', { profileFound: Boolean(profile), profileIdentity: profile?.serverIdentity ?? null, payloadIdentity: payload.serverIdentity, sessionId: payload.sessionId })
      return
    }
    // Main does not keep the tab list; the renderer checks a terminal tab when the notification is opened.
    let session: Session | null | undefined = null
    if (!payload.surface) {
      session = payload.profileId === this.activeProfileId
        ? this.sessions.find(candidate => candidate.id === payload.sessionId)
        : this.cache.session(profileNamespace(profile), payload.sessionId)
      if (!session) {
        appLog('notify', 'dropped: session not in main session list', { sessionId: payload.sessionId, knownSessions: this.sessions.length, activeProfile: payload.profileId === this.activeProfileId })
        return
      }
    }
    const emergencyAlertId = payload.emergencyAlertId?.trim() || null
    if (emergencyAlertId) {
      if (!/^emergency_[0-9a-f]{32}$/.test(emergencyAlertId) || session?.emergency_alert?.id !== emergencyAlertId) return
      if (this.notifiedEmergencyAlertIds.has(emergencyAlertId)) return
      rememberEmergencyAlertId(this.notifiedEmergencyAlertIds, emergencyAlertId)
    }
    const route: ProfileNotificationRoute = {
      profileId: payload.profileId,
      serverIdentity: profile.serverIdentity ?? null,
      sessionId: payload.sessionId,
      ...(payload.surface ? { surface: true } : {})
    }
    if (this.notificationPopups) {
      // macOS: Notification Center drops the ad-hoc build's requests, so the app
      // draws its own banner. Open takes the same focus + route path as a click.
      this.notificationPopups.show({
        key: bannerDedupeKey(route),
        content: notificationBannerContent(payload),
        onOpen: () => {
          const window = this.focusMainWindow()
          if (window && !window.isDestroyed()) this.deliverOrQueueNotificationRoute(window, route)
        }
      })
      appLog('notify', 'banner shown', { sessionId: payload.sessionId, emergency: Boolean(emergencyAlertId) })
      return
    }
    this.postNativeNotification(payload, route, emergencyAlertId)
  }

  private postNativeNotification(payload: ProfileNotificationPayload, route: ProfileNotificationRoute, emergencyAlertId: string | null): void {
    const notification = new Notification({ title: payload.title, body: payload.body, silent: false })
    notification.on('click', () => {
      const window = this.focusMainWindow()
      if (window && !window.isDestroyed()) this.deliverOrQueueNotificationRoute(window, route)
    })
    notification.on('show', () => appLog('notify', 'shown', { sessionId: payload.sessionId }))
    // macOS posts through UNUserNotificationCenter; a request it refuses only
    // reports back through this event, so without a listener it is invisible.
    notification.on('failed', (_event, error) => appLog('notify', 'failed', { sessionId: payload.sessionId, error }))
    notification.show()
    appLog('notify', 'posted', { sessionId: payload.sessionId, title: payload.title, emergency: Boolean(emergencyAlertId) })
  }

  /** Folders survive their last chat being archived or deleted; see shared/folders.ts. */
  private rememberSessionFolders(namespace: string): string[] {
    let stored: string[] = []
    try { stored = this.cache.preference(namespace, 'folderOrder', [] as string[]) } catch { stored = [] }
    const remembered = rememberedFolderOrder(stored, this.sessions)
    if (remembered.length !== stored.length) { try { this.cache.putPreference(namespace, 'folderOrder', remembered) } catch { /* cache unavailable: served from memory this run */ } }
    return remembered
  }

  /** The revision of the shared folder order this namespace's cache holds; null while the cache holds this
   *  device's own order (a server without folder_order_v1, or one whose order has not been read yet). */
  private sharedFolderOrderRevision(namespace: string): number | null {
    try { return this.cache.preference<number | null>(namespace, FOLDER_ORDER_REVISION_KEY, null) } catch { return null }
  }

  /** The order the chat list shows: the shared folder order as the server sent it, once read (the server adds
   *  the folders chats are filed under itself), otherwise this device's own order with every folder its chats
   *  were filed under. */
  private folderOrderProjection(namespace: string): Pick<ProfileFolderOrderEvent, 'folderOrder' | 'sharedFolderOrder'> {
    if (this.sharedFolderOrderRevision(namespace) === null) return { folderOrder: this.rememberSessionFolders(namespace), sharedFolderOrder: false }
    let folderOrder: string[] = []
    try { folderOrder = this.cache.preference(namespace, 'folderOrder', [] as string[]) } catch { /* cache unavailable: the next read sends it again */ }
    return { folderOrder, sharedFolderOrder: true }
  }

  /** Reads the shared folder order (folder_order_v1) when the cache holds none of its revisions, or health
   *  reports another revision than the cached one: a push the summary stream missed. A server without one yet
   *  takes this device's own order as the sidebar shows it, so the first client to connect sets it for all. */
  private syncFolderOrder(scope: ConnectionScope, health: Health): void {
    const cached = this.sharedFolderOrderRevision(scope.namespace)
    if (health.capabilities?.folder_order_v1?.available !== true) {
      if (cached === null) return
      // The server runs an older version again: back to this device's own order, as before.
      try { this.cache.putPreference(scope.namespace, FOLDER_ORDER_REVISION_KEY, null) } catch { return }
      this.emitFolderOrder(scope, this.folderOrderProjection(scope.namespace))
      return
    }
    if (cached !== null && health.folder_order_revision === cached) return
    void (async () => {
      try {
        let current = await scope.client.folderOrder()
        if (!this.isCurrentScope(scope)) return
        if (current.order === null) current = await scope.client.putFolderOrder(sidebarFolders(this.sessions, this.rememberSessionFolders(scope.namespace)))
        if (current.order) this.adoptFolderOrder(scope, current.order, current.revision)
      } catch (error) {
        if (this.isCurrentScope(scope)) appLog('folders', 'shared folder order read failed', { profileId: scope.profileId, error: errorText(error) })
      }
    })()
  }

  /** Takes a shared folder order the server sent (a read, a write's reply or a push) into the cache and the
   *  renderer, when its revision is newer than the cached one. */
  private adoptFolderOrder(scope: ConnectionScope, order: string[], revision: number): void {
    if (!this.isCurrentScope(scope)) return
    const cached = this.sharedFolderOrderRevision(scope.namespace)
    if (cached !== null && revision <= cached) return
    try {
      this.cache.putPreference(scope.namespace, 'folderOrder', order)
      this.cache.putPreference(scope.namespace, FOLDER_ORDER_REVISION_KEY, revision)
    } catch (error) {
      appLog('folders', 'shared folder order was not cached', { profileId: scope.profileId, error: errorText(error) })
    }
    this.emitFolderOrder(scope, { folderOrder: order, sharedFolderOrder: true })
  }

  private notificationRouteIsCurrent(route: ProfileNotificationRoute): boolean {
    const profile = this.settings.getProfile(route.profileId)
    if (!profile || (profile.serverIdentity ?? null) !== route.serverIdentity) return false
    if (route.surface) return true
    return route.profileId === this.activeProfileId
      ? this.sessions.some(session => session.id === route.sessionId)
      : this.cache.session(profileNamespace(profile), route.sessionId) != null
  }

  private deliverOrQueueNotificationRoute(window: BrowserWindow, route: ProfileNotificationRoute): void {
    if (
      this.rendererReadyWindows.has(window)
      && !window.webContents.isDestroyed()
      && !window.webContents.isLoadingMainFrame()
    ) {
      if (this.notificationRouteIsCurrent(route)) {
        window.webContents.send('native:notification', route)
      } else {
        appLog('notify', 'open dropped: chat or server identity changed', { sessionId: route.sessionId })
      }
      return
    }
    appLog('notify', 'open queued until the page is ready', { sessionId: route.sessionId })
    const key = `${route.profileId}\0${route.serverIdentity ?? ''}\0${route.sessionId}`
    this.pendingNotificationRoutes = [
      ...this.pendingNotificationRoutes.filter(candidate => (
        `${candidate.profileId}\0${candidate.serverIdentity ?? ''}\0${candidate.sessionId}` !== key
      )),
      route
    ].slice(-MAX_PENDING_NOTIFICATION_ROUTES)
  }

  setBadge(count: number): void { app.dock?.setBadge(count > 0 ? String(count) : '') }

  /**
   * Keep the expensive all-session poll away from active typing and scrolling.
   * WebContents reports interaction directly to the main process, so this does
   * not add renderer state updates or per-keystroke IPC. A pending poll owns one
   * timer and checks the latest timestamp when it fires instead of rearming on
   * every input event.
   */
  private noteForegroundInteraction(): void {
    if (!this.running) return
    this.lastForegroundInteractionAt = Date.now()
  }

  private scheduleBackgroundRefresh(scope: ConnectionScope): void {
    if (!this.running || !this.isCurrentScope(scope)) return
    const now = Date.now()
    if (!this.isValidatedScope(scope) || now - this.lastForegroundInteractionAt >= FOREGROUND_INTERACTION_QUIET_MS) {
      void this.runBackgroundRefresh(scope)
      return
    }

    // Repeated intervals replace the scope but retain one pending refresh and
    // one timer. Continuous interaction may postpone background work; it must
    // never trade foreground latency for an arbitrary background deadline.
    this.deferredBackgroundRefresh = scope
    this.armDeferredBackgroundRefresh()
  }

  private armDeferredBackgroundRefresh(): void {
    const pending = this.deferredBackgroundRefresh
    if (!this.running || !pending || this.deferredBackgroundRefreshTimer) return
    const now = Date.now()
    const quietAt = this.lastForegroundInteractionAt + FOREGROUND_INTERACTION_QUIET_MS
    const delay = Math.max(0, quietAt - now)
    this.deferredBackgroundRefreshTimer = setTimeout(() => {
      this.deferredBackgroundRefreshTimer = null
      this.flushDeferredBackgroundRefresh()
    }, delay)
  }

  private flushDeferredBackgroundRefresh(): void {
    const pending = this.deferredBackgroundRefresh
    if (!this.running || !pending) {
      this.deferredBackgroundRefresh = null
      return
    }
    const now = Date.now()
    const quietAt = this.lastForegroundInteractionAt + FOREGROUND_INTERACTION_QUIET_MS
    if (this.isValidatedScope(pending) && now < quietAt) {
      this.armDeferredBackgroundRefresh()
      return
    }

    this.deferredBackgroundRefresh = null
    if (this.isCurrentScope(pending)) {
      void this.runBackgroundRefresh(pending)
    }
  }

  /**
   * A poll can begin while the renderer is idle and finish after the user has
   * started typing or scrolling. Hold its stateful apply phase until the same
   * quiet window used by the start fence has elapsed. The waiter checks the
   * latest interaction timestamp when it wakes, so sustained input postpones
   * work without creating or resetting a timer for every input event.
   */
  private waitForForegroundQuiet(scope: ConnectionScope): Promise<boolean> {
    if (!this.isCurrentScope(scope)) return Promise.resolve(false)
    if (this.foregroundApplyBypassGenerations.has(scope.generation)) return Promise.resolve(true)
    const initialDelay = FOREGROUND_INTERACTION_QUIET_MS - (Date.now() - this.lastForegroundInteractionAt)
    if (initialDelay <= 0) return Promise.resolve(true)
    if (!this.running) return Promise.resolve(false)

    return new Promise(resolve => {
      let timer: NodeJS.Timeout | null = null
      let settled = false
      const finish = (apply: boolean): void => {
        if (settled) return
        settled = true
        if (timer) clearTimeout(timer)
        timer = null
        const waiters = this.backgroundApplyQuietWaiters.get(scope.generation)
        waiters?.delete(finish)
        if (waiters?.size === 0) this.backgroundApplyQuietWaiters.delete(scope.generation)
        resolve(apply)
      }
      const check = (): void => {
        timer = null
        if (this.foregroundApplyBypassGenerations.has(scope.generation)) {
          finish(true)
          return
        }
        if (!this.running || !this.isCurrentScope(scope)) {
          finish(false)
          return
        }
        const delay = FOREGROUND_INTERACTION_QUIET_MS - (Date.now() - this.lastForegroundInteractionAt)
        if (delay <= 0) {
          finish(true)
          return
        }
        timer = setTimeout(check, delay)
      }
      const waiters = this.backgroundApplyQuietWaiters.get(scope.generation) ?? new Set<(apply: boolean) => void>()
      waiters.add(finish)
      this.backgroundApplyQuietWaiters.set(scope.generation, waiters)
      check()
    })
  }

  private cancelBackgroundApplyQuietWaiters(): void {
    for (const waiters of [...this.backgroundApplyQuietWaiters.values()]) {
      for (const finish of [...waiters]) finish(false)
    }
    this.backgroundApplyQuietWaiters.clear()
    this.foregroundSensitiveRefreshes.clear()
    this.foregroundApplyBypassGenerations.clear()
  }

  private bypassBackgroundApplyQuietWait(scope: ConnectionScope): void {
    if (!this.foregroundSensitiveRefreshes.has(scope.generation)) return
    this.foregroundApplyBypassGenerations.add(scope.generation)
    const waiters = this.backgroundApplyQuietWaiters.get(scope.generation)
    if (!waiters) return
    for (const finish of [...waiters]) finish(true)
  }

  private runBackgroundRefresh(scope = this.captureScope()): Promise<void> {
    return this.refreshAll(false, true, scope, true).catch(error => {
      appLog('sync', 'background refresh failed', {
        profileId: scope.profileId,
        generation: scope.generation,
        serverId: scope.namespace,
        error: errorText(error)
      })
    })
  }

  private refreshAll(
    announce: boolean,
    includeJobs = true,
    scope = this.captureScope(),
    deferApplyDuringInteraction = false
  ): Promise<void> {
    if (!this.isCurrentScope(scope)) return Promise.resolve()
    if (this.profileResetIsPending(scope)) {
      return announce
        ? Promise.reject(new Error('This server profile is waiting for its prior identity reset to finish. Retry the identity reset before reconnecting.'))
        : Promise.resolve()
    }
    const existing = this.refreshInFlight.get(scope.generation)
    if (existing) {
      if (!deferApplyDuringInteraction) this.bypassBackgroundApplyQuietWait(scope)
      return existing
    }
    if (deferApplyDuringInteraction) this.foregroundSensitiveRefreshes.add(scope.generation)
    const task = this.performRefreshAll(scope, announce, includeJobs, deferApplyDuringInteraction)
    this.refreshInFlight.set(scope.generation, task)
    return task.finally(() => {
      if (this.refreshInFlight.get(scope.generation) === task) this.refreshInFlight.delete(scope.generation)
      this.foregroundSensitiveRefreshes.delete(scope.generation)
      this.foregroundApplyBypassGenerations.delete(scope.generation)
    })
  }

  private async performRefreshAll(
    scope: ConnectionScope,
    announce: boolean,
    includeJobs: boolean,
    deferApplyDuringInteraction: boolean
  ): Promise<void> {
    const started = Date.now()
    const healthResult = Promise.allSettled([
      this.readActivityHealth(scope, () => scope.client.health())
    ])
    const membershipRevision = this.sessionMembershipRevision
    const metadataResults = Promise.allSettled([
      scope.client.sessions(),
      includeJobs ? scope.client.jobs() : Promise.resolve(this.jobs)
    ])
    // A slow chat list must not delay health validation or live-stream recovery.
    const [health] = await healthResult
    if (!this.isCurrentScope(scope)) return

    let activeScope = scope
    let announcedError: unknown = null
    if (health.status === 'fulfilled') {
      try {
        if (health.value.ok !== true) throw new Error('Server health check reported unavailable.')
        this.healthFailureCount = 0
        activeScope = this.adoptHealth(scope, health.value)
        this.ensureEmergencyStream(activeScope, health.value)
        this.ensureSessionSummaryStream(activeScope, health.value)
        this.setProfileRuntime(activeScope.profileId, {
          connectionState: connectionStateForHealth(health.value),
          lastConnectionError: connectionWarningForHealth(health.value),
          lastConnectionCheckedAt: Date.now()
        })
        this.emitConnection(activeScope, true, health.value)
        for (const [sessionId, subscription] of this.timelineSubscriptions) {
          if (subscription.connected) this.emitSync(activeScope, sessionId, 'live')
        }
        void this.refreshRuntime(false, false, activeScope)
      } catch (error) {
        if (!this.isCurrentScope(scope)) return
        this.portTunnels.disposeAll()
        this.browserProxySuspended = true
        this.closeBrowserProxyConnections()
        this.health = null
        this.validatedGeneration = null
        this.suspendTimelineSubscriptions()
        this.stopEmergencyStream()
        this.mailHints.suspend()
        announcedError = error
        const message = errorText(error)
        this.setProfileRuntime(scope.profileId, {
          connectionState: 'offline',
          lastConnectionError: message,
          lastConnectionCheckedAt: Date.now()
        })
        for (const sessionId of this.timelineSubscriptions.keys()) this.emitSync(scope, sessionId, 'reconnecting', message)
        this.emitConnection(scope, false, undefined, message)
      }
    } else {
      // Revalidate privileged requests after failed health, but a transient
      // HTTP failure does not invalidate an already authenticated chat socket
      // or tear down open browser tab connections.
      const transient = health.reason instanceof TypeError
        || health.reason instanceof Error && health.reason.name === 'TimeoutError'
        || health.reason instanceof ServerError && health.reason.status >= 500
      this.portTunnels.disposeAll()
      if (!transient) {
        this.browserProxySuspended = true
        this.closeBrowserProxyConnections()
      }
      this.health = null
      this.validatedGeneration = null
      this.suspendTimelineSubscriptions(transient)
      this.stopEmergencyStream()
      this.mailHints.suspend()
      this.healthFailureCount += 1
      const message = errorText(health.reason)
      announcedError = health.reason
      this.setProfileRuntime(scope.profileId, {
        connectionState: this.healthFailureCount < 2 || this.hasConnectedTimelineSubscription() ? 'retrying' : 'offline',
        lastConnectionError: message,
        lastConnectionCheckedAt: Date.now()
      })
      this.emitProfiles()
      for (const [sessionId, subscription] of this.timelineSubscriptions) {
        if (!subscription.connected) this.emitSync(scope, sessionId, 'reconnecting', message)
      }
      if (this.healthFailureCount >= 2 && !this.hasConnectedTimelineSubscription()) this.emitConnection(scope, false, undefined, message)
    }

    // A server answers on 7850 and wants a token this profile lacks (first launch on a Mac that already runs one).
    if (announcedError instanceof ServerError && announcedError.status === 401 && !announce && scope.serverUrl === DEFAULT_SERVER_URL
      && !this.settings.getProfile(scope.profileId)?.hasAccessToken && await this.adoptLocalHubToken() && this.isCurrentScope(scope)) {
      const adopted = this.activateProfile(scope.profileId, false, true)
      void this.runBackgroundRefresh(adopted)
      return
    }
    if (announcedError) {
      if (announce) throw announcedError
      return
    }
    const namespaceWasAdopted = activeScope !== scope
    if (!this.isCurrentScope(activeScope)) return
    // Already-requested chats need live recovery as soon as health is valid,
    // even while background session/job metadata waits for an input pause.
    if (!namespaceWasAdopted) {
      for (const [sessionId, subscription] of [...this.timelineSubscriptions]) {
        if (subscription.connected || subscription.initializing) continue
        const lease = this.renewTimelineSubscription(sessionId)
        if (lease == null) continue
        const cachedLast = this.cache.latestEventSequence(activeScope.namespace, sessionId)
        queueMicrotask(() => void this.reconcileTimelineAndStream(activeScope, sessionId, cachedLast, lease))
      }
    }
    const [sessions, jobs] = await metadataResults
    if (
      deferApplyDuringInteraction
      && Date.now() - this.lastForegroundInteractionAt < FOREGROUND_INTERACTION_QUIET_MS
      && !await this.waitForForegroundQuiet(activeScope)
    ) return
    if (!this.isCurrentScope(activeScope)) return

    if (sessions.status === 'fulfilled' && membershipRevision === this.sessionMembershipRevision) {
      const mergedSessions = mergePolledSessionSummaries(this.sessions, sessions.value)
      const changed = !jsonEqual(this.sessions, mergedSessions)
      this.replaceSessionList(activeScope, mergedSessions)
      this.noticePolledTurnEnds(activeScope, mergedSessions)
      if (changed) {
        this.cache.putSessions(activeScope.namespace, mergedSessions)
        this.scheduleSearchBackfill()
        this.emitSessions(activeScope, mergedSessions)
      }
      this.refreshProfileUnread(activeScope)
    }
    // After the merge: a server without a shared folder order yet takes this device's own order as the chat list shows it.
    if (sessions.status === 'fulfilled' && health.status === 'fulfilled') this.syncFolderOrder(activeScope, health.value)
    if (jobs.status === 'fulfilled') {
      const changed = !jsonEqual(this.jobs, jobs.value)
      this.jobs = jobs.value
      if (changed) {
        this.cache.putJobs(activeScope.namespace, jobs.value)
        this.emitJobs(activeScope, jobs.value)
      }
    }
    const durationMs = Date.now() - started
    const syncState = `${activeScope.profileId}:${health.status}:${sessions.status}:${jobs.status}`
    // Jobs ride every background poll now; only an explicit refresh is worth a routine log line.
    if (announce || durationMs >= 250 || syncState !== this.lastSyncState) {
      appLog('sync', 'background refresh finished', {
        durationMs,
        profileId: activeScope.profileId,
        generation: activeScope.generation,
        serverId: activeScope.namespace,
        health: health.status,
        sessions: sessions.status,
        jobs: jobs.status,
        jobsPolled: includeJobs,
        sessionCount: sessions.status === 'fulfilled' ? sessions.value.length : undefined
      })
    }
    this.lastSyncState = syncState
    if (this.health?.capabilities?.session_prefetch_v1?.available === true) this.scheduleWarming(WARMING_START_MS)
  }

  private async refreshJobs(scope = this.captureScope(), announce = false): Promise<void> {
    // Scheduled/event-driven job reconciliation is passive. Explicit job
    // mutations set announce=true and remain immediate, but background probes
    // must not start or publish while the user is typing or scrolling.
    if (!announce && Date.now() - this.lastForegroundInteractionAt < FOREGROUND_INTERACTION_QUIET_MS) return
    if (!this.isValidatedScope(scope)) {
      if (!announce) return
      await this.refreshAll(true, false, scope)
      this.assertCurrentScope(scope)
      if (!this.isValidatedScope(scope)) throw this.unvalidatedScopeError(scope)
    }
    try {
      const jobs = await scope.client.jobs()
      if (!announce && !await this.waitForForegroundQuiet(scope)) return
      if (!this.isCurrentScope(scope)) {
        if (announce) throw staleProfileError()
        return
      }
      if (!jsonEqual(this.jobs, jobs)) {
        this.jobs = jobs
        this.cache.putJobs(scope.namespace, jobs)
        this.emitJobs(scope, jobs)
      }
    } catch (error) {
      if (announce) throw error
      if (this.isCurrentScope(scope)) appLog('jobs', 'background refresh failed', { profileId: scope.profileId, error: errorText(error) })
    }
  }

  private refreshRuntime(force = false, forceProbe = false, scope = this.captureScope(), announce = false, handoff = false): Promise<void> {
    if (!this.isValidatedScope(scope)) return Promise.resolve()
    const existing = this.runtimeRefreshInFlight.get(scope.generation)
    if (existing) {
      if ((!forceProbe || existing.forceProbe) && (!handoff || existing.handoff)) return existing.task
      return existing.task.then(() => this.refreshRuntime(true, true, scope, announce, handoff))
    }
    // Checked before the refresh window so it cannot be suppressed by a
    // later cache load pushing runtimeRefreshNextAt back out: the server
    // process changed, so re-probe the CLIs rather than trusting diagnostics
    // the previous process had cached.
    if (this.runtimeInstanceProbePending) {
      this.runtimeInstanceProbePending = false
      force = true
      forceProbe = true
    }
    if (!force && Date.now() < this.runtimeRefreshNextAt) return Promise.resolve()
    const task = this.loadRuntimeCatalog(scope, forceProbe, announce, handoff)
    this.runtimeRefreshInFlight.set(scope.generation, { task, forceProbe, handoff })
    return task.finally(() => {
      if (this.runtimeRefreshInFlight.get(scope.generation)?.task === task) this.runtimeRefreshInFlight.delete(scope.generation)
    })
  }

  private async loadRuntimeCatalog(scope: ConnectionScope, forceProbe = false, announce = false, handoff = false): Promise<void> {
    const started = Date.now()
    try {
      const catalog = await scope.client.runtimeCatalog(forceProbe, handoff)
      if (!this.isCurrentScope(scope)) return
      if (!runtimeCatalogHasSelectableModels(catalog)) {
        throw new Error('Server returned no selectable Claude/Codex models')
      }
      this.runtimeCatalog = catalog
      this.cache.putPreference(scope.namespace, RUNTIME_CATALOG_CACHE_KEY, catalog)
      const geminiModelsPending = geminiBackendSupported(this.health)
        && !(catalog.backends.gemini?.models ?? []).some(option => option.value)
        && (
          this.health?.runtimes?.gemini?.status === 'ready'
          || (catalog.backends.gemini?.diagnostic?.status ?? 'unknown') === 'unknown'
        )
      this.runtimeRefreshNextAt = Date.now() + (geminiModelsPending ? RUNTIME_CATALOG_RETRY_MS : RUNTIME_CATALOG_REFRESH_MS)
      this.emitRuntime(scope, catalog)
      appLog('runtime', 'catalog refreshed', {
        durationMs: Date.now() - started,
        profileId: scope.profileId,
        generation: scope.generation,
        serverId: scope.namespace,
        claudeModels: catalog.backends.claude.models.filter(option => option.value).length,
        codexModels: catalog.backends.codex.models.filter(option => option.value).length,
        claudeSource: catalog.backends.claude.model_source,
        codexSource: catalog.backends.codex.model_source
      })
    } catch (error) {
      if (!this.isCurrentScope(scope)) return
      this.runtimeRefreshNextAt = Date.now() + RUNTIME_CATALOG_RETRY_MS
      appLog('runtime', 'catalog refresh failed; retaining cached choices', {
        durationMs: Date.now() - started,
        profileId: scope.profileId,
        serverId: scope.namespace,
        cached: Boolean(this.runtimeCatalog),
        error: errorText(error)
      })
      if (announce) throw error
    }
  }

  /** Invalidate the cached model list when the server process changes.
   *
   * Upgrading a provider CLI (say `codex update`) only takes effect for a
   * fresh server process, and the catalog is cached for 15 minutes on disk -
   * so after restarting the server the app kept showing the old model list
   * and a newly released model looked missing. A new instance id is the
   * server telling us it is a different process, which is exactly when that
   * cache cannot be trusted.
   */
  private noteServerInstanceForRuntime(health: Health): void {
    const instanceId = health.server_instance_id?.trim() || null
    if (!instanceId) return
    if (this.runtimeCatalogInstanceId && instanceId !== this.runtimeCatalogInstanceId) {
      this.runtimeRefreshNextAt = 0
      this.runtimeInstanceProbePending = true
    }
    this.runtimeCatalogInstanceId = instanceId
  }

  private adoptHealth(scope: ConnectionScope, health: Health): ConnectionScope {
    this.assertCurrentScope(scope)
    if (this.profileResetIsPending(scope)) {
      throw new Error('This server profile is waiting for its prior identity reset to finish.')
    }
    const profile = this.settings.getProfile(scope.profileId)
    if (!profile) throw new Error(`Unknown server profile: ${scope.profileId}`)
    const previousIdentity = profile.serverIdentity?.trim() || null
    const identity = health.server_identity?.trim() || null
    if (previousIdentity && identity !== previousIdentity) {
      if (identity && this.isHubRemoteProfile(profile.serverUrl) && this.profileSwitchesInFlight === 0) {
        // The same reopen the manual reset of an active profile uses; an operation already in flight covers this one.
        if (!this.profileAuthorityOperations.has(scope.profileId)) {
          void this.updateServerAndSwitch(scope.profileId, { resetServerIdentity: true })
            .then(payload => {
              if (!payload.profileTransitionWarning) return this.runBackgroundRefresh(this.captureScope())
              // The manual path shows this in the dialog; here the profile row is the only place, and
              // refreshes stay paused until the reset is retried.
              this.setProfileRuntime(scope.profileId, { connectionState: 'offline', lastConnectionError: payload.profileTransitionWarning, lastConnectionCheckedAt: null })
              this.emitSessions(this.captureScope(), [])
              this.emitProfiles()
            })
            .catch(error => appLog('hub', 'remote identity reset failed', { profileId: scope.profileId, message: errorText(error) }))
        }
        throw new Error(`Server identity changed from ${previousIdentity} to ${identity} behind the hub. Reconnecting to the new server.`)
      }
      throw new Error(`Server identity changed from ${previousIdentity} to ${identity ?? 'an unverified server'}. Confirm the change before reconnecting this profile.`)
    }
    if (identity) {
      const duplicate = this.settings.listProfiles().find(candidate => candidate.id !== scope.profileId && candidate.serverIdentity === identity)
      if (duplicate) throw new Error(`Server identity ${identity} already belongs to “${duplicate.name}”.`)
    }
    const originalHealth = health
    health = this.activityHealth.accept(this.activityScope(scope), health, this.healthActivityRequests.get(health))
    this.adoptedHealthSnapshots.set(originalHealth, health)
    this.noteServerInstanceForRuntime(health)
    if (identity && identity !== scope.namespace) {
      this.flushEventCache()
      this.settings.setProfileServerIdentity(scope.profileId, identity)
      try {
        this.cache.mergeServerNamespace(scope.namespace, identity)
      } catch (error) {
        this.settings.setProfileServerIdentity(scope.profileId, previousIdentity)
        if (error instanceof CacheNamespaceCollisionError) {
          throw new Error(`The canonical server cache conflicts with ${error.sessionIds.length} cached chat${error.sessionIds.length === 1 ? '' : 's'}. The profile was not rebound.`)
        }
        throw error
      }
      scope = this.replaceScopeNamespace(scope, identity)
    }
    this.settings.markProfileServerSetupComplete(scope.profileId, identity)
    const serverVersion = health.server_version?.trim() || null
    if (serverVersion) {
      // Revalidate lazily on the next opened chat; never clear cached content
      // or fan a server upgrade out into requests for every saved transcript.
      this.cache.recordServerVersion(scope.namespace, serverVersion)
      this.setProfileRuntime(scope.profileId, { serverVersion })
    }
    // A credential can recover without a server restart. Let the next ordinary
    // catalog read replace a cached unavailable Gemini entry on that transition.
    if (health.runtimes?.gemini?.status === 'ready' && this.health?.runtimes?.gemini?.status !== 'ready'
      && !this.runtimeCatalog?.backends.gemini?.available) this.runtimeRefreshNextAt = 0
    this.health = health
    this.validatedGeneration = scope.generation
    this.onServerReachable?.(scope.profileId, health)
    if (identity) {
      const verifiedScope = scope
      try {
        this.mailHints.ensure({ profileId: scope.profileId, profileGeneration: scope.generation,
          serverIdentity: identity, namespace: scope.namespace, client: scope.client,
          authorityKey: JSON.stringify([health.server_instance_id, health.capabilities?.team_hub_v1?.designated_host,
            health.capabilities?.team_hub_v1?.hub_id, health.capabilities?.team_hub_v1?.host_server_identity,
            health.capabilities?.team_hub_v1?.routes?.map(route => [route.transport, route.base_path, route.hub_url,
              route.connection_id, route.hub_id, route.host_server_identity])]),
          isCurrent: () => this.isCurrentScope(verifiedScope) && this.isValidatedScope(verifiedScope)
        }, health.capabilities?.team_mail_hints_v1, health.capabilities?.team_mail_hints_v2)
      } catch { this.mailHints.retire() }
    } else this.mailHints.retire()
    if (!portForwardingCapabilityAvailable(health)) {
      this.browserProxySuspended = true
      this.portTunnels.disposeAll()
      this.closeBrowserProxyConnections()
    } else {
      this.browserProxySuspended = false
    }
    const remotes = health.capabilities?.remote_servers_v1
    const remotesKey = remotes && hubRemotesKey(remotes.ids, remotes.hidden, remotes.names)
    if (scope.serverUrl === this.hubUrl() && remotes?.available && remotesKey !== this.lastHubRemotesKey) {
      void this.reconcileHubRemotes(scope, () => this.isCurrentScope(scope), remotesKey).catch(error => appLog('hub', 'remote reconcile failed', { message: errorText(error) }))
    }
    return scope
  }

  private activityScope(scope: ConnectionScope): string {
    return JSON.stringify([scope.profileId, scope.generation])
  }

  private async readActivityHealth(scope: ConnectionScope, read: () => Promise<Health>): Promise<Health> {
    // Capture BEFORE dispatch, not after health/sessions/jobs have all settled.
    this.assertCurrentScope(scope)
    const request = this.activityHealth.capture(this.activityScope(scope))
    const health = await read()
    this.healthActivityRequests.set(health, request)
    return health
  }

  private async reconcileTimelineAndStream(scope: ConnectionScope, sessionId: string, cachedLast: number, lease: number): Promise<void> {
    if (!this.isValidatedScope(scope)) {
      this.finishTimelineInitialization(sessionId, lease)
      return
    }
    const reconcileKey = `${scope.generation}:${sessionId}:${lease}`
    if (this.timelineReconcileInFlight.has(reconcileKey)) return
    this.timelineReconcileInFlight.add(reconcileKey)
    let liveDuringReconcile: Event[] | null = []
    let liveBurstSuppressed = false
    let streamStarted = false
    let reconciledThrough: number | null = null
    try {
      const before = this.cache.snapshot(scope.namespace, sessionId)
      const timelineState = this.cache.timelineState(scope.namespace, sessionId)
      const knownSession = this.sessions.find(session => session.id === sessionId)
        ?? this.cache.session(scope.namespace, sessionId)
        ?? before?.session
      const knownRewind = Boolean(
        before?.events.length
        && knownSession?.history_revision != null
        && knownSession.history_revision > 0
        && (timelineState?.historyRevision ?? 0) < knownSession.history_revision
      )
      const knownLag = cachedLast > 0 && knownSession?.latest_event_seq != null
        ? Math.max(0, knownSession.latest_event_seq - cachedLast)
        : 0
      const knownOverflow = knownLag > DELTA_EVENT_LIMIT
      const initialRequestIsSemantic = cachedLast <= 0 || knownRewind || knownOverflow
      const needsCompletenessAudit = Boolean(
        before
        && !initialRequestIsSemantic
        && cachedLast > 0
        && (
          timelineState?.pagingSchemaVersion !== TIMELINE_PAGING_SCHEMA_VERSION
          || (
            timelineState.semanticPaging === false
            && this.semanticTimelineCapabilityChanged(scope)
          )
        )
      )
      // Caught-up cached chats can receive new output immediately while HTTP checks
      // imports, metadata, queues and cache-schema repairs. Stale chats with a known
      // catchup backlog (or rewind) wait for the one-shot HTTP delta/tail so historical
      // tool calls do not stream into the UI one frame at a time.
      const allowParallelStream = Boolean(before?.events.length)
        && cachedLast > 0
        && !knownRewind
        && knownLag <= PARALLEL_STREAM_MAX_KNOWN_LAG
      if (allowParallelStream) {
        this.activateTimelineStream(scope, sessionId, cachedLast, lease, event => {
          // Once HTTP has supplied this range, a slower socket replay must not
          // reapply old queue mutations over its newer authoritative snapshot.
          if (reconciledThrough !== null && eventEndSeq(event) <= reconciledThrough) return false
          if (liveDuringReconcile) {
            liveDuringReconcile.push(event)
            if (liveDuringReconcile.length > PARALLEL_STREAM_MAX_KNOWN_LAG) {
              liveBurstSuppressed = true
              return false
            }
          }
          return true
        })
        streamStarted = true
      }
      const pageRequest = !initialRequestIsSemantic
        ? scope.client.sessionPage(sessionId, { after: cachedLast, limit: DELTA_EVENT_LIMIT, tail: false, visible: true })
        : this.semanticTimelinePage(scope, sessionId, {
          limit: INITIAL_SEMANTIC_ITEM_LIMIT, tail: true, visible: true
        })
      const [deltaPage, auditPage] = await Promise.all([
        pageRequest,
        needsCompletenessAudit
          ? this.semanticTimelinePage(scope, sessionId, {
            limit: INITIAL_SEMANTIC_ITEM_LIMIT, tail: true, visible: true
          })
          : Promise.resolve(null)
      ])
      let page = deltaPage
      let pageWasSemanticAttempt = initialRequestIsSemantic
      if (!this.isCurrentTimeline(scope, sessionId, lease)) return

      let mode: 'merge' | 'replace' = initialRequestIsSemantic ? 'replace' : 'merge'
      let historyDiverged = knownRewind
      if (auditPage) {
        pageWasSemanticAttempt = true
        const auditSucceeded = semanticAttemptSucceeded(auditPage)
        page = auditSucceeded ? auditPage : {
          ...auditPage,
          session: deltaPage.session,
          events: mergeEventsBySequence(auditPage.events, deltaPage.events),
          queued_turns: deltaPage.queued_turns ?? auditPage.queued_turns,
          latest_seq: Math.max(auditPage.latest_seq ?? 0, deltaPage.latest_seq ?? 0) || null
        }
        mode = auditSucceeded ? 'replace' : 'merge'
        appLog('timeline', auditSucceeded
          ? 'replacing unverified legacy cache from semantic audit'
          : 'merging repaired legacy tail after semantic audit fallback', {
          sessionId,
          semanticItems: auditPage.semantic_item_count,
          tailEvents: auditPage.events.length
        })
      } else if (!initialRequestIsSemantic) {
        const serverRevision = page.session.history_revision
        const seenRevision = seenHistoryRevision(timelineState?.historyRevision, page)
        historyDiverged = Boolean(before?.events.length) && serverRevision != null && serverRevision > 0 && seenRevision < serverRevision
        if (historyDiverged) appLog('timeline', 'cached history revision behind the server; replacing the cached window', {
          sessionId, cached: timelineState?.historyRevision ?? null, seen: seenRevision, server: serverRevision
        })
        if (historyDiverged || (page.events_omitted_after ?? 0) > 0 || (page.latest_seq ?? cachedLast) < cachedLast) {
          page = await this.semanticTimelinePage(scope, sessionId, {
            limit: INITIAL_SEMANTIC_ITEM_LIMIT, tail: true, visible: true
          })
          pageWasSemanticAttempt = true
          if (!this.isCurrentTimeline(scope, sessionId, lease)) return
          mode = 'replace'
        }
      }
      // Settle old socket writes before either a refresh or a log reset. A
      // delayed cache batch must not reinsert the retired log after replacement.
      if (streamStarted) this.flushEventCache()
      // A replaced/truncated server log (or a surprise catchup burst superseded by a full tail)
      // needs a socket anchored at the reconciled cursor.
      if (streamStarted && ((page.latest_seq ?? cachedLast) < cachedLast || (mode === 'replace' && liveBurstSuppressed))) {
        streamStarted = false
      }
      if (streamStarted) {
        // A delayed HTTP snapshot can predate messages or queue changes already
        // delivered by the socket. Retain that newer tail in either merge or
        // replacement mode.
        const pageThrough = page.latest_seq ?? (page.events.length ? eventsEndSeq(page.events) : cachedLast)
        reconciledThrough = pageThrough
        const bufferedLive = liveDuringReconcile ?? []
        liveDuringReconcile = null
        const newerLive = bufferedLive.filter(event => eventEndSeq(event) > pageThrough)
        if (newerLive.length) page = {
          ...page,
          events: mergeEventsBySequence(page.events, newerLive),
          queued_turns: newerLive.reduce(updateQueuedTurns, page.queued_turns ?? []),
          latest_seq: Math.max(pageThrough, eventsEndSeq(newerLive))
        }
      } else {
        liveDuringReconcile = null
      }
      this.cache.putSession(scope.namespace, page.session)
      this.rememberSessionDetail(scope, page.session)
      this.ingestEventsIntoCache(scope, sessionId, page.events, { replace: mode === 'replace', reconciledAfter: cachedLast })
      this.cache.putQueuedTurns(scope.namespace, sessionId, page.queued_turns ?? [])
      const hasMoreEvents = mode === 'replace'
        ? Boolean(page.has_more)
        : cachedLast === 0 ? Boolean(page.has_more || auditPage?.has_more) : Boolean(before?.hasMoreEvents || page.has_more || auditPage?.has_more)
      const verifiedLatestSeq = mode === 'replace' ? page.latest_seq : auditPage?.latest_seq
      const knownTotal = mode === 'replace' ? page.total : auditPage?.total
      const nextTimelineBefore = mode === 'replace'
        ? timelinePageNextBefore(page)
        : auditPage && semanticAttemptSucceeded(auditPage)
          ? timelinePageNextBefore(auditPage)
          : undefined
      this.cache.putTimelineState(
        scope.namespace,
        sessionId,
        hasMoreEvents,
        verifiedLatestSeq,
        knownTotal,
        nextTimelineBefore,
        pageWasSemanticAttempt ? semanticAttemptSucceeded(page) : undefined,
        page.session.history_revision ?? undefined
      )
      const semanticPaging = pageWasSemanticAttempt
        ? semanticAttemptSucceeded(page)
        : before?.semanticPaging ?? null
      const pageLatestSeq = page.latest_seq ?? (page.events.length ? eventsEndSeq(page.events) : cachedLast)
      const snapshot: SessionSnapshot = mode === 'replace' ? { ...(this.cache.snapshot(scope.namespace, sessionId) ?? {
        session: page.session,
        events: page.events,
        queuedTurns: page.queued_turns ?? [],
        files: before?.files ?? [],
        hasMoreEvents,
        eventsTotal: knownTotal ?? before?.eventsTotal ?? null,
        nextTimelineBefore: nextTimelineBefore !== undefined
          ? nextTimelineBefore
          : before?.nextTimelineBefore ?? null,
        semanticPaging,
        filesTotal: before?.filesTotal ?? 0,
        cachedAt: Date.now()
      }), historyVerified: true, queuedAsOfSeq: pageLatestSeq } : {
        session: page.session,
        events: page.events,
        queuedTurns: page.queued_turns ?? [],
        queuedAsOfSeq: pageLatestSeq,
        files: [],
        hasMoreEvents,
        historyVerified: true,
        eventsTotal: before?.eventsTotal ?? auditPage?.total ?? null,
        nextTimelineBefore: nextTimelineBefore !== undefined
          ? nextTimelineBefore
          : before?.nextTimelineBefore ?? null,
        semanticPaging,
        filesTotal: before?.filesTotal ?? 0,
        cachedAt: Date.now(),
        viewState: before?.viewState
      }
      const changed = page.events.length > 0
        || before?.hasMoreEvents !== snapshot.hasMoreEvents
        || before?.eventsTotal !== snapshot.eventsTotal
        || before?.nextTimelineBefore !== snapshot.nextTimelineBefore
        || before?.semanticPaging !== snapshot.semanticPaging
        || !jsonEqual(before?.queuedTurns ?? [], snapshot.queuedTurns)
        || !jsonEqual(before?.session, snapshot.session)
      if (changed) this.emit('server:timeline', {
        sessionId, snapshot, source: 'server', mode, profileId: scope.profileId, profileGeneration: scope.generation,
        ...(historyDiverged ? { authoritative: true } : {})
      })
      const streamAfter = pageLatestSeq
      if (!streamStarted) this.activateTimelineStream(scope, sessionId, streamAfter, lease)
      this.scheduleSubagentSnapshotRefresh(scope, sessionId, lease)
      queueMicrotask(() => void this.refreshTimelineFiles(scope, sessionId))
    } catch (error) {
      reportStorageError(error)
      appLog('timeline', 'tail refresh failed; keeping cached transcript', { sessionId, error: errorText(error) })
      if (streamStarted && liveBurstSuppressed && liveDuringReconcile?.length && this.isCurrentTimeline(scope, sessionId, lease)) {
        const suppressed = liveDuringReconcile.slice(PARALLEL_STREAM_MAX_KNOWN_LAG)
        liveDuringReconcile = null
        if (suppressed.length) {
          this.ingestEventsIntoCache(scope, sessionId, suppressed, { replace: false, reconciledAfter: cachedLast })
          const recovered = this.cache.snapshot(scope.namespace, sessionId)
          if (recovered) {
            this.emit('server:timeline', {
              sessionId, snapshot: recovered, source: 'server', mode: 'merge',
              profileId: scope.profileId, profileGeneration: scope.generation
            })
          }
        }
      }
      if (!streamStarted && this.isCurrentTimeline(scope, sessionId, lease)) this.activateTimelineStream(scope, sessionId, cachedLast, lease)
    } finally {
      liveDuringReconcile = null
      this.finishTimelineInitialization(sessionId, lease)
      this.timelineReconcileInFlight.delete(reconcileKey)
    }
  }

  private async fetchTimeline(scope: ConnectionScope, sessionId: string, lease: number): Promise<SessionSnapshot> {
    await this.ensureValidatedScope(scope)
    const page = await this.semanticTimelinePage(scope, sessionId, {
      limit: INITIAL_SEMANTIC_ITEM_LIMIT, tail: true, visible: true
    })
    if (!this.isCurrentTimeline(scope, sessionId, lease)) throw new Error('Timeline selection superseded')
    this.cache.putSession(scope.namespace, page.session)
    this.rememberSessionDetail(scope, page.session)
    this.ingestEventsIntoCache(scope, sessionId, page.events, { replace: true })
    this.cache.putQueuedTurns(scope.namespace, sessionId, page.queued_turns ?? [])
    const nextTimelineBefore = timelinePageNextBefore(page)
    const semanticPaging = semanticAttemptSucceeded(page)
    this.cache.putTimelineState(
      scope.namespace,
      sessionId,
      Boolean(page.has_more),
      page.latest_seq,
      page.total,
      nextTimelineBefore,
      semanticPaging,
      page.session.history_revision ?? undefined
    )
    const cached = this.cache.snapshot(scope.namespace, sessionId)
    if (!this.isCurrentTimeline(scope, sessionId, lease)) throw new Error('Timeline selection superseded')
    const openLatestSeq = page.latest_seq ?? eventsEndSeq(page.events)
    this.activateTimelineStream(scope, sessionId, openLatestSeq, lease)
    this.scheduleSubagentSnapshotRefresh(scope, sessionId, lease)
    queueMicrotask(() => void this.refreshTimelineFiles(scope, sessionId, true))
    const queuedAsOfSeq = openLatestSeq
    return cached ? {
      ...cached,
      session: page.session,
      queuedTurns: page.queued_turns ?? [],
      queuedAsOfSeq,
      hasMoreEvents: Boolean(page.has_more),
      historyVerified: true,
      eventsTotal: page.total ?? cached.eventsTotal ?? null,
      nextTimelineBefore,
      semanticPaging,
      cachedAt: Date.now()
    } : {
      session: page.session,
      events: page.events,
      queuedTurns: page.queued_turns ?? [],
      queuedAsOfSeq,
      files: [],
      hasMoreEvents: Boolean(page.has_more),
      historyVerified: true,
      eventsTotal: page.total ?? null,
      nextTimelineBefore,
      semanticPaging,
      filesTotal: 0,
      cachedAt: Date.now()
    }
  }

  private async whileUserWaits<T>(request: Promise<T>): Promise<T> {
    this.userRequestsInFlight += 1
    try {
      return await request
    } finally {
      this.userRequestsInFlight -= 1
    }
  }

  /**
   * Warming (chat-warming.ts): the caches of chats nobody has open follow the server a small page at a time, so
   * opening one later reads only its newest rows; a cached chat otherwise opens with a socket replay of every row
   * after its cache. One request at a time, paced, within a byte budget, and never while the user types, scrolls,
   * opens, loads or sends. Its reads (prefetch=true) mark nothing read and leave the chat list alone.
   */
  private scheduleWarming(delayMs: number): void {
    if (!this.running || this.warmingRunning) return
    if (this.warmingTimer) {
      // A wait of the connection before a profile switch (a budget wait can take minutes) does not hold the new one.
      if (this.warming.generation === this.captureScope().generation) return
      clearTimeout(this.warmingTimer)
    }
    this.warmingTimer = setTimeout(() => {
      this.warmingTimer = null
      this.warmingRunning = true
      void this.warmingStep()
        .catch(error => {
          appLog('warming', 'warming step failed; waiting for the next chat list poll', { error: errorText(error) })
          return null
        })
        .then(next => {
          this.warmingRunning = false
          if (next !== null) this.scheduleWarming(next)
        })
    }, delayMs)
  }

  /** One warming step: the delay before the next, or null to wait for the next chat list poll. */
  private async warmingStep(): Promise<number | null> {
    const scope = this.captureScope()
    // A server before session_prefetch_v1 would take every warming read for an open; the poll that scheduled this
    // step saw the flag, a later one may not.
    if (!this.isValidatedScope(scope) || this.health?.capabilities?.session_prefetch_v1?.available !== true) return null
    // The user's own requests come first: input in the last few seconds, and an open, older page or send on its way.
    const quietIn = this.lastForegroundInteractionAt + FOREGROUND_INTERACTION_QUIET_MS - Date.now()
    if (quietIn > 0) return quietIn
    if (this.userRequestsInFlight || this.timelineReconcileInFlight.size) return FOREGROUND_INTERACTION_QUIET_MS
    if (this.warming.generation !== scope.generation) this.warming = { generation: scope.generation, pauseMs: 0, budget: { level: 0, at: 0 } }
    // A remote behind a hub's proxy (`{hub}/api/remote/{id}`, this Mac's hub or another one) shares that hub's tunnel.
    const pace = /\/api\/remote\/[^/]+$/.test(scope.serverUrl) ? REMOTE_WARMING_PACE : DIRECT_WARMING_PACE
    const now = Date.now()
    const budgetWait = warmingBudgetWaitMs(this.warming.budget.level, this.warming.budget.at, now, pace.bytesPerMinute)
    if (budgetWait > 0) return budgetWait
    // The shortest remaining cooldown among chats that are behind; returned when none can be read now.
    let cooldownWait: number | null = null
    const open = new Set(this.timelineSubscriptions.keys())
    for (const { session, cachedThrough } of warmChatOrder(this.sessions, open, id => this.cache.latestEventSequence(scope.namespace, id))) {
      const key = `${scope.namespace}\n${session.id}`
      const listed = session.latest_event_seq ?? 0
      const warmed = this.warmedChats.get(key)
      if (listed <= cachedThrough || warmed?.stalledAtSeq === listed) continue
      if (warmed && now - warmed.caughtUpAt < WARMING_CHAT_COOLDOWN_MS) {
        cooldownWait = Math.min(cooldownWait ?? Infinity, warmed.caughtUpAt + WARMING_CHAT_COOLDOWN_MS - now)
        continue
      }
      const started = Date.now()
      try {
        const { bytes, rows, reachedSeq } = await this.warmChat(scope, session.id, cachedThrough, pace)
        if (!this.isValidatedScope(scope)) return null
        const done = Date.now()
        this.warming.budget = { level: warmingBucketLevel(this.warming.budget.level, this.warming.budget.at, done, pace.bytesPerMinute) + bytes, at: done }
        this.warming.pauseMs = nextWarmingPause(pace, this.warming.pauseMs, done - started)
        // A read that brought no rows (the server's newest rows are ones a visible page leaves out) waits until the
        // chat changes again; one an open superseded (rows null) leaves the record as it was.
        if (rows !== null) this.warmedChats.set(key, {
          caughtUpAt: (reachedSeq ?? 0) >= listed ? done : warmed?.caughtUpAt ?? 0,
          stalledAtSeq: rows ? null : listed
        })
      } catch (error) {
        if (!this.isValidatedScope(scope)) return null
        reportStorageError(error)
        appLog('warming', 'chat read failed; it waits until it changes', { sessionId: session.id, error: errorText(error) })
        // The next request backs off as after a slow answer.
        this.warmedChats.set(key, { caughtUpAt: warmed?.caughtUpAt ?? 0, stalledAtSeq: listed })
        this.warming.pauseMs = nextWarmingPause(pace, this.warming.pauseMs, pace.slowMs)
      }
      return this.warming.pauseMs
    }
    return cooldownWait
  }

  /**
   * Brings one chat's cache closer to the server's: the page after it, or, for a backlog longer than an open merges,
   * the window an open shows (older history stays on demand). Returns the bytes read, the rows it brought (null when
   * the page was dropped) and, when it reached the server's newest row, that row's sequence.
   */
  private async warmChat(
    scope: ConnectionScope, sessionId: string, after: number, pace: WarmingPace
  ): Promise<{ bytes: number; rows: number | null; reachedSeq: number | null }> {
    let page = await scope.client.sessionPage(sessionId, { after, limit: pace.pageLimit, tail: false, visible: true, prefetch: true })
    let bytes = JSON.stringify(page).length
    // A profile switch voids this read, and so does any change to this chat's cache meanwhile: an open
    // (reconcileTimelineAndStream) owns the cache while it lasts, and what it wrote, a rewind's tombstone included, is
    // newer than this page. Live rows still buffered for the cache count as written.
    const superseded = () => {
      this.flushEventCache()
      return !this.isValidatedScope(scope) || this.timelineSubscriptions.has(sessionId)
        || this.cache.latestEventSequence(scope.namespace, sessionId) !== after
    }
    // The same rules as an open: a rewind this cache never saw, a server log behind the cache, or a backlog longer
    // than an open merges get the window an open shows.
    const serverRevision = page.session.history_revision ?? 0
    const replace = serverRevision > seenHistoryRevision(this.cache.timelineState(scope.namespace, sessionId)?.historyRevision, page)
      || (page.latest_seq ?? after) < after
      || rawEventSpan(page.events) + (page.events_omitted_after ?? 0) > DELTA_EVENT_LIMIT
    if (replace && !superseded()) {
      page = await this.semanticTimelinePage(scope, sessionId, { limit: INITIAL_SEMANTIC_ITEM_LIMIT, tail: true, visible: true, prefetch: true })
      bytes += JSON.stringify(page).length
    }
    if (superseded()) return { bytes, rows: null, reachedSeq: null }
    if (replace) {
      this.ingestEventsIntoCache(scope, sessionId, page.events, { replace: true })
      this.cache.putTimelineState(scope.namespace, sessionId, Boolean(page.has_more), page.latest_seq, page.total,
        timelinePageNextBefore(page), semanticAttemptSucceeded(page), page.session.history_revision ?? undefined)
    } else {
      this.ingestEventsIntoCache(scope, sessionId, page.events, { reconciledAfter: after })
    }
    // The chat list keeps its own row: the page's session (read state included) is not taken from a warming read.
    this.cache.putQueuedTurns(scope.namespace, sessionId, page.queued_turns ?? [])
    const lastSeq = Math.max(after, eventsEndSeq(page.events))
    if (replace || page.events.length) this.emit('server:timeline', {
      sessionId, source: 'server', mode: replace ? 'replace' : 'merge', warmed: { after },
      profileId: scope.profileId, profileGeneration: scope.generation,
      snapshot: {
        session: page.session, events: page.events, queuedTurns: page.queued_turns ?? [], queuedAsOfSeq: page.latest_seq ?? lastSeq,
        files: [], hasMoreEvents: Boolean(page.has_more), filesTotal: 0, cachedAt: Date.now()
      }
    })
    return { bytes, rows: page.events.length, reachedSeq: (page.events_omitted_after ?? 0) > 0 ? null : page.latest_seq ?? lastSeq }
  }

  private async fetchSubagentSnapshot(
    scope: ConnectionScope,
    sessionId: string,
    options?: { fresh?: boolean }
  ): Promise<{ snapshot: SubagentSnapshot | null; seq: number }> {
    const key = `${scope.generation}:${sessionId}`
    const existing = this.subagentSnapshotInFlight.get(key)
    if (existing && !options?.fresh) return existing
    const seq = (this.subagentSnapshotSeq.get(key) ?? 0) + 1
    this.subagentSnapshotSeq.set(key, seq)
    const task = (async (): Promise<{ snapshot: SubagentSnapshot | null; seq: number }> => {
      try {
        const snapshot = await scope.client.subagents(sessionId)
        this.assertCurrentScope(scope)
        return { snapshot, seq }
      } catch (error) {
        if (error instanceof ServerError && [404, 405, 501].includes(error.status)) return { snapshot: null, seq }
        appLog('timeline', 'subagent snapshot refresh failed', {
          sessionId,
          error: errorText(error)
        })
        return { snapshot: null, seq }
      }
    })()
    this.subagentSnapshotInFlight.set(key, task)
    void task.finally(() => {
      if (this.subagentSnapshotInFlight.get(key) === task) this.subagentSnapshotInFlight.delete(key)
    })
    return task
  }

  private scheduleSubagentSnapshotRefresh(
    scope: ConnectionScope,
    sessionId: string,
    lease: number,
    options?: { fresh?: boolean }
  ): void {
    queueMicrotask(() => {
      const refresh = options
        ? this.refreshSubagentSnapshot(scope, sessionId, lease, options)
        : this.refreshSubagentSnapshot(scope, sessionId, lease)
      void refresh.catch(error => {
        appLog('timeline', 'background subagent snapshot persistence failed', {
          profileId: scope.profileId,
          generation: scope.generation,
          sessionId,
          error: errorText(error)
        })
      })
    })
  }

  private async refreshSubagentSnapshot(
    scope: ConnectionScope,
    sessionId: string,
    lease: number,
    options?: { fresh?: boolean }
  ): Promise<void> {
    const session = this.cache.snapshot(scope.namespace, sessionId)?.session
    if (session?.backend !== 'codex' && session?.backend !== 'claude' && session?.backend !== 'cursor') return
    const { snapshot: subagents, seq } = await this.fetchSubagentSnapshot(scope, sessionId, options)
    if (!subagents || !this.isCurrentTimeline(scope, sessionId, lease)) return
    const key = `${scope.generation}:${sessionId}`
    if (seq < (this.subagentSnapshotAppliedSeq.get(key) ?? 0)) return
    this.subagentSnapshotAppliedSeq.set(key, seq)
    const persistable = persistableSubagentSnapshotEvents(subagents, sessionId)
    if (persistable.dropped > 0) appLog('timeline', 'discarded malformed subagent snapshot events', {
      profileId: scope.profileId,
      generation: scope.generation,
      sessionId,
      dropped: persistable.dropped
    })
    const events = persistable.events.filter(event => event.backend !== 'claude' || (
      event.subagent_kind !== 'local_bash'
      && event.subagent_kind !== 'local_workflow'
      && this.subagentProjector.project(event) !== null
    ))
    if (!events.length) return
    this.flushEventCache()
    this.ingestEventsIntoCache(scope, sessionId, events)
    const snapshot = this.cache.snapshot(scope.namespace, sessionId)
    if (!snapshot || !this.isCurrentTimeline(scope, sessionId, lease)) return
    this.emit('server:timeline', {
      sessionId,
      snapshot,
      source: 'server',
      mode: 'merge',
      profileId: scope.profileId,
      profileGeneration: scope.generation
    })
  }

  /**
   * Children that started before a reconnect (Claude), server-side
   * reconciliation (Codex) and a sub-agent's steps (Cursor) reach the renderer
   * only through the snapshot endpoint, so poll it while the open chat's run
   * is live. The projector's ordering guard keeps a late snapshot from
   * regressing streamed state.
   */
  private syncSubagentPolling(scope: ConnectionScope, sessionId: string, lease: number): void {
    if (!this.sessionRunActive(sessionId)) {
      this.stopSubagentPolling(sessionId)
      return
    }
    if (this.subagentPollTimers.has(sessionId)) return
    this.subagentPollTimers.set(sessionId, setInterval(() => {
      if (!this.isCurrentTimeline(scope, sessionId, lease) || !this.sessionRunActive(sessionId)) {
        this.stopSubagentPolling(sessionId)
        return
      }
      // One request at a time; a slow server skips ticks instead of stacking.
      if (this.subagentSnapshotInFlight.has(`${scope.generation}:${sessionId}`)) return
      void this.refreshSubagentSnapshot(scope, sessionId, lease).catch(error => {
        appLog('timeline', 'subagent snapshot poll failed', { sessionId, error: errorText(error) })
      })
    }, SUBAGENT_POLL_INTERVAL_MS))
  }

  private stopSubagentPolling(sessionId: string): void {
    const timer = this.subagentPollTimers.get(sessionId)
    if (!timer) return
    clearInterval(timer)
    this.subagentPollTimers.delete(sessionId)
  }

  private sessionRunActive(sessionId: string): boolean {
    return Boolean(this.activityHealth.runId(sessionId))
      || (this.health?.active ?? this.health?.active_sessions ?? []).includes(sessionId)
  }

  private async refreshTimelineFiles(scope: ConnectionScope, sessionId: string, force = false): Promise<void> {
    if (!this.isValidatedScope(scope)) return
    const key = `${scope.generation}:${sessionId}`
    if (this.filesRefreshInFlight.has(key)) return
    if (!force && Date.now() - (this.filesRefreshedAt.get(key) ?? 0) < 30_000) return
    this.filesRefreshInFlight.add(key)
    try {
      const before = this.cache.files(scope.namespace, sessionId, FILE_PAGE_LIMIT)
      const page = sessionOwnedFilesPage(
        await scope.client.files(sessionId, 0, FILE_PAGE_LIMIT),
        sessionId
      )
      if (!this.isCurrentScope(scope)) return
      this.cache.putFiles(scope.namespace, sessionId, page.files)
      this.filesRefreshedAt.set(key, Date.now())
      if (!jsonEqual(before, page.files)) this.emit('server:files', {
        sessionId, files: page.files, total: page.total, profileId: scope.profileId, profileGeneration: scope.generation
      })
    } catch (error) {
      if (this.isCurrentScope(scope)) appLog('files', 'background timeline file refresh failed', { sessionId, error: errorText(error) })
    } finally {
      this.filesRefreshInFlight.delete(key)
    }
  }

  /**
   * The one way rows enter the durable cache. Streamed batches, send receipts, catch-up pages,
   * first-open and refresh windows and older pages all pass here: the rows persist, a tombstone
   * prunes its range (recording the history revision it carries) when it first enters, and the
   * queue, file and session caches derive from the rows newer than the tail the cache knew.
   */
  private ingestEventsIntoCache(
    scope: ConnectionScope, sessionId: string, events: readonly Event[],
    options: { replace?: boolean; reconciledAfter?: number } = {}
  ): void {
    if (!events.length) return
    const tailBefore = this.cache.latestEventSequence(scope.namespace, sessionId)
    if (options.replace) {
      // The window replaces every cached row of the chat, so no tombstone range can still hold
      // rows, and the page's own queue and the file list follow from their own sources.
      this.cache.replaceEvents(scope.namespace, sessionId, [...events])
      return
    }
    try {
      if (options.reconciledAfter === undefined) this.cache.putEvents(scope.namespace, sessionId, [...events])
      else this.cache.putEvents(scope.namespace, sessionId, [...events], options.reconciledAfter)
    } finally {
      // A tombstone prunes even when the row write failed (a storage gap), so the cache never
      // keeps rows the server removed; an already-empty range costs one no-op delete.
      for (const event of events) {
        if (event.type === 'history_rewound') this.applyHistoryRewind(scope, sessionId, event.from_seq, event.through_seq, event.history_revision)
      }
    }
    // Rows newer than the tail the cache knew feed the queue, file and session caches; older
    // rows (an older page) change none of them.
    this.applyEventsToCaches(scope, sessionId, events.filter(event => event.seq > tailBefore))
  }

  private applyEventsToCaches(scope: ConnectionScope, sessionId: string, events: readonly Event[]): void {
    if (!events.length) return
    const session = this.sessions.find(candidate => candidate.id === sessionId)
    if (session && this.isCurrentScope(scope)) {
      const updated = events.reduce((value, event) => applyGeminiGoalEvent(applyOpenCodeSessionEvent(value, event), event), session)
      if (updated !== session) this.upsertSession(scope, updated)
    }
    let queued: QueuedTurn[] | null = null
    let nextQueued: QueuedTurn[] | null = null
    let shouldRefreshQueue = false
    let files: Map<string, AgentFile> | null = null

    for (const event of events) {
      if (QUEUE_CACHE_EVENT_TYPES.has(event.type) || isNativeSteerEvent(event) || event.positions) {
        if (!queued) {
          queued = this.cache.queuedTurns(scope.namespace, sessionId)
          nextQueued = queued
        }
        if (event.type === 'queue_snapshot' && event.positions && !nextQueued?.length) {
          shouldRefreshQueue = true
        }
        nextQueued = updateQueuedTurns(nextQueued ?? [], event)
      }
      const safe = isolateSessionEvent(event, sessionId)
      if (!safe) continue
      if (safe.file || safe.artifact) files ??= new Map()
      if (safe.file) files?.set(safe.file.id, safe.file)
      if (safe.artifact) files?.set(safe.artifact.id, safe.artifact)
    }

    if (queued && nextQueued && nextQueued !== queued) {
      this.cache.putQueuedTurns(scope.namespace, sessionId, nextQueued)
    }
    if (files?.size) this.cache.putFiles(scope.namespace, sessionId, [...files.values()])
    if (shouldRefreshQueue && this.isCurrentScope(scope)) void this.queue(sessionId)
  }

  private isCurrentTimeline(scope: ConnectionScope, sessionId: string, lease: number): boolean {
    return this.isCurrentScope(scope) && this.timelineSubscriptions.get(sessionId)?.lease === lease
  }

  private enqueueEventCache(scope: ConnectionScope, event: Event): void {
    const key = `${scope.generation}:${event.session_id}`
    const pending = this.pendingEventCache.get(key) ?? { scope, sessionId: event.session_id, events: [] }
    pending.events.push(event)
    this.pendingEventCache.set(key, pending)
    if (!this.eventCacheTimer) {
      this.eventCacheTimer = setTimeout(() => this.flushEventCache(), EVENT_CACHE_FLUSH_MS)
    }
  }

  /** Mirrors a server-side history rewind in the durable cache and the landmark index. */
  private applyHistoryRewind(
    scope: ConnectionScope, sessionId: string,
    fromSeq: number | null | undefined, throughSeq: number | null | undefined, historyRevision?: number | null
  ): void {
    if (!Number.isSafeInteger(fromSeq) || !Number.isSafeInteger(throughSeq)) return
    // Buffered live events may fall inside the removed range; persist them
    // first so the single range delete below covers them too.
    this.flushEventCache()
    let removed = 0
    try {
      removed = this.cache.removeEventRange(scope.namespace, sessionId, fromSeq!, throughSeq!)
      // The revision lets the next reconcile prove this cache saw every rewind the server made.
      if (Number.isSafeInteger(historyRevision)) this.cache.recordHistoryRevision(scope.namespace, sessionId, historyRevision!)
    } catch (error) {
      reportStorageError(error)
      appLog('cache', 'failed to remove rewound events', {
        profileId: scope.profileId, generation: scope.generation, sessionId, fromSeq, throughSeq, error: errorText(error)
      })
    }
    // A range that held nothing (a tombstone seen again, or a window that replaced the rows)
    // leaves the landmark index and the file list as they are.
    if (!removed) return
    this.timelineIndexes.delete(`${scope.namespace}:${sessionId}`)
    // The server deletes the artifacts of rewound turns; bypass the 30 s throttle so they leave the file list now.
    void this.refreshTimelineFiles(scope, sessionId, true)
  }

  private flushEventCache(): void {
    if (this.eventCacheTimer) clearTimeout(this.eventCacheTimer)
    this.eventCacheTimer = null
    const pending = this.pendingEventCache
    this.pendingEventCache = new Map()
    for (const { scope, sessionId, events } of pending.values()) {
      try {
        this.ingestEventsIntoCache(scope, sessionId, events)
      } catch (error) {
        reportStorageError(error)
        appLog('cache', 'failed to persist streamed events', {
          profileId: scope.profileId, generation: scope.generation, sessionId, count: events.length, error: errorText(error)
        })
      }
    }
  }

  private async codexRequest<T>(request: (scope: ConnectionScope) => Promise<T>): Promise<T> {
    return this.providerRequest(request)
  }

  private async providerRequest<T>(request: (scope: ConnectionScope) => Promise<T>): Promise<T> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const result = await request(scope)
    this.assertCurrentScope(scope)
    return result
  }

  private pinSyncContext(scope: ConnectionScope, sessionId: string): PinSyncContext {
    return {
      queueKey: `${scope.profileId}:${scope.generation}:${sessionId}`,
      sessionId,
      namespace: () => scope.namespace,
      connect: async () => {
        await this.ensureValidatedScope(scope)
        this.assertCurrentScope(scope)
        const capability = this.health?.capabilities?.pinned_items
        if (!(capability?.available === true && Number(capability.version) >= 1)) return null
        const checked = async <T>(operation: Promise<T>): Promise<T> => {
          const result = await operation
          this.assertCurrentScope(scope)
          return result
        }
        return {
          list: requestedSessionId => checked(scope.client.pinnedItems(requestedSessionId)),
          put: (item, expectedRevision) => checked(scope.client.putPinnedItem(item, expectedRevision)),
          remove: (requestedSessionId, itemId, expectedRevision) => (
            checked(scope.client.removePinnedItem(requestedSessionId, itemId, expectedRevision))
          )
        }
      },
      assertCurrent: () => this.assertCurrentScope(scope),
      isCurrent: () => this.isCurrentScope(scope),
      shouldDefer: pinSyncCanDefer,
      prepareLegacy: item => normalizePinnedItemForSync(item, sessionId),
      deferred: error => appLog('pins', 'server sync deferred; retaining local pin state', {
        profileId: scope.profileId,
        sessionId,
        error: errorText(error)
      })
    }
  }

  private async refreshPinsFromNotice(scope: ConnectionScope, sessionId: string, minimumRevision?: number): Promise<void> {
    try {
      const context = this.pinSyncContext(scope, sessionId)
      const pins = await this.pinSync.list(context, minimumRevision)
      this.assertCurrentScope(scope)
      this.emit('server:pins', {
        profileId: scope.profileId,
        profileGeneration: scope.generation,
        serverIdentity: this.settings.getProfile(scope.profileId)?.serverIdentity ?? null,
        sessionId,
        pins,
        revision: this.pinSync.revision(context)
      })
    } catch (error) {
      if (this.isCurrentScope(scope)) appLog('pins', 'live pin refresh was superseded or failed', {
        profileId: scope.profileId,
        sessionId,
        error: errorText(error)
      })
    }
  }

  private captureScope(): ConnectionScope { return this.scope }

  private profileScopeMatches(profileId: string, profileGeneration: number): boolean {
    const scope = this.captureScope()
    return scope.profileId === profileId && scope.generation === profileGeneration
  }

  private requireProfileScope(profileId: string, profileGeneration: number): ConnectionScope {
    const scope = this.captureScope()
    if (scope.profileId !== profileId || scope.generation !== profileGeneration) throw staleProfileError()
    return scope
  }

  private requireWorkspaceScope(expected: WorkspaceProfileScope): ConnectionScope {
    const scope = this.requireProfileScope(expected.profileId, expected.profileGeneration)
    const identity = this.settings.getProfile(scope.profileId)?.serverIdentity ?? null
    if (identity !== (expected.serverIdentity ?? null)) throw staleProfileError()
    return scope
  }

  private isCurrentScope(scope: ConnectionScope): boolean {
    return this.scope === scope && this.profileGeneration === scope.generation && this.activeProfileId === scope.profileId
  }

  private isValidatedScope(scope: ConnectionScope): boolean {
    return this.isCurrentScope(scope) && this.validatedGeneration === scope.generation
  }

  private assertCurrentScope(scope: ConnectionScope): void {
    if (!this.isCurrentScope(scope)) throw staleProfileError()
  }

  private captureRendererGrantEpoch(rendererId: number): number {
    if (!Number.isSafeInteger(rendererId) || rendererId <= 0) throw new Error('The upload renderer is invalid.')
    const epoch = this.rendererGrantEpochs.get(rendererId)
    if (epoch === undefined) throw new Error('The upload renderer is no longer available.')
    return epoch
  }

  private assertRendererGrantEpoch(rendererId: number, epoch: number): void {
    if (this.rendererGrantEpochs.get(rendererId) !== epoch) {
      throw new Error('The upload renderer changed before the file operation completed.')
    }
  }

  private invalidateRendererFileGrants(rendererId: number, destroyed: boolean): void {
    if (!Number.isSafeInteger(rendererId) || rendererId <= 0) return
    this.abortRendererFileOperations(rendererId)
    this.fileUploadGrants.revokeRenderer(rendererId)
    if (destroyed) this.rendererGrantEpochs.delete(rendererId)
    else this.rendererGrantEpochs.set(rendererId, (this.rendererGrantEpochs.get(rendererId) ?? 0) + 1)
  }

  private beginRendererFileOperation(rendererId: number, epoch: number): {
    signal: AbortSignal
    release: () => void
  } {
    this.assertRendererGrantEpoch(rendererId, epoch)
    const controller = new AbortController()
    const controllers = this.rendererFileOperations.get(rendererId) ?? new Set<AbortController>()
    controllers.add(controller)
    this.rendererFileOperations.set(rendererId, controllers)
    let released = false
    return {
      signal: controller.signal,
      release: () => {
        if (released) return
        released = true
        controllers.delete(controller)
        if (!controllers.size && this.rendererFileOperations.get(rendererId) === controllers) {
          this.rendererFileOperations.delete(rendererId)
        }
      }
    }
  }

  private abortRendererFileOperations(rendererId: number): void {
    const controllers = this.rendererFileOperations.get(rendererId)
    if (!controllers) return
    this.rendererFileOperations.delete(rendererId)
    for (const controller of controllers) controller.abort(new Error('The upload renderer is no longer available.'))
    controllers.clear()
  }

  private abortAllRendererFileOperations(): void {
    let firstError: unknown
    for (const rendererId of [...this.rendererFileOperations.keys()]) {
      try { this.abortRendererFileOperations(rendererId) }
      catch (error) { firstError ??= error }
    }
    if (firstError) throw firstError
  }

  private ensureClipboardStagingDirectory(): string {
    const existing = this.clipboardStagingDirectory
    if (existing && existsSync(existing)) return existing
    this.scavengeStaleClipboardDirectories()
    const directory = mkdtempSync(join(this.clipboardTempRoot, 'AgentsDockClipboard-'))
    chmodSync(directory, 0o700)
    this.clipboardStagingDirectory = directory
    return directory
  }

  private scavengeStaleClipboardDirectories(): void {
    if (this.clipboardStagingScavenged) return
    this.clipboardStagingScavenged = true
    const currentUid = process.getuid?.()
    const windows = process.platform === 'win32'
    // Windows does not expose POSIX ownership or mode bits through Node. Its
    // per-user temp directory supplies the ownership boundary instead.
    if (!windows && currentUid === undefined) return
    let names: string[]
    try { names = readdirSync(this.clipboardTempRoot) } catch { return }
    const cutoff = Date.now() - STALE_CLIPBOARD_DIRECTORY_AGE_MS
    for (const name of names) {
      if (!/^AgentsDockClipboard-[A-Za-z0-9]{6}$/.test(name)) continue
      const directory = join(this.clipboardTempRoot, name)
      try {
        const info = lstatSync(directory)
        if (
          !info.isDirectory()
          || info.isSymbolicLink()
          || (!windows && (
            info.uid !== currentUid
            || (info.mode & 0o077) !== 0
            || (info.mode & 0o700) !== 0o700
          ))
          || info.mtimeMs > cutoff
        ) continue
        rmSync(directory, { recursive: true, force: true })
      } catch { /* stale staging cleanup is best effort */ }
    }
  }

  private retainStagedClipboardFile(path: string): () => void {
    const staged = this.stagedClipboardFiles.get(path)
    if (!staged) return () => undefined
    staged.activeUses += 1
    let released = false
    return () => {
      if (released) return
      released = true
      staged.activeUses = Math.max(0, staged.activeUses - 1)
      if (staged.cleanupRequested && staged.activeUses === 0) this.removeStagedClipboardFile(staged)
    }
  }

  private requestStagedClipboardCleanup(path: string): void {
    const staged = this.stagedClipboardFiles.get(path)
    if (!staged) {
      rmSync(path, { force: true })
      return
    }
    staged.cleanupRequested = true
    if (staged.activeUses === 0) this.removeStagedClipboardFile(staged)
  }

  private removeStagedClipboardFile(staged: StagedClipboardFile): void {
    if (this.stagedClipboardFiles.get(staged.path) !== staged) return
    this.stagedClipboardFiles.delete(staged.path)
    rmSync(staged.path, { force: true })
    if (staged.cleanupDir) rmSync(staged.cleanupDir, { recursive: true, force: true })
  }

  private removeClipboardStagingDirectory(): void {
    const directory = this.clipboardStagingDirectory
    this.clipboardStagingDirectory = null
    this.stagedClipboardFiles.clear()
    if (directory) rmSync(directory, { recursive: true, force: true })
  }

  private async ensureValidatedScope(scope: ConnectionScope): Promise<void> {
    if (this.profileResetIsPending(scope)) {
      throw new Error('This server profile is waiting for its prior identity reset to finish. Retry the identity reset before reconnecting.')
    }
    if (this.isValidatedScope(scope)) return
    await this.refreshAll(true, false, scope)
    this.assertCurrentScope(scope)
    if (!this.isValidatedScope(scope)) throw this.unvalidatedScopeError(scope)
  }

  private unvalidatedScopeError(scope: ConnectionScope): Error {
    // An announced refresh that joined an in-flight background probe resolves without
    // throwing when that probe fails; the recorded failure is the reason the user needs.
    const reason = this.profileRuntime.get(scope.profileId)?.lastConnectionError
    if (!reason) return new Error('The server profile has not passed its identity check.')
    const name = this.settings.getProfile(scope.profileId)?.name ?? scope.profileId
    return new Error(`Health check for “${name}” failed, so the request was not sent: ${reason}`)
  }

  private async withScope<T>(fn: (client: AgentServerClient) => Promise<T>): Promise<T> {
    const scope = this.captureScope()
    await this.ensureValidatedScope(scope)
    const result = await fn(scope.client)
    // load-bearing: the profile may have switched while the request was in flight; a reply
    // from a retired scope must not be handed back as if it belonged to the current profile.
    this.assertCurrentScope(scope)
    return result
  }

  private async withWorkspaceScope<T>(expected: WorkspaceProfileScope, fn: (client: AgentServerClient) => Promise<T>): Promise<T> {
    const scope = this.requireWorkspaceScope(expected)
    await this.ensureValidatedScope(scope)
    // load-bearing: ensureValidatedScope yields; re-check before the request is issued and
    // again after it so a retired scope never contacts the server or returns a reply.
    this.assertCurrentScope(scope)
    const result = await fn(scope.client)
    this.assertCurrentScope(scope)
    return result
  }

  private activateProfile(
    profileId: string,
    persist: boolean,
    force: boolean,
    preparedClient?: AgentServerClient,
    afterPreviousScopeRetired?: () => void,
    namespaceOverride?: string,
    resetPendingNamespaces?: readonly string[]
  ): ConnectionScope {
    this.requireProfileNotRemoving(profileId)
    let profile = this.settings.getProfile(profileId)
    if (!profile) {
      preparedClient?.dispose()
      throw new Error(`Unknown server profile: ${profileId}`)
    }
    if (!force && profileId === this.activeProfileId) {
      preparedClient?.dispose()
      return this.captureScope()
    }
    this.profileSelectionIntent += 1

    this.invalidateProfileHealthProbe(profileId)
    const nextServerUrl = this.settings.serverUrl(profileId)
    const nextClient = preparedClient ?? this.clientFactory(nextServerUrl, this.settings.accessToken(profileId))
    if (persist) {
      try { this.settings.setActiveProfile(profileId) }
      catch (error) {
        try { nextClient.dispose() } catch { /* prospective cleanup is best effort */ }
        throw error
      }
    }

    const previous = this.captureScope()
    this.profileTransitionWarning = null
    this.profileGeneration += 1
    this.cancelBackgroundApplyQuietWaiters()
    this.profileResetPending = resetPendingNamespaces
      ? { profileId, generation: this.profileGeneration, retiredNamespaces: [...resetPendingNamespaces] }
      : null
    let retirementError: unknown
    const retire = (operation: () => void): void => {
      retirementError = attemptCleanup(retirementError, operation)
    }
    // The generation fence is already active. From here onward every old
    // resource is retired independently so one hostile/buggy close callback
    // cannot prevent a coherent replacement scope from being installed.
    // Side chats own independent transports and survive ordinary navigation.
    retire(() => this.flushEventCache())
    retire(() => this.closeAllTimelineSubscriptions())
    retire(() => this.stopEmergencyStream())
    retire(() => this.stopGroupChatStream())
    retire(() => this.mailHints.retire())
    this.focusedSessionId = null
    retire(() => this.disconnectAllTerminals())
    this.terminalLeases.clear()
    retire(() => this.portTunnels.disposeAll())
    retire(() => this.disposeBrowserProxies())
    retire(() => this.subagentProjector.reset())
    retire(() => this.abortAllRendererFileOperations())
    const previousClientAvailable = this.clientAvailable
    this.clientAvailable = false
    if (previousClientAvailable && previous.client !== nextClient) retire(() => previous.client.dispose())
    if (this.eventCacheTimer) clearTimeout(this.eventCacheTimer)
    this.eventCacheTimer = null
    this.pendingEventCache.clear()
    this.refreshInFlight.clear()
    this.runtimeRefreshInFlight.clear()
    this.subagentSnapshotInFlight.clear()
    this.subagentSnapshotSeq.clear()
    this.subagentSnapshotAppliedSeq.clear()
    this.filesRefreshInFlight.clear()
    this.filesRefreshedAt.clear()
    this.fileDownloads.clear()
    retire(() => this.fileUploadGrants.clear())
    retire(() => this.removeClipboardStagingDirectory())
    this.timelineIndexes.clear()
    if (this.searchBackfillTimer) clearTimeout(this.searchBackfillTimer)
    this.searchBackfillTimer = null
    this.healthFailureCount = 0
    this.lastHubRemotesKey = null
    this.validatedGeneration = null
    this.lastSyncState = ''
    this.runtimeRefreshNextAt = 0

    let transitionError: unknown
    if (afterPreviousScopeRetired) {
      try { afterPreviousScopeRetired() }
      catch (error) { transitionError = error }
    }
    try {
      const persistedProfile = this.settings.getProfile(profileId)
      if (!persistedProfile) throw new Error(`Unknown server profile: ${profileId}`)
      profile = persistedProfile
    } catch (error) {
      transitionError ??= error
    }

    this.activeProfileId = profileId
    this.serverId = namespaceOverride ?? profileNamespace(profile)
    this.client = nextClient
    this.clientAvailable = true
    this.scope = {
      profileId,
      generation: this.profileGeneration,
      serverUrl: nextServerUrl,
      namespace: this.serverId,
      client: nextClient
    }
    let installationError: unknown
    try {
      if (resetPendingNamespaces) {
        this.sessions = []
        this.jobs = []
        this.runtimeCatalog = null
        this.health = null
        this.focusedSessionId = null
      } else {
        this.loadScopeCache(this.scope)
      }
    }
    catch (error) {
      installationError = error
      this.sessions = []
      this.jobs = []
      this.runtimeCatalog = null
      this.health = null
      this.focusedSessionId = null
    }
    try {
      this.setProfileRuntime(profileId, {
        connectionState: 'connecting',
        lastConnectionError: null,
        lastConnectionCheckedAt: null
      })
      this.emitProfiles()
      this.scheduleSearchBackfill()
      if (this.running) queueMicrotask(() => this.requestInactiveProfileHealthSweep())
    } catch (error) {
      installationError ??= error
    }
    const activationError = transitionError ?? retirementError ?? installationError
    if (activationError) {
      this.recordProfileTransitionWarning(transitionError
        ? `The server profile reopened, but its prior identity could not be reset safely: ${errorText(activationError)}`
        : installationError
          ? `The server profile changed, but its local cache could not be loaded: ${errorText(activationError)}`
          : `The server profile changed, but an old connection resource could not be closed cleanly: ${errorText(activationError)}`)
      appLog('profiles', 'profile activated with a retirement error', {
        profileId,
        generation: this.profileGeneration,
        error: errorText(activationError)
      })
    }
    return this.scope
  }

  private recordProfileTransitionWarning(message: string): void {
    this.profileTransitionWarning = this.profileTransitionWarning
      ? `${this.profileTransitionWarning} ${message}`
      : message
  }

  private async cleanupRetiredProfileAuthority(
    profileId: string,
    retiredNamespaces: readonly string[]
  ): Promise<string | null> {
    this.disposeZedTunnel(profileId)
    this.sideQuestions.cancelProfile(profileId)
    const namespaces = [...new Set([
      ...(this.pendingProfileAuthorityNamespaces.get(profileId) ?? []),
      ...retiredNamespaces
    ].map(value => value.trim()).filter(Boolean))]
    const cleanup = (async (): Promise<string | null> => {
      const failures: string[] = []
      try {
        // A reset is already durably committed before this helper is entered.
        // Never invoke the returned rollback handle: restoring the retired Hub
        // binding after cache deletion would re-establish stale authority.
        const result = await this.removeTeamHubProfile(profileId)
        if (result?.cleanupWarning) failures.push(result.cleanupWarning)
      } catch (error) {
        failures.push(`Teamspace cleanup failed: ${errorText(error)}`)
      }
      try {
        this.cache.removeServerNamespaces(namespaces)
        this.canvasCache.removeServerNamespaces(namespaces)
      } catch (error) {
        failures.push(`workspace cache cleanup failed: ${errorText(error)}`)
      }
      await this.sweepProfileBrowserPartitions(profileId, namespaces)
      if (failures.length) {
        this.pendingProfileAuthorityNamespaces.set(profileId, namespaces)
        return failures.join(' ')
      }
      try {
        this.settings.setRetiredServerNamespaces(profileId, [])
        this.pendingProfileAuthorityNamespaces.delete(profileId)
      } catch (error) {
        this.pendingProfileAuthorityNamespaces.set(profileId, namespaces)
        return `retired cache cleanup state could not be cleared: ${errorText(error)}`
      }
      return null
    })()
    return cleanup
  }

  private withProfileAuthorityOperation<T>(profileId: string, operation: () => Promise<T>): Promise<T> {
    const previous = this.profileAuthorityOperations.get(profileId) ?? null
    let release!: () => void
    const own = new Promise<void>(resolve => { release = resolve })
    this.profileAuthorityOperations.set(profileId, own)
    const run = async (): Promise<T> => {
      // The reservation is installed synchronously before any await. If this
      // is the first caller, invoke the operation immediately so rapid UI
      // switches retain their existing last-call-wins lifecycle semantics.
      if (previous) await previous
      try {
        return await operation()
      } finally {
        release()
        if (this.profileAuthorityOperations.get(profileId) === own) {
          this.profileAuthorityOperations.delete(profileId)
        }
      }
    }
    return run()
  }

  private profileResetIsPending(scope: ConnectionScope): boolean {
    return this.profileResetPending?.profileId === scope.profileId
      && this.profileResetPending.generation === scope.generation
  }

  private requireProfileNotRemoving(profileId: string): void {
    if (this.profileRemovals.has(profileId)) {
      throw new Error('This server profile is already being removed.')
    }
  }

  private replaceScopeNamespace(scope: ConnectionScope, namespace: string): ConnectionScope {
    this.assertCurrentScope(scope)
    this.flushEventCache()
    this.runtimeRefreshNextAt = 0
    this.serverId = namespace
    scope.namespace = namespace
    this.loadScopeCache(scope)
    this.emitProfiles()
    this.emitSessions(scope, this.sessions)
    this.emitJobs(scope, this.jobs)
    if (this.runtimeCatalog) this.emitRuntime(scope, this.runtimeCatalog)
    return scope
  }

  private loadScopeCache(scope: ConnectionScope): void {
    this.sessions = this.cache.sessions(scope.namespace)
    this.seenEmergencyAlertIds = new Set<string>()
    this.decidedTurnEnds.clear()
    this.polledAgentSeq = null
    this.polledAgentWatermark = 0
    for (const session of this.sessions) {
      const alertId = session.emergency_alert?.status === 'active'
        ? session.emergency_alert.id
        : ''
      if (alertId) rememberEmergencyAlertId(this.seenEmergencyAlertIds, alertId)
    }
    this.jobs = this.cache.jobs(scope.namespace)
    const cachedRuntime = this.cache.preference(scope.namespace, RUNTIME_CATALOG_CACHE_KEY, null as RuntimeCatalog | null)
    this.runtimeCatalog = runtimeCatalogHasSelectableModels(cachedRuntime) ? cachedRuntime : null
    this.runtimeRefreshNextAt = this.runtimeCatalog ? Date.now() + RUNTIME_CATALOG_REFRESH_MS : 0
    this.health = null
    this.focusedSessionId = this.cache.preference(scope.namespace, 'selectedSessionId', null as string | null)
  }

  private loadCachedBootstrap(scope: ConnectionScope): ProfileBootstrapPayload {
    this.assertCurrentScope(scope)
    let warning = this.profileTransitionWarning
    const resetPending = this.profileResetIsPending(scope)
    const cacheValue = <T>(read: () => T, fallback: T): T => {
      try { return read() }
      catch (error) {
        warning ??= `The server profile changed, but its local cache could not be loaded: ${errorText(error)}`
        return fallback
      }
    }
    if (!resetPending && !this.sessions.length && cacheValue(() => this.cache.serverSummary(scope.namespace).sessionCount, 0)) {
      this.sessions = cacheValue(() => this.cache.sessions(scope.namespace), [])
    }
    if (!resetPending && !this.jobs.length) this.jobs = cacheValue(() => this.cache.jobs(scope.namespace), [])
    this.profileTransitionWarning = null
    return {
      settings: this.settings.publicSettings(),
      storageFull: localStorageWasFull(),
      health: this.health,
      mailHints: this.mailHints.projection(scope.profileId, scope.generation),
      sessions: this.sessions,
      jobs: this.jobs,
      runtimeCatalog: this.runtimeCatalog,
      selectedSessionId: this.focusedSessionId,
      ...(resetPending ? { folderOrder: [], sharedFolderOrder: false } : this.folderOrderProjection(scope.namespace)),
      collapsedFolders: resetPending ? [] : cacheValue(() => this.cache.preference(scope.namespace, 'collapsedFolders', [] as string[]), []),
      // Never restored: the user wants Archived collapsed by default, and expanding it is a per-session choice.
      archivedCollapsed: true,
      activeProfileId: scope.profileId,
      profiles: this.publicProfiles(),
      profileGeneration: scope.generation,
      ...(warning ? { profileTransitionWarning: warning } : {})
    }
  }

  private reconcileStoredProfileCache(profile: PublicServerProfile): void {
    const fallback = fallbackNamespace(profile.id)
    const legacyURL = profile.serverUrl
    try {
      if (legacyURL !== fallback) this.cache.mergeServerNamespace(legacyURL, fallback)
      if (profile.serverIdentity && profile.serverIdentity !== fallback) {
        this.cache.mergeServerNamespace(fallback, profile.serverIdentity)
      }
    } catch (error) {
      const message = `Cached workspace reconciliation failed: ${errorText(error)}`
      this.setProfileRuntime(profile.id, { connectionState: 'cached', lastConnectionError: message })
      appLog('cache', 'profile cache reconciliation retained both namespaces', {
        profileId: profile.id,
        legacyURL,
        fallback,
        serverIdentity: profile.serverIdentity,
        error: errorText(error)
      })
    }
  }

  private refreshInactiveProfileHealth(): Promise<void> {
    const existing = this.profileHealthSweepInFlight
    if (existing) return existing
    // Re-publish first so a machine waking from sleep cannot retain a stale green dot
    // while the bounded probes are in flight.
    this.emitProfiles()
    const epoch = this.profileHealthSweepEpoch
    const profileIds = this.settings.listProfiles()
      .map(profile => profile.id)
      .filter(profileId => profileId !== this.activeProfileId && !this.pendingProfileAuthorityNamespaces.has(profileId))
    const task = this.performInactiveProfileHealthSweep(profileIds, epoch)
    this.profileHealthSweepInFlight = task
    return task.finally(() => {
      if (this.profileHealthSweepInFlight === task) this.profileHealthSweepInFlight = null
    })
  }

  private requestInactiveProfileHealthSweep(): void {
    const existing = this.profileHealthSweepInFlight
    if (!existing) {
      void this.refreshInactiveProfileHealth()
      return
    }
    if (this.profileHealthSweepRescanRequested) return
    this.profileHealthSweepRescanRequested = true
    const rescan = (): void => {
      if (!this.profileHealthSweepRescanRequested) return
      this.profileHealthSweepRescanRequested = false
      if (this.running) void this.refreshInactiveProfileHealth()
    }
    void existing.then(rescan, rescan)
  }

  private async performInactiveProfileHealthSweep(profileIds: string[], epoch: number): Promise<void> {
    let index = 0
    const worker = async (): Promise<void> => {
      while (epoch === this.profileHealthSweepEpoch) {
        const profileId = profileIds[index++]
        if (!profileId) return
        await this.probeInactiveProfileHealth(profileId, epoch)
      }
    }
    await Promise.all(Array.from(
      { length: Math.min(INACTIVE_PROFILE_HEALTH_MAX_CONCURRENCY, profileIds.length) },
      () => worker()
    ))
  }

  private probeInactiveProfileHealth(profileId: string, epoch: number): Promise<void> {
    if (
      profileId === this.activeProfileId
      || !this.settings.getProfile(profileId)
      || this.pendingProfileAuthorityNamespaces.has(profileId)
    ) return Promise.resolve()
    const existing = this.profileHealthProbeInFlight.get(profileId)
    if (existing) return existing
    const revision = this.profileHealthProbeRevision.get(profileId) ?? 0
    const task = this.performInactiveProfileHealthProbe(profileId, revision, epoch)
    this.profileHealthProbeInFlight.set(profileId, task)
    return task.finally(() => {
      if (this.profileHealthProbeInFlight.get(profileId) === task) this.profileHealthProbeInFlight.delete(profileId)
    })
  }

  private async performInactiveProfileHealthProbe(profileId: string, revision: number, epoch: number): Promise<void> {
    let client: AgentServerClient | null = null
    try {
      if (this.pendingProfileAuthorityNamespaces.has(profileId)) return
      const credentialRevision = this.settings.connectionRevision(profileId)
      const token = await this.profileHealthAccessToken(profileId)
      if (!this.profileHealthProbeIsCurrent(profileId, revision, epoch)
        || this.settings.connectionRevision(profileId) !== credentialRevision) return
      client = this.clientFactory(this.settings.serverUrl(profileId), token)
      this.profileHealthProbeClients.set(profileId, client)
      const health = await this.profileHealthWithTimeout(profileId, client)
      if (!this.profileHealthProbeIsCurrent(profileId, revision, epoch)
        || this.settings.connectionRevision(profileId) !== credentialRevision) return
      if (health.ok !== true) throw new Error('Server health check reported unavailable.')
      const profile = this.settings.getProfile(profileId)
      if (!profile) return
      const expectedIdentity = profile.serverIdentity?.trim() || null
      const actualIdentity = health.server_identity?.trim() || null
      if (expectedIdentity && actualIdentity !== expectedIdentity) {
        if (actualIdentity && this.isHubRemoteProfile(profile.serverUrl) && this.profileSwitchesInFlight === 0) {
          // The manual reset of an inactive profile; the next activation pins the new identity.
          await this.updateServer(profileId, { resetServerIdentity: true })
          return
        }
        throw new Error(`Server identity changed from ${expectedIdentity} to ${actualIdentity ?? 'an unverified server'}. Confirm the change before reconnecting this profile.`)
      }
      const serverVersion = health.server_version?.trim() || null
      const connectionState = connectionStateForHealth(health)
      this.setProfileRuntime(profileId, {
        connectionState: expectedIdentity ? connectionState : 'cached',
        lastConnectionError: expectedIdentity ? connectionWarningForHealth(health) : null,
        lastConnectionCheckedAt: Date.now(),
        ...(serverVersion ? { serverVersion } : {})
      })
      if (expectedIdentity && actualIdentity === expectedIdentity) {
        this.onServerReachable?.(profileId, health)
        this.ensureInactiveEmergencyStream(
          profileId,
          revision,
          health,
          expectedIdentity,
          token,
        )
        // A remote deleted, reordered or renamed on the hub while another profile is active must show in the switcher.
        const remotes = health.capabilities?.remote_servers_v1
        const remotesKey = remotes && hubRemotesKey(remotes.ids, remotes.hidden, remotes.names)
        if (profile.serverUrl === this.hubUrl() && remotes?.available && remotesKey !== this.lastHubRemotesKey) {
          await this.reconcileHubRemotes({ profileId, serverUrl: profile.serverUrl, client }, () => this.profileHealthProbeIsCurrent(profileId, revision, epoch), remotesKey)
            .catch(error => appLog('hub', 'remote reconcile failed', { message: errorText(error) }))
        }
      } else {
        this.stopInactiveEmergencyStream(profileId)
      }
    } catch (error) {
      if (!this.profileHealthProbeIsCurrent(profileId, revision, epoch)) return
      this.stopInactiveEmergencyStream(profileId)
      this.setProfileRuntime(profileId, {
        connectionState: 'offline',
        lastConnectionError: errorText(error),
        lastConnectionCheckedAt: Date.now()
      })
    } finally {
      if (client) this.disposeProfileHealthProbeClient(profileId, client)
    }
    if (this.profileHealthProbeIsCurrent(profileId, revision, epoch)) this.emitProfiles()
  }

  private async profileHealthWithTimeout(profileId: string, client: AgentServerClient): Promise<Health> {
    const timeoutMs = this.isHubRemoteProfile(this.settings.serverUrl(profileId))
      ? INACTIVE_HUB_REMOTE_HEALTH_TIMEOUT_MS
      : INACTIVE_PROFILE_HEALTH_TIMEOUT_MS
    let timer: NodeJS.Timeout | null = null
    const timeout = new Promise<never>((_resolve, reject) => {
      timer = setTimeout(() => {
        this.disposeProfileHealthProbeClient(profileId, client)
        reject(new Error(`Server health check timed out after ${timeoutMs / 1000} seconds.`))
      }, timeoutMs)
    })
    try {
      return await Promise.race([client.health(), timeout])
    } finally {
      if (timer) clearTimeout(timer)
    }
  }

  private profileHealthProbeIsCurrent(profileId: string, revision: number, epoch: number): boolean {
    return epoch === this.profileHealthSweepEpoch
      && revision === (this.profileHealthProbeRevision.get(profileId) ?? 0)
      && profileId !== this.activeProfileId
      && Boolean(this.settings.getProfile(profileId))
  }

  private async profileHealthAccessToken(profileId: string): Promise<string> {
    const revision = this.settings.connectionRevision(profileId)
    const probeRevision = this.profileHealthProbeRevision.get(profileId) ?? 0
    const epoch = this.profileHealthSweepEpoch
    const cached = this.profileHealthAccessTokens.get(profileId)
    if (cached?.revision === revision) return cached.token
    const token = await this.settings.accessTokenForConnectionAsync(profileId)
    if (this.settings.connectionRevision(profileId) !== revision
      || (this.profileHealthProbeRevision.get(profileId) ?? 0) !== probeRevision
      || this.profileHealthSweepEpoch !== epoch) throw staleProfileError()
    this.profileHealthAccessTokens.set(profileId, { revision, token })
    return token
  }

  private invalidateProfileHealthProbe(profileId: string): void {
    this.profileHealthProbeRevision.set(profileId, (this.profileHealthProbeRevision.get(profileId) ?? 0) + 1)
    const client = this.profileHealthProbeClients.get(profileId)
    if (client) this.disposeProfileHealthProbeClient(profileId, client)
    this.profileHealthProbeInFlight.delete(profileId)
    this.stopInactiveEmergencyStream(profileId)
  }

  private invalidateAllProfileHealthProbes(): void {
    this.profileHealthSweepEpoch += 1
    this.profileHealthSweepInFlight = null
    this.profileHealthSweepRescanRequested = false
    const profileIds = new Set([
      ...this.settings.listProfiles().map(profile => profile.id),
      ...this.profileHealthProbeClients.keys(),
      ...this.profileHealthProbeInFlight.keys(),
      ...this.inactiveEmergencyStreams.keys()
    ])
    for (const profileId of profileIds) this.invalidateProfileHealthProbe(profileId)
  }

  private disposeProfileHealthProbeClient(profileId: string, client: AgentServerClient): void {
    if (this.profileHealthProbeClients.get(profileId) !== client) return
    this.profileHealthProbeClients.delete(profileId)
    client.dispose()
  }

  private runtimeForProfile(profileId: string, metadata?: Pick<PublicServerProfile, 'id' | 'serverIdentity'>): ServerProfileRuntimeState {
    const profile = metadata ?? this.settings.getProfileMetadata(profileId)
    const namespace = profile ? profileNamespace(profile) : fallbackNamespace(profileId)
    const summary = this.cache.serverSummary(namespace)
    const runtime = this.profileRuntime.get(profileId)
    const checkedAt = runtime?.lastConnectionCheckedAt ?? null
    const inactiveConnectionState = profileId !== this.activeProfileId
      && checkedAt !== null
      && Date.now() - checkedAt <= INACTIVE_PROFILE_HEALTH_FRESH_MS
      && (runtime?.connectionState === 'online' || runtime?.connectionState === 'degraded' || runtime?.connectionState === 'offline')
      ? runtime.connectionState
      : 'cached'
    return {
      connectionState: profileId === this.activeProfileId
        ? runtime?.connectionState ?? 'cached'
        : inactiveConnectionState,
      cachedUnreadCount: summary.unreadCount,
      lastConnectionError: runtime?.lastConnectionError ?? null,
      serverVersion: runtime?.serverVersion ?? this.cache.preference(namespace, SERVER_VERSION_CACHE_KEY, null),
      lastConnectionCheckedAt: checkedAt
    }
  }

  private persistServerUpdate(profileId: string, patch: UpdateServerProfilePatch): PublicServerProfile {
    const previous = this.settings.getProfile(profileId)
    if (!previous) throw new Error(`Unknown server profile: ${profileId}`)
    const { resetServerIdentity, ...storedPatch } = patch
    const retiredNamespaces = resetServerIdentity
      ? [...new Set([
          ...this.settings.retiredServerNamespaces(profileId),
          ...(this.pendingProfileAuthorityNamespaces.get(profileId) ?? []),
          fallbackNamespace(profileId),
          previous.serverIdentity?.trim() || ''
        ].filter(Boolean))]
      : undefined
    const profile = this.settings.updateProfile(profileId, {
      ...storedPatch,
      ...(resetServerIdentity ? { serverIdentity: null, retiredServerNamespaces: retiredNamespaces } : {})
    })
    if (profileConnectionChanged(previous, patch)) this.sideQuestions.cancelProfile(profileId)
    if (retiredNamespaces?.length) this.pendingProfileAuthorityNamespaces.set(profileId, retiredNamespaces)
    if (patch.accessToken !== undefined) this.profileHealthAccessTokens.delete(profileId)
    return profile
  }

  /**
   * Hub remote profiles hold a copy of the hub's token (reconcileHubRemotes); a new hub token must reach
   * them, or every remote connection fails with 401.
   */
  private copyHubTokenToRemotes(token: string): void {
    for (const remote of this.settings.listProfiles()) {
      if (!isHubRemoteUrl(this.hubUrl(), remote.serverUrl)) continue
      this.persistServerUpdate(remote.id, { accessToken: token })
      if (remote.id === this.activeProfileId) void this.runBackgroundRefresh(this.activateProfile(remote.id, false, true))
      else {
        // As for an edited profile: its last error (a 401 with the old token) no longer applies.
        this.invalidateProfileHealthProbe(remote.id)
        this.setProfileRuntime(remote.id, { connectionState: 'cached', lastConnectionError: null, lastConnectionCheckedAt: null })
      }
    }
  }

  private publicProfiles(): PublicServerProfile[] {
    return this.settings.listProfiles(profile => this.runtimeForProfile(profile.id, profile))
  }

  private assertProfileSelection(profileId: string, intent: number, revision: number): void {
    this.requireProfileNotRemoving(profileId)
    if (this.profileSelectionIntent !== intent || this.settings.connectionRevision(profileId) !== revision) throw staleProfileError()
  }

  private setProfileRuntime(profileId: string, patch: ServerProfileRuntimeState): void {
    this.profileRuntime.set(profileId, { ...this.profileRuntime.get(profileId), ...patch })
    if (patch.connectionState === 'offline') this.onServerUnavailable?.(profileId)
  }

  private refreshProfileUnread(scope: ConnectionScope): void {
    if (!this.isCurrentScope(scope)) return
    const unreadCount = this.cache.serverSummary(scope.namespace).unreadCount
    if (this.profileRuntime.get(scope.profileId)?.cachedUnreadCount === unreadCount) return
    this.setProfileRuntime(scope.profileId, { cachedUnreadCount: unreadCount })
    this.emitProfiles()
  }

  private emitProfiles(): void {
    const payload = {
      activeProfileId: this.activeProfileId,
      profiles: this.publicProfiles(),
      profileGeneration: this.profileGeneration
    }
    const signature = JSON.stringify(payload)
    if (signature === this.lastProfilesPayload) return
    this.lastProfilesPayload = signature
    this.emit('server:profiles', payload)
  }

  private emitConnection(scope: ConnectionScope, connected: boolean, health?: Health, error?: string): void {
    if (!this.isCurrentScope(scope)) return
    if (health) health = this.adoptedHealthSnapshots.get(health) ?? health
    const connectionState: ServerConnectionState = connected
      ? health ? connectionStateForHealth(health) : this.profileRuntime.get(scope.profileId)?.connectionState ?? 'online'
      : this.profileRuntime.get(scope.profileId)?.connectionState ?? 'offline'
    const payload = {
      connected, health, error, profileId: scope.profileId, profileGeneration: scope.generation, connectionState
    }
    const signature = connectionPayloadSignature(payload)
    if (signature !== this.lastConnectionPayload) {
      this.lastConnectionPayload = signature
      this.emit('server:connection', payload)
    }
    this.emitProfiles()
  }

  private emitSync(scope: ConnectionScope, sessionId: string, state: import('../shared/types').ChatSyncStatus, error?: string): void {
    if (!this.isCurrentScope(scope)) return
    this.emit('server:sync', { sessionId, state, error, profileId: scope.profileId, profileGeneration: scope.generation })
  }

  private emitForwardedPorts(ports: ForwardedPort[]): void {
    const scope = this.captureScope()
    if (!this.isCurrentScope(scope)) return
    this.emit('ports:changed', {
      profileId: scope.profileId,
      profileGeneration: scope.generation,
      ports
    })
  }

  private withSessionReadMutation<T>(
    scope: ConnectionScope,
    sessionId: string,
    operation: () => Promise<T>
  ): Promise<T> {
    const key = JSON.stringify([scope.profileId, scope.generation, sessionId])
    const previous = this.readStateMutations.get(key) ?? Promise.resolve()
    const task = previous.catch(() => undefined).then(async () => {
      this.assertCurrentScope(scope)
      return operation()
    })
    const barrier = task.then(() => undefined, () => undefined)
    this.readStateMutations.set(key, barrier)
    void barrier.finally(() => {
      if (this.readStateMutations.get(key) === barrier) this.readStateMutations.delete(key)
    })
    return task
  }

  private applyReadStateReceipt(scope: ConnectionScope, sessionId: string, receipt: Session): Session {
    this.assertCurrentScope(scope)
    if (receipt.id !== sessionId) throw new Error('AgentsServer returned read state for another chat.')
    const current = this.sessions.find(candidate => candidate.id === sessionId)
    const currentSequence = current?.last_read_agent_event_seq ?? 0
    const receiptSequence = receipt.last_read_agent_event_seq ?? 0
    const useReceiptSequence = receiptSequence >= currentSequence
    const merged: Session = current
      ? {
          ...current,
          last_read_agent_event_seq: Math.max(currentSequence, receiptSequence),
          last_read_agent_event_at: useReceiptSequence
            ? receipt.last_read_agent_event_at ?? current.last_read_agent_event_at
            : current.last_read_agent_event_at,
          manual_unread: receipt.manual_unread
        }
      : receipt
    this.upsertSession(scope, merged)
    return merged
  }

  private upsertSession(scope: ConnectionScope, session: Session): void {
    this.assertCurrentScope(scope)
    const index = this.sessions.findIndex(candidate => candidate.id === session.id)
    if (index >= 0) session = preserveCustomProviderModels(this.sessions[index], session)
    if (index >= 0) this.sessions = this.sessions.map(candidate => candidate.id === session.id ? session : candidate)
    else {
      this.sessionMembershipRevision++
      this.sessions = [...this.sessions, session]
    }
    this.cache.putSession(scope.namespace, session)
    this.scheduleSearchBackfill()
    this.emitSessions(scope, this.sessions)
    this.refreshProfileUnread(scope)
  }

  private rememberSessionDetail(scope: ConnectionScope, session: Session): void {
    const existing = this.sessions.find(candidate => candidate.id === session.id)
    if (existing && jsonEqual(existing, session)) return
    this.upsertSession(scope, session)
  }

  private replaceSessionList(scope: ConnectionScope, next: Session[]): void {
    const nextById = new Map(next.map(session => [session.id, session]))
    let changed = this.sessions.length !== next.length
    for (const session of this.sessions) {
      const current = nextById.get(session.id)
      if (!current) {
        changed = true
        this.pendingSummaryDeltas?.delete(session.id)
        scope.client.clearDeletedSessionCache?.(session.id)
      }
      if (!session.archived && (!current || current.archived)) this.portTunnels.disposeSession(session.id)
    }
    if (changed) this.sessionMembershipRevision++
    this.sessions = next
  }

  private requirePortForwardingCapability(): void {
    const capability = this.health?.capabilities?.port_forwarding_v1
    if (!portForwardingCapabilityAvailable(this.health)) {
      throw new Error(capability?.action || capability?.message || 'This AgentsServer version does not support port forwarding.')
    }
  }

  private requireActivePortTunnelSession(sessionId: string): Session {
    const session = this.sessions.find(candidate => candidate.id === sessionId)
    if (!session) throw new Error('This chat is no longer available for port forwarding.')
    if (session.archived) throw new Error('Archived chats cannot open port forwards.')
    return session
  }

  private emitSessions(scope: ConnectionScope, sessions: Session[]): void {
    if (!this.isCurrentScope(scope)) return
    this.notifyNewEmergencyAlerts(scope, sessions)
    this.emit('server:sessions', {
      profileId: scope.profileId,
      profileGeneration: scope.generation,
      sessions
    })
  }

  private anyWindowFocused(): boolean {
    return [...(this.windows ?? new Set<BrowserWindow>())]
      .some(window => !window.isDestroyed() && typeof window.isFocused === 'function' && window.isFocused())
  }

  /**
   * "Response finished" is decided here, not in the renderer: the renderer only
   * receives streamed events for chats open in a pane, and a 30 s health poll
   * misses turns shorter than its interval. The streamed terminal covers open
   * chats; the sessions poll covers background chats via latest_agent_event_seq.
   */
  private decideTurnEndNotification(scope: ConnectionScope, sessionId: string, seq: number, source: 'stream' | 'poll'): void {
    const key = `${sessionId}:${seq}`
    if (this.decidedTurnEnds.has(key)) return
    this.decidedTurnEnds.add(key)
    if (this.decidedTurnEnds.size > MAX_DECIDED_TURN_ENDS) this.decidedTurnEnds.delete(this.decidedTurnEnds.values().next().value!)
    // The renderer subscribes exactly the chats open in a pane, so a live
    // timeline subscription is the main-process view of "on screen".
    const onScreen = this.timelineSubscriptions.has(sessionId) && this.anyWindowFocused()
    const session = this.sessions.find(candidate => candidate.id === sessionId)
    const profile = this.settings.getProfile(scope.profileId)
    // Same rule as notifyOnce in mobile-react: a job run chat other than the open one, archived or not,
    // ends a turn without a banner. The job card in the chat that scheduled it reports the run, and a job
    // that runs every minute would raise one banner per run. An active emergency alert means the run needs
    // the user, so its turn end notifies like any chat's. Its questions and approvals still notify from
    // the renderer store (needs_user_action).
    const skipRunChatBanner = Boolean(session?.scheduled_job_run) && sessionId !== this.focusedSessionId && session?.emergency_alert?.status !== 'active'
    appLog('notify', 'turn end', { sessionId, seq, source, onScreen, known: Boolean(session), skipRunChatBanner })
    if (onScreen || !session || !profile || skipRunChatBanner) return
    this.showProfileNotification({
      title: session.title,
      body: t(session.backend === 'gemini' ? 'notifications.geminiTurnFinished' : session.backend === 'cursor' ? 'notifications.cursorTurnFinished' : 'notifications.turnFinished'),
      profileId: scope.profileId,
      serverIdentity: profile.serverIdentity ?? null,
      sessionId
    })
  }

  private noticePolledTurnEnds(scope: ConnectionScope, sessions: Session[]): void {
    const previous = this.polledAgentSeq
    const next = new Map<string, number>()
    let watermark = this.polledAgentWatermark
    for (const session of sessions) {
      const seq = session.latest_agent_event_seq
      if (typeof seq !== 'number' || !Number.isSafeInteger(seq)) continue
      next.set(session.id, seq)
      const at = Date.parse(session.latest_agent_event_at ?? '')
      if (at > watermark) watermark = at
      // The first poll of a scope only records a baseline; the cached list could
      // otherwise replay turn ends from before this app run.
      if (!previous) continue
      const before = previous.get(session.id)
      // A chat first listed after the baseline (created by another client, or
      // created and finished inside one poll interval) counts only when its
      // terminal is newer than everything the previous poll had seen; imported
      // or restored history carries older server timestamps.
      if (before === undefined ? !(at > this.polledAgentWatermark) : seq <= before) continue
      if (session.latest_agent_event_type !== 'turn_finished' && session.latest_agent_event_type !== 'turn_stopped') continue
      this.decideTurnEndNotification(scope, session.id, seq, 'poll')
    }
    this.polledAgentSeq = next
    this.polledAgentWatermark = watermark
  }

  private notifyNewEmergencyAlerts(scope: ConnectionScope, sessions: Session[]): void {
    const seen = this.seenEmergencyAlertIds ??= new Set<string>()
    const focusedWindow = this.anyWindowFocused()
    const profile = this.settings.getProfile(scope.profileId)
    if (!profile) return
    for (const session of sessions) {
      const alert = session.emergency_alert
      if (
        !alert
        || alert.status !== 'active'
        || alert.severity !== 'critical'
        || !/^emergency_[0-9a-f]{32}$/.test(alert.id)
        || !alert.message.trim()
        || seen.has(alert.id)
      ) continue
      rememberEmergencyAlertId(seen, alert.id)
      if (focusedWindow && this.focusedSessionId === session.id) continue
      void this.notify({
        title: `EMERGENCY · ${session.title}`,
        body: alert.message,
        profileId: scope.profileId,
        serverIdentity: profile.serverIdentity ?? null,
        sessionId: session.id,
        emergencyAlertId: alert.id
      })
    }
  }

  private emitAgentEvent(scope: ConnectionScope, event: Event): void {
    if (!this.isCurrentScope(scope)) return
    if ((event.type === 'turn_finished' || event.type === 'turn_stopped') && Number.isSafeInteger(event.seq)
      && !isImportedHistoryRecord(event) && !isImportedProviderControlMetadata(event) && !isNativeSteerTransitionStop(event)) {
      this.decideTurnEndNotification(scope, event.session_id, event.seq, 'stream')
    }
    const previousHealth = this.health
    const projectedHealth = this.activityHealth.observe(this.activityScope(scope), event)
    // Activity cannot re-establish authority after a failed identity/health
    // check cleared the service's validated capabilities.
    if (this.health) this.health = projectedHealth ?? this.health
    if (this.health !== previousHealth) {
      // A fresh idle sample must still be published after a streamed start,
      // even if it equals the last pre-start connection payload byte-for-byte.
      this.lastConnectionPayload = ''
    }
    this.emit('server:event', {
      profileId: scope.profileId,
      profileGeneration: scope.generation,
      ...(this.health && event.run_id?.trim() && Number.isSafeInteger(event.seq)
        && ['turn_started', 'turn_finished', 'turn_stopped', 'error'].includes(event.type)
        ? { activeSession: (this.health.active ?? this.health.active_sessions ?? []).includes(event.session_id),
          activeRunId: this.activityHealth.runId(event.session_id) }
        : {}),
      event
    })
  }

  private emitProviderRuntimeChanged(scope: ConnectionScope, event: ProviderRuntimeChanged): void {
    if (!this.isCurrentScope(scope)) return
    this.emit('server:provider-runtime', {
      profileId: scope.profileId,
      profileGeneration: scope.generation,
      event
    })
  }

  private emitFolderOrder(scope: ConnectionScope, projection: Pick<ProfileFolderOrderEvent, 'folderOrder' | 'sharedFolderOrder'>): void {
    if (!this.isCurrentScope(scope)) return
    this.emit('server:folder-order', { profileId: scope.profileId, profileGeneration: scope.generation, ...projection })
  }

  private emitJobs(scope: ConnectionScope, jobs: Job[]): void {
    if (!this.isCurrentScope(scope)) return
    this.emit('server:jobs', {
      profileId: scope.profileId,
      profileGeneration: scope.generation,
      jobs
    })
  }

  private emitRuntime(scope: ConnectionScope, runtimeCatalog: RuntimeCatalog): void {
    if (!this.isCurrentScope(scope)) return
    this.emit('server:runtime', {
      profileId: scope.profileId,
      profileGeneration: scope.generation,
      runtimeCatalog
    })
  }

  private emit<K extends keyof AppEventMap>(name: K, payload: AppEventMap[K]): void {
    for (const window of this.windows) {
      if (!window.isDestroyed()) window.webContents.send(name, payload)
    }
  }

  private disconnectAllTerminalsSafely(): void {
    try { this.disconnectAllTerminals() } catch { /* ignore close errors during window lifecycle */ }
  }

  private disconnectAllTerminals(): void {
    const connections = [...this.terminalConnections]
    this.terminalConnections.clear()
    for (const sessionId of new Set([...this.terminalLeases.keys(), ...this.pendingTerminalInputs.keys()])) {
      this.terminalLeases.set(sessionId, (this.terminalLeases.get(sessionId) ?? 0) + 1)
    }
    this.pendingTerminalInputs.clear()
    let firstError: unknown
    for (const [sessionId, connection] of connections) {
      if (!this.terminalLeases.has(sessionId)) {
        this.terminalLeases.set(sessionId, 1)
      }
      try { connection.close() }
      catch (error) { firstError ??= error }
    }
    if (firstError) throw firstError
  }

  private async ensureLocalFile(sessionId: string, file: AgentFile): Promise<string> {
    requireSessionFile(sessionId, file)
    const scope = this.captureScope()
    const path = this.localFilePath(scope, sessionId, file)
    if (existsSync(path)) {
      this.assertCurrentScope(scope)
      return path
    }
    const key = `${scope.generation}:${sessionId}:${file.id}:${path}`
    const existing = this.fileDownloads.get(key)
    if (existing) {
      const existingPath = await existing
      this.assertCurrentScope(scope)
      return existingPath
    }
    await this.ensureValidatedScope(scope)
    const download = this.downloadFile(sessionId, file, path, async resume => {
      this.assertCurrentScope(scope)
      const response = await scope.client.fileRequest(sessionId, file.id, resume)
      this.assertCurrentScope(scope)
      return response
    })
      .then(() => {
        this.assertCurrentScope(scope)
        return path
      })
      .finally(() => {
        if (this.fileDownloads.get(key) === download) this.fileDownloads.delete(key)
      })
    this.fileDownloads.set(key, download)
    return download
  }

  private localFilePath(scope: ConnectionScope, sessionId: string, file: AgentFile): string {
    const profileKey = createHash('sha256').update(`${scope.profileId}\0${scope.namespace}`).digest('hex').slice(0, 20)
    const sessionKey = createHash('sha256').update(sessionId).digest('hex').slice(0, 20)
    const fileKey = createHash('sha256').update(file.id).digest('hex').slice(0, 20)
    return join(app.getPath('temp'), 'AgentsDockFiles', profileKey, sessionKey, fileKey, basename(file.filename))
  }

  /**
   * `send` requests the file, or the rest of it when given Range headers. Its caller chooses the
   * client and decides whether a profile switch ends the download.
   */
  private async downloadFile(
    sessionId: string,
    file: AgentFile,
    path: string,
    send: (resume?: Pick<RequestInit, 'headers'>) => Promise<Response>,
    onProgress?: (written: number, total: number | null) => void
  ): Promise<void> {
    requireSessionFile(sessionId, file)
    mkdirSync(dirname(path), { recursive: true })
    const partial = `${path}.part-${randomUUID()}`
    // Only clean up a file this download created; another save may target the
    // same destination concurrently, including within the same millisecond.
    await writeFile(partial, '', { flag: 'wx', mode: 0o600 })
    // A body cut off mid-way continues after the bytes already written when the server
    // confirms the file is unchanged (If-Range with the ETag it sent); otherwise it starts over.
    let written = 0
    let etag: string | null = null
    try {
      await readFileWithRetry(() => (
        send(written > 0 && etag ? { headers: { Range: `bytes=${written}-`, 'If-Range': etag } } : undefined)
      ), async response => {
        if (!response.ok) {
          const detail = (await response.text().catch(() => '')).trim().slice(0, 500)
          const status = `${response.status}${response.statusText ? ` ${response.statusText}` : ''}`
          throw new Error(`Download failed (${status})${detail ? `: ${detail}` : ''}`)
        }
        if (!response.body) throw new Error('Download failed: server returned an empty response')
        if (response.status !== 206) written = 0
        else if (!response.headers.get('content-range')?.startsWith(`bytes ${written}-`)) {
          throw new Error('Download failed: the server resumed the file at another byte')
        }
        etag = response.headers.get('etag')
        const body = Readable.fromWeb(response.body as never)
        if (onProgress) {
          // Content-Length counts the compressed wire bytes when Content-Encoding is set; prefer
          // X-Uncompressed-Length (or uncompressed Content-Length + resumed offset), else file.size.
          const decodedLength = responseExpectedTotalBytes(response.headers)
          const total = decodedLength != null
            ? (response.status === 206 ? written + decodedLength : decodedLength)
            : file.size ?? null
          let received = written
          body.on('data', (chunk: Buffer) => onProgress(received += chunk.length, total))
        }
        try {
          await pipeline(body, createWriteStream(partial, { flags: written ? 'r+' : 'w', start: written }))
        } finally {
          // Count what reached the disk, also when the body stopped mid-way; pipeline settles only after the file is closed.
          written = (await stat(partial)).size
        }
      })
      await rename(partial, path)
    } catch (error) {
      await rm(partial, { force: true }).catch(() => undefined)
      throw error
    }
  }

  private async downloadResponse(response: Response, path: string): Promise<void> {
    mkdirSync(dirname(path), { recursive: true })
    const partial = `${path}.part-${randomUUID()}`
    // Only clean up a file this download created; another save may target the
    // same destination concurrently, including within the same millisecond.
    const output = await open(partial, 'wx', 0o600)
    try {
      await pipeline(Readable.fromWeb(response.body as never), output.createWriteStream())
      await rename(partial, path)
    } catch (error) {
      await output.close().catch(() => undefined)
      await rm(partial, { force: true }).catch(() => undefined)
      throw error
    }
  }
}

interface ArtifactTextPreview {
  bytes: Buffer
  totalSize: number
  truncated: boolean
}

async function readArtifactTextPreviewFromFile(
  path: string,
  maximumBytes: number,
  signal?: AbortSignal
): Promise<ArtifactTextPreview> {
  const file = await open(path, 'r')
  try {
    if (signal) throwIfArtifactReadAborted(signal)
    const metadata = await file.stat()
    if (!metadata.isFile()) throw new Error('Artifact is not a regular file.')
    const targetBytes = Math.min(metadata.size, maximumBytes)
    const chunks: Buffer[] = []
    let total = 0
    while (total < targetBytes) {
      if (signal) throwIfArtifactReadAborted(signal)
      const buffer = Buffer.allocUnsafe(Math.min(64 * 1024, targetBytes - total))
      const read = file.read(buffer, 0, buffer.byteLength, null)
      const { bytesRead } = signal ? await abortable(read, signal) : await read
      if (!bytesRead) break
      total += bytesRead
      chunks.push(Buffer.from(buffer.subarray(0, bytesRead)))
    }
    return {
      bytes: Buffer.concat(chunks, total),
      totalSize: metadata.size,
      truncated: metadata.size > total
    }
  } finally {
    await file.close()
  }
}

async function readArtifactTextPreviewFromResponse(
  response: Response,
  maximumBytes: number,
  sizeHint?: number,
  signal?: AbortSignal,
  onProgress?: (progress: DownloadProgress) => void
): Promise<ArtifactTextPreview> {
  if (!response.body) throw new Error('Artifact download returned an empty response.')
  const reader = response.body.getReader()
  const chunks: Buffer[] = []
  let total = 0
  let observed = 0
  let truncated = false
  const declaredSize = responseExpectedTotalBytes(response.headers, sizeHint)
  const expectedTotal = declaredSize != null ? Math.min(declaredSize, maximumBytes) : null
  const speed = createDownloadSpeedTracker()
  speed.reset(0)
  let lastEmitAt = 0
  onProgress?.({ loadedBytes: 0, totalBytes: expectedTotal, bytesPerSecond: null })
  const cancel = () => { void reader.cancel().catch(() => undefined) }
  signal?.addEventListener('abort', cancel, { once: true })
  try {
    while (true) {
      if (signal) throwIfArtifactReadAborted(signal)
      const { done, value } = await reader.read()
      if (signal) throwIfArtifactReadAborted(signal)
      if (done) break
      observed += value.byteLength
      const remaining = maximumBytes - total
      if (remaining > 0) {
        const accepted = value.subarray(0, remaining)
        total += accepted.byteLength
        chunks.push(Buffer.from(accepted))
      }
      if (onProgress) {
        const now = Date.now()
        const bytesPerSecond = speed.sample(total, now)
        if (now - lastEmitAt >= 100 || (expectedTotal != null && total >= expectedTotal)) {
          lastEmitAt = now
          onProgress({ loadedBytes: total, totalBytes: expectedTotal, bytesPerSecond })
        }
      }
      if (observed > maximumBytes) {
        truncated = true
        await reader.cancel().catch(() => undefined)
        break
      }
      if (total >= maximumBytes && declaredSize !== null && declaredSize > total) {
        truncated = true
        await reader.cancel().catch(() => undefined)
        break
      }
    }
  } finally {
    signal?.removeEventListener('abort', cancel)
    reader.releaseLock()
  }
  const knownSize = declaredSize ?? observed
  truncated ||= knownSize > total
  return {
    bytes: Buffer.concat(chunks, total),
    totalSize: Math.max(knownSize, observed),
    truncated
  }
}

async function cacheArtifactBytes(path: string, bytes: Buffer): Promise<void> {
  mkdirSync(dirname(path), { recursive: true })
  const partial = `${path}.part-text-${process.pid}-${Date.now()}`
  try {
    await writeFile(partial, bytes, { mode: 0o600 })
    await rename(partial, path)
  } catch (error) {
    await rm(partial, { force: true }).catch(() => undefined)
    throw error
  }
}

function hasBinaryControlCharacters(content: string): boolean {
  for (let index = 0; index < content.length; index += 1) {
    const code = content.charCodeAt(index)
    if (code < 0x20 && code !== 0x09 && code !== 0x0a && code !== 0x0c && code !== 0x0d && code !== 0x1b) return true
    if (code === 0x7f) return true
  }
  return false
}

function throwIfArtifactReadAborted(signal: AbortSignal): void {
  if (!signal.aborted) return
  throw signal.reason instanceof Error ? signal.reason : new DOMException('The operation was aborted.', 'AbortError')
}

function abortable<T>(promise: Promise<T>, signal: AbortSignal): Promise<T> {
  if (signal.aborted) return Promise.reject(signal.reason)
  return new Promise<T>((resolve, reject) => {
    const aborted = () => reject(signal.reason)
    signal.addEventListener('abort', aborted, { once: true })
    promise.then(
      value => {
        signal.removeEventListener('abort', aborted)
        resolve(value)
      },
      error => {
        signal.removeEventListener('abort', aborted)
        reject(error)
      }
    )
  })
}

function connectionStateForHealth(health: Health): ServerConnectionState {
  return health.capabilities?.tmux?.available === false ? 'degraded' : 'online'
}

function connectionWarningForHealth(health: Health): string | null {
  const tmux = health.capabilities?.tmux
  if (tmux?.available !== false) return null
  return tmux.message?.trim() || 'tmux is not available; terminal sessions and detached server updates are disabled.'
}

function fallbackNamespace(profileId: string): string { return `profile:${profileId}` }

function profileNamespace(profile: Pick<PublicServerProfile, 'id' | 'serverIdentity'>): string {
  return profile.serverIdentity?.trim() || fallbackNamespace(profile.id)
}

function uploadGrantScope(scope: ConnectionScope, rendererId: number): {
  profileId: string
  profileGeneration: number
  rendererId: number
} {
  if (!Number.isSafeInteger(rendererId) || rendererId <= 0) throw new Error('The upload renderer is invalid.')
  return {
    profileId: scope.profileId,
    profileGeneration: scope.generation,
    rendererId
  }
}

function exactClipboardImageType(value: string): string {
  if (typeof value !== 'string' || value.length > 80 || value.trim() !== value) {
    throw new Error('The clipboard image type is invalid.')
  }
  const normalized = value.toLowerCase()
  if (!CLIPBOARD_IMAGE_EXTENSIONS.has(normalized)) throw new Error('That clipboard image type is not supported.')
  return normalized
}

function safeClipboardImageName(value: string, extension: string): string {
  if (typeof value !== 'string' || Buffer.byteLength(value, 'utf8') > MAX_CLIPBOARD_IMAGE_NAME_BYTES) {
    throw new Error('The clipboard image name is too long.')
  }
  if (/[\u0000-\u001f\u007f/\\]/.test(value)) throw new Error('The clipboard image name is invalid.')
  const trimmed = value.trim()
  if (!trimmed) return `clipboard-${Date.now()}.${extension}`
  if (trimmed === '.' || trimmed === '..') throw new Error('The clipboard image name is invalid.')
  const sanitized = trimmed.replace(/[^\p{L}\p{N} ._()-]/gu, '_')
  const filename = sanitized.toLowerCase().endsWith(`.${extension}`) ? sanitized : `${sanitized}.${extension}`
  if (Buffer.byteLength(filename, 'utf8') > MAX_CLIPBOARD_IMAGE_NAME_BYTES) {
    throw new Error('The clipboard image name is too long.')
  }
  return filename
}

function profileConnectionChanged(profile: PublicServerProfile, patch: UpdateServerProfilePatch): boolean {
  return Boolean(
    patch.accessToken !== undefined
    || patch.resetServerIdentity
    || patch.serverUrl !== undefined && normalizeServerURL(patch.serverUrl) !== normalizeServerURL(profile.serverUrl)
  )
}

function sameTeamHubServerScope(left: TeamHubServerScope, right: TeamHubServerScope): boolean {
  return left.profileId === right.profileId
    && left.profileGeneration === right.profileGeneration
    && left.serverIdentity === right.serverIdentity
    && left.serverUrl === right.serverUrl
}

function parseTeamHubDiscovery(value: unknown, serverIdentity: string): TeamHubDiscovery {
  const unavailable = (message: string, action: string | null): TeamHubDiscovery => ({
    available: false,
    designatedHost: false,
    version: 1,
    basePath: null,
    transport: null,
    hubUrl: null,
    hubIdentity: null,
    hostServerIdentity: null,
    message,
    action
  })
  if (value == null) return unavailable(
    'This AgentsServer does not advertise Team Hub V1.',
    'Update the server or configure exactly one designated Team Hub host.'
  )
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw invalidTeamHubCapability()
  const item = value as Record<string, unknown>
  if (
    item.version !== 1
    || typeof item.available !== 'boolean'
    || typeof item.designated_host !== 'boolean'
    || typeof item.message !== 'string'
    || item.message.length < 1
    || item.message.length > 400
    || /[\u0000-\u001f\u007f]/.test(item.message)
    || !(item.action === null || typeof item.action === 'string' && item.action.length >= 1 && item.action.length <= 400 && !/[\u0000-\u001f\u007f]/.test(item.action))
  ) throw invalidTeamHubCapability()

  const common = {
    version: 1 as const,
    message: item.message,
    action: item.action as string | null
  }
  const serverSessionBasePath = item.server_session_base_path === undefined || item.server_session_base_path === null
    ? undefined
    : item.server_session_base_path === '/api/team-hub-server'
      ? item.server_session_base_path
      : (() => { throw invalidTeamHubCapability() })()
  if (item.transport === 'secure_peer') {
    if (serverSessionBasePath) throw invalidTeamHubCapability()
    if (item.designated_host || item.available !== true) throw invalidTeamHubCapability()
    const connectionId = securePeerCapabilityUUID(item.connection_id)
    const basePath = `/api/team-hub-secure/${connectionId}`
    if (item.base_path !== basePath) throw invalidTeamHubCapability()
    // The server advertises only a path capability. Accepting an absolute URL
    // here would let an untrusted Host header select the control-token origin.
    if (item.hub_url != null) throw invalidTeamHubCapability()
    const hubIdentity = boundedTeamHubControlField(item.hub_id, 'Hub identity', 240)
    const hostServerIdentity = boundedTeamHubControlField(item.host_server_identity, 'host server identity', 240)
    const rawRoutes = item.routes === undefined ? [{
      transport: 'secure_peer', hub_url: null, base_path: basePath,
      connection_id: connectionId, host_server_identity: hostServerIdentity, hub_id: hubIdentity
    }] : item.routes
    if (!Array.isArray(rawRoutes) || rawRoutes.length !== 1) throw invalidTeamHubCapability()
    const routeItem = rawRoutes[0]
    if (!routeItem || typeof routeItem !== 'object' || Array.isArray(routeItem)) throw invalidTeamHubCapability()
    const route = routeItem as Record<string, unknown>
    if (
      Object.keys(route).some(key => ![
        'transport', 'hub_url', 'base_path', 'connection_id', 'host_server_identity', 'hub_id'
      ].includes(key))
      || route.transport !== 'secure_peer'
      || route.base_path !== basePath
      || securePeerCapabilityUUID(route.connection_id) !== connectionId
      || boundedTeamHubControlField(route.host_server_identity, 'host server identity', 240) !== hostServerIdentity
      || boundedTeamHubControlField(route.hub_id, 'Hub identity', 240) !== hubIdentity
      || route.hub_url != null
    ) throw invalidTeamHubCapability()
    return {
      ...common,
      available: true,
      designatedHost: false,
      basePath,
      transport: 'secure_peer',
      hubUrl: null,
      routes: [{
        transport: 'secure_peer', hubUrl: null, basePath, connectionId, hostServerIdentity, hubIdentity
      }],
      hubIdentity,
      hostServerIdentity,
      connectionId
    }
  }
  if (!item.designated_host) {
    if (
      item.available
      || serverSessionBasePath
      || item.base_path !== null
      || item.hub_id !== null
      || item.host_server_identity !== null
      || !(item.transport === undefined || item.transport === null)
      || !(item.hub_url === undefined || item.hub_url === null)
      || !(item.routes === undefined || Array.isArray(item.routes) && item.routes.length === 0)
    ) {
      throw invalidTeamHubCapability()
    }
    return {
      ...common, available: false, designatedHost: false, basePath: null,
      transport: null, hubUrl: null, hubIdentity: null, hostServerIdentity: null
    }
  }
  if (item.base_path !== '/api/team-hub' || item.host_server_identity !== serverIdentity) throw invalidTeamHubCapability()
  const legacyLoopback = item.transport === undefined && item.hub_url === undefined && item.available === true
  const transport = legacyLoopback
    ? 'loopback'
    : item.transport === 'loopback' || item.transport === 'tailscale_serve' || item.transport === 'direct_ip'
      ? item.transport
      : null
  if (!transport) throw invalidTeamHubCapability()
  let hubUrl: string | null
  if (item.hub_url === undefined || item.hub_url === null) hubUrl = null
  else if (typeof item.hub_url === 'string') hubUrl = item.hub_url
  else throw invalidTeamHubCapability()
  if (transport === 'loopback' && hubUrl !== null) throw invalidTeamHubCapability()
  if (transport === 'tailscale_serve') {
    if (typeof hubUrl !== 'string') throw invalidTeamHubCapability()
    try { normalizeTailscaleServeTeamHubURL(hubUrl) } catch { throw invalidTeamHubCapability() }
  }
  if (transport === 'direct_ip') {
    if (typeof hubUrl !== 'string') throw invalidTeamHubCapability()
    try { normalizeDirectIPTeamHubURL(hubUrl) } catch { throw invalidTeamHubCapability() }
  }
  const routesAdvertised = item.routes !== undefined
  const rawRoutes = item.routes === undefined
    ? [{ transport, hub_url: hubUrl }]
    : item.routes
  if (!Array.isArray(rawRoutes) || rawRoutes.length < 1 || rawRoutes.length > 3) throw invalidTeamHubCapability()
  const routes = rawRoutes.map(value => {
    if (!value || typeof value !== 'object' || Array.isArray(value)) throw invalidTeamHubCapability()
    const route = value as Record<string, unknown>
    if (
      Object.keys(route).some(key => !['transport', 'hub_url'].includes(key))
      || !['loopback', 'tailscale_serve', 'direct_ip'].includes(String(route.transport))
    ) throw invalidTeamHubCapability()
    const routeTransport = route.transport as 'loopback' | 'tailscale_serve' | 'direct_ip'
    const routeHubUrl = route.hub_url === null ? null : typeof route.hub_url === 'string' ? route.hub_url : undefined
    if (routeHubUrl === undefined) throw invalidTeamHubCapability()
    if (routeTransport === 'loopback' && routeHubUrl !== null) throw invalidTeamHubCapability()
    if (routeTransport === 'tailscale_serve') {
      if (routeHubUrl === null) throw invalidTeamHubCapability()
      try { normalizeTailscaleServeTeamHubURL(routeHubUrl) } catch { throw invalidTeamHubCapability() }
    }
    if (routeTransport === 'direct_ip') {
      if (routeHubUrl === null) throw invalidTeamHubCapability()
      try { normalizeDirectIPTeamHubURL(routeHubUrl) } catch { throw invalidTeamHubCapability() }
    }
    return { transport: routeTransport, hubUrl: routeHubUrl }
  })
  if (
    new Set(routes.map(route => route.transport)).size !== routes.length
    || routes[0]?.transport !== transport
    || routes[0]?.hubUrl !== hubUrl
  ) throw invalidTeamHubCapability()
  if (!item.available) {
    if (item.hub_id !== null) throw invalidTeamHubCapability()
    return {
      ...common,
      available: false,
      designatedHost: true,
      basePath: '/api/team-hub',
      transport,
      hubUrl,
      ...(serverSessionBasePath ? { serverSessionBasePath } : {}),
      ...(routesAdvertised ? { routes } : {}),
      hubIdentity: null,
      hostServerIdentity: serverIdentity
    }
  }
  if (typeof item.hub_id !== 'string' || !item.hub_id.trim() || item.hub_id.length > 240 || /[\u0000-\u001f\u007f]/.test(item.hub_id)) {
    throw invalidTeamHubCapability()
  }
  return {
    ...common,
    available: true,
    designatedHost: true,
    basePath: '/api/team-hub',
    transport,
    hubUrl,
    ...(serverSessionBasePath ? { serverSessionBasePath } : {}),
    ...(routesAdvertised ? { routes } : {}),
    hubIdentity: item.hub_id,
    hostServerIdentity: serverIdentity
  }
}

function securePeerEndpointTrustKey(pairing: SecurePeerPairing): string {
  return JSON.stringify([
    pairing.id, pairing.direction, pairing.trustState, pairing.connectionId,
    pairing.hostServerIdentity, pairing.hubIdentity, pairing.hostCaFingerprint,
    pairing.peerServerIdentity, pairing.peerPublicKeyFingerprint, pairing.transcriptHash,
    pairing.teamId, pairing.certificateFingerprint, pairing.localProxyBasePath,
    [...pairing.grantedScopes].sort()
  ])
}

function securePeerCapabilityUUID(value: unknown): string {
  const clean = boundedTeamHubControlField(value, 'secure connection', 64)
  if (!/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(clean)) {
    throw invalidTeamHubCapability()
  }
  return clean
}

function securePeerV4ID(value: unknown, label: string): string {
  const clean = boundedTeamHubControlField(value, label, 64)
  if (!/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(clean)) {
    throw new Error(`Secure peer ${label} identifier is invalid.`)
  }
  return clean
}

function securePeerRouteActions(value: unknown): Array<'instruction' | 'request_reply'> {
  if (!Array.isArray(value) || value.length < 1 || value.length > 2) throw new Error('Select at least one remote chat action.')
  if (!value.every(action => action === 'instruction' || action === 'request_reply') || new Set(value).size !== value.length) {
    throw new Error('Secure peer route actions are invalid.')
  }
  return value as Array<'instruction' | 'request_reply'>
}

function securePeerCertificateFingerprint(value: unknown): string {
  if (typeof value !== 'string' || !/^sha256:[0-9a-f]{64}$/.test(value)) {
    throw new Error('Secure peer certificate fingerprint is invalid.')
  }
  return value
}

function securePeerTranscriptHash(value: unknown): string {
  if (typeof value !== 'string' || !/^[0-9a-f]{64}$/.test(value)) {
    throw new Error('Secure peer transcript hash is invalid.')
  }
  return value
}

function sameTeamHubDiscovery(left: TeamHubDiscovery, right: TeamHubDiscovery): boolean {
  return left.available === right.available
    && left.designatedHost === right.designatedHost
    && left.version === right.version
    && left.basePath === right.basePath
    && left.serverSessionBasePath === right.serverSessionBasePath
    && left.transport === right.transport
    && left.hubUrl === right.hubUrl
    && JSON.stringify(left.routes ?? []) === JSON.stringify(right.routes ?? [])
    && left.hubIdentity === right.hubIdentity
    && left.hostServerIdentity === right.hostServerIdentity
    && left.connectionId === right.connectionId
}

function requireTeamHubBootstrapContext(
  health: Health | null,
  server: TeamHubServerScope,
  input: TeamHubBootstrapProofInput
): {
  discovery: TeamHubDiscovery
  serverInstanceId: string
  recipientEmail: string
  displayName: string
  deviceLabel: string
} {
  if (!health || health.ok !== true || health.server_identity !== server.serverIdentity) throw staleProfileError()
  const serverInstanceId = boundedTeamHubControlField(health.server_instance_id, 'server instance', 240)
  const advertised = parseTeamHubDiscovery(health.capabilities?.team_hub_v1, server.serverIdentity!)
  const requestedTransport = input.transport ?? advertised.transport
  const selectedRoute = advertised.routes?.find(route => (
    route.transport === requestedTransport && route.hubUrl === input.hubUrl
  ))
  const discovery = selectedRoute
    ? { ...advertised, transport: selectedRoute.transport, hubUrl: selectedRoute.hubUrl }
    : advertised
  if (
    !discovery.available
    || !discovery.designatedHost
    || !['tailscale_serve', 'direct_ip'].includes(String(discovery.transport))
    || !discovery.hubIdentity
    || !discovery.hubUrl
    || input.hubIdentity !== discovery.hubIdentity
    || input.hubUrl !== discovery.hubUrl
    || requestedTransport !== discovery.transport
  ) throw staleProfileError()
  if (
    discovery.transport === 'direct_ip'
    && input.unsafeDirectIPConfirmed !== true
  ) throw new Error('Direct-IP Teamspace setup requires explicit unencrypted-transport confirmation.')
  const recipientEmail = boundedTeamHubControlField(input.recipientEmail, 'recipient email', 320).toLowerCase()
  if (recipientEmail !== input.recipientEmail || !/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(recipientEmail)) {
    throw new Error('Teamspace setup recipient email is invalid.')
  }
  return {
    discovery,
    serverInstanceId,
    recipientEmail,
    displayName: boundedTeamHubControlField(input.displayName, 'display name', 160),
    deviceLabel: boundedTeamHubControlField(input.deviceLabel, 'device name', 160)
  }
}

function boundedTeamHubControlField(value: unknown, label: string, maxLength: number): string {
  if (typeof value !== 'string' || value.trim() !== value || !value || value.length > maxLength || /[\u0000-\u001f\u007f]/.test(value)) {
    throw new Error(`Teamspace setup ${label} is invalid.`)
  }
  return value
}

function requireExactTeamHubBootstrapGrant(
  result: {
    request_id: string
    server_identity: string
    server_instance_id: string
    hub_id: string
    tailnet_login: string
    expires_at: string
    bootstrap_proof: string
  },
  expected: { requestId: string; serverIdentity: string; serverInstanceId: string; hubIdentity: string }
): void {
  if (
    result.request_id !== expected.requestId
    || result.server_identity !== expected.serverIdentity
    || result.server_instance_id !== expected.serverInstanceId
    || result.hub_id !== expected.hubIdentity
    || !result.tailnet_login
    || !/^bootstrap_remote\.[A-Za-z0-9_-]{43}$/.test(result.bootstrap_proof)
  ) throw new Error('Teamspace setup returned a mismatched one-time grant.')
  const expiresAt = Date.parse(result.expires_at)
  if (!Number.isFinite(expiresAt) || expiresAt < Date.now() - 30_000 || expiresAt > Date.now() + 6 * 60_000) {
    throw new Error('Teamspace setup returned an invalid grant expiry.')
  }
}

function requireTeamHubHostControlCapability(value: unknown): TeamHubHostControlCapability {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    throw new Error('The connected AgentsServer build does not include Team Network host control. Install a build that includes host control, then reconnect.')
  }
  const capability = value as Record<string, unknown>
  if (
    capability.version !== 1
    || typeof capability.available !== 'boolean'
    || typeof capability.enabled !== 'boolean'
    || typeof capability.can_enable !== 'boolean'
    || typeof capability.can_disable !== 'boolean'
    || capability.status_path !== '/api/admin/team-hub/host'
    || capability.enable_path !== '/api/admin/team-hub/host/enable'
    || capability.disable_path !== '/api/admin/team-hub/host/disable'
    || typeof capability.message !== 'string'
    || capability.message.length < 1
    || capability.message.length > 400
    || /[\u0000-\u001f\u007f]/.test(capability.message)
    || !(capability.action === null || typeof capability.action === 'string'
      && capability.action.length >= 1
      && capability.action.length <= 400
      && !/[\u0000-\u001f\u007f]/.test(capability.action))
  ) throw new Error('AgentsServer returned an invalid Team Network host-control capability.')
  return capability as unknown as TeamHubHostControlCapability
}

function requireExactTeamHubServerRoleReceipt(
  result: TeamHubHostRoleResponse,
  expected: {
    requestId: string
    serverIdentity: string
    serverInstanceId: string
    serverName: string
    role: 'host' | 'member'
  }
): void {
  if (
    !result || typeof result !== 'object'
    || result.phase !== 'complete'
    || result.request_id !== expected.requestId
    || !['create', 'reactivate', 'enable', 'disable', 'rename', 'already_host', 'already_member'].includes(result.operation)
    || result.server_identity !== expected.serverIdentity
    || result.server_instance_id !== expected.serverInstanceId
    || result.server_name !== expected.serverName
    || result.reconnect_required !== false
    || typeof result.message !== 'string'
    || !result.message.trim()
    || !result.team_hub || typeof result.team_hub !== 'object'
  ) throw new Error('AgentsServer returned a mismatched Team Network role activation receipt.')
  const discovery = parseTeamHubDiscovery(result.team_hub, expected.serverIdentity)
  if (discovery.designatedHost !== (expected.role === 'host')) {
    throw new Error('AgentsServer returned an incomplete Team Network role activation receipt.')
  }
}

function teamHubServerName(value: unknown): string {
  if (typeof value !== 'string') throw new Error('Server name is required.')
  const clean = value.trim()
  if (!clean) throw new Error('Server name is required.')
  if (Buffer.byteLength(clean, 'utf8') > 160 || /[\u0000-\u001f\u007f]/.test(clean)) {
    throw new Error('Server name is invalid.')
  }
  return clean
}

function invalidTeamHubCapability(): Error {
  return new Error('AgentsServer returned an invalid Team Hub V1 capability.')
}

function staleProfileError(): Error { return new Error('Server profile switch superseded this operation.') }

function serverCapabilityVersion(value: unknown): number {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return 0
  const version = (value as { version?: unknown }).version
  return typeof version === 'number' && Number.isFinite(version) ? version : 0
}

function unsupportedCodexGoalsConfiguration(): CodexGoalsConfiguration {
  return {
    // Persisted goals were enabled by default before the server exposed this
    // switch. Report that legacy default without pretending it is mutable.
    enabled: true,
    configurable: false,
    message: 'Update AgentsServer to manage persistent Codex goals.'
  }
}

function requireSessionFile(sessionId: string, file: AgentFile): void {
  if (!isValidMediaIdentifier(sessionId) || !file || !isValidMediaIdentifier(file.id)) {
    throw new Error('Invalid chat-scoped file request.')
  }
  if (!agentFileBelongsToSession(file, sessionId)) {
    throw new Error('The requested file belongs to another chat.')
  }
}

function insertAfter(sessions: Session[], session: Session, parentId: string): Session[] {
  const filtered = sessions.filter(candidate => candidate.id !== session.id)
  const index = filtered.findIndex(candidate => candidate.id === parentId)
  if (index < 0) return [...filtered, session]
  return [...filtered.slice(0, index + 1), session, ...filtered.slice(index + 1)]
}

function errorText(error: unknown): string { return error instanceof Error ? error.message : String(error) }

/** The hub process answering now; null while it does not answer (stopped for a restart). */
function hubInstanceId(client: AgentServerClient): Promise<string | null> {
  return client.health().then(health => health.server_instance_id ?? null, () => null)
}

function attemptCleanup(currentError: unknown, operation: () => void): unknown {
  try {
    operation()
    return currentError
  } catch (error) {
    return currentError ?? error
  }
}

function portForwardingCapabilityAvailable(health: Health | null | undefined): boolean {
  const capability = health?.capabilities?.port_forwarding_v1
  return capability?.available === true && (capability.version ?? 0) >= 1
}

function portForwardingSessionBridgeLimit(health: Health | null | undefined): number {
  const advertised = health?.capabilities?.port_forwarding_v1?.max_active_connections_per_session
  if (typeof advertised !== 'number' || !Number.isFinite(advertised) || advertised < 1) {
    return PORT_TUNNEL_MAX_BRIDGES_PER_TUNNEL
  }
  return Math.min(PORT_TUNNEL_MAX_BRIDGES_PER_TUNNEL, Math.floor(advertised))
}

function pinSyncCanDefer(error: unknown): boolean {
  if (error instanceof ServerError) {
    return error.status === 408
      || error.status === 425
      || error.status === 429
      || error.status >= 500
  }
  // Fetch/timeout failures, response-contract problems, local cache failures,
  // and revision-churn exhaustion all retain the durable outbox. Direct local
  // input is normalized before it is staged, so permanent user mutations reach
  // this point as explicit 4xx ServerErrors and are rolled back above.
  return true
}
function restartDelay(delayMs: number): Promise<void> {
  return delayMs > 0 ? new Promise(resolve => setTimeout(resolve, delayMs)) : Promise.resolve()
}
function jsonEqual(a: unknown, b: unknown): boolean { return JSON.stringify(a) === JSON.stringify(b) }
function connectionPayloadSignature(payload: {
  connected: boolean
  health?: Health
  error?: string
  profileId: string
  profileGeneration: number
  connectionState: ServerConnectionState
}): string {
  const rawJobGuard = payload.health?.job_guard
  if (!rawJobGuard || typeof rawJobGuard !== 'object' || Array.isArray(rawJobGuard)) {
    return JSON.stringify(payload)
  }
  const stableJobGuard = { ...rawJobGuard } as Record<string, unknown>
  // AgentsServer samples these values on every /api/health request. They are
  // diagnostic telemetry, not renderer state; including them in the event
  // signature caused an otherwise unchanged connection payload to fan out
  // through Zustand every five seconds. Keep the complete latest Health on the
  // service itself and suppress only telemetry-only renderer publications.
  delete stableJobGuard.load_1m
  delete stableJobGuard.load_per_cpu
  delete stableJobGuard.available_mem_mb
  return JSON.stringify({
    ...payload,
    health: { ...payload.health, job_guard: stableJobGuard }
  })
}
function rememberEmergencyAlertId(seen: Set<string>, alertId: string): void {
  seen.add(alertId)
  while (seen.size > MAX_REMEMBERED_EMERGENCY_ALERT_IDS) {
    const oldest = seen.values().next().value
    if (typeof oldest !== 'string') break
    seen.delete(oldest)
  }
}

export function sessionOwnedFilesPage(page: FilesPage, sessionId: string): FilesPage {
  const files = page.files.filter(file => agentFileBelongsToSession(file, sessionId))
  if (files.length === page.files.length) return page
  const rejected = page.files.length - files.length
  return {
    ...page,
    files,
    total: Math.max(files.length, page.total - rejected)
  }
}

export function mergeSessionSummaries(previous: Session[], incoming: Session[]): Session[] {
  if (!previous.length) return incoming
  const previousById = new Map(previous.map(session => [session.id, session]))
  return incoming.map(summary => {
    const existing = previousById.get(summary.id)
    if (!existing) return summary
    const next: Session = { ...existing, ...summary }
    // load-bearing: older Rust v2 servers omit cleared false/0 interaction flags from Session JSON;
    // never let a stale waiting badge survive across `{ ...existing, ...summary }`.
    if (summary.needs_user_action === undefined && existing.needs_user_action) next.needs_user_action = false
    if (summary.pending_interaction_count === undefined && (existing.pending_interaction_count ?? 0) > 0) next.pending_interaction_count = 0
    if (summary.codex_needs_user_action === undefined && existing.codex_needs_user_action) next.codex_needs_user_action = false
    if (summary.codex_pending_interaction_count === undefined && (existing.codex_pending_interaction_count ?? 0) > 0) next.codex_pending_interaction_count = 0
    if (summary.claude_needs_user_action === undefined && existing.claude_needs_user_action) next.claude_needs_user_action = false
    if (summary.claude_pending_interaction_count === undefined && (existing.claude_pending_interaction_count ?? 0) > 0) next.claude_pending_interaction_count = 0
    if (summary.handover_and_archive === undefined && existing.handover_and_archive) next.handover_and_archive = false
    const merged = preserveCustomProviderModels(existing, next)
    return jsonEqual(existing, merged) ? existing : merged
  })
}

function preserveCustomProviderModels(previous: Session, incoming: Session): Session {
  const saved = previous.codex_provider_catalog
  const summary = incoming.codex_provider_catalog
  if (incoming.codex_provider !== 'custom' || previous.codex_provider !== 'custom' || !saved || !summary
    || !summary.configured || saved.base_url !== summary.base_url || summary.models !== undefined) return incoming
  return { ...incoming, codex_provider_catalog: {
    ...summary,
    ...(saved.models !== undefined ? { models: saved.models } : {}),
    ...(saved.model_efforts !== undefined ? { model_efforts: saved.model_efforts } : {}),
    ...(saved.model_capabilities !== undefined ? { model_capabilities: saved.model_capabilities } : {})
  } }
}

export function mergePolledSessionSummaries(previous: Session[], incoming: Session[]): Session[] {
  return mergeSessionSummaries(previous, incoming.map(summary => ({
    ...summary,
    emergency_alert: summary.emergency_alert ?? null,
    unacknowledged_emergency_count: summary.unacknowledged_emergency_count
      ?? (summary.emergency_alert ? 1 : 0)
  })))
}

export function reconcileEmergencySnapshot(previous: Session[], incoming: Session[]): Session[] {
  const incomingById = new Map(incoming.map(session => [session.id, session]))
  const previousIds = new Set(previous.map(session => session.id))
  const reconciled = previous.map(existing => {
    const summary = incomingById.get(existing.id)
    if (summary) return mergeSessionSummaries([existing], [summary])[0]
    if (existing.emergency_alert == null && !(existing.unacknowledged_emergency_count ?? 0)) return existing
    return {
      ...existing,
      emergency_alert: null,
      unacknowledged_emergency_count: 0
    }
  })
  for (const summary of incoming) {
    if (!previousIds.has(summary.id)) reconciled.push(summary)
  }
  return reconciled
}

function mergeEventsBySequence(...pages: Event[][]): Event[] {
  const byId = new Map<string, Event>()
  for (const event of pages.flat()) {
    const key = event.id || `seq:${event.seq}`
    const previous = byId.get(key)
    if (previous && eventEndSeq(previous) > eventEndSeq(event)) continue
    const merged = previous ? mergeProviderInterruptionEvent(previous, event) : event
    byId.set(
      key,
      previous?.trace_counts && !merged.trace_counts
        ? { ...merged, trace_counts: previous.trace_counts }
        : merged
    )
  }
  return [...byId.values()].sort((left, right) => left.seq - right.seq)
}

function timelinePageNextBefore(page: TimelinePage): number | null {
  if (!page.has_more) return null
  return page.next_semantic_before
    ?? page.next_before
    ?? page.before
    ?? page.events[0]?.seq
    ?? null
}

function semanticAttemptSucceeded(page: TimelinePage): boolean {
  return page.semantic_paging ?? (page.semantic_item_count != null)
}

/**
 * The newest history revision a cache knows once it takes this page: its own, or one a tombstone in the page carries.
 * Every rewind bumps the server's revision and stamps it on its tombstone, so a server revision above this one is a
 * deletion the cache never saw: its window is rebuilt from the server instead of merged over rows that may be gone.
 */
function seenHistoryRevision(cachedRevision: number | null | undefined, page: TimelinePage): number {
  return Math.max(cachedRevision ?? 0, ...page.events.map(event => (
    event.type === 'history_rewound' && Number.isSafeInteger(event.history_revision) ? event.history_revision! : 0
  )))
}


function linkedFilename(response: Response, target: string): string {
  const disposition = response.headers.get('content-disposition') ?? ''
  const encoded = disposition.match(/filename\*=UTF-8''([^;]+)/i)?.[1]
  const quoted = disposition.match(/filename="([^"]+)"/i)?.[1]
  const plain = disposition.match(/filename=([^;]+)/i)?.[1]?.trim()
  let candidate = encoded ? safeDecode(encoded) : quoted || plain
  if (!candidate) candidate = basename(target.split(/[?#]/, 1)[0])
  return sanitizeFilename(candidate || 'linked-file')
}

function safeDecode(value: string): string {
  try { return decodeURIComponent(value) } catch { return value }
}

function sanitizeFilename(value: string): string {
  const cleaned = basename(value).replace(/[\u0000-\u001f/:]/g, '_').trim()
  return cleaned || 'linked-file'
}
