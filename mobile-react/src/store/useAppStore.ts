import { create } from 'zustand'
import { rememberedFolderOrder, sharesFolderOrder, sidebarFolderOrder, unreadCount } from '../lib/session-order'
import { sessionNeedsProviderInteraction } from '../lib/claude-controls'
import { newIdempotencyKey } from '../lib/team-network'
import { remoteChatTitlesFrom } from '../lib/live-chat-title'
import { clearAllTerminalStatuses, clearProfileTerminalRuntime, clearTerminalTabRuntime } from '../lib/terminalStatus'
import { isImportedHistoryRecord, isImportedProviderControlMetadata } from '../lib/provider-origin'
import { shouldAcceptReasoningStream } from '../lib/reasoning-stream'
import { AppState as NativeAppState, Linking } from 'react-native'
import NetInfo from '@react-native-community/netinfo'
import * as Notifications from 'expo-notifications'
import { rustSuspendTransportAsync } from 'agentsdock-rust-core'
import type {
  AgentFile,
  AgentCrossChatRoutesSnapshot,
  AppearanceMode,
  Backend,
  ChatDefaults,
  ChatReference,
  CrossServerChats,
  TeamReference,
  CreateJobInput,
  CreateGroupChatInput,
  CreateSessionInput,
  Event,
  FailedUpload,
  FolderOrder,
  GroupChat,
  GroupChatEvent,
  GroupChatMemberRef,
  Health,
  SendGroupMessageInput,
  UpdateGroupChatInput,
  Job,
  JobRunResponse,
  JobRunHistoryPage,
  PinnedItem,
  ProcessSnapshot,
  ProviderCommandSelection,
  ProviderReloadResult,
  QueuedRunNowResponse,
  QueuedRunStatus,
  QueuedTurn,
  ReasoningSummaryStreamSnapshot,
  RemoteServer,
  DelegatedHubInfo,
  DelegatedHubStatus,
  DelegatedHubSyncAuthResult,
  RemoteServerDeployJob,
  ServerRunningChats,
  RemoteServerDeployLogEntry,
  RuntimeCatalog,
  ServerUpdateStatus,
  Session,
  Snapshot,
  TimelinePage,
  TimelineIndex,
  TimelineTracePage,
  TimelineSearchResult,
  TmuxPane,
  PublicServerProfile,
  StoredServerProfile,
  UpdateServerProfileInput,
  UpdateJobInput,
  UploadRef,
  WorkspacePreferences,
  Surface,
  SurfaceKind,
  UpdateSurfaceInput,
} from '../types'
import { AgentServerClient, AgentServerClientDisposedError, AgentServerClientUnvalidatedError, ServerError, WebSocketConnectionError } from '../api/AgentServerClient'
import { addressProvesServer } from '../lib/connect-proof'
import { DIRECT_WARMING_PACE, REMOTE_WARMING_PACE, drainedWarmingBytes, nextWarmingPause, warmChatOrder, warmingBudgetWaitMs, type WarmingPace } from '../lib/chat-warming'
import { errorMessage, isUnread, normalizeServerURL } from '../lib/format'
import { classifyPushedSessionSummary, reconcileHealthActiveSessions } from '../lib/active-sessions'
import { isSubagentActive, subagentsFromEvents } from '../lib/subagents'
import { isServerSetupRequired, shouldAutoConnectServer } from '../lib/first-launch'
import { SNAPSHOT_CACHE_VERSION, eventEndSeq, eventsEndSeq, rawEventSpan, shouldReplaceCachedTimeline, snapshotLatestSeq } from '../lib/history'
import { crossChatQueueRefreshSessionId, isUserQueuedTurn, queuedDeliverySkipIdentity, queuedMoveCrossesDeliveryBarrier, queuedTurnHasEarlierDeliveryBarrier, resolveNewQueuedTurn, updateQueuedTurns } from '../lib/queue'
import { isAgentActivityEvent, isTurnEndNotificationEvent } from '../lib/codex-controls'
import { checkpointRestoreAvailable, sessionRewindAvailable } from '../lib/session-rewind'
import {
  agentCrossChatRoutesAvailable,
  chatReferencesEqual,
  crossServerChatReferencesAccepted,
  interactiveClientCapabilities,
  localChatReferenceContractSupported,
  parseStoredChatReferences,
  reconcileChatReferences,
  removeChatReferencesForSession,
  routeHintMentionsAvailable,
  restoreFailedChatComposer,
  supportedCrossChatTargetBackends,
  validChatReferences,
} from '../lib/chat-references'
import { agentRouteCapacityError, isAgentRouteRevisionConflict } from '../lib/agent-route-policy'
import { publishProviderRuntimeChanged } from '../lib/provider-runtime-events'
import { publishProviderUsageChanged } from '../lib/provider-usage-events'
import { publishSideChatChanged } from '../lib/side-chat'
import { reconcileTeamReferences, requireTeamReferenceSupport, restoreFailedTeamReferences, teamMessagesAvailable, teamReferenceContractSupported, teamReferencesEqual, teamReferenceTokenPresent, validTeamReferences } from '../lib/team-references'
import { BUILT_IN_HUB_TOKEN, DEFAULT_SERVER_URL, localHubAlive } from '../lib/server-setup'
import { serverSearchQuery } from '../lib/server-search'
import { geminiBackendSupported, runtimeCurrentEffort, runtimeSelectionError, sessionRuntimeCatalog } from '../lib/runtime-catalog'
import { clearCodeReviewFallbacks } from '../lib/code-review'
import { SessionMutationReconciler, clearOmittedPendingInteractions, type SessionReadToken } from '../lib/session-mutation-reconciler'
import { subagentSnapshotMeta, type SubagentSnapshotMeta } from '../lib/run-subagents'
import { APP_FONT_SCALE_DEFAULT, clampAppFontScale } from '../lib/typography'
import { isWelcomeSession, withoutWelcomeRecord } from '../lib/welcome-session'
import { isNativeSteerSupersession, projectPresentableHistory } from '../lib/timeline'
import { timelineTargetIsRepresented } from '../lib/timeline-history-navigation'
import {
  IN_MEMORY_SNAPSHOT_LIMIT,
  LIVE_TIMELINE_EVENT_LIMIT,
  boundHistoricalTimelineEvents,
  boundLiveTimelineEvents,
  historicalTimelineEvents,
  liveTimelineEventsWereTrimmed,
  mergeEvents,
  mergeFiles,
  sanitizeTimelineEvent,
  sanitizeTimelineFile,
  snapshotMapWith,
} from '../lib/timeline-memory'
import {
  loadCachedModelChoices,
  loadCachedSessions,
  cachedServerSummary,
  deleteProfileToken,
  loadPins,
  loadProfileSettings,
  loadProfileToken,
  loadSnapshot,
  loadWorkspacePreferences,
  migrateCacheNamespace,
  prepareSnapshotCacheGeneration,
  purgeCacheNamespace,
  removeSnapshot,
  saveCachedModelChoices,
  saveCachedSessions,
  savePins,
  saveProfileSettings,
  saveProfileToken,
  saveSnapshot,
  saveWorkspacePreferences,
  stageProfileToken,
} from '../storage/cache'
import {
  applyStoredServerProfileUpdate,
  assertUniqueServerProfile,
  createStoredServerProfile,
  DEFAULT_APPEARANCE,
  DEFAULT_CHAT_DEFAULTS,
  findDuplicateProfileByIdentity,
  HUB_PROXY_PREFIX,
  hubProxyBaseURL,
  hubOrphanCandidates,
  hubProxyRemoteId,
  hubRemoteProfileOrder,
  profileNamespace,
  reconcileHubProfiles,
} from '../lib/server-profiles'

const MIN_API_CONTRACT = 8
const SEMANTIC_PAGING_API_CONTRACT = 9
const TAIL_LIMIT = 240
// Keep cold legacy tail pages compact on mobile/cellular links (3-4x smaller than TAIL_LIMIT)
// while preserving TAIL_LIMIT for forward `after=` delta reconciliation; older history pages
// load on demand with compact=true.
const LEGACY_COLD_TAIL_LIMIT = 60
const SEMANTIC_TAIL_LIMIT = 20
// Wait briefly for an in-flight /subagents prefetch so fast LAN opens still commit atomically
// without layout shift, while slow cellular/tunnel /subagents reads never hold up first paint.
const SUBAGENT_PREFETCH_GRACE_MS = 150
const SUBAGENT_PREFETCH_PENDING = Symbol('subagent-prefetch-pending')
// Maximum known sequence lag (and immediate WS event budget while HTTP reconcile is in flight)
// for racing a cached timeline WebSocket against HTTP. Larger gaps wait for one-shot HTTP
// delta/tail reconciliation so historical tool calls never visibly tick upward one by one.
const PARALLEL_STREAM_MAX_KNOWN_LAG = 8
// A socket can replay hundreds of trace packets without a replay-end marker.
// A quiet interval ends the batch; continuous output must still make progress.
const TRACE_QUIET_MS = 100
const TRACE_BURST_QUIET_MS = 400
const TRACE_MAX_WAIT_MS = 1_000
const TRACE_CATCHUP_MAX_WAIT_MS = 3_000
const SEMANTIC_OLDER_LIMIT = 96
const LEGACY_OLDER_LIMIT = 240
const OLDER_TARGET_EVENTS = 96
const OLDER_MAX_REQUESTS = 6
const HISTORY_SEEK_SIDE_LIMIT = 80
const FOREGROUND_REFRESH_MS = 60_000
const BACKGROUND_SUMMARY_STREAM_MAX_MS = 5 * 60_000
const LIVE_SNAPSHOT_SAVE_DEBOUNCE_MS = 2_000
const READ_RECEIPT_DEBOUNCE_MS = 3_000
const SUBAGENT_POLL_MS = 5_000
const WORKSPACE_SAVE_DEBOUNCE_MS = 350
const SYNC_RECOVERY_DELAYS_MS = [1_000, 2_000, 4_000, 8_000, 15_000, 30_000] as const
// Keep recently-viewed foreground chats' live streams warm (matching IN_MEMORY_SNAPSHOT_LIMIT)
// so flipping back to a chat just opened is instant instead of repeating HTTP + WS handshakes.
// Non-selected streams close after WARM_TIMELINE_STREAM_IDLE_MS, on any drop, or on backgrounding.
const WARM_TIMELINE_STREAM_LIMIT = IN_MEMORY_SNAPSHOT_LIMIT
const WARM_TIMELINE_STREAM_IDLE_MS = 90_000

interface TimelineStreamEntry {
  sessionId: string
  scope: ConnectionScope
  stop: () => void
  connected: boolean
  latestSeq: number
  /** Highest seq already applied from HTTP reconcile so lagging WS catchup skips duplicates. */
  reconciledThrough: number | null
  /** True while an HTTP reconcile is in flight alongside a parallel WS opened on cached selection. */
  reconciling: boolean
  reconcileAppliedCount: number
  bufferedDuringReconcile: Event[]
  idleTimer: ReturnType<typeof setTimeout> | null
}

let selectedStream: TimelineStreamEntry | null = null
const warmTimelineStreams = new Map<string, TimelineStreamEntry>()
let selectionEpoch = 0
let historyPagingEpoch = 0
let timelineSeekIntentEpoch = 0
let surfacesMutationEpoch = 0
let surfaceFieldSeqCounter = 0
const surfaceFieldSeqs = new Map<string, Partial<Record<'name' | 'folder' | 'url' | 'page_title', number>>>()
let refreshTimer: ReturnType<typeof setInterval> | null = null
let periodicRefreshInFlight = false
let inactiveProbeInFlight = false
let appStateSubscription: { remove(): void } | null = null
let syncInFlight: { sessionId: string; epoch: number; replaying: TimelineStreamEntry | null; promise: Promise<void> } | null = null
let syncRecovery: { key: string; attempt: number; timer: ReturnType<typeof setTimeout> | null } | null = null
let refreshSessionsInFlight: { scope: ConnectionScope; promise: Promise<void> } | null = null
let reconnectSessionsInFlight: Promise<unknown> | null = null
let refreshJobsInFlight: { scope: ConnectionScope; promise: Promise<void>; dirty: boolean } | null = null
// Live events arrive in bursts (turn_finished plus its codex_* trailers, several
// artifacts per tool call); the follow-up fetch runs once per quiet burst.
const LIVE_EVENT_REFRESH_DEBOUNCE_MS = 500
let pendingSessionRowRefresh: { scope: ConnectionScope; sessionIds: Set<string>; timer: ReturnType<typeof setTimeout> } | null = null
let pendingJobsRefreshTimer: ReturnType<typeof setTimeout> | null = null
let quickCreateSessionInFlight: { scope: ConnectionScope; promise: Promise<boolean> } | null = null
/** The hub job `deployHubRemoteServer` or `moveHubRemote` is currently polling, if any; lets cancelHubDeploy reach both the poll loop and the server-side job. */
let hubDeployInFlight: { client: AgentServerClient; jobId: string; cancelled: boolean } | null = null
/**
 * How long a hub that does not answer is asked again: for a job's poll, and for the question which job it runs.
 * A hub that restarts for its Update & redeploy all goes on with the job when it is ready within 300 s of the
 * request (UPDATE_ALL_READY_SECONDS in server/remote_servers.py). This window begins with the first request that
 * got no answer, at the earliest 5 s after that request, so it covers every job the hub goes on with.
 */
const HUB_NO_ANSWER_MS = 300_000
/** The one poll loop of `followRunningHubJob`, however often the Servers sheet opens while the hub's job runs. */
let hubJobFollow: {
  listeners: Set<(entry: RemoteServerDeployLogEntry) => void>
  log: RemoteServerDeployLogEntry[]
  result: Promise<{ failures: string | null; restarted: boolean } | null>
} | null = null
/** The `server_instance_id` whose catalog `runtime` holds; a profile switch clears `runtime` itself. */
let runtimeServerInstance: string | undefined

/**
 * The profile of the hub that proxies `/api/remote/<id>` profiles: the base of any such profile, or the
 * active server while it is a hub with no remotes yet. Remotes are added through it from any server.
 */
export function hubProfile(state: Pick<AppState, 'profiles' | 'activeProfileId' | 'serverURL' | 'health'>): PublicServerProfile | undefined {
  const bases = new Set(state.profiles.map(profile => hubProxyBaseURL(profile.serverURL)))
  return state.profiles.find(profile => bases.has(normalizeServerURL(profile.serverURL)))
    ?? (state.health?.capabilities?.remote_servers_v1?.available && hubProxyRemoteId(state.serverURL) === null
      ? state.profiles.find(profile => profile.id === state.activeProfileId)
      : undefined)
}
/** The automatic identity reset of a hub-proxied remote (see acceptHealthIdentity), so repeated health checks start it once. */
let hubIdentityResetInFlight: Promise<void> | null = null
let readReceiptTimer: ReturnType<typeof setTimeout> | null = null
let pinSaveQueue: Promise<void> = Promise.resolve()
const notifiedEvents = new Set<string>()
let foregroundRepairInFlight: Promise<void> | null = null
let activeSessionRevision = 0
let profileSwitchIntent = 0
let initializePromise: Promise<void> | null = null
let profileMutationQueue: Promise<void> = Promise.resolve()
let activeConnectionMutationDepth = 0
let reconnectInFlight: { scope: ConnectionScope; promise: Promise<void> } | null = null
let searchRequestRevision = 0
let notificationPermissionRequested = false
let lastBadgeCount: number | null = null
let pendingWorkspaceSave: { scope: ConnectionScope; value: WorkspacePreferences; timer: ReturnType<typeof setTimeout> } | null = null
let pendingLiveSnapshotSave: { scope: ConnectionScope; snapshot: Snapshot; timer: ReturnType<typeof setTimeout> } | null = null
const sendPromptInFlight = new Set<string>()
// A send whose outcome is unknown (timeout, lost response) may still reach the
// server. Resending the same message reuses its request id so it runs only once.
const unconfirmedTurnRequests = new Map<string, { clientRequestId: string; prompt: string; fileIds: string }>()
let turnAdmissionCounter = 0
const queuedRunInFlight = new Map<string, { queuedId: string; promise: Promise<boolean> }>()
const scheduledJobRunInFlight = new Map<string, { scope: ConnectionScope; promise: Promise<JobRunResponse | null> }>()
const stopTurnInFlight = new Set<string>()
const providerReloadInFlight = new Set<string>()
const forkSessionInFlight = new Set<string>()
const rewindSessionInFlight = new Set<string>()
const queueSnapshotRefreshInFlight = new Map<string, { dirty: boolean }>()
const queuedDeliverySkipTokens = new Map<string, symbol>()
const olderPageInFlight = new Map<string, Promise<number>>()
const subagentsRefreshInFlight = new Map<string, Promise<void>>()
let subagentFetchSeqCounter = 0
const subagentFetchLatestToken = new Map<string, number>()
function nextSubagentFetchToken(sessionId: string): number {
  subagentFetchSeqCounter += 1
  subagentFetchLatestToken.set(sessionId, subagentFetchSeqCounter)
  return subagentFetchSeqCounter
}
let subagentPoll: { sessionId: string; timer: ReturnType<typeof setInterval> } | null = null
const filePageInFlight = new Map<string, Promise<void>>()
const sessionMutations = new SessionMutationReconciler()
let sessionMembershipSeq = 0
const sessionDeletedAtSeq = new Map<string, number>()
const sessionCreatedAtSeq = new Map<string, number>()

function markSessionMembershipDeleted(sessionId: string): void {
  sessionMembershipSeq += 1
  sessionDeletedAtSeq.set(sessionId, sessionMembershipSeq)
  sessionCreatedAtSeq.delete(sessionId)
  pendingSummaryBatch.delete(sessionId)
  subagentFetchLatestToken.delete(sessionId)
  subagentsRefreshInFlight.delete(sessionId)
  stopTimelineStream(sessionId)
  if (pendingLiveSnapshotSave?.snapshot.session.id === sessionId) {
    clearTimeout(pendingLiveSnapshotSave.timer)
    pendingLiveSnapshotSave = null
  }
}

function markSessionMembershipCreated(sessionId: string): void {
  sessionMembershipSeq += 1
  sessionCreatedAtSeq.set(sessionId, sessionMembershipSeq)
  sessionDeletedAtSeq.delete(sessionId)
}

function clearSessionMembershipTracking(): void {
  sessionMembershipSeq += 1
  sessionDeletedAtSeq.clear()
  sessionCreatedAtSeq.clear()
}

function removeSessionData(state: AppState, removed: Set<string>, sessions: Session[], active: Set<string>) {
  const snapshots = { ...state.snapshots }
  const drafts = { ...state.drafts }
  const chatReferencesBySession = removeChatReferencesForSession(state.chatReferencesBySession, removed)
  const teamReferencesBySession = { ...state.teamReferencesBySession }
  const uploads = { ...state.uploads }
  const uploadPending = { ...state.uploadPending }
  const uploadFailed = { ...state.uploadFailed }
  const subagentsBySession = { ...state.subagentsBySession }
  const subagentSnapshotMetaBySession = { ...state.subagentSnapshotMetaBySession }
  const activeSessionIds = new Set(active)
  for (const id of removed) {
    delete snapshots[id]
    delete drafts[id]
    delete teamReferencesBySession[id]
    delete uploads[id]
    delete uploadPending[id]
    delete uploadFailed[id]
    delete subagentsBySession[id]
    delete subagentSnapshotMetaBySession[id]
    activeSessionIds.delete(id)
  }
  const selectedSessionId = state.selectedSessionId && removed.has(state.selectedSessionId)
    ? firstListedSession(sessions)?.id ?? null : state.selectedSessionId
  return {
    sessions, snapshots, drafts, chatReferencesBySession, teamReferencesBySession,
    uploads, uploadPending, uploadFailed, subagentsBySession, subagentSnapshotMetaBySession,
    activeSessionIds, selectedSessionId,
    historyWindow: state.historyWindow && removed.has(state.historyWindow.sessionId) ? null : state.historyWindow,
  }
}

async function applyLocalSessionRemovals(
  scope: ConnectionScope,
  removed: Set<string>,
  set: (value: Partial<AppState>) => void,
  get: () => AppState,
): Promise<void> {
  if (!connectionIsCurrent(scope)) return
  const state = get()
  const sessions = state.sessions.filter(value => !removed.has(value.id))
  const selectedRemoved = state.selectedSessionId && removed.has(state.selectedSessionId)
  const cleanup = Promise.all(Array.from(removed, id => removeSnapshot(scope.namespace, id))).catch(error => {
    if (connectionIsCurrent(scope)) set({ error: errorMessage(error) })
  })
  if (sessions.length !== state.sessions.length || selectedRemoved
      || Array.from(removed).some(id => state.snapshots[id] || state.subagentsBySession[id] || state.drafts[id] || state.uploads[id])) {
    const next = removeSessionData(state, removed, sessions, state.activeSessionIds)
    set({
      ...next,
      profiles: updateProfileRuntime(state.profiles, scope.profileId, { cachedUnreadCount: unreadCount(sessions) }),
    })
    if (!scope.namespaceAdopting) void saveCachedSessions(scope.namespace, sessions).catch(() => undefined)
    scheduleCurrentWorkspaceSave(get)
    void updateBadge(get())
    // Publish the successor before yielding to storage. A later tap must win,
    // including when persistence is slow or fails.
    if (selectedRemoved) {
      selectionEpoch += 1
      if (next.selectedSessionId) await get().selectSession(next.selectedSessionId, scope.generation, { preserveSurface: true })
      else set({ liveConnected: false, syncSessionId: null, syncStatus: 'idle', syncError: null, lastTimelineSyncAt: null })
    }
  }
  await cleanup
}

const SEND_IN_FLIGHT_SERVER_MUTATION_MESSAGE = 'A message is still sending. Wait for it to finish before switching or changing the active server.'
const SESSION_REWIND_UNAVAILABLE_MESSAGE = 'Update AgentsServer to edit earlier turns or restore checkpoints in this chat.'
const SESSION_REWIND_BUSY_MESSAGE = 'Wait for the current turn to finish before editing an earlier turn or restoring a checkpoint.'
const HISTORY_RELOAD_BUSY_MESSAGE = 'Wait for the current turn to finish before reloading history.'
const SERVER_MUTATION_IN_FLIGHT_SEND_MESSAGE = 'The active server is being changed. Wait for it to finish before sending.'
const TIMELINE_INTERNAL_EVENT_TYPES = new Set([
  'turn_queued',
  'turn_unqueued',
  'turn_queue_updated',
  'turn_queue_reordered',
  'turn_queue_run_now',
  'turn_queue_paused',
  'turn_queue_delivery_fenced',
  'queue_snapshot',
  'subagent_state',
  'job_updated',
  'job_deleted',
  'claude_subagents_stopped',
])
const BATCHABLE_TRACE_TYPES = new Set(['reasoning_summary', 'tool_started', 'tool_finished', 'codex_thread_status'])
// These calls drive the child activity strip and its poll, even before a subagent_state arrives.
const SUBAGENT_TOOLS = new Set(['agent', 'task', 'spawn_agent', 'invoke_agent', 'invoke_subagent'])
const SESSION_METADATA_PASSIVE_EVENT_TYPES = new Set([
  ...TIMELINE_INTERNAL_EVENT_TYPES,
  ...BATCHABLE_TRACE_TYPES,
  // Retained in the snapshot so the projector can carry its checkpoint commit
  // onto the turn, but never a transcript row or session activity.
  'turn_checkpoint',
  'raw_event',
])

class SendInFlightServerMutationError extends Error {
  constructor() {
    super(SEND_IN_FLIGHT_SERVER_MUTATION_MESSAGE)
    this.name = 'SendInFlightServerMutationError'
  }
}

class StaleActionScopeError extends Error {
  constructor() {
    super('This action belongs to a server workspace that is no longer active.')
    this.name = 'StaleActionScopeError'
  }
}

interface ConnectionScope {
  readonly profileId: string
  readonly generation: number
  namespace: string
  namespaceAdopting: boolean
  pendingDeletions?: Set<string>
  catalogRead?: { revision: number; promise: Promise<void> }
  healthFailures: number
  healthRetry?: { timer: ReturnType<typeof setTimeout>; retry: () => void }
  jobsMutationRevision: number
  readonly client: AgentServerClient
}

let connectionGeneration = 0
let activeConnection: ConnectionScope = {
  profileId: 'uninitialized',
  generation: connectionGeneration,
  namespace: 'profile:uninitialized',
  namespaceAdopting: false,
  healthFailures: 0,
  jobsMutationRevision: 0,
  client: new AgentServerClient(DEFAULT_SERVER_URL, '', { requireValidation: true }),
}

export let client = activeConnection.client

/**
 * expo-image source for a chat attachment through `connection`. A file id names bytes that never change, and the
 * disk cache key leaves the server's address out: switching between its LAN and Tailscale addresses never downloads an
 * image again.
 */
export function attachmentImageSource(connection: AgentServerClient, sessionId: string, fileId: string): { uri: string; headers: Record<string, string>; cacheKey: string } {
  return { uri: connection.fileURL(sessionId, fileId), headers: connection.authHeaders(), cacheKey: attachmentCacheKey(sessionId, fileId) }
}

/** attachmentImageSource's cache key: the server's identity (its profile until one is pinned), the chat, the file id. */
export function attachmentCacheKey(sessionId: string, fileId: string): string {
  return `${activeConnection.namespace}/${sessionId}/${fileId}`
}

const agentRouteRefreshTokens = new Map<string, symbol>()
const agentRouteMutationTokens = new Map<string, symbol>()

function emptyAgentRouteState() {
  agentRouteRefreshTokens.clear()
  agentRouteMutationTokens.clear()
  queuedDeliverySkipTokens.clear()
  return {
    agentRoutesBySession: {},
    agentRouteErrorsBySession: {},
    agentRouteLoadingSessionIds: new Set<string>(),
    revokingAgentRouteIds: new Set<string>(),
    skippingQueuedDeliveryIds: new Set<string>(),
  }
}

/**
 * The request fence shared by every component that holds a connection for a
 * request: that connection is still the one the user is on and requests are
 * allowed. Callers add narrower checks (selected chat, workspace adoption).
 * `isValidated` is already false once the client is disposed.
 */
export function capturedConnectionIsCurrent(connection: AgentServerClient, profileId: string | null, generation: number): boolean {
  const state = useAppStore.getState()
  return client === connection
    && connection.isValidated
    && state.activeProfileId === profileId
    && state.profileGeneration === generation
    && state.connected
    && !state.connecting
    && !state.switchingProfileId
}

function captureAgentRouteGuard(scope: ConnectionScope, get: () => AppState): () => boolean {
  const validationRevision = scope.client.validationRevision
  const identity = get().health?.server_identity
  const instance = get().health?.server_instance_id
  return () => capturedConnectionIsCurrent(scope.client, scope.profileId, scope.generation)
    && scope.client.validationRevision === validationRevision
    && !get().workspaceAdopting
    && get().health?.server_identity === identity
    && get().health?.server_instance_id === instance
}

function captureConnection(): ConnectionScope { return activeConnection }
function connectionIsCurrent(scope: ConnectionScope): boolean { return activeConnection === scope }
function markJobsMutated(scope: ConnectionScope): void {
  scope.jobsMutationRevision += 1
  if (refreshJobsInFlight?.scope === scope) refreshJobsInFlight.dirty = true
}
function isStaleConnectionError(error: unknown, scope: ConnectionScope): boolean {
  return !connectionIsCurrent(scope) || isClientGoneError(error)
}
/** The client was disposed or lost its validation while the request ran; nothing to report. */
function isClientGoneError(error: unknown): boolean {
  return error instanceof AgentServerClientDisposedError || error instanceof AgentServerClientUnvalidatedError
}

function captureValidatedConnection(get: () => AppState, expectedGeneration?: number): ConnectionScope {
  const scope = captureConnection()
  const state = get()
  if (
    (expectedGeneration !== undefined && expectedGeneration !== scope.generation)
    || state.profileGeneration !== scope.generation
    || state.activeProfileId !== scope.profileId
  ) {
    throw new StaleActionScopeError()
  }
  if (!scope.client.isValidated || !state.connected || state.connecting || state.switchingProfileId) {
    throw new Error('Wait for server identity verification before sending requests.')
  }
  return scope
}

function validatedConnectionOrReport(
  get: () => AppState,
  set: (value: Partial<AppState>) => void,
  expectedGeneration?: number,
): ConnectionScope | null {
  try {
    return captureValidatedConnection(get, expectedGeneration)
  } catch (error) {
    set({ error: errorMessage(error) })
    return null
  }
}

function installConnection(
  profileId: string,
  serverURL: string,
  token: string,
  namespace: string,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
): ConnectionScope {
  const previous = activeConnection
  cancelHealthRetry(previous)
  filePageInFlight.clear()
  let next: ConnectionScope
  next = {
    profileId,
    generation: ++connectionGeneration,
    namespace,
    namespaceAdopting: false,
    healthFailures: 0,
    jobsMutationRevision: 0,
    client: new AgentServerClient(serverURL, token, {
      requireValidation: true,
      onAuthorizationFailure: error => forceValidationOffline(next, errorMessage(error), set),
      onServerError: error => {
        if (!connectionIsCurrent(next) || !serverUpdatePendingError(error)) return
        set(state => ({
          error: errorMessage(error),
          pendingServerUpdate: serverUpdateNotice(next, state.health),
        }))
      },
      // A failed request on a second address can mean the phone changed networks before NetInfo said so: the
      // connection moves to the primary before any retry, and the address waits for the next network change or
      // foreground to prove itself again.
      onConnectionLost: () => {
        if (!connectionIsCurrent(next) || !usesSecondAddress(next)) return
        const owner = secondAddressOwnerOf(next.profileId)
        if (owner) failedSecondAddressProfileIds.add(owner.id)
        forgetSecondAddresses()
      },
      onValidationChange: () => {
        if (!next.client.isValidated && connectionIsCurrent(next)) stopAllWarmTimelineStreams()
        if (connectionIsCurrent(next)) set(state => ({ validationRevision: state.validationRevision + 1 }))
      },
      // Open at a second address only while the current proof allows exactly this address.
      addressOpen: () => {
        if (!usesSecondAddress(next)) return true
        const profiles = useAppStore.getState().profiles
        const profile = profiles.find(value => value.id === next.profileId)
        return Boolean(profile) && profileAddress(profile!, profiles) === next.client.baseURL
      },
    }),
  }
  activeConnection = next
  client = next.client
  stopSelectedStream()
  previous.client.dispose()
  // load-bearing: `previous.client.dispose()` aborts every in-flight request of the old scope,
  // and those requests' `finally` blocks intentionally skip state mutation once
  // `connectionIsCurrent(previous)` is false. Reset all connection-scoped pending flags here so
  // `moveActiveConnection` (second-address switch/failover) never strands `Run now` or `Loading…`.
  set(state => {
    let filePaging = state.filePaging
    for (const [sessionId, entry] of Object.entries(state.filePaging)) {
      if (!entry?.loading) continue
      if (filePaging === state.filePaging) filePaging = { ...state.filePaging }
      filePaging[sessionId] = { ...entry, loading: false }
    }
    return {
      ...emptyAgentRouteState(),
      loadingSessionId: null,
      loadingOlder: {},
      filePaging,
      sendingSessionIds: new Set(),
      stoppingSessionIds: new Set(),
      rewindingSessionIds: new Set(),
      pendingQueuedRunIds: new Set(),
      pendingJobRunIds: new Set(),
      cancelingServerUpdate: false,
      groupChatLoading: false,
      searchBusy: false,
      validationRevision: state.validationRevision + 1,
    }
  })
  return next
}

/**
 * Second addresses proven on the current network, by profile id, each with what the proof was made for (proofKey). A
 * network change or the app's return to the foreground forgets them: a LAN address may belong to another device on the
 * next network, so the token goes there again only after a fresh proof.
 */
const provenSecondAddresses = new Map<string, string>()
/** Profiles whose second address proved but then failed to carry the connection: not probed again until the network changes or the app returns. */
const failedSecondAddressProfileIds = new Set<string>()
/** NetInfo's network (type, connected, IP address, access point); null until its first report. */
let networkFingerprint: string | null = null
/** Advanced by every network change after NetInfo's first report: a proof holds only within one. */
let networkGeneration = 0
let addressRoutingInFlight: { promise: Promise<void>; dirty: boolean } | null = null

/** The profile whose second address carries `profile`'s traffic: itself, or the hub a remote is proxied through. */
function secondAddressOwner(profile: PublicServerProfile, profiles: readonly PublicServerProfile[]): PublicServerProfile | undefined {
  const hub = hubProxyBaseURL(profile.serverURL)
  return hub === null ? profile : profiles.find(value => normalizeServerURL(value.serverURL) === hub)
}

function secondAddressOwnerOf(profileId: string): PublicServerProfile | undefined {
  const profiles = useAppStore.getState().profiles
  const profile = profiles.find(value => value.id === profileId)
  return profile && secondAddressOwner(profile, profiles)
}

/** What a proof was made for: a change of the address, the pinned identity or the token voids it. */
function proofKey(owner: PublicServerProfile): string {
  return `${owner.secondServerURL}\n${owner.serverIdentity}\n${owner.credentialVersion}`
}

/** The address `profile` is reached at: under its owner's second address while that is proven, else its own. */
function profileAddress(profile: PublicServerProfile, profiles: readonly PublicServerProfile[]): string {
  const owner = secondAddressOwner(profile, profiles)
  const remoteId = hubProxyRemoteId(profile.serverURL)
  if (!owner?.secondServerURL || provenSecondAddresses.get(owner.id) !== proofKey(owner)) return normalizeServerURL(profile.serverURL)
  return remoteId === null ? owner.secondServerURL : normalizeServerURL(owner.secondServerURL + HUB_PROXY_PREFIX + remoteId)
}

/**
 * A profile whose health on its primary address advertises connect_proof_v1 gets its second address probed. Saved
 * with the profile, so a cold start with the primary down can still try the second address.
 */
function learnConnectProof(profileId: string, health: Health): void {
  const advertised = health.capabilities?.connect_proof_v1?.available === true
  const profile = useAppStore.getState().profiles.find(value => value.id === profileId)
  if (!profile || Boolean(profile.connectProof) === advertised) return
  // A later health check sets it again if a concurrent profile edit drops it before this save.
  useAppStore.setState(state => ({ profiles: state.profiles.map(value => value.id === profileId ? { ...value, connectProof: advertised || undefined } : value) }))
  void saveProfileSettingsFromState(useAppStore.getState).catch(() => undefined)
  if (advertised) void routeActiveConnection()
}

/** AppState.secondAddressInUse for `profile` connected at `address`. */
function secondAddressState(profile: PublicServerProfile, profiles: readonly PublicServerProfile[], address: string): AppState['secondAddressInUse'] {
  const owner = secondAddressOwner(profile, profiles)
  return owner?.secondServerURL && address !== normalizeServerURL(profile.serverURL) ? { profileId: owner.id, address: owner.secondServerURL } : null
}

function usesSecondAddress(scope: ConnectionScope): boolean {
  return scope.client.baseURL !== normalizeServerURL(useAppStore.getState().serverURL)
}

/**
 * Forgets every proven second address, which closes a second-address client at once (its addressOpen), and moves the
 * active connection to its primary; routeActiveConnection brings it back after a fresh proof.
 */
function forgetSecondAddresses(): void {
  provenSecondAddresses.clear()
  const scope = activeConnection
  const profile = useAppStore.getState().profiles.find(value => value.id === scope.profileId)
  if (!profile || !usesSecondAddress(scope)) return
  // Requests already on their way there are aborted, and nothing waits on the connection while a profile switch holds
  // the move back. Do not open a fresh primary connection while the app is backgrounded; foreground return routes it.
  scope.client.revokeValidation()
  useAppStore.setState({ connected: false, liveConnected: false })
  if (NativeAppState.currentState !== 'active') return
  moveActiveConnection(scope, profile, normalizeServerURL(profile.serverURL))
}

/**
 * Moves the active profile's connection to `address`, another address of the same server, as a new client: every
 * component holding the old one (streams, terminals, browser tabs, images) reattaches to the new client. While a
 * profile switch or an identity adoption runs, the move waits for the next routing; the closed gate keeps the old
 * client from sending anything meanwhile.
 */
function moveActiveConnection(scope: ConnectionScope, profile: PublicServerProfile, address: string): void {
  const { getState: get, setState: set } = useAppStore
  if (!connectionIsCurrent(scope) || scope.namespaceAdopting || get().switchingProfileId || get().workspaceAdopting) return
  stopSelectedStream()
  const next = installConnection(scope.profileId, address, get().token, scope.namespace, set)
  set({
    profileGeneration: next.generation,
    addressMoveGeneration: next.generation,
    connected: false,
    connecting: false,
    liveConnected: false,
    secondAddressInUse: secondAddressState(profile, get().profiles, address),
  })
  void get().reconnect()
}

/**
 * Moves the active connection to its second address once that proves to be the same server (only a nonce goes
 * there), or to its primary when it does not. A call while one runs makes it run once more.
 */
function routeActiveConnection(): Promise<void> {
  if (addressRoutingInFlight) {
    addressRoutingInFlight.dirty = true
    return addressRoutingInFlight.promise
  }
  const routing = { promise: Promise.resolve(), dirty: false }
  addressRoutingInFlight = routing
  routing.promise = (async () => {
    try {
      do {
        routing.dirty = false
        const get = useAppStore.getState
        if (NativeAppState.currentState !== 'active') return
        const scope = captureConnection()
        const profile = get().profiles.find(value => value.id === scope.profileId)
        if (!profile) return
        const owner = secondAddressOwner(profile, get().profiles)
        // Probed only with a pinned identity, and only for a server whose health on the primary advertised the proof.
        if (owner?.secondServerURL && owner.serverIdentity && owner.connectProof
          && !failedSecondAddressProfileIds.has(owner.id) && provenSecondAddresses.get(owner.id) !== proofKey(owner)) {
          const network = networkGeneration
          const proven = await addressProvesServer(owner.secondServerURL, await loadProfileToken(owner.id, owner.credentialVersion), owner.serverIdentity)
          // A proof that straddled a network change says nothing about the new network.
          if (proven && network === networkGeneration) provenSecondAddresses.set(owner.id, proofKey(owner))
        }
        const address = profileAddress(profile, get().profiles)
        if (connectionIsCurrent(scope) && address !== scope.client.baseURL) moveActiveConnection(scope, profile, address)
      } while (routing.dirty)
    } finally {
      addressRoutingInFlight = null
    }
  })()
  return routing.promise
}

export type ChatSyncStatus = 'idle' | 'cached' | 'syncing' | 'live' | 'reconnecting' | 'offline' | 'error'
type SyncReason = 'selection' | 'manual' | 'foreground' | 'server-ahead' | 'recovery' | 'backlog'

export interface HistoryWindow {
  profileGeneration: number
  sessionId: string
  beforeCursor: number
  snapshot: Snapshot
  /** Search results use a bounded, non-contiguous window around one anchor. */
  detached?: boolean
  anchorEventId?: string | null
  anchorSeq?: number | null
  anchorRevision?: number
}

interface FilePagingState {
  loading: boolean
  hasMore: boolean
  nextOffset: number
  error: string | null
  retryAppend: boolean
}

interface PendingServerUpdateNotice {
  profileId: string
  profileGeneration: number
  canCancel: boolean
}

interface SendPromptOptions {
  promptOverride?: string
  consumeComposer?: boolean
  allowBackgroundSession?: boolean
  admissionToken?: string
  admittedDraft?: string
  admittedFiles?: AgentFile[]
  chatReferences?: ChatReference[]
  teamReferences?: TeamReference[]
  /** Opaque provider command chosen from the composer palette. */
  skillSelection?: ProviderCommandSelection
  onAccepted?: (result: { queued: boolean }) => void
}

function timelinePageNextBefore(page: TimelinePage): number | null {
  if (!page.has_more) return null
  return page.next_before
    ?? page.next_semantic_before
    ?? page.before
    ?? page.events[0]?.seq
    ?? null
}

async function timelineSeekPage(
  scope: ConnectionScope,
  sessionId: string,
  options: { after?: number; before?: number; limit: number; tail: boolean },
  semantic: boolean,
): Promise<TimelinePage> {
  let page = await scope.client.sessionPage(sessionId, {
    ...options,
    visible: true,
    pageMode: semantic ? 'semantic' : undefined,
  })
  if (semantic && page.semantic_paging !== true) {
    // A proxy can report the current contract while dropping the semantic
    // query. Retry the same bounded window without compaction so the exact
    // search hit is not silently discarded.
    page = await scope.client.sessionPage(sessionId, { ...options, visible: true })
  }
  return page
}

function timelineDeltaLimit(health: Health | null): number {
  // Rust caps pages at 1,000 and keeps large tool results out of skeletons.
  // Use the full delta window there without enlarging cold opens or legacy payloads.
  const caps = health?.capabilities
  return caps?.rust_native_v2?.available && caps.skeleton_events_v1?.available ? 1_000 : TAIL_LIMIT
}

function supportsSemanticTimelinePaging(health: Health | null, targetClient: AgentServerClient): boolean {
  // load-bearing: `agentsdock-server-rs` advertises api_contract_version >= 9 (`rust_native_v2`)
  // without implementing `page_mode=semantic`; skip the wasted probe RTT unless it explicitly
  // advertises `semantic_paging_v1`.
  if (
    health?.capabilities?.rust_native_v2?.available === true
    && health?.capabilities?.semantic_paging_v1?.available !== true
  ) {
    return false
  }
  return (health?.api_contract_version ?? 0) >= SEMANTIC_PAGING_API_CONTRACT
    && targetClient.semanticPagingSupported !== false
}

/** A chat's newest window, the one it shows on open: semantic when the server honors it, else the legacy tail. */
async function fetchTimelineTail(
  scope: ConnectionScope,
  sessionId: string,
  semantic: boolean,
  { prefetch = false, catchUp }: { prefetch?: boolean; catchUp?: { after: number; limit: number } } = {},
): Promise<{ page: TimelinePage; semanticPaging: boolean }> {
  if (semantic) {
    const page = await scope.client.sessionPage(sessionId, { limit: SEMANTIC_TAIL_LIMIT, tail: true, visible: true, pageMode: 'semantic', prefetch })
    // A health contract alone is not proof that semantic paging was honored. Retry through the legacy endpoint shape
    // when older events exist so a proxy or non-semantic server cannot leave the tail truncated at 20 events.
    if (page.semantic_paging === true || !page.has_more || NativeAppState.currentState !== 'active') {
      return { page, semanticPaging: page.semantic_paging === true }
    }
  }
  // On a large jump the newest message may be thousands of tools behind
  // the live edge. Read both windows in one round trip. Only the activity
  // page owns the cursor, queue and session, even if the other read is newer.
  const [page, context] = await Promise.all([
    scope.client.sessionPage(sessionId, { limit: catchUp?.limit ?? LEGACY_COLD_TAIL_LIMIT, tail: true, visible: true, prefetch }),
    catchUp ? scope.client.sessionPage(sessionId, { limit: SEMANTIC_TAIL_LIMIT, tail: true, visible: true, compact: true }) : null,
  ])
  const before = page.events[0]?.seq
  if (catchUp && context && page.has_more && before != null && before > catchUp.after + 1
    && context.session.history_revision === page.session.history_revision) {
    const earlier = context.events.filter(event => eventEndSeq(event) < before)
    if (earlier.length) return {
      page: { ...page, events: [...earlier, ...page.events], next_before: earlier[0]!.seq },
      semanticPaging: false,
    }
  }
  return { page, semanticPaging: false }
}

/**
 * Every rewind bumps the server's history revision and stamps it on its tombstone. A revision the page's tombstones do
 * not reach is a deletion this cache never saw: the window is rebuilt from the server instead of merged over rows
 * that may be gone.
 */
function timelineHistoryDiverged(cached: Snapshot | undefined, page: TimelinePage): boolean {
  const serverRevision = page.session.history_revision
  const seenRevision = Math.max(cached?.historyRevision ?? 0, ...page.events.map(event => (
    event.type === 'history_rewound' && Number.isSafeInteger(event.history_revision) ? event.history_revision! : 0
  )))
  return Boolean(cached?.events.length) && serverRevision != null && serverRevision > 0 && seenRevision < serverRevision
}

/** The cached timeline after one page: merged into `current`, or replaced by an authoritative tail. */
function snapshotFromPage(current: Snapshot | undefined, page: TimelinePage, options: {
  session: Session
  fetchedFullTail: boolean
  fullTailSemanticPaging: boolean | null
  historyDiverged: boolean
  /** Rows the snapshot held when the request started; any others arrived meanwhile. */
  eventIdsAtStart: ReadonlySet<string>
}): Snapshot {
  const { session, fetchedFullTail, fullTailSemanticPaging, historyDiverged, eventIdsAtStart } = options
  const incomingEvents = page.events
    .filter(event => event.session_id === session.id && Number.isFinite(event.seq))
    .map(sanitizeTimelineEvent)
  const replaceEvents = (fetchedFullTail && fullTailSemanticPaging === true)
    || historyDiverged
    || shouldReplaceCachedTimeline(current, incomingEvents, page.latest_seq, page.has_more, fetchedFullTail)
  const now = Date.now()
  // If the live stream appended while a full-tail request was pending,
  // keep only those genuinely concurrent additions when replacing the
  // cached window. Old disconnected cache entries must not leak back in.
  const incomingIds = new Set(incomingEvents.map(event => event.id))
  const concurrentEvents = replaceEvents
    ? (current?.events ?? []).filter(event => !eventIdsAtStart.has(event.id) && !incomingIds.has(event.id))
    : []
  // Page rows (and, when replacing, the socket rows that overtook the page) enter through the
  // same reducer as live events; the page's queue is current as of its latest sequence.
  const seed: Snapshot = replaceEvents || !current
    ? {
        cacheVersion: SNAPSHOT_CACHE_VERSION, session, events: [], queuedTurns: [],
        files: current?.files ?? [], filesTotal: current?.filesTotal ?? 0,
        hasMore: false, total: current?.total ?? null, latestSeq: null, nextBefore: null, semanticPaging: null, cachedAt: now,
      }
    : { ...current, hasMore: false }
  const asOfSeq = page.latest_seq ?? Math.max(snapshotLatestSeq(current), eventsEndSeq(incomingEvents))
  const preserveNewerQueue = !replaceEvents && current != null && (current.queuedAsOfSeq ?? 0) > asOfSeq
  const ingested = ingestSnapshot(seed, {
    events: replaceEvents ? [...incomingEvents, ...concurrentEvents] : incomingEvents,
    ...(preserveNewerQueue ? {} : { queue: { turns: page.queued_turns, asOfSeq } }),
  })
  // A delta page that stops short of the server's newest row (a warming page) leaves the cursor at its last row, stored
  // or not, where the next page continues.
  const partial = !fetchedFullTail && (page.events_omitted_after ?? 0) > 0
  return {
    ...ingested,
    cacheVersion: SNAPSHOT_CACHE_VERSION,
    session,
    hasMore: (fetchedFullTail ? page.has_more : current?.hasMore ?? page.has_more) || ingested.hasMore,
    total: fetchedFullTail ? page.total : ingested.total,
    latestSeq: Math.max(ingested.latestSeq ?? 0, partial ? eventsEndSeq(incomingEvents) : page.latest_seq ?? 0),
    nextBefore: fetchedFullTail
      ? (page.has_more
          ? timelinePageNextBefore(page)
          : ingested.hasMore ? ingested.events[0]?.seq ?? null : null)
      : current?.nextBefore ?? null,
    semanticPaging: fetchedFullTail
      ? fullTailSemanticPaging
      : current?.semanticPaging ?? null,
    // The server's revision is adopted only with an authoritative window; a merged page
    // keeps the revision its tombstones reached, so a missed rewind stays detectable.
    historyRevision: (replaceEvents || fetchedFullTail)
      ? page.session.history_revision ?? ingested.historyRevision ?? null
      : ingested.historyRevision ?? null,
    cachedAt: now,
  }
}

Notifications.setNotificationHandler({
  handleNotification: async () => ({ shouldShowBanner: true, shouldShowList: true, shouldPlaySound: false, shouldSetBadge: true }),
})

interface AppState {
  initialized: boolean
  profiles: PublicServerProfile[]
  activeProfileId: string | null
  profileGeneration: number
  /** Monotonic revision incremented when client validation changes or a new client is installed. */
  validationRevision: number
  switchingProfileId: string | null
  workspaceAdopting: boolean
  connected: boolean
  liveConnected: boolean
  /** Counts, per chat, the times its Canvas comment threads should be read again. */
  canvasCommentNotices: Record<string, number>
  syncSessionId: string | null
  syncStatus: ChatSyncStatus
  syncError: string | null
  syncRetryAttempt: number
  syncRetryAt: number | null
  lastTimelineSyncAt: number | null
  connecting: boolean
  error: string | null
  pendingServerUpdate: PendingServerUpdateNotice | null
  cancelingServerUpdate: boolean
  serverURL: string
  /** The second address the active connection goes through and the profile it belongs to (the active one, or its hub); null on the primary. */
  secondAddressInUse: { profileId: string; address: string } | null
  /** The profileGeneration of the latest move between a server's addresses: the same server, so the UI stays as it is. */
  addressMoveGeneration: number
  serverConfigured: boolean
  token: string
  health: Health | null
  runtime: RuntimeCatalog | null
  cachedModelChoices: RuntimeCatalog | null
  sessions: Session[]
  /** See LiveChatTitleSource; filled by rememberRemoteChatTitles from the hub's chat list. */
  remoteChatTitles: Record<string, string>
  selectedSessionId: string | null
  /** The chat whose timeline is visible right now (AppShell keeps it current); null on the chat list. */
  onScreenSessionId: string | null
  /** The server's terminal and browser tabs for the active profile; refreshed with the chat list. */
  surfaces: Surface[]
  /** The server's `surfaces_revision` that `surfaces` was read at; null until the first read. */
  surfacesRevision: number | null
  selectedSurfaceId: string | null
  groupChats: GroupChat[]
  groupChatsRevision: number | null
  selectedGroupChatId: string | null
  groupChatEvents: Record<string, GroupChatEvent[]>
  groupChatHasMore: Record<string, boolean>
  groupChatLoading: boolean
  snapshots: Record<string, Snapshot>
  /** React can batch A -> B -> A without unmounting A's timeline. */
  timelineVisit: number
  historyWindow: HistoryWindow | null
  loadingSessionId: string | null
  loadingOlder: Record<string, boolean>
  filePaging: Record<string, FilePagingState | undefined>
  activeSessionIds: Set<string>
  /** Latest `subagent_state` record per subagent id, per chat; fed by the stream and the snapshot route, never the timeline. */
  subagentsBySession: Record<string, Record<string, Event>>
  /** Ephemeral live reasoning stream snapshot per chat; never persisted to offline cache. */
  reasoningStreams: Record<string, ReasoningSummaryStreamSnapshot>
  /** Completeness / 64-item truncation floor from the latest `/subagents` snapshot per chat. */
  subagentSnapshotMetaBySession: Record<string, SubagentSnapshotMeta>
  turnAdmissionTokens: Record<string, string>
  sendingSessionIds: Set<string>
  stoppingSessionIds: Set<string>
  rewindingSessionIds: Set<string>
  pendingQueuedRunIds: Set<string>
  pendingJobRunIds: Set<string>
  queuedRunStatus: Record<string, QueuedRunStatus | undefined>
  jobs: Job[]
  drafts: Record<string, string>
  /** An earlier user turn being edited in the composer; sending it rewinds the chat first. */
  editingTurn: Record<string, {
    runId: string
    seq?: number
    previousDraft: string
    previousUploads: AgentFile[]
    previousChatReferences: ChatReference[]
    previousTeamReferences: TeamReference[]
  } | null>
  chatReferencesBySession: Record<string, ChatReference[]>
  agentRoutesBySession: Record<string, AgentCrossChatRoutesSnapshot>
  agentRouteErrorsBySession: Record<string, string | null>
  agentRouteLoadingSessionIds: Set<string>
  revokingAgentRouteIds: Set<string>
  skippingQueuedDeliveryIds: Set<string>
  teamReferencesBySession: Record<string, TeamReference[]>
  uploads: Record<string, AgentFile[]>
  uploadPending: Record<string, UploadRef[]>
  uploadFailed: Record<string, FailedUpload[]>
  pins: PinnedItem[]
  folderOrder: string[]
  /** The revision of the shared folder order (folder_order_v1) that `folderOrder` shows; null before the first read and with an older server. */
  folderOrderRevision: number | null
  collapsedFolders: string[]
  chatDefaults: ChatDefaults
  fontScale: number
  appearance: AppearanceMode
  searchResults: TimelineSearchResult[]
  searchBusy: boolean
  searchError: string | null
  timelineIndex: Record<string, TimelineIndex>
  processes: Record<string, ProcessSnapshot>
  tmuxPanes: Record<string, TmuxPane[]>

  initialize(): Promise<void>
  applySettings(serverURL: string, token: string): Promise<void>
  testServerProfile(input: { profileId?: string; serverURL: string; accessToken?: string | null }): Promise<Health>
  /**
   * Deploys a new remote over SSH through the hub, or attaches an install another hub already deployed there,
   * whichever server is active, then reconciles the hub's registry into profiles. Resolves to the new profile id
   * and to what the deploy's CLI step could not do there.
   */
  deployHubRemoteServer(
    input: { mode: 'deploy' | 'attach'; sshHost: string; installDir?: string; name?: string; password?: string },
    onProgress: (entry: RemoteServerDeployLogEntry) => void,
  ): Promise<{ id: string; cliFailures?: string[] }>
  cancelHubDeploy(): Promise<void>
  /**
   * Server list "Redeploy", whichever server is active. The restart stops the remote's running chats and
   * background work, so without `force` it stops at a remote with any and reports its running chats: a count
   * (0: background work only), or null when the remote could not be checked.
   */
  redeployHubRemote(profileId: string, force: boolean, onProgress: (entry: RemoteServerDeployLogEntry) => void): Promise<{ redeployed: boolean; running: number | null; cliFailures?: string[] }>
  /**
   * Server list "Edit" with a new SSH host or install dir, whichever server is active: the hub moves the remote
   * under the same id and deploys there (server/remote_servers.py); chats stay with the previous install. The
   * new install's identity is adopted like any identity change behind the hub. Cancel stops it as it stops an add.
   */
  moveHubRemote(profileId: string, input: { sshHost?: string; installDir?: string }, onProgress: (entry: RemoteServerDeployLogEntry) => void): Promise<string[]>
  /**
   * Server list eye toggle, whichever server is active: the hub keeps the flag, so every device leaves a hidden
   * remote out of its server picker. The remote keeps running and its profile can still be selected.
   */
  setHubRemoteHidden(profileId: string, hidden: boolean): Promise<void>
  /**
   * Server list "Edit" with a new name for a hub remote, whichever server is active: the hub keeps the name, so every
   * device shows the same one. The profile takes the name the hub saved; a failed rename changes nothing here.
   */
  renameHubRemote(profileId: string, name: string): Promise<void>
  /**
   * Server list "Update & redeploy all", whichever server is active: the hub redeploys its remotes, updates
   * Claude Code and Codex on every server, then restarts itself. The restarts stop running chats, so without
   * `force` it changes nothing and resolves to the servers that have some (`running` null: could not be
   * checked); otherwise it resolves once the hub is back, with the steps that failed.
   */
  updateAndRedeployAll(force: boolean, onProgress: (entry: RemoteServerDeployLogEntry) => void): Promise<{ running: Array<ServerRunningChats & { name: string }>; failures: string | null; hubFirst: boolean }>
  /**
   * The Servers sheet opening: follows the deploy or Update & redeploy all the hub already runs (started on
   * another device, or by this app before the sheet closed or the app restarted) to its end, as
   * `updateAndRedeployAll` follows its own. Resolves to null when the hub runs none or cannot be asked;
   * `restarted`: the job ended with the hub's restart.
   */
  followRunningHubJob(onProgress: (entry: RemoteServerDeployLogEntry) => void): Promise<{ failures: string | null; restarted: boolean } | null>
  getDelegatedHub(): Promise<DelegatedHubInfo | null>
  setDelegatedHub(profileId: string, options?: { syncAuth?: boolean }): Promise<{ delegated_hub: DelegatedHubStatus; auth_sync?: DelegatedHubSyncAuthResult | null }>
  clearDelegatedHub(): Promise<DelegatedHubStatus>
  syncDelegatedHubAuth(profileId?: string): Promise<DelegatedHubSyncAuthResult>
  /** Server list "Update CLI" on any saved server; resolves with the CLI's last output line. */
  updateServerCli(profileId: string, backend: Backend): Promise<string>
  updateServerProfile(profileId: string, patch: UpdateServerProfileInput): Promise<void>
  removeServerProfile(profileId: string): Promise<void>
  reorderServerProfiles(profileIds: string[]): Promise<void>
  switchServerProfile(profileId: string): Promise<boolean>
  reconnect(): Promise<void>
  probeInactiveProfiles(): Promise<void>
  retryConnection(): Promise<void>
  cancelPendingServerUpdate(expectedGeneration?: number): Promise<boolean>
  refreshRuntime(): Promise<void>
  loadModelChoices(force: boolean): Promise<void>
  refreshSessions(expectedGeneration?: number): Promise<void>
  rememberRemoteChatTitles(servers: readonly CrossServerChats[]): void
  refreshSurfaces(expectedGeneration?: number): Promise<void>
  createSurface(kind: SurfaceKind, folder: string, expectedGeneration?: number, url?: string | null): Promise<boolean>
  /** A web link from a chat opens in the app's browser tab: the tab already showing it, else a new one in the chat's folder. */
  openLinkInBrowser(url: string, sourceSessionId: string | null): Promise<void>
  selectSurface(surfaceId: string | null): void
  refreshGroupChats(expectedGeneration?: number): Promise<void>
  createGroupChat(folder: string, input?: Omit<CreateGroupChatInput, 'folder'>, expectedGeneration?: number): Promise<GroupChat | null>
  selectGroupChat(groupId: string | null, expectedGeneration?: number): Promise<void>
  loadOlderGroupChatEvents(groupId: string): Promise<number>
  updateGroupChat(groupId: string, patch: UpdateGroupChatInput, expectedGeneration?: number): Promise<GroupChat | null>
  deleteGroupChat(groupId: string, expectedGeneration?: number): Promise<boolean>
  addGroupChatMembers(groupId: string, members: GroupChatMemberRef[], expectedGeneration?: number): Promise<boolean>
  removeGroupChatMember(groupId: string, member: GroupChatMemberRef, expectedGeneration?: number): Promise<boolean>
  sendGroupChatMessage(groupId: string, input: SendGroupMessageInput, expectedGeneration?: number): Promise<boolean>
  stopGroupChat(groupId: string, expectedGeneration?: number): Promise<boolean>
  markGroupChatRead(groupId: string, seq?: number, expectedGeneration?: number): Promise<void>
  updateSurface(surfaceId: string, patch: UpdateSurfaceInput, expectedGeneration?: number): Promise<boolean>
  reorderSurfaces(ids: string[], expectedGeneration?: number): Promise<void>
  removeSurface(surfaceId: string, expectedGeneration?: number): Promise<void>
  selectSession(sessionId: string, expectedGeneration?: number, options?: { preserveSurface?: boolean }): Promise<void>
  syncSelectedSession(reason?: SyncReason): Promise<void>
  loadOlder(sessionId?: string): Promise<number>
  seekTimelineResult(result: TimelineSearchResult, expectedGeneration?: number): Promise<boolean>
  cancelTimelineSeek(): void
  exitHistory(): void
  refreshFiles(sessionId?: string, append?: boolean, expectedGeneration?: number): Promise<void>
  refreshTimelineIndex(sessionId?: string): Promise<void>
  loadRunTrace(sessionId: string, runId: string, anchorSeq: number, afterSeq?: number, limit?: number, expectedGeneration?: number): Promise<TimelineTracePage>
  loadBlobText(sha256: string, expectedGeneration?: number): Promise<{ text: string; truncated: boolean }>
  loadJobRuns(sessionId: string, jobId: string, beforeSeq?: number | null, limit?: number, expectedGeneration?: number): Promise<JobRunHistoryPage>
  setDraft(text: string): void
  setSessionDraft(sessionId: string, text: string, expectedGeneration?: number): void
  setChatReferencesForSession(sessionId: string, references: ChatReference[], expectedGeneration?: number): void
  setTeamReferencesForSession(sessionId: string, references: TeamReference[], expectedGeneration?: number): void
  refreshAgentRoutes(sessionId: string, expectedGeneration?: number): Promise<AgentCrossChatRoutesSnapshot | null>
  refreshSubagents(sessionId: string): Promise<void>
  revokeAgentRoute(sessionId: string, routeId: string, expectedRevision: string, expectedGeneration?: number): Promise<boolean>
  beginTurnAdmission(sessionId: string): string | null
  endTurnAdmission(sessionId: string, token: string): void
  sendPrompt(steer?: boolean, expectedGeneration?: number, expectedSessionId?: string, options?: SendPromptOptions): Promise<boolean>
  stopTurn(expectedGeneration?: number, expectedSessionId?: string): Promise<void>
  stopSessionTurn(sessionId: string, expectedGeneration?: number): Promise<void>
  attachFiles(files: UploadRef[], expectedGeneration?: number, expectedSessionId?: string): Promise<void>
  addExistingUploads(files: AgentFile[], expectedGeneration?: number, expectedSessionId?: string): boolean
  removeUpload(fileId: string, expectedGeneration?: number, expectedSessionId?: string): void
  removeFailedUpload(fileUri: string, expectedGeneration?: number, expectedSessionId?: string): void
  updateSession(sessionId: string, patch: Partial<Pick<Session, 'title' | 'folder' | 'cwd' | 'backend' | 'model' | 'effort' | 'system_prompt' | 'provider_jobs_access' | 'gemini_permission_mode' | 'pinned' | 'archived' | 'handover_and_archive'>>, expectedGeneration?: number): Promise<boolean>
  reloadProvider(sessionId: string, expectedGeneration?: number): Promise<ProviderReloadResult | null>
  createSession(input: CreateSessionInput, expectedGeneration?: number): Promise<boolean>
  quickCreateSession(expectedGeneration?: number, preset?: { folder: string; backend: Backend }): Promise<boolean>
  setChatDefaults(patch: Partial<ChatDefaults>): void
  forkSession(sessionId: string, expectedGeneration?: number): Promise<void>
  beginEditingTurn(
    sessionId: string,
    runId: string,
    prompt: string,
    seq?: number,
    files?: AgentFile[],
    chatReferences?: ChatReference[],
    teamReferences?: TeamReference[],
  ): void
  cancelEditingTurn(sessionId: string): void
  /** Truncates the chat to the rows before `runId` and rewinds the provider. Resolves false when refused. */
  /** `toSeq` names the turn_started row: imported turns all share their import's run id. */
  rewindSession(sessionId: string, runId: string, expectedGeneration?: number, toSeq?: number): Promise<boolean>
  /** Removes what history sync appended after the chat's first turn and syncs again. */
  reloadHistory(sessionId: string, expectedGeneration?: number): Promise<boolean>
  /** Reverts the workspace to before `runId`, then rewinds the chat to it. */
  restoreCheckpoint(sessionId: string, runId: string, expectedGeneration?: number, files?: AgentFile[]): Promise<boolean>
  deleteSession(sessionId: string, expectedGeneration?: number): Promise<void>
  reorderSession(sessionId: string, targetId: string, placement: 'before' | 'after', expectedGeneration?: number, targetFolder?: string): Promise<void>
  markRead(sessionId: string, expectedGeneration?: number): Promise<void>
  markUnread(sessionId: string, expectedGeneration?: number): Promise<void>
  acknowledgeEmergency(sessionId: string, alertId: string, expectedGeneration?: number): Promise<boolean>
  /** Changes this device's own order or, once the shared folder order has been read, shows the change and sends it; resolves false when it was refused or could not be sent. */
  setFolderOrder(order: string[], expectedGeneration?: number): Promise<boolean>
  setCollapsedFolders(folders: string[], expectedGeneration?: number): void
  setFontScale(value: number): void
  setAppearance(mode: AppearanceMode): void
  updateQueued(sessionId: string, queuedId: string, prompt: string, chatReferences?: ChatReference[], expectedGeneration?: number, teamReferencesInput?: TeamReference[]): Promise<boolean>
  removeQueued(sessionId: string, queuedId: string, expectedGeneration?: number): Promise<boolean>
  skipQueuedDelivery(sessionId: string, queuedId: string, expectedGeneration?: number): Promise<boolean>
  moveQueued(sessionId: string, queuedId: string, direction: 'up' | 'down', expectedGeneration?: number): Promise<boolean>
  runQueuedNow(sessionId: string, queuedId: string, expectedGeneration?: number): Promise<boolean>
  clearQueuedRunStatus(sessionId: string, expectedGeneration?: number): void
  refreshJobs(expectedGeneration?: number): Promise<void>
  createJob(input: CreateJobInput, expectedGeneration?: number): Promise<boolean>
  updateJob(jobId: string, patch: UpdateJobInput, expectedGeneration?: number): Promise<boolean>
  deleteJob(jobId: string, expectedGeneration?: number): Promise<void>
  runJob(jobId: string, expectedGeneration?: number): Promise<JobRunResponse | null>
  search(query: string, sessionId?: string, expectedGeneration?: number): Promise<void>
  clearSearch(): void
  pinMessage(sessionId: string, event: Event, body: string, expectedGeneration?: number): Promise<boolean>
  pinFile(sessionId: string, file: AgentFile, expectedGeneration?: number): Promise<boolean>
  removePin(id: string, expectedGeneration?: number): Promise<boolean>
  inspectProcesses(sessionId?: string): Promise<void>
  inspectTmux(sessionId?: string, includeAll?: boolean): Promise<void>
  clearError(): void
}

/** Browser tabs record the page they navigated to: compare origin, path without its trailing slash, and query; the fragment is ignored. */
function sameWebAddress(stored: string | null, link: string): boolean {
  if (!stored) return false
  const key = (value: string) => { const parsed = new URL(value); return `${parsed.origin}${parsed.pathname.replace(/\/+$/, '')}${parsed.search}` }
  try { return key(stored) === key(link) } catch { return stored === link }
}

export const useAppStore = create<AppState>((set, get) => ({
  initialized: false,
  profiles: [],
  activeProfileId: null,
  profileGeneration: 0,
  validationRevision: 0,
  switchingProfileId: null,
  workspaceAdopting: false,
  connected: false,
  liveConnected: false,
  canvasCommentNotices: {},
  syncSessionId: null,
  syncStatus: 'idle',
  syncError: null,
  syncRetryAttempt: 0,
  syncRetryAt: null,
  lastTimelineSyncAt: null,
  connecting: false,
  error: null,
  pendingServerUpdate: null,
  cancelingServerUpdate: false,
  serverURL: DEFAULT_SERVER_URL,
  secondAddressInUse: null,
  addressMoveGeneration: 0,
  serverConfigured: false,
  token: '',
  health: null,
  runtime: null,
  cachedModelChoices: null,
  sessions: [],
  remoteChatTitles: {},
  selectedSessionId: null,
  surfaces: [],
  surfacesRevision: null,
  selectedSurfaceId: null,
  groupChats: [],
  groupChatsRevision: null,
  selectedGroupChatId: null,
  groupChatEvents: {},
  groupChatHasMore: {},
  groupChatLoading: false,
  snapshots: {},
  timelineVisit: 0,
  historyWindow: null,
  loadingSessionId: null,
  loadingOlder: {},
  filePaging: {},
  activeSessionIds: new Set(),
  onScreenSessionId: null,
  subagentsBySession: {},
  reasoningStreams: {},
  subagentSnapshotMetaBySession: {},
  turnAdmissionTokens: {},
  sendingSessionIds: new Set(),
  stoppingSessionIds: new Set(),
  rewindingSessionIds: new Set(),
  pendingQueuedRunIds: new Set(),
  pendingJobRunIds: new Set(),
  queuedRunStatus: {},
  jobs: [],
  drafts: {},
  editingTurn: {},
  chatReferencesBySession: {},
  ...emptyAgentRouteState(),
  teamReferencesBySession: {},
  uploads: {},
  uploadPending: {},
  uploadFailed: {},
  pins: [],
  folderOrder: [],
  folderOrderRevision: null,
  chatDefaults: DEFAULT_CHAT_DEFAULTS,
  collapsedFolders: [],
  fontScale: APP_FONT_SCALE_DEFAULT,
  appearance: DEFAULT_APPEARANCE,
  searchResults: [],
  searchBusy: false,
  searchError: null,
  timelineIndex: {},
  processes: {},
  tmuxPanes: {},

  async initialize() {
    if (get().initialized) return
    if (initializePromise) return initializePromise
    const operation = (async () => {
      try {
        // Build 87 reused the old cache version after reducing timeline limits,
        // leaving multi-megabyte snapshots trusted. Remove them by key before
        // any JSON value can be read or parsed on a memory-constrained device.
        await prepareSnapshotCacheGeneration()
        let settings = await loadProfileSettings()
        // Apply before the hub probe and cache loads below, which can take
        // seconds; until then the app renders the default appearance.
        set({ appearance: settings.appearance })
        let activeProfile = settings.profiles.find(profile => profile.id === settings.activeProfileId) ?? settings.profiles[0]
        // A phone usually reaches the Mac hub through a local forward (Tailscale,
        // ssh -L), so the 127.0.0.1:7850 placeholder is a real candidate: adopt it
        // when something answers there, with the token baked into this build.
        if (isServerSetupRequired(activeProfile) && await localHubAlive(activeProfile.serverURL)) {
          activeProfile = { ...activeProfile, serverConfigured: true, updatedAt: new Date().toISOString() }
          settings = { ...settings, profiles: settings.profiles.map(profile => profile.id === activeProfile.id ? activeProfile : profile) }
          await saveProfileSettings(settings)
          if (BUILT_IN_HUB_TOKEN && !await loadProfileToken(activeProfile.id, activeProfile.credentialVersion)) {
            await saveProfileToken(activeProfile.id, activeProfile.credentialVersion, BUILT_IN_HUB_TOKEN)
          }
        }
        const namespace = profileNamespace(activeProfile)
        const [token, sessions, pins, workspace, profiles, cachedModelChoices] = await Promise.all([
          loadProfileToken(activeProfile.id, activeProfile.credentialVersion),
          loadCachedSessions(namespace),
          loadPins(namespace),
          loadWorkspacePreferences(namespace),
          hydratePublicProfiles(settings.profiles, activeProfile.id),
          loadCachedModelChoices(namespace),
        ])
        const scope = installConnection(activeProfile.id, activeProfile.serverURL, token, namespace, set)
        const selected = workspace.selectedSessionId && sessions.some(value => value.id === workspace.selectedSessionId)
          ? workspace.selectedSessionId
          : firstListedSession(sessions)?.id ?? null
        set({
          initialized: true,
          profiles,
          activeProfileId: activeProfile.id,
          profileGeneration: scope.generation,
          serverURL: activeProfile.serverURL,
          serverConfigured: activeProfile.serverConfigured,
          cachedModelChoices,
          token,
          sessions,
          // Tabs belong to the server; the first chat-list refresh for this profile loads them.
          surfaces: [],
          surfacesRevision: null,
          selectedSurfaceId: null,
          groupChats: [],
          groupChatsRevision: null,
          selectedGroupChatId: null,
          groupChatEvents: {},
          groupChatHasMore: {},
          groupChatLoading: false,
          pins,
          drafts: workspace.drafts,
          chatReferencesBySession: workspace.chatReferencesBySession ?? {},
          teamReferencesBySession: workspace.teamReferencesBySession ?? {},
          selectedSessionId: selected,
          syncSessionId: selected,
          syncStatus: selected ? 'cached' : 'idle',
          folderOrder: rememberedFolderOrder(workspace.folderOrder, sessions),
          folderOrderRevision: null,
          collapsedFolders: workspace.collapsedFolders,
          chatDefaults: workspace.chatDefaults ?? DEFAULT_CHAT_DEFAULTS,
          fontScale: settings.fontScale,
        })
        // Subscribe before any cache or network await below. Otherwise the app
        // can background during launch while initialization still assumes it
        // is active, then continue into the expensive reconciliation fan-out.
        installAppLifecycle(get, set)
        if (selected) {
          const cached = await loadSnapshot(namespace, selected)
          if (connectionIsCurrent(scope) && cached) set(state => ({ snapshots: snapshotMapWith(state.snapshots, selected, cached) }))
        }
        if (NativeAppState.currentState === 'active' && shouldAutoConnectServer(get())) {
          await get().reconnect()
          if (get().connected) {
            void updateBadge(get())
          }
        }
      } catch (error) {
        set({ initialized: true, connecting: false, connected: false, error: `Could not load saved server profiles: ${errorMessage(error)}` })
      } finally {
        installAppLifecycle(get, set)
      }
    })()
    initializePromise = operation
    try {
      await operation
    } finally {
      if (initializePromise === operation) initializePromise = null
    }
  },

  async applySettings(rawURL, token) {
    const profileId = get().activeProfileId
    if (!profileId) throw new Error('No active server profile.')
    await get().updateServerProfile(profileId, { serverURL: normalizeServerURL(rawURL), accessToken: token })
  },

  async probeInactiveProfiles() {
    const inactive = get().profiles.filter(profile => profile.id !== get().activeProfileId && profile.serverConfigured)
    // Hub-proxied remotes share one host (and OkHttp's 5-connection-per-host cap) with the active chat;
    // probe one at a time when a hub proxy is involved and yield while active chat sync/reconnect is in flight.
    const activeHub = hubProxyBaseURL(get().serverURL) ?? normalizeServerURL(get().serverURL)
    const sharesActiveHost = inactive.some(profile => (hubProxyBaseURL(profile.serverURL) ?? normalizeServerURL(profile.serverURL)) === activeHub)
    const batchSize = sharesActiveHost ? 1 : 2
    for (let index = 0; index < inactive.length; index += batchSize) {
      const blocking = reconnectInFlight?.promise ?? syncInFlight?.promise
      if (blocking) await blocking.catch(() => undefined)
      if (NativeAppState.currentState !== 'active') return
      await Promise.all(inactive.slice(index, index + batchSize).map(async profile => {
        let patch: Parameters<typeof updateProfileRuntime>[2]
        let remotesKey: string | null = null
        let token = ''
        try {
          token = await loadProfileToken(profile.id, profile.credentialVersion)
          const health = await probeServerHealth(profile.serverURL, token)
          if (hubProxyRemoteId(profile.serverURL) === null) learnConnectProof(profile.id, health)
          // A changed identity is settled when the server is selected, not by a background check;
          // until then the row shows its cached state, not the new server's.
          patch = profile.serverIdentity && health.server_identity !== profile.serverIdentity
            ? { connectionState: 'cached' }
            : { connectionState: 'online', lastConnectionError: null, serverVersion: healthVersion(health) }
          const remotes = health.capabilities?.remote_servers_v1
          if (patch.connectionState === 'online' && remotes?.available && remotes.ids && profile.id === hubProfile(get())?.id) {
            // A remote hidden, shown or renamed on another device changes only `hidden` or `names`, and must reach the
            // server list too.
            remotesKey = JSON.stringify([remotes.ids, remotes.hidden ?? [], remotes.names ?? []])
          }
        } catch (error) {
          patch = { connectionState: 'offline', lastConnectionError: errorMessage(error) }
        }
        set(state => state.activeProfileId === profile.id ? {} : {
          profiles: updateProfileRuntime(state.profiles, profile.id, { ...patch, lastConnectionCheckedAt: Date.now() }),
        })
        // A remote added or removed on the hub while another server is active must show in the server list, as on
        // the desktop. The first pass after launch also brings each remote's SSH host. Once the hub is selected, its
        // own connection mirrors the registry instead. Until a pass mirrors everything, the next probe tries again.
        if (remotesKey !== null && remotesKey !== lastHubRemotesKey) {
          const hubURL = normalizeServerURL(profile.serverURL)
          const client = new AgentServerClient(hubURL, token)
          const mirrored = await reconcileHubRegistry({ profileId: profile.id, serverURL: hubURL, client }, () => get().activeProfileId !== profile.id, set, get, true)
            .finally(() => client.dispose())
          if (mirrored) lastHubRemotesKey = remotesKey
        }
      }))
    }
  },

  async testServerProfile(input) {
    const existing = input.profileId ? get().profiles.find(profile => profile.id === input.profileId) : null
    const token = input.accessToken === undefined && existing
      ? await loadProfileToken(existing.id, existing.credentialVersion)
      : input.accessToken ?? ''
    return probeServerHealth(input.serverURL, token)
  },

  async deployHubRemoteServer(input, onProgress) {
    const hub = hubProfile(get())
    if (!hub) throw new Error('Remote servers are added through the hub; connect to it once first.')
    if (hubDeployInFlight) throw new Error('A remote server deployment is already running.')
    const hubURL = normalizeServerURL(hub.serverURL)
    // The hub profile's own token: a changed hub token is not copied into existing remote profiles.
    const client = new AgentServerClient(hubURL, await loadProfileToken(hub.id, hub.credentialVersion))
    try {
      const request = { ssh_host: input.sshHost, install_dir: input.installDir, name: input.name, password: input.password }
      const started = await (input.mode === 'attach' ? client.startRemoteAttach(request) : client.startRemoteDeploy(request))
      const state = { client, jobId: started.job_id, cancelled: false }
      hubDeployInFlight = state
      const job = await followHubJob(client, state.jobId, onProgress)
      // load-bearing: only a job that failed. A cancel that arrives once the server is up ends the CLI step, and the
      // job then reports a deployed server.
      if (job.error) throw new Error(state.cancelled ? 'The deployment was cancelled.' : job.error)
      if (!job.server) throw new Error('The deployment finished without reporting the new server.')
      await reconcileHubRegistry({ profileId: hub.id, serverURL: hubURL, client }, () => true, set, get)
      const remoteURL = normalizeServerURL(hubURL + job.server.proxy_path)
      const profile = get().profiles.find(candidate => normalizeServerURL(candidate.serverURL) === remoteURL)
      if (!profile) throw new Error(`The deployment finished, but ${job.server.name} did not appear in the hub's server list.`)
      return { id: profile.id, cliFailures: job.cli_failures }
    } finally {
      if (hubDeployInFlight?.client === client) hubDeployInFlight = null
      client.dispose()
    }
  },

  async redeployHubRemote(profileId, force, onProgress) {
    const profile = get().profiles.find(value => value.id === profileId)
    const remote = profile ? /^(.*)\/api\/remote\/([A-Za-z0-9_-]{1,128})$/.exec(normalizeServerURL(profile.serverURL)) : null
    const hubProfile = remote ? get().profiles.find(value => normalizeServerURL(value.serverURL) === remote[1]) : undefined
    if (!profile || !remote || !hubProfile) throw new Error('Only servers the hub deployed can be redeployed.')
    // The hub profile's own token: a changed hub token is not copied into existing remote profiles.
    const hub = new AgentServerClient(remote[1], await loadProfileToken(hubProfile.id, hubProfile.credentialVersion))
    let cliFailures: string[] | undefined
    try {
      if (!force) {
        // The hub reports what the redeploy would stop. Unreachable (for example its tunnel is down) says nothing
        // about the work there. `deploy_waits` is the test the hub's deploy waits by, so it also counts background
        // agents, shells and queued messages without a running chat; a hub from before the field knows only the chats.
        const status = await hub.remoteServerStatus(remote[2]).catch(() => null)
        const running = status?.health ? status.health.active?.length ?? 0 : null
        if (running !== 0 || status?.deploy_waits === true) return { redeployed: false, running }
      }
      // `force` is the user's answer to that question: the hub's deploy then does not wait for the work.
      const job = await followHubJob(hub, (await hub.startRemoteRedeploy(remote[2], force)).job_id, onProgress)
      if (job.error) throw new Error(job.error)
      cliFailures = job.cli_failures
    } finally {
      hub.dispose()
    }
    void get().probeInactiveProfiles()
    return { redeployed: true, running: 0, cliFailures }
  },

  async moveHubRemote(profileId, input, onProgress) {
    const profile = get().profiles.find(value => value.id === profileId)
    const remoteId = profile ? hubProxyRemoteId(profile.serverURL) : null
    const hubURL = profile ? hubProxyBaseURL(profile.serverURL) : null
    const hub = hubURL ? get().profiles.find(value => normalizeServerURL(value.serverURL) === hubURL) : undefined
    if (!remoteId || !hubURL || !hub) throw new Error('Only servers the hub manages can be moved.')
    if (hubDeployInFlight) throw new Error('A remote server deployment is already running.')
    // The hub profile's own token: a changed hub token is not copied into existing remote profiles.
    const client = new AgentServerClient(hubURL, await loadProfileToken(hub.id, hub.credentialVersion))
    // What the CLI step of the move's deploy could not do.
    let cliFailures: string[] = []
    try {
      const { job_id: jobId } = await client.moveRemoteServer(remoteId, { ssh_host: input.sshHost, install_dir: input.installDir })
      // A registry list fetched before the move would put the old host back.
      hubRegistryEdits += 1
      // No job: the hub already has this host and install dir.
      if (!jobId) return cliFailures
      hubDeployInFlight = { client, jobId, cancelled: false }
      const job = await followHubJob(client, jobId, onProgress)
      // The hub moved its entry before deploying, so the profile follows even a failed deploy.
      await reconcileHubRegistry({ profileId: hub.id, serverURL: hubURL, client }, () => true, set, get)
      // Saving the same place again starts no job on the hub, so the message points to Redeploy.
      if (job.error) throw new Error(`${job.error} The hub already points this server at the new place; Redeploy retries the deploy there.`)
      cliFailures = job.cli_failures ?? []
    } finally {
      if (hubDeployInFlight?.client === client) hubDeployInFlight = null
      client.dispose()
    }
    void get().probeInactiveProfiles()
    return cliFailures
  },

  async setHubRemoteHidden(profileId, hidden) {
    const profile = get().profiles.find(value => value.id === profileId)
    const remoteId = profile ? hubProxyRemoteId(profile.serverURL) : null
    const hubURL = profile ? hubProxyBaseURL(profile.serverURL) : null
    const hub = hubURL ? get().profiles.find(value => normalizeServerURL(value.serverURL) === hubURL) : undefined
    if (!remoteId || !hubURL || !hub) throw new Error('Only servers the hub manages can be hidden.')
    // The hub profile's own token: a changed hub token is not copied into existing remote profiles.
    const client = new AgentServerClient(hubURL, await loadProfileToken(hub.id, hub.credentialVersion))
    try {
      const { server } = await client.setRemoteServerHidden(remoteId, hidden)
      // A hub from before hiding ignores the field.
      if (server.hidden !== hidden) throw new Error('This hub cannot hide servers yet: restart it on a newer AgentsServer.')
      // A registry list fetched before the change would put the old flag back.
      hubRegistryEdits += 1
      await reconcileHubRegistry({ profileId: hub.id, serverURL: hubURL, client }, () => true, set, get)
    } finally {
      client.dispose()
    }
  },

  async renameHubRemote(profileId, name) {
    const profile = get().profiles.find(value => value.id === profileId)
    const remoteId = profile ? hubProxyRemoteId(profile.serverURL) : null
    const hubURL = profile ? hubProxyBaseURL(profile.serverURL) : null
    const hub = hubURL ? get().profiles.find(value => normalizeServerURL(value.serverURL) === hubURL) : undefined
    if (!remoteId || !hubURL || !hub) throw new Error('Only servers the hub manages can be renamed.')
    // The hub profile's own token: a changed hub token is not copied into existing remote profiles.
    const client = new AgentServerClient(hubURL, await loadProfileToken(hub.id, hub.credentialVersion))
    try {
      await client.renameRemoteServer(remoteId, name)
      // A registry list fetched before the rename would put the old name back.
      hubRegistryEdits += 1
      await reconcileHubRegistry({ profileId: hub.id, serverURL: hubURL, client }, () => true, set, get)
    } finally {
      client.dispose()
    }
  },

  async getDelegatedHub() {
    const hub = hubProfile(get())
    if (!hub) return null
    const hubURL = normalizeServerURL(hub.serverURL)
    const client = new AgentServerClient(hubURL, await loadProfileToken(hub.id, hub.credentialVersion))
    try {
      const listing = await client.remoteServers()
      const status = listing.delegated_hub ?? (await client.delegatedHub().catch(() => null))?.delegated_hub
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
  },

  async setDelegatedHub(profileId, options) {
    const profile = get().profiles.find(value => value.id === profileId)
    const remoteId = profile ? hubProxyRemoteId(profile.serverURL) : null
    const hubURL = profile ? hubProxyBaseURL(profile.serverURL) : null
    const hub = hubURL ? get().profiles.find(value => normalizeServerURL(value.serverURL) === hubURL) : undefined
    if (!remoteId || !hubURL || !hub) throw new Error('Only direct remote servers of the hub can be set as the Always-On Hub.')
    const client = new AgentServerClient(hubURL, await loadProfileToken(hub.id, hub.credentialVersion))
    try {
      const result = await client.setDelegatedHub({ remote_id: remoteId, sync_auth: options?.syncAuth === true })
      hubRegistryEdits += 1
      await reconcileHubRegistry({ profileId: hub.id, serverURL: hubURL, client }, () => true, set, get)
      return result
    } finally {
      client.dispose()
    }
  },

  async clearDelegatedHub() {
    const hub = hubProfile(get())
    if (!hub) throw new Error('No hub profile is configured.')
    const hubURL = normalizeServerURL(hub.serverURL)
    const client = new AgentServerClient(hubURL, await loadProfileToken(hub.id, hub.credentialVersion))
    try {
      const { delegated_hub } = await client.clearDelegatedHub()
      hubRegistryEdits += 1
      await reconcileHubRegistry({ profileId: hub.id, serverURL: hubURL, client }, () => true, set, get)
      return delegated_hub
    } finally {
      client.dispose()
    }
  },

  async syncDelegatedHubAuth(profileId) {
    const hub = hubProfile(get())
    if (!hub) throw new Error('No hub profile is configured.')
    const profile = profileId ? get().profiles.find(value => value.id === profileId) : undefined
    const remoteId = profile ? hubProxyRemoteId(profile.serverURL) ?? undefined : undefined
    const hubURL = normalizeServerURL(hub.serverURL)
    const client = new AgentServerClient(hubURL, await loadProfileToken(hub.id, hub.credentialVersion))
    try {
      return await client.syncDelegatedHubAuth(remoteId)
    } finally {
      client.dispose()
    }
  },

  async updateAndRedeployAll(force, onProgress) {
    const hub = hubProfile(get())
    if (!hub) throw new Error('Update & redeploy all needs the hub; connect to it once first.')
    if (hubDeployInFlight) throw new Error('A remote server deployment is already running.')
    const client = new AgentServerClient(normalizeServerURL(hub.serverURL), await loadProfileToken(hub.id, hub.credentialVersion))
    try {
      // One answer for both: the instance the job starts in, and whether this hub restarts first in its job.
      // The question to the user says which comes first, so a hub whose health cannot be read is not asked to
      // start anything: the error shows instead of a question that may name the wrong order.
      const health = await client.health()
      const hubFirst = health.capabilities?.remote_servers_v1?.update_all_hub_first === true
      const started = await client.startHubUpdateAll(force)
      if ('running' in started) return { running: started.running.map(server => ({ ...server, name: server.name ?? hub.name })), failures: null, hubFirst }
      const { failures } = await followHubJobThroughRestart(client, started.job_id, health.server_instance_id ?? null, onProgress)
      void get().probeInactiveProfiles()
      return { running: [], failures, hubFirst }
    } finally {
      client.dispose()
    }
  },

  async followRunningHubJob(onProgress) {
    const joined = hubJobFollow
    if (joined) {
      // The sheet opened again while the job runs: no second poll loop (each answer carries the whole log); this
      // caller starts from the lines the loop has read.
      for (const entry of joined.log) onProgress(entry)
      joined.listeners.add(onProgress)
      return joined.result
    }
    const follow: NonNullable<typeof hubJobFollow> = { listeners: new Set([onProgress]), log: [], result: Promise.resolve(null) }
    // Set before the first await, so a second caller in the same tick joins.
    hubJobFollow = follow
    follow.result = (async () => {
      const hub = hubProfile(get())
      if (!hub) return null
      const client = new AgentServerClient(normalizeServerURL(hub.serverURL), await loadProfileToken(hub.id, hub.credentialVersion))
      try {
        // A hub that does not answer may be in the restart that begins its Update & redeploy all, and the job
        // is there again when the hub is: the question is repeated for HUB_NO_ANSWER_MS, by the rule of the
        // job's polls (followHubJob). A hub that answers 404, or does not come back, has no job to follow.
        let jobId: string | null | undefined
        const askUntil = Date.now() + HUB_NO_ANSWER_MS
        for (;;) {
          try {
            jobId = (await client.remoteServers()).running_job_id
            break
          } catch (error) {
            if ((error instanceof ServerError && error.status === 404) || Date.now() > askUntil) return null
            await new Promise(resolve => setTimeout(resolve, 1_500))
          }
        }
        if (!jobId) return null
        const result = await followHubJobThroughRestart(client, jobId, await hubInstanceId(client), entry => {
          follow.log.push(entry)
          for (const listener of follow.listeners) listener(entry)
        })
        void get().probeInactiveProfiles()
        return result
      } finally {
        client.dispose()
      }
    })().finally(() => { if (hubJobFollow === follow) hubJobFollow = null })
    return follow.result
  },

  async updateServerCli(profileId, backend) {
    const profile = get().profiles.find(value => value.id === profileId)
    if (!profile) throw new Error('Server profile not found.')
    const server = new AgentServerClient(normalizeServerURL(profile.serverURL), await loadProfileToken(profile.id, profile.credentialVersion))
    try {
      // An admin action goes only to the server the profile pinned, as on the active connection.
      const health = profile.serverIdentity || backend === 'gemini' ? await server.health() : null
      if (backend === 'gemini' && !geminiBackendSupported(health)) throw new Error('Update this AgentsServer to enable Antigravity CLI updates.')
      if (profile.serverIdentity && health?.server_identity !== profile.serverIdentity) {
        throw new Error('This server reports a different identity. Select it once to confirm the change, then update again.')
      }
      const { output, diagnostic } = await server.updateRuntimeCli(backend)
      if (get().activeProfileId === profileId) {
        set(state => ({ health: state.health && { ...state.health, runtimes: { ...state.health.runtimes, [backend]: diagnostic } } }))
      }
      return output.split('\n').at(-1) || 'Update finished.'
    } finally {
      server.dispose()
    }
  },

  /** Stops the poll loop in `deployHubRemoteServer` or `moveHubRemote` and asks the hub to cancel the job. Silently a no-op with nothing running. */
  async cancelHubDeploy() {
    const state = hubDeployInFlight
    if (!state) return
    state.cancelled = true
    await state.client.cancelRemoteDeploy(state.jobId).catch(() => undefined)
  },

  async updateServerProfile(profileId, patch) {
    let activation: { intent: number; scope: ConnectionScope } | null = null
    const activeBefore = get().profiles.find(value => value.id === get().activeProfileId)
    const requestedProfile = get().profiles.find(value => value.id === profileId)
    if (requestedProfile && profileId === get().activeProfileId && serverProfileConnectionChanges(requestedProfile, patch)) {
      assertNoSendInFlightForServerMutation(set, get)
    }
    await withProfileMutation(async () => {
      const profile = get().profiles.find(value => value.id === profileId)
      const update = async () => {
        const changed = await updateServerProfileLocked(profileId, patch, set, get)
        if (changed && profileId === get().activeProfileId) {
          activation = await prepareServerProfileActivation(profileId, true, set, get)
        }
      }
      if (profile && profileId === get().activeProfileId && serverProfileConnectionChanges(profile, patch)) {
        await withActiveConnectionMutation(set, get, update)
      } else await update()
    })
    if (activation) await completeServerProfileActivation(activation, set, get)
    if (patch.secondServerURL !== undefined) {
      // A changed second address proves itself before the token goes there.
      failedSecondAddressProfileIds.delete(profileId)
      forgetSecondAddresses()
      void routeActiveConnection()
    }
    // updateServerProfileLocked moved the hub's remotes with it; an active remote reconnects at its new URL.
    const active = get().profiles.find(value => value.id === activeBefore?.id)
    if (active && active.id !== profileId && active.serverURL !== activeBefore?.serverURL) await activateServerProfile(active.id, true, set, get)
    const hub = get().profiles.find(value => value.id === profileId)
    const token = patch.accessToken
    if (hub && token) {
      const copied = await withProfileMutation(() => copyHubTokenToRemotes(hub.serverURL, token, set, get))
      // The active remote's client still carries the old token.
      const active = get().activeProfileId
      if (active && copied.includes(active)) await activateServerProfile(active, true, set, get)
    }
  },

  async removeServerProfile(profileId) {
    // A hub-proxied profile is unregistered on the hub first so the next reconcile does not recreate
    // it. Without a saved hub profile nothing reconciles it, so it is only removed from this device.
    const target = get().profiles.find(profile => profile.id === profileId)
    const remoteId = target ? hubProxyRemoteId(target.serverURL) : null
    const hubURL = target && remoteId ? normalizeServerURL(target.serverURL).slice(0, -(HUB_PROXY_PREFIX.length + remoteId.length)) : null
    const hubProfile = hubURL ? get().profiles.find(profile => normalizeServerURL(profile.serverURL) === hubURL) : undefined
    if (hubURL && remoteId && hubProfile) {
      if (profileId === get().activeProfileId && !await get().switchServerProfile(hubProfile.id)) return
      const hub = new AgentServerClient(hubURL, await loadProfileToken(hubProfile.id, hubProfile.credentialVersion))
      try {
        await hub.removeRemoteServer(remoteId)
      } catch (error) {
        if (!(error instanceof ServerError && error.status === 404)) throw error
      } finally {
        hub.dispose()
      }
      hubRegistryEdits += 1
    }
    let removedOwnedSecondAddress = false
    await withProfileMutation(async () => {
      if (profileId === get().activeProfileId) throw new Error('Switch to another server before removing this profile.')
      const removed = get().profiles.find(profile => profile.id === profileId)
      if (!removed) throw new Error('Server profile not found.')
      const profiles = storedProfiles(get().profiles).filter(profile => profile.id !== profileId)
      if (!profiles.length) throw new Error('At least one server profile is required.')
      await saveProfileSettings({ schemaVersion: 2, activeProfileId: get().activeProfileId ?? profiles[0].id, profiles, fontScale: get().fontScale, appearance: get().appearance })
      if (profileId === get().activeProfileId) throw new Error('The active server changed while removal was being saved.')
      removedOwnedSecondAddress = get().secondAddressInUse?.profileId === profileId
      set(state => ({ profiles: state.profiles.filter(profile => profile.id !== profileId) }))
      clearProfileTerminalRuntime(profileId)
      await deleteProfileToken(profileId, removed.credentialVersion).catch(() => undefined)
    })
    if (removedOwnedSecondAddress) {
      provenSecondAddresses.delete(profileId)
      failedSecondAddressProfileIds.delete(profileId)
      set({ secondAddressInUse: null })
      activeConnection.client.revokeValidation()
    }
  },

  async reorderServerProfiles(profileIds) {
    // Every device lists the hub's remotes in the registry's order: the hub takes the one chosen here
    // first, so a failed write leaves this device showing the order the hub still has. Outside the
    // mutation, like removeServerProfile's hub call: a slow hub must not block switching servers.
    const hub = hubProfile(get())
    if (hub) {
      const hubURL = normalizeServerURL(hub.serverURL)
      const urls = new Map(get().profiles.map(profile => [profile.id, profile.serverURL]))
      const ids = profileIds.map(id => urls.get(id) ?? '').filter(url => hubProxyBaseURL(url) === hubURL).map(url => hubProxyRemoteId(url)!)
      if (ids.length) {
        const client = new AgentServerClient(hubURL, await loadProfileToken(hub.id, hub.credentialVersion))
        try { await client.reorderRemoteServers(ids) } finally { client.dispose() }
      }
    }
    await withProfileMutation(async () => {
      const current = get().profiles
      if (profileIds.length !== current.length || new Set(profileIds).size !== current.length || profileIds.some(id => !current.some(profile => profile.id === id))) {
        throw new Error('Server profile order is invalid.')
      }
      const byId = new Map(current.map(profile => [profile.id, profile]))
      const profiles = profileIds.map(id => byId.get(id)!)
      await saveProfileSettings({ schemaVersion: 2, activeProfileId: get().activeProfileId ?? profiles[0].id, profiles: storedProfiles(profiles), fontScale: get().fontScale, appearance: get().appearance })
      set({ profiles })
      hubRegistryEdits += 1
    })
  },

  async switchServerProfile(profileId) {
    if (profileId !== get().activeProfileId || get().switchingProfileId) {
      assertNoSendInFlightForServerMutation(set, get)
    }
    return activateServerProfile(profileId, false, set, get)
  },

  async reconnect() {
    if (NativeAppState.currentState !== 'active' || !shouldAutoConnectServer(get())) return
    const requestedScope = captureConnection()
    const probingOffline = !get().connected && !!requestedScope.healthRetry
    cancelHealthRetry(requestedScope)
    // A second address whose proof was forgotten is closed: routing proves it again or moves to the primary, then reconnects.
    if (!requestedScope.client.isAddressOpen) return routeActiveConnection()
    if (reconnectInFlight?.scope === requestedScope) return reconnectInFlight.promise
    const operation = (async () => {
      if (NativeAppState.currentState !== 'active' || get().connecting) return
      const scope = requestedScope
      scope.client.revokeValidation()
      // Keep the cached chat and its offline notice stable during automatic health probes.
      if (!probingOffline) {
        set(emptyAgentRouteState())
        stopSelectedStream()
        set(state => ({
          connecting: true,
          error: null,
          profiles: updateProfileRuntime(state.profiles, scope.profileId, {
            connectionState: state.connected ? 'retrying' : 'connecting',
            lastConnectionError: null,
          }),
          syncStatus: state.selectedSessionId
            ? (state.syncStatus === 'offline' || state.syncStatus === 'reconnecting' ? 'reconnecting' : 'syncing')
            : state.syncStatus,
          syncError: null,
        }))
      }
    const activeRevisionAtRequest = activeSessionRevision
    const healthValidationRevision = scope.client.validationRevision
    let health: Health
    try {
      health = await scope.client.health()
      if (pauseReconnectForInactiveApp(scope, set)) return
      if (health.ok !== true) throw new Error('Server health check did not report ready.')
      const contract = health.api_contract_version ?? 0
      if (contract < MIN_API_CONTRACT) throw new Error(`Server upgrade required: app needs API v${MIN_API_CONTRACT}, server reports v${contract}.`)
      await acceptHealthIdentity(scope, health, healthValidationRevision, set, get)
      if (pauseReconnectForInactiveApp(scope, set)) return
      if (!scope.client.isValidated) throw new AgentServerClientUnvalidatedError()
    } catch (error) {
      if (pauseReconnectForInactiveApp(scope, set)) return
      if (isStaleConnectionError(error, scope)) return
      const message = errorMessage(error)
      scope.healthFailures += 1
      forceValidationOffline(scope, message, set)
      scheduleHealthRetry(scope, error)
      const owner = secondAddressOwnerOf(scope.profileId)
      // A primary that fails tries the second address, if this server ever advertised the proof on the primary, also
      // one that lost the connection before on this network.
      if (!owner || !usesSecondAddress(scope)) {
        if (owner) failedSecondAddressProfileIds.delete(owner.id)
        void routeActiveConnection()
      }
      // A second address that fails moves the connection to the primary.
      else if (!(error instanceof ServerError)) {
        failedSecondAddressProfileIds.add(owner.id)
        forgetSecondAddresses()
      }
      // Otherwise the server answered through the second address (a hub's 502 for a remote whose tunnel is down): it stays.
      return
    }

    const acceptedValidationRevision = scope.client.validationRevision
    if (pauseReconnectForInactiveApp(scope, set)) return
    if (!validatedRevisionIsCurrent(scope, acceptedValidationRevision)) return
    scope.healthFailures = 0
    scope.client.nudgeStreams()
    if (!usesSecondAddress(scope) && hubProxyRemoteId(get().serverURL) === null) learnConnectProof(scope.profileId, health)
    set(state => ({
      connected: true,
      // Identity and credentials are authoritative once health validation
      // succeeds. Do not keep the composer disabled while the independent
      // session-list refresh finishes (it may be slow on a busy server).
      connecting: false,
      error: null,
      syncError: null,
      serverConfigured: true,
      health,
      activeSessionIds: reconcileHealthActiveSessions(health, state.activeSessionIds, activeRevisionAtRequest, activeSessionRevision),
      profiles: updateProfileRuntime(state.profiles, scope.profileId, {
        connectionState: 'online',
        lastConnectionError: null,
        lastConnectionCheckedAt: Date.now(),
        serverVersion: healthVersion(health),
      }),
    }))
    // Start the first catalog read alongside chat sync. A sheet opened during sync
    // can then share it without waiting behind the timeline or forcing CLI probes.
    const cachedRuntime = get().runtime
    const geminiCatalogIncomplete = geminiBackendSupported(health)
      && (!cachedRuntime?.backends.gemini?.available || !cachedRuntime.backends.gemini.models.some(option => option.value))
    if (!cachedRuntime || !health.server_instance_id || runtimeServerInstance !== health.server_instance_id || geminiCatalogIncomplete) {
      void reloadRuntimeIfUnchanged(get, set, cachedRuntime)
    }
    const releaseSyncPriority = scope.client.enterSyncPriority()
    try {
      requestNotificationPermissionOnce()
      void reconcileHubRemoteServers(scope, set, get)
      const sessionRead = sessionMutations.captureRead()
      const membershipSeqAtRead = sessionMembershipSeq
      const sessionsRequest = Promise.allSettled([scope.client.sessions()] as const)
      reconnectSessionsInFlight = sessionsRequest
      void sessionsRequest.finally(() => { if (reconnectSessionsInFlight === sessionsRequest) reconnectSessionsInFlight = null })
      // When a chat is already selected, start its timeline sync in parallel with the chat list
      // instead of paying two serial round trips over Tailscale before the open chat begins syncing.
      const initialSelected = get().selectedSessionId
      let initialSelectionError: unknown = null
      const initialSelectionPromise = initialSelected
        ? get().selectSession(initialSelected, scope.generation, { preserveSurface: true }).catch(error => {
          initialSelectionError = error
        })
        : null

      const [sessionsResult] = await sessionsRequest
      if (pauseReconnectForInactiveApp(scope, set)) return
      if (!validatedRevisionIsCurrent(scope, acceptedValidationRevision)) return
      if (
        sessionsResult.status === 'rejected'
        && isDefinitiveValidationFailure(sessionsResult.reason, errorMessage(sessionsResult.reason))
      ) {
        forceValidationOffline(scope, errorMessage(sessionsResult.reason), set)
        return
      }
      const { sessions: current, selectedSessionId: selectedAtResponse } = get()
      const sessions = sessionsResult.status === 'fulfilled'
        ? mergeSessionState(sessionsResult.value, current, sessionRead, membershipSeqAtRead)
        : current
      const selected = sessionsResult.status === 'fulfilled' && !sessions.some(value => value.id === selectedAtResponse)
        ? firstListedSession(sessions)?.id ?? null : selectedAtResponse
      set(state => ({
        connected: true,
        connecting: false,
        health,
        sessions,
        profiles: updateProfileRuntime(state.profiles, scope.profileId, {
          connectionState: sessionsResult.status === 'fulfilled' ? 'online' : 'degraded',
          cachedUnreadCount: unreadCount(sessions),
          lastConnectionError: sessionsResult.status === 'rejected' ? errorMessage(sessionsResult.reason) : null,
          lastConnectionCheckedAt: Date.now(),
          serverVersion: healthVersion(health),
        }),
        activeSessionIds: reconcileHealthActiveSessions(health, state.activeSessionIds, activeRevisionAtRequest, activeSessionRevision),
        selectedSessionId: selected,
        error: sessionsResult.status === 'rejected' ? errorMessage(sessionsResult.reason) : null,
      }))
      void updateBadge(get())
      const saves: Promise<void>[] = [saveCurrentWorkspace(get)]
      if (sessionsResult.status === 'fulfilled') saves.push(saveCachedSessions(scope.namespace, sessions))
      void Promise.all(saves).catch(error => { if (connectionIsCurrent(scope)) set({ error: errorMessage(error) }) })

      if (selected && selected === initialSelected && initialSelectionPromise) {
        await initialSelectionPromise
        if (initialSelectionError && !isStaleConnectionError(initialSelectionError, scope) && get().selectedSessionId === selected) {
          const message = errorMessage(initialSelectionError)
          set({ error: message, loadingSessionId: null, liveConnected: false, syncSessionId: selected, syncStatus: 'error', syncError: message })
        }
      } else if (selected && selected !== selectedAtResponse) {
        // A selection made while the list was loading already owns its timeline request.
        try {
          await get().selectSession(selected, undefined, { preserveSurface: true })
        } catch (error) {
          if (isStaleConnectionError(error, scope)) return
          const message = errorMessage(error)
          set({ error: message, loadingSessionId: null, liveConnected: false, syncSessionId: selected, syncStatus: 'error', syncError: message })
        }
      } else if (!selected) {
        stopSelectedStream()
        set({ syncSessionId: null, syncStatus: 'idle', syncError: null, lastTimelineSyncAt: null })
      }
      // Critical chat list + open chat timeline are done: release background reads now.
      releaseSyncPriority()
      void scope.client.jobs().then(jobs => {
        if (NativeAppState.currentState === 'active' && validatedRevisionIsCurrent(scope, acceptedValidationRevision)) set({ jobs })
      }).catch(() => undefined)
      // Read tabs now rather than at the next chat-list poll, a minute away; skip unchanged revisions.
      if (health.surfaces_revision !== undefined && health.surfaces_revision !== get().surfacesRevision) {
        void get().refreshSurfaces(scope.generation)
      }
      if (
        health.capabilities?.group_chats_v1?.available === true
        && (hubProxyRemoteId(get().serverURL) !== null || health.group_chats_revision === undefined || health.group_chats_revision !== get().groupChatsRevision)
      ) {
        void get().refreshGroupChats(scope.generation)
      }
      // Only with the chat list loaded: a server without a shared folder order takes this device's, built from the chats' folders.
      if (sessionsResult.status === 'fulfilled') void syncFolderOrder(scope, health)
    } finally {
      releaseSyncPriority()
    }
    })()
    reconnectInFlight = { scope: requestedScope, promise: operation }
    try {
      await operation
    } finally {
      if (reconnectInFlight?.promise === operation) reconnectInFlight = null
    }
  },

  async retryConnection() {
    cancelSyncRecovery(set)
    const { connected, connecting, liveConnected, selectedSessionId } = get()
    if (connecting) return
    if (!connected) {
      cancelHealthRetry(captureConnection())
      stopSelectedStream()
      await get().reconnect()
      return
    }
    if (!selectedSessionId) {
      await get().refreshSessions()
      return
    }
    if (hasSelectedStream(selectedSessionId) && !liveConnected) stopTimelineStream(selectedSessionId)
    await get().syncSelectedSession('manual')
  },

  async cancelPendingServerUpdate(expectedGeneration) {
    const state = get()
    const currentScope = captureConnection()
    const notice = state.pendingServerUpdate
    if (
      state.cancelingServerUpdate
      || !notice
      || notice.profileId !== currentScope.profileId
      || notice.profileGeneration !== currentScope.generation
      || (expectedGeneration !== undefined && expectedGeneration !== currentScope.generation)
    ) return false
    if (!notice.canCancel || !serverUpdateCancellationAvailable(state.health)) {
      set({
        pendingServerUpdate: null,
        error: 'This AgentsServer cannot cancel a pending managed update from mobile. Wait for the update to finish, then send again.',
      })
      return false
    }
    const scope = validatedConnectionOrReport(get, set, currentScope.generation)
    if (!scope) return false
    set({ cancelingServerUpdate: true })
    try {
      const status = await scope.client.serverUpdateStatus()
      if (!connectionIsCurrent(scope)) return false
      const scheduleId = cancelableServerUpdateScheduleId(status)
      if (!scheduleId) {
        set({
          pendingServerUpdate: null,
          error: serverUpdateUncancelableMessage(status),
        })
        return false
      }
      await scope.client.cancelServerUpdate(scheduleId)
      if (!connectionIsCurrent(scope)) return false
      set({ pendingServerUpdate: null, error: null })
      return true
    } catch (error) {
      if (isStaleConnectionError(error, scope)) return false
      const code = serverErrorCode(error)
      if (code === 'server_update_changed') {
        let refreshed: ServerUpdateStatus | null = null
        try {
          refreshed = await scope.client.serverUpdateStatus()
        } catch {
          // Preserve the compare-and-swap failure. A later explicit tap will
          // fetch authoritative status again; cancellation is never replayed.
        }
        if (!connectionIsCurrent(scope)) return false
        const canRetry = refreshed === null || Boolean(cancelableServerUpdateScheduleId(refreshed))
        set({
          pendingServerUpdate: canRetry ? serverUpdateNotice(scope, get().health) : null,
          error: refreshed === null
            ? 'The scheduled server update changed, but its current status could not be refreshed. Tap Cancel update to try again.'
            : canRetry
              ? 'The scheduled server update changed. Tap Cancel update again to confirm the current reservation.'
              : serverUpdateUncancelableMessage(refreshed),
        })
        return false
      }
      set({
        pendingServerUpdate: code === 'server_update_not_cancelable' ? null : notice,
        error: errorMessage(error),
      })
      return false
    } finally {
      if (connectionIsCurrent(scope)) set({ cancelingServerUpdate: false })
    }
  },

  async loadModelChoices(force) {
    return reloadRuntimeIfUnchanged(get, set, get().runtime, force)
  },

  async refreshRuntime() {
    return get().loadModelChoices(true)
  },

  rememberRemoteChatTitles(servers) {
    set(state => ({ remoteChatTitles: { ...state.remoteChatTitles, ...remoteChatTitlesFrom(servers) } }))
  },
  async refreshSessions(expectedGeneration) {
    if (NativeAppState.currentState !== 'active' || !get().connected) return
    const scope = captureConnection()
    if (expectedGeneration !== undefined && expectedGeneration !== scope.generation) return
    cancelHealthRetry(scope)
    // A second address whose proof no longer holds (its hub profile removed, the identity reset) is closed: routing
    // proves it again or moves the connection to the primary.
    if (!scope.client.isAddressOpen) return routeActiveConnection()
    if (refreshSessionsInFlight?.scope === scope) return refreshSessionsInFlight.promise
    const operation = (async () => {
      const activeRevisionAtRequest = activeSessionRevision
      const healthValidationRevision = scope.client.validationRevision
      let health: Health
      try {
        health = await scope.client.health()
        if (NativeAppState.currentState !== 'active' || !connectionIsCurrent(scope)) return
        await acceptHealthIdentity(scope, health, healthValidationRevision, set, get)
        if (NativeAppState.currentState !== 'active' || !connectionIsCurrent(scope)) return
        // Foreground refresh keeps remotes deployed on the Mac appearing
        // without an app restart.
        void reconcileHubRemoteServers(scope, set, get)
      } catch (error) {
        if (NativeAppState.currentState !== 'active') return
        if (isStaleConnectionError(error, scope)) return
        const message = errorMessage(error)
        const validationFailure = isDefinitiveValidationFailure(error, message)
        scope.healthFailures += 1
        const offline = validationFailure || scope.healthFailures >= 2
        if (offline) {
          scope.client.revokeValidation()
          stopSelectedStream()
          set(emptyAgentRouteState())
        }
        set(state => ({
          connected: offline ? false : state.connected,
          liveConnected: offline ? false : state.liveConnected,
          health: offline ? null : state.health,
          error: validationFailure ? message : state.error,
          syncStatus: state.selectedSessionId
            ? (!offline && state.liveConnected ? 'live' : !offline ? 'reconnecting' : 'offline')
            : state.syncStatus,
          syncError: state.selectedSessionId && !(!offline && state.liveConnected) ? message : state.syncError,
          profiles: updateProfileRuntime(state.profiles, scope.profileId, {
            connectionState: offline ? 'offline' : 'degraded',
            lastConnectionError: message,
            lastConnectionCheckedAt: Date.now(),
          }),
        }))
        scheduleHealthRetry(scope, error)
        return
      }

      const acceptedValidationRevision = scope.client.validationRevision
      if (!validatedRevisionIsCurrent(scope, acceptedValidationRevision)) return
      scope.healthFailures = 0
      if (!get().liveConnected) scope.client.nudgeStreams()
      let sessions: Session[]
      const sessionRead = sessionMutations.captureRead()
      const membershipSeqAtRead = sessionMembershipSeq
      try {
        sessions = await scope.client.sessions()
      } catch (error) {
        if (NativeAppState.currentState !== 'active') return
        if (isStaleConnectionError(error, scope)) return
        const message = errorMessage(error)
        if (isDefinitiveValidationFailure(error, message)) {
          forceValidationOffline(scope, message, set)
          return
        }
        if (!validatedRevisionIsCurrent(scope, acceptedValidationRevision)) return
        set(state => ({
          connected: true,
          health,
          error: message,
          profiles: updateProfileRuntime(state.profiles, scope.profileId, {
            connectionState: 'degraded',
            lastConnectionError: message,
            lastConnectionCheckedAt: Date.now(),
            serverVersion: healthVersion(health),
          }),
          activeSessionIds: reconcileHealthActiveSessions(health, state.activeSessionIds, activeRevisionAtRequest, activeSessionRevision),
        }))
        return
      }
      if (NativeAppState.currentState !== 'active' || !validatedRevisionIsCurrent(scope, acceptedValidationRevision)) return
      let mergedSessions = sessions
      let sessionsChanged = false
      const previous = get()
      if (health.runtimes?.gemini?.status === 'ready'
        && (previous.health?.runtimes?.gemini?.status !== 'ready'
          || previous.health?.runtimes?.gemini?.checked_at !== health.runtimes.gemini.checked_at)
        && previous.runtime && !previous.runtime.backends.gemini?.available) {
        reloadRuntimeIfUnchanged(get, set, previous.runtime)
      }
      const activeBeforePoll = previous.activeSessionIds
      let removedByAuthoritativeList: string[] = []
      let selectedRemovedByList = false
      let nextSelectedAfterListRemoval: string | null = null
      set(state => {
        const merged = mergeSessionState(sessions, state.sessions, sessionRead, membershipSeqAtRead)
        mergedSessions = merged
        sessionsChanged = merged !== state.sessions
        const mergedIds = new Set(merged.map(item => item.id))
        removedByAuthoritativeList = state.sessions
          .filter(existing => !mergedIds.has(existing.id))
          .map(existing => existing.id)
        if (!removedByAuthoritativeList.length) {
          return {
            connected: true,
            sessions: merged,
            health,
            profiles: updateProfileRuntime(state.profiles, scope.profileId, { connectionState: 'online', cachedUnreadCount: unreadCount(merged), lastConnectionError: null, lastConnectionCheckedAt: Date.now(), serverVersion: healthVersion(health) }),
            activeSessionIds: reconcileHealthActiveSessions(health, state.activeSessionIds, activeRevisionAtRequest, activeSessionRevision),
          }
        }
        const removeSet = new Set(removedByAuthoritativeList)
        selectedRemovedByList = Boolean(state.selectedSessionId && removeSet.has(state.selectedSessionId))
        const active = reconcileHealthActiveSessions(health, state.activeSessionIds, activeRevisionAtRequest, activeSessionRevision)
        const next = removeSessionData(state, removeSet, merged, active)
        nextSelectedAfterListRemoval = next.selectedSessionId
        return {
          ...next,
          connected: true,
          health,
          profiles: updateProfileRuntime(state.profiles, scope.profileId, { connectionState: 'online', cachedUnreadCount: unreadCount(merged), lastConnectionError: null, lastConnectionCheckedAt: Date.now(), serverVersion: healthVersion(health) }),
        }
      })
      if (removedByAuthoritativeList.length) {
        if (selectedRemovedByList) selectionEpoch += 1
        for (const id of removedByAuthoritativeList) {
          markSessionMembershipDeleted(id)
          void removeSnapshot(scope.namespace, id).catch(error => {
            if (connectionIsCurrent(scope)) set({ error: errorMessage(error) })
          })
        }
        scheduleCurrentWorkspaceSave(get)
      }
      // Any device creating, changing, or closing a tab moves the revision; an unchanged one spares the list fetch.
      // Compare with the list's own revision: connecting and the runtime refresh store health without reading tabs.
      if (health.surfaces_revision !== undefined && health.surfaces_revision !== get().surfacesRevision) void get().refreshSurfaces(scope.generation)
      if (
        health.capabilities?.group_chats_v1?.available === true
        && (hubProxyRemoteId(get().serverURL) !== null || health.group_chats_revision === undefined || health.group_chats_revision !== get().groupChatsRevision)
      ) {
        void get().refreshGroupChats(scope.generation)
      }
      void syncFolderOrder(scope, health)
      // Chats that are not on screen have no timeline stream, so their turn
      // ends surface only here, when polled health drops them from `active`.
      // The selected chat notifies from its streamed terminal event instead.
      const activeAfterPoll = get().activeSessionIds
      if (activeAfterPoll !== activeBeforePoll) {
        const selectedSessionId = get().selectedSessionId
        for (const sessionId of activeBeforePoll) {
          if (activeAfterPoll.has(sessionId) || sessionId === selectedSessionId) continue
          const session = mergedSessions.find(value => value.id === sessionId)
          if (session) void notifyOnce(scope, session, `poll:${session.latest_event_seq ?? 0}`)
        }
      }
      if (sessionsChanged) {
        void saveCachedSessions(scope.namespace, mergedSessions)
        void updateBadge(get())
      }
      if (selectedRemovedByList) {
        if (nextSelectedAfterListRemoval) {
          void get().selectSession(nextSelectedAfterListRemoval, scope.generation, { preserveSurface: true })
        } else {
          set({ liveConnected: false, syncSessionId: null, syncStatus: 'idle', syncError: null, lastTimelineSyncAt: null })
        }
      } else {
        const selectedId = get().selectedSessionId
        if (selectedId && NativeAppState.currentState === 'active') {
          const remote = mergedSessions.find(value => value.id === selectedId)
          const localSeq = Math.max(
            get().snapshots[selectedId]?.latestSeq ?? 0,
            streamLatestSeqFor(selectedId),
          )
          const remoteSeq = remote?.latest_event_seq ?? 0
          const streamExists = hasSelectedStream(selectedId)
          if (remoteSeq > localSeq) void get().syncSelectedSession('server-ahead')
          else if (!streamExists && (!get().liveConnected || ['reconnecting', 'error', 'offline', 'cached'].includes(get().syncStatus))) void get().syncSelectedSession('recovery')
        }
      }
    })()
    refreshSessionsInFlight = { scope, promise: operation }
    try {
      await operation
    } finally {
      if (refreshSessionsInFlight?.promise === operation) refreshSessionsInFlight = null
    }
  },

  async refreshSurfaces(expectedGeneration) {
    // Tabs follow the chat list: a failed read (an older server, a dropped link) keeps the
    // last list, and the chat-list refresh already reports connection problems.
    let scope: ConnectionScope
    try { scope = captureValidatedConnection(get, expectedGeneration) } catch { return }
    // The list is read after this health, so it is at least this new.
    const revision = get().health?.surfaces_revision ?? null
    const mutationEpoch = surfacesMutationEpoch
    let surfaces: Surface[]
    try { surfaces = await scope.client.listSurfaces() } catch { return }
    if (!connectionIsCurrent(scope) || mutationEpoch !== surfacesMutationEpoch) return
    set(state => ({ surfaces, surfacesRevision: revision, selectedSurfaceId: surfaces.some(surface => surface.id === state.selectedSurfaceId) ? state.selectedSurfaceId : null }))
  },

  async createSurface(kind, folder, expectedGeneration, url = null) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    const state = get()
    // A terminal starts where the folder's newest chat works, else where the server works by default.
    // On a hub-proxied remote that chat directory is a workspace path, often absent on that host;
    // the terminal opens in the account's home directory instead (the server default).
    const newest = newestChatInFolder(state.sessions, folder)
    const remote = hubProxyRemoteId(state.serverURL) !== null
    surfacesMutationEpoch += 1
    try {
      const surface = await scope.client.createSurface({
        kind,
        folder,
        cwd: kind === 'terminal' && !remote ? newest?.cwd?.trim() || state.health?.default_cwd?.trim() || null : null,
        ...(kind === 'browser' && url ? { url } : {}),
      })
      if (!connectionIsCurrent(scope)) return false
      surfacesMutationEpoch += 1
      set(current => ({ surfaces: [...current.surfaces.filter(item => item.id !== surface.id), surface], selectedSurfaceId: surface.id }))
      return true
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return false
    }
  },

  selectSurface(surfaceId) {
    stopGroupChatStream()
    set(state => ({
      selectedSurfaceId: surfaceId && state.surfaces.some(surface => surface.id === surfaceId) ? surfaceId : null,
      selectedGroupChatId: null,
    }))
  },

  async openLinkInBrowser(url, sourceSessionId) {
    const state = get()
    const startProfileId = state.activeProfileId
    const startGeneration = state.profileGeneration
    const existing = state.surfaces.find(surface => surface.kind === 'browser' && sameWebAddress(surface.url, url))
    if (existing) {
      state.selectSurface(existing.id)
      return
    }
    const source = sourceSessionId ? state.sessions.find(session => session.id === sourceSessionId) : null
    const created = await state.createSurface('browser', source?.folder?.trim() || 'General', startGeneration, url)
    // Offline, a stale profile or a refusing server: the link still has to open somewhere,
    // unless the user switched servers while the create request was in flight.
    const now = get()
    if (!created && now.activeProfileId === startProfileId && now.profileGeneration === startGeneration) {
      void Linking.openURL(url).catch(() => undefined)
    }
  },

  async updateSurface(surfaceId, patch, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope || !get().surfaces.some(surface => surface.id === surfaceId)) return false
    const patchedFields = (['name', 'folder', 'url', 'page_title'] as const).filter(key => key in patch)
    const seqs = surfaceFieldSeqs.get(surfaceId) ?? {}
    const sentSeqs: Partial<Record<'name' | 'folder' | 'url' | 'page_title', number>> = {}
    for (const key of patchedFields) {
      const nextSeq = ++surfaceFieldSeqCounter
      seqs[key] = nextSeq
      sentSeqs[key] = nextSeq
    }
    surfaceFieldSeqs.set(surfaceId, seqs)
    surfacesMutationEpoch += 1
    set(state => ({ surfaces: state.surfaces.map(surface => surface.id === surfaceId ? { ...surface, ...patch } : surface) }))
    try {
      const updated = await scope.client.updateSurface(surfaceId, patch)
      if (!connectionIsCurrent(scope)) return false
      surfacesMutationEpoch += 1
      set(state => ({
        surfaces: state.surfaces.map(surface => {
          if (surface.id !== surfaceId) return surface
          const latestSeqs = surfaceFieldSeqs.get(surfaceId)
          const merged: Surface = { ...surface, updated_at: updated.updated_at }
          for (const key of patchedFields) {
            if (latestSeqs?.[key] === sentSeqs[key]) {
              if (key === 'name') merged.name = updated.name
              else if (key === 'folder') merged.folder = updated.folder
              else if (key === 'url') merged.url = updated.url
              else if (key === 'page_title') merged.page_title = updated.page_title
            }
          }
          return merged
        }),
      }))
      return true
    } catch (error) {
      if (isStaleConnectionError(error, scope)) return false
      set({ error: errorMessage(error), surfacesRevision: null })
      void get().refreshSurfaces(scope.generation)
      return false
    }
  },

  async reorderSurfaces(ids, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return
    const known = new Set(get().surfaces.map(surface => surface.id))
    if (!ids.length || !ids.every(id => known.has(id))) return
    // The listed tabs take their current slots in the new order, as the server does.
    const slots = (surfaces: Surface[]) => {
      const chosen = new Set(ids)
      const listed = ids.map(id => surfaces.find(surface => surface.id === id) as Surface)[Symbol.iterator]()
      return surfaces.map(surface => chosen.has(surface.id) ? listed.next().value as Surface : surface)
    }
    const requestEpoch = ++surfacesMutationEpoch
    set(state => ({ surfaces: slots(state.surfaces) }))
    try {
      const surfaces = await scope.client.reorderSurfaces(ids)
      if (!connectionIsCurrent(scope)) return
      const concurrentMutation = surfacesMutationEpoch !== requestEpoch
      surfacesMutationEpoch += 1
      if (!concurrentMutation) {
        set({ surfaces })
      } else {
        set(state => {
          const currentById = new Map(state.surfaces.map(item => [item.id, item]))
          const ordered: Surface[] = []
          for (const item of surfaces) {
            const current = currentById.get(item.id)
            if (current) {
              ordered.push(current)
              currentById.delete(item.id)
            }
          }
          for (const remaining of currentById.values()) ordered.push(remaining)
          return { surfaces: ordered }
        })
      }
    } catch (error) {
      if (isStaleConnectionError(error, scope)) return
      set({ error: errorMessage(error), surfacesRevision: null })
      void get().refreshSurfaces(scope.generation)
    }
  },

  async removeSurface(surfaceId, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope || !get().surfaces.some(surface => surface.id === surfaceId)) return
    surfacesMutationEpoch += 1
    surfaceFieldSeqs.delete(surfaceId)
    clearTerminalTabRuntime(scope.profileId, surfaceId)
    set(state => ({
      surfaces: state.surfaces.filter(surface => surface.id !== surfaceId),
      selectedSurfaceId: state.selectedSurfaceId === surfaceId ? null : state.selectedSurfaceId,
    }))
    try {
      await scope.client.deleteSurface(surfaceId)
      if (connectionIsCurrent(scope)) surfacesMutationEpoch += 1
    } catch (error) {
      if (isStaleConnectionError(error, scope)) return
      set({ error: errorMessage(error), surfacesRevision: null })
      void get().refreshSurfaces(scope.generation)
    }
  },

  async refreshGroupChats(expectedGeneration) {
    let scope: ConnectionScope
    try { scope = captureValidatedConnection(get, expectedGeneration) } catch { return }
    const token = ++groupChatsRefreshToken
    try {
      const snapshot = await scope.client.listGroupChats()
      if (!connectionIsCurrent(scope) || token !== groupChatsRefreshToken) return
      const sorted = [...snapshot.groups].sort((a, b) => (b.updated_at || '').localeCompare(a.updated_at || ''))
      set(state => ({
        groupChats: sorted,
        groupChatsRevision: get().health?.group_chats_revision ?? snapshot.revision,
        selectedGroupChatId: sorted.some(item => item.id === state.selectedGroupChatId) ? state.selectedGroupChatId : null,
      }))
    } catch {
      // Keep existing list on transient error or legacy hub.
    }
  },

  async createGroupChat(folder, input, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return null
    const entryIdentity = get().health?.server_identity?.trim() || undefined
    try {
      const group = await scope.client.createGroupChat({
        folder,
        ...input,
        ...(entryIdentity && !input?.entry_server_identity ? { entry_server_identity: entryIdentity } : {}),
      })
      if (!connectionIsCurrent(scope)) return null
      set(state => ({
        groupChats: upsertMobileGroupChatList(state.groupChats, group),
        selectedSurfaceId: null,
        selectedGroupChatId: group.id,
        groupChatEvents: { ...state.groupChatEvents, [group.id]: state.groupChatEvents[group.id] ?? [] },
        groupChatHasMore: { ...state.groupChatHasMore, [group.id]: false },
      }))
      await get().selectGroupChat(group.id, scope.generation)
      return group
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return null
    }
  },

  async selectGroupChat(groupId, expectedGeneration) {
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return
    if (!groupId) {
      stopGroupChatStream()
      set({ selectedGroupChatId: null, groupChatLoading: false })
      return
    }
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return
    const selection = ++groupChatSelectionToken
    // Foreground-only exclusivity: close surface tab, keep selectedSessionId intact underneath.
    set({ selectedSurfaceId: null, selectedGroupChatId: groupId, groupChatLoading: true })
    stopGroupChatStream()
    try {
      const detail = await scope.client.getGroupChat(groupId, { limit: 100 })
      if (!connectionIsCurrent(scope) || selection !== groupChatSelectionToken) return
      const mergedEvents = mergeMobileGroupEvents(get().groupChatEvents[groupId] ?? [], detail.events)
      const lastSeq = mergedEvents.length ? mergedEvents[mergedEvents.length - 1].seq : detail.group.latest_seq
      set(state => ({
        groupChats: upsertMobileGroupChatList(state.groupChats, detail.group),
        groupChatEvents: { ...state.groupChatEvents, [groupId]: mergedEvents },
        groupChatHasMore: { ...state.groupChatHasMore, [groupId]: detail.has_more },
        groupChatLoading: false,
      }))
      startGroupChatStream(scope, groupId, lastSeq)
      if (detail.group.unread && lastSeq > 0) void get().markGroupChatRead(groupId, lastSeq, scope.generation)
    } catch (error) {
      if (!isStaleConnectionError(error, scope) && selection === groupChatSelectionToken) {
        set({ groupChatLoading: false, error: errorMessage(error) })
      }
    }
  },

  async loadOlderGroupChatEvents(groupId) {
    const scope = validatedConnectionOrReport(get, set)
    if (!scope) return 0
    const existing = get().groupChatEvents[groupId] ?? []
    const oldest = existing[0]?.seq
    if (!oldest || oldest <= 1) return 0
    try {
      const detail = await scope.client.getGroupChat(groupId, { before: oldest, limit: 100 })
      if (!connectionIsCurrent(scope)) return 0
      set(state => ({
        groupChats: upsertMobileGroupChatList(state.groupChats, detail.group),
        groupChatEvents: {
          ...state.groupChatEvents,
          [groupId]: mergeMobileGroupEvents(detail.events, state.groupChatEvents[groupId] ?? []),
        },
        groupChatHasMore: { ...state.groupChatHasMore, [groupId]: detail.has_more },
      }))
      return detail.events.length
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return 0
    }
  },

  async updateGroupChat(groupId, patch, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return null
    try {
      const updated = await scope.client.updateGroupChat(groupId, patch)
      if (!connectionIsCurrent(scope)) return null
      set(state => ({ groupChats: upsertMobileGroupChatList(state.groupChats, updated) }))
      return updated
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return null
    }
  },

  async deleteGroupChat(groupId, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    try {
      await scope.client.deleteGroupChat(groupId)
      if (!connectionIsCurrent(scope)) return false
      if (get().selectedGroupChatId === groupId) stopGroupChatStream()
      set(state => {
        const nextEvents = { ...state.groupChatEvents }
        const nextHasMore = { ...state.groupChatHasMore }
        delete nextEvents[groupId]
        delete nextHasMore[groupId]
        return {
          groupChats: state.groupChats.filter(item => item.id !== groupId),
          selectedGroupChatId: state.selectedGroupChatId === groupId ? null : state.selectedGroupChatId,
          groupChatEvents: nextEvents,
          groupChatHasMore: nextHasMore,
        }
      })
      return true
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return false
    }
  },

  async addGroupChatMembers(groupId, members, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope || !members.length) return false
    try {
      const result = await scope.client.addGroupChatMembers(groupId, members)
      if (!connectionIsCurrent(scope)) return false
      set(state => ({
        groupChats: upsertMobileGroupChatList(state.groupChats, result.group),
        groupChatEvents: {
          ...state.groupChatEvents,
          [groupId]: mergeMobileGroupEvents(state.groupChatEvents[groupId] ?? [], result.events),
        },
      }))
      return true
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return false
    }
  },

  async removeGroupChatMember(groupId, member, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    try {
      const result = await scope.client.removeGroupChatMember(groupId, member)
      if (!connectionIsCurrent(scope)) return false
      set(state => ({
        groupChats: upsertMobileGroupChatList(state.groupChats, result.group),
        groupChatEvents: {
          ...state.groupChatEvents,
          [groupId]: mergeMobileGroupEvents(state.groupChatEvents[groupId] ?? [], [result.event]),
        },
      }))
      return true
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return false
    }
  },

  async sendGroupChatMessage(groupId, input, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    try {
      const result = await scope.client.sendGroupChatMessage(groupId, {
        ...input,
        client_request_id: input.client_request_id ?? newIdempotencyKey(),
      })
      if (!connectionIsCurrent(scope)) return false
      set(state => ({
        groupChats: upsertMobileGroupChatList(state.groupChats, result.group),
        groupChatEvents: {
          ...state.groupChatEvents,
          [groupId]: mergeMobileGroupEvents(state.groupChatEvents[groupId] ?? [], [result.event]),
        },
      }))
      return true
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return false
    }
  },

  async stopGroupChat(groupId, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    try {
      const result = await scope.client.stopGroupChat(groupId)
      if (!connectionIsCurrent(scope)) return false
      set(state => ({
        groupChats: upsertMobileGroupChatList(state.groupChats, result.group),
        groupChatEvents: {
          ...state.groupChatEvents,
          [groupId]: mergeMobileGroupEvents(state.groupChatEvents[groupId] ?? [], [result.event]),
        },
      }))
      return true
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return false
    }
  },

  async markGroupChatRead(groupId, seq, expectedGeneration) {
    let scope: ConnectionScope
    try { scope = captureValidatedConnection(get, expectedGeneration) } catch { return }
    try {
      const updated = await scope.client.markGroupChatRead(groupId, seq)
      if (!connectionIsCurrent(scope)) return
      set(state => ({ groupChats: upsertMobileGroupChatList(state.groupChats, updated) }))
    } catch {
      // Ignore transient read receipt failures.
    }
  },

  async selectSession(sessionId, expectedGeneration, options) {
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return
    const scope = captureConnection()
    if (scope.namespaceAdopting) return
    const stateBefore = get()
    const existingInMemory = stateBefore.snapshots[sessionId]

    // Fast path 1: already selected, live, and cached — returning from the chat list,
    // a surface, or re-tapping the open chat must not tear down the live WebSocket or flash Syncing.
    if (
      stateBefore.selectedSessionId === sessionId
      && stateBefore.connected
      && stateBefore.liveConnected
      && hasSelectedStream(sessionId)
      && existingInMemory
      && !snapshotNeedsFullTail(stateBefore, sessionId, existingInMemory)
    ) {
      const leavingOtherSurface = !options?.preserveSurface && Boolean(stateBefore.selectedSurfaceId || stateBefore.selectedGroupChatId)
      if (leavingOtherSurface) stopGroupChatStream()
      if (leavingOtherSurface || stateBefore.historyWindow?.detached || stateBefore.error || stateBefore.syncStatus !== 'live' || stateBefore.loadingSessionId) {
        set(state => ({
          selectedSurfaceId: options?.preserveSurface ? state.selectedSurfaceId : null,
          selectedGroupChatId: options?.preserveSurface ? state.selectedGroupChatId : null,
          historyWindow: state.historyWindow?.detached ? null : state.historyWindow,
          error: null,
          syncSessionId: sessionId,
          syncStatus: 'live',
          syncError: null,
          loadingSessionId: null,
        }))
        if (leavingOtherSurface) void saveCurrentWorkspace(get)
      }
      const knownSession = get().sessions.find(value => value.id === sessionId)
      if (knownSession && isUnread(knownSession)) void get().markRead(sessionId)
      if ((knownSession?.latest_event_seq ?? 0) > Math.max(snapshotLatestSeq(existingInMemory), streamLatestSeqFor(sessionId))) {
        void get().syncSelectedSession('server-ahead')
      }
      return
    }

    const epoch = ++selectionEpoch
    cancelSyncRecovery(set)
    historyPagingEpoch += 1
    if (!options?.preserveSurface) stopGroupChatStream()

    // Fast path 2: recently-opened chat still has a healthy warm live stream and in-memory snapshot.
    // Park the previous chat's live stream and promote this one synchronously with zero Syncing delay.
    const warmCandidate = warmTimelineStreams.get(sessionId)
    if (
      warmCandidate
      && warmCandidate.connected
      && warmCandidate.scope === scope
      && stateBefore.connected
      && NativeAppState.currentState === 'active'
      && existingInMemory
      && !snapshotNeedsFullTail(stateBefore, sessionId, existingInMemory)
    ) {
      // Detach target before parking the outgoing stream so LRU eviction can never evict the target itself.
      const promoted = detachWarmStream(sessionId, scope)
      if (promoted) {
        parkSelectedStream()
        selectedStream = promoted
        set(state => ({
          selectedSessionId: sessionId,
          timelineVisit: epoch,
          loadingOlder: {},
          selectedSurfaceId: options?.preserveSurface ? state.selectedSurfaceId : null,
          selectedGroupChatId: options?.preserveSurface ? state.selectedGroupChatId : null,
          historyWindow: null,
          error: null,
          liveConnected: true,
          syncSessionId: sessionId,
          syncStatus: 'live',
          syncError: null,
          loadingSessionId: null,
          lastTimelineSyncAt: Date.now(),
        }))
        void saveCurrentWorkspace(get)
        // Reconcile queues, history revisions, and read receipts quietly while the promoted
        // stream stays live (`streamIsLive === true`, so `syncStatus` never flashes Syncing).
        await get().syncSelectedSession('selection')
        return
      }
    }

    // Standard path: park the previous chat's live stream (when healthy) so switching back to it is instant.
    if (selectedStream?.sessionId === sessionId) stopTimelineStream(sessionId)
    else parkSelectedStream()
    if (warmTimelineStreams.has(sessionId)) stopTimelineStream(sessionId)

    const existing = get().snapshots[sessionId]
    set(state => ({
      selectedSessionId: sessionId,
      timelineVisit: epoch,
      loadingOlder: {},
      // Opening a chat leaves the terminal, browser tab, or group chat, unless syncing the underlying chat in the background.
      selectedSurfaceId: options?.preserveSurface ? state.selectedSurfaceId : null,
      selectedGroupChatId: options?.preserveSurface ? state.selectedGroupChatId : null,
      historyWindow: null,
      error: null,
      liveConnected: false,
      syncSessionId: sessionId,
      syncStatus: existing ? 'cached' : 'syncing',
      syncError: null,
      loadingSessionId: existing ? null : sessionId,
    }))
    void saveCurrentWorkspace(get)
    let snapshot: Snapshot | undefined = existing
    if (!snapshot) {
      snapshot = await loadSnapshot(scope.namespace, sessionId) ?? undefined
      if (snapshot && connectionIsCurrent(scope) && epoch === selectionEpoch) set(state => ({
        snapshots: snapshotMapWith(state.snapshots, sessionId, snapshot!),
        syncStatus: 'cached',
        loadingSessionId: null,
      }))
    }
    if (!snapshot && connectionIsCurrent(scope) && epoch === selectionEpoch) set({ loadingSessionId: sessionId })
    if (!connectionIsCurrent(scope) || epoch !== selectionEpoch) return
    await get().syncSelectedSession('selection')
  },

  async syncSelectedSession(reason = 'manual') {
    const sessionId = get().selectedSessionId
    if (!sessionId || NativeAppState.currentState !== 'active') return
    if (reason === 'manual') cancelSyncRecovery(set)
    const scope = captureConnection()
    const epoch = selectionEpoch
    if (!get().connected) {
      cancelSyncRecovery(set)
      set({ syncSessionId: sessionId, syncStatus: 'offline', syncError: 'Server is offline.', syncRetryAttempt: 0, syncRetryAt: null })
      return
    }
    if (syncInFlight?.sessionId === sessionId && syncInFlight.epoch === epoch) return syncInFlight.promise

    const replaying = reason === 'backlog' ? selectedStream : null
    const promise = (async () => {
      if (NativeAppState.currentState !== 'active') return
      const sessionRead = sessionMutations.captureRead()
      const existingAtStart = get().snapshots[sessionId]
      const eventIdsAtStart = new Set(existingAtStart?.events.map(event => event.id) ?? [])
      const after = snapshotLatestSeq(existingAtStart)
      // Trusted cached snapshots can reconcile through the server's fast
      // append-only delta path. Full tails are reserved for cold/manual loads
      // or gaps detected by session summaries or sustained socket replay.
      const fullTail = reason === 'manual' || !!replaying || snapshotNeedsFullTail(get(), sessionId, existingAtStart)
      const shouldRefreshSubagents = reason === 'selection' || reason === 'manual' || reason === 'foreground'
      const supportsSemanticPaging = supportsSemanticTimelinePaging(get().health, scope.client)
      const streamIsLive = get().liveConnected && hasSelectedStream(sessionId)
      const exposeProgress = !streamIsLive && (fullTail || get().syncStatus !== 'live')
      if (exposeProgress) set({ syncSessionId: sessionId, syncStatus: 'syncing', syncError: null })
      const releaseSyncPriority = scope.client.enterSyncPriority()
      const knownSessionAtStart = get().sessions.find(value => value.id === sessionId)
      const knownLag = knownSessionAtStart?.latest_event_seq != null
        ? Math.max(0, knownSessionAtStart.latest_event_seq - after)
        : 0
      // Caught-up cached chats can start their WebSocket handshake in parallel with the HTTP delta
      // read on foreground selection, cutting open latency from RTT(HTTP) + RTT(WS) to max/min.
      // Stale chats with a catchup backlog or foreground/recovery wakes wait for the one-shot HTTP
      // delta/tail so historical tool calls jump straight to latest instead of visibly climbing.
      const startParallelStream = !fullTail
        && reason === 'selection'
        && knownLag <= PARALLEL_STREAM_MAX_KNOWN_LAG
        && Boolean(existingAtStart?.events.length)
        && after > 0
        && !hasSelectedStream(sessionId)
      if (startParallelStream) {
        startSelectedStream(sessionId, after, set, get, { reconciling: true })
      }
      try {
        let fullTailSemanticPaging: boolean | null = existingAtStart?.semanticPaging ?? null
        const subagentsFetchToken = fullTail && shouldRefreshSubagents && !get().workspaceAdopting
          ? nextSubagentFetchToken(sessionId)
          : null
        const subagentsPromise = subagentsFetchToken != null
          ? scope.client.subagents(sessionId).catch(() => null)
          : null
        const deltaLimit = timelineDeltaLimit(get().health)
        // A replay of unknown length can still fit in one skeleton page. Once
        // we know it won't, keep only the recent activity and its conversation.
        const replayFits = replaying && Math.max(knownLag, replaying.latestSeq - after) <= deltaLimit
        const catchUp = after > 0 && deltaLimit > TAIL_LIMIT && reason !== 'manual'
          ? { after, limit: replayFits ? deltaLimit : TAIL_LIMIT }
          : undefined
        let page: TimelinePage
        if (fullTail) ({ page, semanticPaging: fullTailSemanticPaging } = await fetchTimelineTail(scope, sessionId, supportsSemanticPaging, { catchUp }))
        else page = await scope.client.sessionPage(sessionId, { after, limit: deltaLimit, tail: false, visible: true })
        if (NativeAppState.currentState !== 'active') return
        let fetchedFullTail = fullTail
        const historyDiverged = timelineHistoryDiverged(get().snapshots[sessionId], page)
        if (!fullTail && (historyDiverged || (page.events_omitted_after ?? 0) > 0 || (page.latest_seq ?? after) < after)) {
          ({ page, semanticPaging: fullTailSemanticPaging } = await fetchTimelineTail(scope, sessionId, supportsSemanticPaging, { catchUp }))
          fetchedFullTail = true
        }
        let prefetchedSubagents: Awaited<ReturnType<AgentServerClient['subagents']>> | null = null
        let subagentsSettled = !subagentsPromise
        if (subagentsPromise) {
          let graceTimer: ReturnType<typeof setTimeout> | null = null
          const grace = new Promise<typeof SUBAGENT_PREFETCH_PENDING>(resolve => {
            graceTimer = setTimeout(() => resolve(SUBAGENT_PREFETCH_PENDING), SUBAGENT_PREFETCH_GRACE_MS)
            ;(graceTimer as { unref?: () => void }).unref?.()
          })
          try {
            const raced = await Promise.race([subagentsPromise, grace])
            if (raced !== SUBAGENT_PREFETCH_PENDING) {
              prefetchedSubagents = raced
              subagentsSettled = true
            }
          } finally {
            if (graceTimer) clearTimeout(graceTimer)
          }
        }
        if (NativeAppState.currentState !== 'active' || !connectionIsCurrent(scope) || epoch !== selectionEpoch || get().selectedSessionId !== sessionId) return
        // The socket keeps running during this read. If it won the race, keep
        // its full trace instead of replacing it with a shorter, older tail.
        if (replaying && (selectedStream !== replaying || replaying.latestSeq >= (page.latest_seq ?? 0))) return

        const current = get().snapshots[sessionId]
        const currentSession = get().sessions.find(value => value.id === sessionId)
          ?? current?.session
          ?? page.session
        const reconciledSession = sessionMutations.reconcileIncoming(currentSession, page.session, sessionRead)
        const currentLatestSeq = Math.max(currentSession?.latest_event_seq ?? 0, current?.latestSeq ?? 0)
        const pageReportsRunning = page.session.running === true
          && (page.session.latest_event_seq ?? 0) >= currentLatestSeq
        const now = Date.now()
        const bufferedDuringReconcile = selectedStream?.sessionId === sessionId
          ? selectedStream.bufferedDuringReconcile.splice(0)
          : []
        if (selectedStream?.sessionId === sessionId) {
          selectedStream.reconciling = false
          selectedStream.reconcileAppliedCount = 0
        }
        let next = snapshotFromPage(current, page, {
          session: reconciledSession, fetchedFullTail, fullTailSemanticPaging, historyDiverged, eventIdsAtStart,
        })
        const pageThrough = page.latest_seq ?? next.latestSeq ?? after
        if (bufferedDuringReconcile.length && !historyDiverged && (page.latest_seq ?? after) >= after) {
          const newerBuffered = bufferedDuringReconcile.filter(ev => eventEndSeq(ev) > pageThrough)
          if (newerBuffered.length) next = ingestSnapshot(next, { events: newerBuffered })
        }
        // An open socket promoted from another chat may still be replaying.
        // Ignoring its duplicates won't let the next live message pass them.
        const fastForward = replaying !== null || (selectedStream?.sessionId === sessionId
          && pageThrough - selectedStream.latestSeq > PARALLEL_STREAM_MAX_KNOWN_LAG)
        const skippedTurnEnd = fastForward && classifyPushedSessionSummary(page.session, { latest_event_seq: currentLatestSeq }).active === false
        const needsStreamRestart = hasSelectedStream(sessionId) && (
          fastForward
          || historyDiverged
          || (page.latest_seq ?? after) < after
          || (fetchedFullTail && bufferedDuringReconcile.length > 0)
        )
        if (needsStreamRestart) {
          stopTimelineStream(sessionId)
        } else if (selectedStream?.sessionId === sessionId) {
          selectedStream.reconciledThrough = Math.max(selectedStream.reconciledThrough ?? 0, pageThrough)
        }
        set(state => {
          const canApplyPrefetchedSubagents = Boolean(
            prefetchedSubagents
            && subagentsFetchToken != null
            && subagentFetchLatestToken.get(sessionId) === subagentsFetchToken,
          )
          const subagentsBySession = canApplyPrefetchedSubagents
            ? withSubagentStates(state.subagentsBySession, sessionId, prefetchedSubagents!.subagents)
            : state.subagentsBySession
          const nextMeta = canApplyPrefetchedSubagents ? subagentSnapshotMeta(prefetchedSubagents!) : null
          const prevMeta = state.subagentSnapshotMetaBySession[sessionId]
          const metaUnchanged = !nextMeta || Boolean(
            prevMeta
            && prevMeta.complete === nextMeta.complete
            && prevMeta.truncatedFloorSeq === nextMeta.truncatedFloorSeq,
          )
          let activeSessionIds = state.activeSessionIds
          if (pageReportsRunning && !activeSessionIds.has(sessionId)) {
            activeSessionIds = new Set([...activeSessionIds, sessionId])
          } else if (skippedTurnEnd && activeSessionIds.has(sessionId)) {
            activeSessionIds = new Set(activeSessionIds)
            activeSessionIds.delete(sessionId)
            activeSessionRevision += 1
          }
          return {
            snapshots: snapshotMapWith(state.snapshots, sessionId, next),
            ...(activeSessionIds === state.activeSessionIds ? {} : { activeSessionIds }),
            ...(subagentsBySession === state.subagentsBySession ? {} : { subagentsBySession }),
            ...(metaUnchanged || !nextMeta ? {} : {
              subagentSnapshotMetaBySession: {
                ...state.subagentSnapshotMetaBySession,
                [sessionId]: nextMeta,
              },
            }),
            queuedRunStatus: reconcileQueuedRunStatus(state.queuedRunStatus, sessionId, next.queuedTurns),
            sessions: state.sessions.map(value => value.id === sessionId ? reconciledSession : value),
            loadingSessionId: null,
            syncSessionId: sessionId,
            syncStatus: hasSelectedStream(sessionId)
              ? (state.liveConnected ? 'live' : state.syncStatus === 'reconnecting' ? 'reconnecting' : 'syncing')
              : 'syncing',
            syncError: null,
            lastTimelineSyncAt: now,
          }
        })
        cancelSyncRecovery(set)
        // Open or wake the live stream BEFORE snapshot JSON serialization and secondary fetches
        // so the WebSocket handshake never queues behind files/subagents or AsyncStorage work.
        if (!hasSelectedStream(sessionId)) {
          startSelectedStream(sessionId, next.latestSeq ?? snapshotLatestSeq(next), set, get)
        } else if (get().liveConnected) set({ syncStatus: 'live' })
        else if (get().syncStatus === 'reconnecting') scope.client.nudgeStreams()
        releaseSyncPriority()
        scheduleLiveSnapshotSave(scope, next, true)
        if (subagentsPromise && !subagentsSettled && subagentsFetchToken != null) {
          const committedHistoryRevision = next.historyRevision ?? 0
          void subagentsPromise.then(delayed => {
            if (!delayed || !connectionIsCurrent(scope)) return
            if (subagentFetchLatestToken.get(sessionId) !== subagentsFetchToken) return
            const liveState = get()
            const latestSnap = liveState.snapshots[sessionId]
            // Never re-populate subagents for a deleted session or superseded read.
            if (!latestSnap || !liveState.sessions.some(value => value.id === sessionId)) return
            if ((latestSnap.historyRevision ?? 0) !== committedHistoryRevision) return
            set(state => {
              if (subagentFetchLatestToken.get(sessionId) !== subagentsFetchToken) return {}
              const snapNow = state.snapshots[sessionId]
              if (!snapNow || !state.sessions.some(value => value.id === sessionId)) return {}
              if ((snapNow.historyRevision ?? 0) !== committedHistoryRevision) return {}
              const subagentsBySession = withSubagentStates(state.subagentsBySession, sessionId, delayed.subagents)
              const nextMeta = subagentSnapshotMeta(delayed)
              const prevMeta = state.subagentSnapshotMetaBySession[sessionId]
              const metaUnchanged = Boolean(
                prevMeta
                && prevMeta.complete === nextMeta.complete
                && prevMeta.truncatedFloorSeq === nextMeta.truncatedFloorSeq,
              )
              if (subagentsBySession === state.subagentsBySession && metaUnchanged) return {}
              return {
                ...(subagentsBySession === state.subagentsBySession ? {} : { subagentsBySession }),
                ...(metaUnchanged ? {} : {
                  subagentSnapshotMetaBySession: {
                    ...state.subagentSnapshotMetaBySession,
                    [sessionId]: nextMeta,
                  },
                }),
              }
            })
          })
        }
        if (shouldRefreshSubagents) {
          void get().refreshFiles(sessionId)
          if (!subagentsPromise) void get().refreshSubagents(sessionId)
        }
        // A chat list read that is on its way was computed before this receipt and would bring the old read marker
        // back, so the receipt waits for it. On return to the app this catch-up finishes before that read.
        const chatListRead = refreshSessionsInFlight?.promise ?? reconnectSessionsInFlight
        if (chatListRead) {
          void chatListRead.catch(() => undefined).then(() => {
            // Not on a connection that this read took offline or that was replaced in the meantime.
            if (get().connected && connectionIsCurrent(scope)) void get().markRead(sessionId)
          })
        } else void get().markRead(sessionId)
      } catch (error) {
        if (NativeAppState.currentState !== 'active') return
        if (isStaleConnectionError(error, scope) || epoch !== selectionEpoch || get().selectedSessionId !== sessionId) return
        if (replaying && (selectedStream !== replaying || syncFailureIsTransient(error))) return
        const bufferedOnError = selectedStream?.sessionId === sessionId
          ? selectedStream.bufferedDuringReconcile.splice(0)
          : []
        if (selectedStream?.sessionId === sessionId) {
          selectedStream.reconciling = false
          selectedStream.reconcileAppliedCount = 0
        }
        if (bufferedOnError.length) {
          set(state => {
            const snapshot = state.snapshots[sessionId]
            if (!snapshot) return {}
            const next = ingestSnapshot(snapshot, { events: bufferedOnError })
            return next === snapshot ? {} : { snapshots: snapshotMapWith(state.snapshots, sessionId, next, state.selectedSessionId) }
          })
        }
        const message = errorMessage(error)
        const transient = syncFailureIsTransient(error)
        if (!transient) cancelSyncRecovery(set)
        if (hasSelectedStream(sessionId)) {
          if (!transient) stopTimelineStream(sessionId)
          set({
            loadingSessionId: null,
            ...(transient ? {} : { liveConnected: false }),
            syncSessionId: sessionId,
            syncStatus: transient ? (get().liveConnected ? 'live' : 'reconnecting') : 'error',
            syncError: transient && get().liveConnected ? null : message,
            ...(reason === 'manual' ? { error: message } : {}),
          })
          if (transient) scheduleSyncRecovery(scope, sessionId, epoch, get, set)
          return
        }
        set({
          loadingSessionId: null,
          liveConnected: false,
          syncSessionId: sessionId,
          syncStatus: get().connected ? (transient ? 'reconnecting' : 'error') : 'offline',
          syncError: message,
          syncRetryAttempt: 0,
          syncRetryAt: null,
          ...(reason === 'manual' ? { error: message } : {}),
        })
        if (transient) scheduleSyncRecovery(scope, sessionId, epoch, get, set)
      } finally {
        releaseSyncPriority()
      }
    })()
    const inFlight = { sessionId, epoch, replaying, promise }
    syncInFlight = inFlight
    try { await promise }
    finally { if (syncInFlight === inFlight) syncInFlight = null }
  },

  loadOlder(sessionId = get().selectedSessionId ?? undefined) {
    if (!sessionId) return Promise.resolve(0)
    const scope = captureConnection()
    const epoch = selectionEpoch
    const requestKey = `${scope.generation}:${epoch}:${sessionId}`
    const existingRequest = olderPageInFlight.get(requestKey)
    if (existingRequest) return existingRequest

    const liveSnapshot = get().snapshots[sessionId]
    if (!liveSnapshot?.hasMore || !liveSnapshot.events.length || get().selectedSessionId !== sessionId) return Promise.resolve(0)
    const pagingEpoch = historyPagingEpoch
    const existingWindow = get().historyWindow
    const matchingWindow = existingWindow
      && existingWindow.profileGeneration === scope.generation
      && existingWindow.sessionId === sessionId
      ? existingWindow
      : null
    if (matchingWindow && !matchingWindow.snapshot.hasMore) return Promise.resolve(0)
    // A rolling raw tail can evict rows after the initial fetch (including on
    // disk). Only semantic pages can start before their first representative.
    const initialBefore = matchingWindow?.beforeCursor
      ?? (liveSnapshot.semanticPaging ? liveSnapshot.nextBefore : null)
      ?? liveSnapshot.events[0]!.seq
    let semanticPaging = (matchingWindow?.snapshot.semanticPaging ?? liveSnapshot.semanticPaging) === true
    const initialSnapshot: Snapshot = matchingWindow?.snapshot ?? {
      ...liveSnapshot,
      // Preserve the currently rendered tail so entering history mode does not
      // invalidate the user's visible-row anchor. Newly fetched pages are
      // conversation-first and compacted below.
      events: boundHistoricalTimelineEvents(liveSnapshot.events.map(sanitizeTimelineEvent)),
      cachedAt: Date.now(),
    }

    // Keep rendering the authoritative live snapshot while the first older
    // page is in flight. Publishing a speculative history window here can
    // strand the UI behind an empty compact page if the server updates or the
    // request fails before any displayable history arrives.
    set(state => ({
      loadingOlder: { ...state.loadingOlder, [sessionId]: true },
    }))

    const operation = (async () => {
      const sessionRead = sessionMutations.captureRead()
      let cursor = initialBefore
      let hasMore = initialSnapshot.hasMore
      let latestSession = initialSnapshot.session
      let latestQueuedTurns = initialSnapshot.queuedTurns
      let latestTotal = initialSnapshot.total ?? null
      let latestSeq = initialSnapshot.latestSeq ?? snapshotLatestSeq(initialSnapshot)
      const fetchedEvents: Event[] = []
      const loadedIds = new Set(initialSnapshot.events.map(event => event.id))

      try {
        for (
          let request = 0;
          request < OLDER_MAX_REQUESTS
            && hasMore
            && historicalTimelineEvents(fetchedEvents, initialSnapshot.events).length < OLDER_TARGET_EVENTS;
          request += 1
        ) {
          // Contract v9 semantic pages retain logical turn boundaries needed
          // to link public commentary across page edges. Older servers fall
          // back to compact conversation pages.
          let page = await scope.client.sessionPage(sessionId, {
            before: cursor,
            limit: semanticPaging ? SEMANTIC_OLDER_LIMIT : LEGACY_OLDER_LIMIT,
            tail: true,
            visible: true,
            compact: semanticPaging ? undefined : true,
            pageMode: semanticPaging ? 'semantic' : undefined,
          })
          if (
            !connectionIsCurrent(scope)
            || epoch !== selectionEpoch
            || pagingEpoch !== historyPagingEpoch
            || get().selectedSessionId !== sessionId
          ) return 0
          if (semanticPaging && page.semantic_paging !== true) {
            // Do not trust a server/proxy that advertises v9 but ignores the
            // semantic request. Retry this exact cursor through the legacy
            // compact path and remember the downgrade for later pages.
            semanticPaging = false
            page = await scope.client.sessionPage(sessionId, {
              before: cursor,
              limit: LEGACY_OLDER_LIMIT,
              tail: true,
              visible: true,
              compact: true,
            })
            if (
              !connectionIsCurrent(scope)
              || epoch !== selectionEpoch
              || pagingEpoch !== historyPagingEpoch
              || get().selectedSessionId !== sessionId
            ) return 0
          }
          latestSession = page.session
          if (page.queued_turns.length) latestQueuedTurns = page.queued_turns
          latestTotal = Math.max(latestTotal ?? 0, page.total ?? 0) || null
          latestSeq = Math.max(latestSeq, page.latest_seq ?? 0)
          hasMore = page.has_more

          for (const rawEvent of page.events) {
            if (
              rawEvent.session_id !== sessionId
              || !Number.isFinite(rawEvent.seq)
              // A semantic cursor is the logical item's start anchor. Other
              // representative events from that same older item may have raw
              // sequence numbers at or beyond the anchor, so only legacy raw
              // pages may be constrained by the numeric cursor.
              || (!semanticPaging && rawEvent.seq >= cursor)
              || loadedIds.has(rawEvent.id)
            ) continue
            const event = sanitizeTimelineEvent(rawEvent)
            loadedIds.add(event.id)
            fetchedEvents.push(event)
          }

          if (!hasMore) break
          const nextBefore = timelinePageNextBefore(page)
          if (nextBefore == null || nextBefore >= cursor) {
            hasMore = false
            break
          }
          cursor = nextBefore
        }

        const currentWindow = get().historyWindow
        if (pagingEpoch !== historyPagingEpoch) return 0
        if (matchingWindow && (
          !currentWindow
          || currentWindow.profileGeneration !== scope.generation
          || currentWindow.sessionId !== sessionId
          || currentWindow.beforeCursor !== initialBefore
        )) return 0
        if (!matchingWindow && currentWindow) return 0

        const baseSnapshot = currentWindow?.snapshot ?? initialSnapshot
        const detachedHistory = Boolean(currentWindow?.detached ?? matchingWindow?.detached)
        const currentLiveSnapshot = get().snapshots[sessionId]
        const collected = historicalTimelineEvents(fetchedEvents, baseSnapshot.events)
          .sort((left, right) => left.seq - right.seq)
        const baseEvents = detachedHistory
          ? baseSnapshot.events
          : mergeEvents(baseSnapshot.events, currentLiveSnapshot?.events ?? [])
        const merged = boundHistoricalTimelineEvents(mergeEvents(collected, baseEvents))
        const retainedIds = new Set(merged.map(event => event.id))
        const retainedCollected = collected.filter(event => retainedIds.has(event.id))
        // The history window deliberately retains its newest edge. Once its
        // memory budget rejects any newly fetched older event, stop paging so
        // advancing the cursor cannot create an invisible gap.
        const retainedWholePage = retainedCollected.length === collected.length
        hasMore = hasMore && retainedWholePage
        const currentSession = get().sessions.find(value => value.id === sessionId)
          ?? get().snapshots[sessionId]?.session
          ?? latestSession
        const reconciledSession = sessionMutations.reconcileIncoming(currentSession, latestSession, sessionRead)
        const nextSnapshot: Snapshot = {
          ...baseSnapshot,
          session: reconciledSession,
          events: merged,
          queuedTurns: latestQueuedTurns,
          files: mergeFiles(
            mergeFiles(baseSnapshot.files, detachedHistory ? [] : currentLiveSnapshot?.files ?? []),
            filesFromEvents(retainedCollected),
          ),
          hasMore,
          total: latestTotal,
          latestSeq: Math.max(
            latestSeq,
            detachedHistory ? 0 : currentLiveSnapshot?.latestSeq ?? 0,
            merged.at(-1)?.seq ?? 0,
          ),
          nextBefore: hasMore ? cursor : null,
          semanticPaging,
          cachedAt: Date.now(),
        }
        if (!currentWindow && !projectPresentableHistory(collected, filesFromEvents(collected), reconciledSession.backend)) {
          return 0
        }
        set({
          historyWindow: {
            ...(currentWindow ?? matchingWindow ?? {}),
            profileGeneration: scope.generation,
            sessionId,
            beforeCursor: cursor,
            snapshot: nextSnapshot,
          },
        })
        return retainedCollected.length
      } catch (error) {
        if (
          pagingEpoch === historyPagingEpoch
          && epoch === selectionEpoch
          && get().selectedSessionId === sessionId
          && !isStaleConnectionError(error, scope)
        ) set({ error: errorMessage(error) })
        return 0
      } finally {
        olderPageInFlight.delete(requestKey)
        if (connectionIsCurrent(scope) && epoch === selectionEpoch) {
          set(state => {
            const loadingOlder = { ...state.loadingOlder }
            delete loadingOlder[sessionId]
            return { loadingOlder }
          })
        }
      }
    })()
    olderPageInFlight.set(requestKey, operation)
    return operation
  },

  async seekTimelineResult(result, expectedGeneration) {
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return false
    if (!Number.isFinite(result.seq) || !result.session_id || !result.event_id) return false
    // This starts before cross-chat selection, while historyPagingEpoch must be
    // allowed to change as selectSession establishes the target chat.
    const seekIntent = ++timelineSeekIntentEpoch

    try {
      if (get().selectedSessionId !== result.session_id) {
        await get().selectSession(result.session_id, expectedGeneration)
        if (seekIntent !== timelineSeekIntentEpoch || get().selectedSessionId !== result.session_id) return false
      }
    } catch (error) {
      if (
        seekIntent === timelineSeekIntentEpoch
        && (expectedGeneration === undefined || expectedGeneration === get().profileGeneration)
      ) {
        set({ error: errorMessage(error) })
      }
      return false
    }

    if (seekIntent !== timelineSeekIntentEpoch) return false
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    const epoch = selectionEpoch
    const seekRevision = ++historyPagingEpoch
    const semantic = supportsSemanticTimelinePaging(get().health, scope.client)
    const sessionRead = sessionMutations.captureRead()

    try {
      const [older, newer] = await Promise.all([
        timelineSeekPage(scope, result.session_id, {
          before: result.seq,
          limit: HISTORY_SEEK_SIDE_LIMIT,
          tail: true,
        }, semantic),
        timelineSeekPage(scope, result.session_id, {
          after: Math.max(0, result.seq - 1),
          limit: HISTORY_SEEK_SIDE_LIMIT,
          tail: false,
        }, semantic),
      ])
      if (
        !connectionIsCurrent(scope)
        || seekIntent !== timelineSeekIntentEpoch
        || epoch !== selectionEpoch
        || seekRevision !== historyPagingEpoch
        || get().selectedSessionId !== result.session_id
      ) return false

      const events = boundHistoricalTimelineEvents(
        mergeEvents(older.events, newer.events)
          .filter(event => event.session_id === result.session_id && Number.isFinite(event.seq))
          .map(sanitizeTimelineEvent),
      )
      const files = mergeFiles([], filesFromEvents(events))
      // The same backend as the timeline that will show this window, or a hit that it shows is refused here.
      const projected = projectPresentableHistory(events, files, (newer.session ?? older.session).backend)
      // Search returns the newest copy of a run's final answer, so a hit can be
      // its turn_finished. The timeline drops a turn_finished whose result_text
      // repeats an assistant_text (appendAssistant), so open that assistant_text.
      // A turn_finished matched by its message (an import's end) keeps no row.
      let target = { eventId: result.event_id, seq: result.seq }
      const hit = events.find(event => event.id === result.event_id)
      if (projected && hit?.type === 'turn_finished' && hit.result_text?.trim() && !timelineTargetIsRepresented(projected, target)) {
        const repeated = hit.result_text.replace(/\s+/g, ' ').trim()
        const answer = [...events].reverse().find(event =>
          event.type === 'assistant_text'
          && event.run_id === hit.run_id
          && event.seq < hit.seq
          && event.text?.replace(/\s+/g, ' ').trim() === repeated,
        )
        if (answer) target = { eventId: answer.id, seq: answer.seq }
      }
      if (!projected || !timelineTargetIsRepresented(projected, target)) {
        set({ error: 'The matching message is no longer available in this chat.' })
        return false
      }

      const nextBefore = timelinePageNextBefore(older)
        ?? older.events[0]?.seq
        ?? events[0]?.seq
        ?? result.seq
      const incomingSession = newer.session ?? older.session
      const currentSession = get().sessions.find(value => value.id === result.session_id)
        ?? get().snapshots[result.session_id]?.session
        ?? incomingSession
      const reconciledSession = sessionMutations.reconcileIncoming(currentSession, incomingSession, sessionRead)
      const snapshot: Snapshot = {
        cacheVersion: SNAPSHOT_CACHE_VERSION,
        session: reconciledSession,
        events,
        queuedTurns: newer.queued_turns.length ? newer.queued_turns : older.queued_turns,
        files,
        filesTotal: files.length,
        hasMore: older.has_more,
        historyRevision: incomingSession.history_revision ?? null,
        total: Math.max(older.total ?? 0, newer.total ?? 0) || null,
        latestSeq: Math.max(
          older.latest_seq ?? 0,
          newer.latest_seq ?? 0,
          eventsEndSeq(events),
        ),
        nextBefore: older.has_more ? nextBefore : null,
        semanticPaging: older.semantic_paging === true && newer.semantic_paging === true,
        cachedAt: Date.now(),
      }
      set({
        historyWindow: {
          profileGeneration: scope.generation,
          sessionId: result.session_id,
          beforeCursor: nextBefore,
          snapshot,
          detached: true,
          anchorEventId: target.eventId,
          anchorSeq: target.seq,
          anchorRevision: seekRevision,
        },
      })
      return true
    } catch (error) {
      if (
        connectionIsCurrent(scope)
        && seekIntent === timelineSeekIntentEpoch
        && epoch === selectionEpoch
        && seekRevision === historyPagingEpoch
        && get().selectedSessionId === result.session_id
      ) set({ error: errorMessage(error) })
      return false
    }
  },

  cancelTimelineSeek() {
    // Invalidate an in-flight result without discarding the history window
    // already on screen. Search dismissal must not publish a late response.
    timelineSeekIntentEpoch += 1
    historyPagingEpoch += 1
  },

  exitHistory() {
    timelineSeekIntentEpoch += 1
    historyPagingEpoch += 1
    set({ historyWindow: null })
  },

  refreshFiles(sessionId = get().selectedSessionId ?? undefined, append = false, expectedGeneration) {
    if (!sessionId || NativeAppState.currentState !== 'active') return Promise.resolve()
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return Promise.resolve()
    const namespace = scope.namespace
    const requestKey = `${scope.generation}:${namespace}:${sessionId}`
    const existingRequest = filePageInFlight.get(requestKey)
    if (existingRequest) return existingRequest

    const snapshot = get().snapshots[sessionId]
    if (!snapshot) return Promise.resolve()
    const paging = get().filePaging[sessionId]
    if (append && paging?.hasMore === false) return Promise.resolve()
    const offset = append ? paging?.nextOffset ?? snapshot.files.length : 0

    set(state => ({
      filePaging: {
        ...state.filePaging,
        [sessionId]: {
          loading: true,
          hasMore: state.filePaging[sessionId]?.hasMore ?? true,
          nextOffset: offset,
          error: null,
          retryAppend: append,
        },
      },
    }))

    const operation = Promise.resolve().then(async () => {
      try {
        const page = await scope.client.files(sessionId, offset, 60)
        if (
          NativeAppState.currentState !== 'active'
          || !connectionIsCurrent(scope)
          || scope.namespace !== namespace
        ) return
        if (page.offset !== offset) throw new Error('The server returned an unexpected file page. Retry loading the files.')
        if (page.has_more && page.files.length === 0) throw new Error('The server returned an empty file page before the end. Retry loading the files.')
        const safeFiles = page.files.map(file => sanitizeTimelineFile(file) ?? file)
        const nextOffset = offset + page.files.length
        set(state => {
          const current = state.snapshots[sessionId]
          if (!current) return {
            filePaging: {
              ...state.filePaging,
              [sessionId]: {
                loading: false,
                hasMore: false,
                nextOffset,
                error: 'This chat is no longer available.',
                retryAppend: false,
              },
            },
          }
          const files = mergeFiles(append ? current.files : mergeFiles(filesFromEvents(current.events), current.files), safeFiles)
          const next = {
            ...current,
            // Keep files selected locally while a concurrent metadata refresh is
            // resolving; otherwise its older response can erase a just-uploaded
            // preview before the turn is sent.
            files,
            filesTotal: Math.max(page.total, files.length),
          }
          return {
            snapshots: snapshotMapWith(state.snapshots, sessionId, next),
            filePaging: {
              ...state.filePaging,
              [sessionId]: {
                loading: false,
                hasMore: page.has_more,
                nextOffset,
                error: null,
                retryAppend: page.has_more,
              },
            },
          }
        })
      } catch (error) {
        if (!connectionIsCurrent(scope) || scope.namespace !== namespace) return
        set(state => {
          const current = state.filePaging[sessionId]
          return {
            filePaging: {
              ...state.filePaging,
              [sessionId]: {
                loading: false,
                hasMore: current?.hasMore ?? true,
                nextOffset: offset,
                error: errorMessage(error),
                retryAppend: append,
              },
            },
          }
        })
      }
    }).finally(() => {
      if (filePageInFlight.get(requestKey) === operation) filePageInFlight.delete(requestKey)
      if (!connectionIsCurrent(scope) || scope.namespace !== namespace) return
      set(state => {
        const current = state.filePaging[sessionId]
        if (!current?.loading) return state
        return { filePaging: { ...state.filePaging, [sessionId]: { ...current, loading: false } } }
      })
    })
    filePageInFlight.set(requestKey, operation)
    return operation
  },

  async refreshTimelineIndex(sessionId = get().selectedSessionId ?? undefined) {
    if (!sessionId) return
    const scope = captureConnection()
    try {
      const index = await scope.client.timelineIndex(sessionId)
      if (!connectionIsCurrent(scope)) return
      set(state => ({ timelineIndex: { ...state.timelineIndex, [sessionId]: index } }))
    } catch { /* navigator is optional */ }
  },

  async loadRunTrace(sessionId, runId, anchorSeq, afterSeq = 0, limit = 160, expectedGeneration) {
    const scope = captureValidatedConnection(get, expectedGeneration)
    const epoch = selectionEpoch
    if (get().selectedSessionId !== sessionId) {
      throw new Error('This trace belongs to a chat that is no longer selected.')
    }
    try {
      const page = await scope.client.runTrace(sessionId, runId, anchorSeq, afterSeq, limit)
      if (
        !connectionIsCurrent(scope)
        || epoch !== selectionEpoch
        || get().selectedSessionId !== sessionId
      ) {
        throw new AgentServerClientUnvalidatedError()
      }
      return {
        ...page,
        events: page.events.map(sanitizeTimelineEvent),
      }
    } catch (error) {
      if (
        !connectionIsCurrent(scope)
        || epoch !== selectionEpoch
        || get().selectedSessionId !== sessionId
      ) {
        throw error
      }
      if (error instanceof ServerError && error.status === 404) {
        return {
          events: [],
          has_more: false,
          next_after: null,
        }
      }
      throw error
    }
  },

  async loadBlobText(sha256, expectedGeneration) {
    const scope = captureValidatedConnection(get, expectedGeneration)
    const result = await scope.client.blobText(sha256)
    if (!connectionIsCurrent(scope)) {
      throw new AgentServerClientUnvalidatedError()
    }
    return result
  },

  async loadJobRuns(sessionId, jobId, beforeSeq = null, limit = 20, expectedGeneration) {
    const scope = captureValidatedConnection(get, expectedGeneration)
    try {
      const page = await scope.client.jobRuns(sessionId, jobId, beforeSeq, limit)
      if (!connectionIsCurrent(scope)) throw new AgentServerClientUnvalidatedError()
      return {
        ...page,
        runs: page.runs.map(sanitizeTimelineEvent),
      }
    } catch (error) {
      if (!connectionIsCurrent(scope)) throw error
      if (error instanceof ServerError && error.status === 404) {
        return {
          runs: [],
          total: 0,
          has_more: false,
          next_before: null,
          supported: false,
        }
      }
      throw error
    }
  },

  setDraft(text) {
    if (captureConnection().namespaceAdopting) return
    const id = get().selectedSessionId
    if (id) {
      set(state => ({ drafts: { ...state.drafts, [id]: text } }))
      scheduleCurrentWorkspaceSave(get)
    }
  },
  setSessionDraft(sessionId, text, expectedGeneration) {
    if (captureConnection().namespaceAdopting) return
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return
    set(state => ({ drafts: { ...state.drafts, [sessionId]: text } }))
    scheduleCurrentWorkspaceSave(get)
  },
  setChatReferencesForSession(sessionId, references, expectedGeneration) {
    if (captureConnection().namespaceAdopting) return
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return
    set(state => ({
      chatReferencesBySession: {
        ...state.chatReferencesBySession,
        [sessionId]: references.map(reference => ({ ...reference })),
      },
    }))
    scheduleCurrentWorkspaceSave(get)
  },

  setTeamReferencesForSession(sessionId, references, expectedGeneration) {
    if (captureConnection().namespaceAdopting) return
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return
    set(state => ({ teamReferencesBySession: { ...state.teamReferencesBySession, [sessionId]: references.map(reference => ({ ...reference })) } }))
    scheduleCurrentWorkspaceSave(get)
  },

  async refreshSubagents(sessionId) {
    const inFlight = subagentsRefreshInFlight.get(sessionId)
    if (inFlight) return inFlight
    const scope = captureConnection()
    if (!get().connected || get().workspaceAdopting) return
    const fetchToken = nextSubagentFetchToken(sessionId)
    const startingHistoryRevision = get().snapshots[sessionId]?.historyRevision ?? 0
    let promise: Promise<void> | null = null
    promise = (async () => {
      try {
        const snapshot = await scope.client.subagents(sessionId)
        if (!connectionIsCurrent(scope)) return
        if (subagentFetchLatestToken.get(sessionId) !== fetchToken) return
        // An unchanged snapshot (a 304) adds nothing newer: no store write, so no subscriber runs.
        set(state => {
          if (subagentFetchLatestToken.get(sessionId) !== fetchToken) return state
          if (!state.sessions.some(value => value.id === sessionId)) return state
          const currentSnap = state.snapshots[sessionId]
          if (!currentSnap || (currentSnap.historyRevision ?? 0) !== startingHistoryRevision) {
            return state
          }
          const subagentsBySession = withSubagentStates(state.subagentsBySession, sessionId, snapshot.subagents)
          const nextMeta = subagentSnapshotMeta(snapshot)
          const prevMeta = state.subagentSnapshotMetaBySession[sessionId]
          const metaUnchanged = Boolean(
            prevMeta
            && prevMeta.complete === nextMeta.complete
            && prevMeta.truncatedFloorSeq === nextMeta.truncatedFloorSeq,
          )
          if (subagentsBySession === state.subagentsBySession && metaUnchanged) return state
          return {
            ...(subagentsBySession === state.subagentsBySession ? {} : { subagentsBySession }),
            ...(metaUnchanged ? {} : {
              subagentSnapshotMetaBySession: {
                ...state.subagentSnapshotMetaBySession,
                [sessionId]: nextMeta,
              },
            }),
          }
        })
      } catch {
        // Advisory rows: the last known state stays on screen and the next poll or turn end retries.
      } finally {
        if (subagentsRefreshInFlight.get(sessionId) === promise) subagentsRefreshInFlight.delete(sessionId)
      }
    })()
    subagentsRefreshInFlight.set(sessionId, promise)
    return promise
  },

  async refreshAgentRoutes(sessionId, expectedGeneration) {
    if (get().workspaceAdopting) return null
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return null
    const available = () => agentCrossChatRoutesAvailable(get().health)
      && get().sessions.some(session => session.id === sessionId && !session.archived)
    if (!available()) {
      agentRouteRefreshTokens.delete(sessionId)
      set(state => {
        const agentRoutesBySession = { ...state.agentRoutesBySession }
        const agentRouteErrorsBySession = { ...state.agentRouteErrorsBySession }
        const agentRouteLoadingSessionIds = new Set(state.agentRouteLoadingSessionIds)
        delete agentRoutesBySession[sessionId]
        delete agentRouteErrorsBySession[sessionId]
        agentRouteLoadingSessionIds.delete(sessionId)
        return { agentRoutesBySession, agentRouteErrorsBySession, agentRouteLoadingSessionIds }
      })
      return null
    }
    let scope: ConnectionScope
    try { scope = captureValidatedConnection(get, expectedGeneration) } catch { return null }
    const guard = captureAgentRouteGuard(scope, get)
    const token = Symbol()
    agentRouteRefreshTokens.set(sessionId, token)
    const current = () => guard() && available() && agentRouteRefreshTokens.get(sessionId) === token
    set(state => ({
      agentRouteLoadingSessionIds: new Set(state.agentRouteLoadingSessionIds).add(sessionId),
      agentRouteErrorsBySession: { ...state.agentRouteErrorsBySession, [sessionId]: null },
    }))
    try {
      const snapshot = await scope.client.agentHandoffRoutes(sessionId)
      if (!current()) return null
      set(state => ({ agentRoutesBySession: { ...state.agentRoutesBySession, [sessionId]: snapshot } }))
      return snapshot
    } catch (error) {
      if (current()) set(state => ({ agentRouteErrorsBySession: { ...state.agentRouteErrorsBySession, [sessionId]: errorMessage(error) } }))
      return null
    } finally {
      if (agentRouteRefreshTokens.get(sessionId) === token) {
        agentRouteRefreshTokens.delete(sessionId)
        if (connectionIsCurrent(scope)) set(state => {
          const agentRouteLoadingSessionIds = new Set(state.agentRouteLoadingSessionIds)
          agentRouteLoadingSessionIds.delete(sessionId)
          return { agentRouteLoadingSessionIds }
        })
      }
    }
  },

  async revokeAgentRoute(sessionId, routeId, expectedRevision, expectedGeneration) {
    if (get().workspaceAdopting) return false
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope || !agentCrossChatRoutesAvailable(get().health)) return false
    const key = `${sessionId}:${routeId}`
    if (get().revokingAgentRouteIds.has(key)) return false
    const route = get().agentRoutesBySession[sessionId]?.routes.find(value => value.route_id === routeId)
    if (!route || !expectedRevision.trim() || route.revision !== expectedRevision) {
      await get().refreshAgentRoutes(sessionId, expectedGeneration)
      return false
    }
    const guard = captureAgentRouteGuard(scope, get)
    const token = Symbol()
    agentRouteMutationTokens.set(key, token)
    const current = () => guard() && agentCrossChatRoutesAvailable(get().health) && agentRouteMutationTokens.get(key) === token
    set(state => ({
      revokingAgentRouteIds: new Set(state.revokingAgentRouteIds).add(key),
      agentRouteErrorsBySession: { ...state.agentRouteErrorsBySession, [sessionId]: null },
    }))
    try {
      const result = await scope.client.deleteAgentHandoffRoute(sessionId, routeId, expectedRevision)
      if (!current()) return false
      if (result.ok !== true || result.route_id !== routeId) throw new Error('The server did not confirm this grant removal. Refresh and try again.')
      const snapshot = await get().refreshAgentRoutes(sessionId, expectedGeneration)
      if (current() && snapshot?.routes.some(value => value.route_id === routeId)) {
        throw new Error('The current server grant is still present. Review the refreshed grant before revoking again.')
      }
      return current() && snapshot !== null && !snapshot.routes.some(value => value.route_id === routeId)
    } catch (error) {
      if (!current()) return false
      if (error instanceof ServerError && isAgentRouteRevisionConflict(error)) {
        await get().refreshAgentRoutes(sessionId, expectedGeneration)
        if (current()) set(state => ({ agentRouteErrorsBySession: {
          ...state.agentRouteErrorsBySession,
          [sessionId]: 'This grant changed on the server. The current grant was refreshed; review it before revoking again.',
        } }))
      } else set(state => ({ agentRouteErrorsBySession: { ...state.agentRouteErrorsBySession, [sessionId]: errorMessage(error) } }))
      return false
    } finally {
      if (agentRouteMutationTokens.get(key) === token) {
        agentRouteMutationTokens.delete(key)
        if (connectionIsCurrent(scope)) set(state => {
          const revokingAgentRouteIds = new Set(state.revokingAgentRouteIds)
          revokingAgentRouteIds.delete(key)
          return { revokingAgentRouteIds }
        })
      }
    }
  },

  beginTurnAdmission(sessionId) {
    const current = get()
    if (
      current.switchingProfileId
      || current.workspaceAdopting
      || current.turnAdmissionTokens[sessionId]
      || current.sendingSessionIds.has(sessionId)
    ) return null
    const token = `${current.activeProfileId ?? 'local'}:${current.profileGeneration}:${++turnAdmissionCounter}`
    let admitted = false
    set(state => {
      if (
        state.switchingProfileId
        || state.workspaceAdopting
        || state.turnAdmissionTokens[sessionId]
        || state.sendingSessionIds.has(sessionId)
      ) return state
      admitted = true
      return { turnAdmissionTokens: { ...state.turnAdmissionTokens, [sessionId]: token } }
    })
    return admitted ? token : null
  },

  endTurnAdmission(sessionId, token) {
    set(state => {
      if (state.turnAdmissionTokens[sessionId] !== token) return state
      const turnAdmissionTokens = { ...state.turnAdmissionTokens }
      delete turnAdmissionTokens[sessionId]
      return { turnAdmissionTokens }
    })
  },

  async sendPrompt(steer = false, expectedGeneration, expectedSessionId, options) {
    if (activeConnectionMutationDepth > 0) {
      set({ error: SERVER_MUTATION_IN_FLIGHT_SEND_MESSAGE })
      return false
    }
    const sessionId = expectedSessionId ?? get().selectedSessionId
    if (!sessionId) return false
    if (!options?.allowBackgroundSession && get().selectedSessionId !== sessionId) return false
    const consumeComposer = options?.consumeComposer !== false
    const hasAdmissionSnapshot = options?.admittedDraft !== undefined && options?.admittedFiles !== undefined
    if (consumeComposer && !hasAdmissionSnapshot && (get().uploadPending[sessionId]?.length ?? 0) > 0) return false
    if (consumeComposer && !hasAdmissionSnapshot && (get().uploadFailed[sessionId]?.length ?? 0) > 0) return false
    const originalDraft = options?.admittedDraft ?? get().drafts[sessionId] ?? ''
    const prompt = (options?.promptOverride ?? originalDraft).trim()
    const files = consumeComposer ? options?.admittedFiles ?? get().uploads[sessionId] ?? [] : []
    if (!prompt && !files.length) return false
    const session = get().sessions.find(value => value.id === sessionId)
    if (!session || (options?.allowBackgroundSession && session.archived)) return false
    const runtime = sessionRuntimeCatalog(session, get().runtime)
    const selectionError = runtimeSelectionError(get().health, runtime, session.backend, session.model)
    if (selectionError) {
      set({ error: selectionError })
      return false
    }
    if (
      session.backend === 'gemini'
      && geminiBackendSupported(get().health)
      && !get().runtime?.backends.gemini?.models?.some(option => option.value)
    ) {
      void get().refreshRuntime()
    }
    const rawPrompt = options?.promptOverride ?? originalDraft
    const leadingWhitespace = rawPrompt.length - rawPrompt.trimStart().length
    const rawReferences = options?.chatReferences ?? (consumeComposer
      ? get().chatReferencesBySession[sessionId] ?? []
      : [])
    // The composer paired cross-server chips through the hub before this call. A server
    // that takes them gets the chip; an older one rejects their kind, so the turn carries
    // their text only. They stay in rawReferences, which must equal the composer's to
    // consume or restore it.
    const crossServerAccepted = crossServerChatReferencesAccepted(get().health)
    const requestedReferences = rawReferences.filter(reference => crossServerAccepted || reference.target_kind !== 'cross_server').map(reference => ({
      ...reference,
      source_text_start: reference.source_text_start - leadingWhitespace,
      source_text_end: reference.source_text_end - leadingWhitespace,
    }))
    const chatReferences = validChatReferences(prompt, requestedReferences, sessionId)
    const rawTeamReferences = consumeComposer ? options?.teamReferences ?? get().teamReferencesBySession[sessionId] ?? [] : []
    const requestedTeamReferences = rawTeamReferences.map(reference => ({
      ...reference,
      source_text_start: reference.source_text_start - leadingWhitespace,
      source_text_end: reference.source_text_end - leadingWhitespace,
    }))
    const teamReferences = validTeamReferences(prompt, requestedTeamReferences, chatReferences)
    if (teamReferences.length !== requestedTeamReferences.length) {
      set({ error: 'A Team Network reference was edited or is no longer valid. Remove it and select the recipient again.' })
      return false
    }
    if (teamReferences.length && !teamMessagesAvailable(get().health)) {
      set({ error: 'Connect the active server to a Team Network that supports @@ messages, or remove the recipient reference.' })
      return false
    }
    if (chatReferences.length !== requestedReferences.length) {
      set({ error: 'A chat reference was edited or is no longer valid. Remove it and select the chat again.' })
      return false
    }
    const capacityError = agentRouteCapacityError(get().agentRoutesBySession[sessionId], chatReferences)
    if (capacityError) { set({ error: capacityError }); return false }
    if ([...get().revokingAgentRouteIds].some(key => key.startsWith(`${sessionId}:`))) {
      set({ error: 'Wait for the current route removal before sending.' })
      return false
    }
    if (chatReferences.length && !routeHintMentionsAvailable(get().health)) {
      set({ error: 'Inline @Chat routes require the complete v7 default-deny contract. Update AgentsServer and select the chat again.' })
      return false
    }
    if (chatReferences.length) {
      const state = get()
      const targetBackends = supportedCrossChatTargetBackends(state.health)
      const unsupported = chatReferences.some(reference => {
        // The composer paired it through the hub; its chat is on another server.
        if (reference.target_kind === 'cross_server') return false
        const target = state.sessions.find(candidate => candidate.id === reference.session_id)
        return !localChatReferenceContractSupported(state.health, reference)
          || !target
          || target.archived
          || !targetBackends.includes(target.backend)
          || (reference.action === 'request_reply' && (!session || !targetBackends.includes(session.backend)))
      })
      if (unsupported) {
        set({ error: 'This cross-chat action is not supported by the active server or one of the selected chats. Change or remove it and try again.' })
        return false
      }
    }
    const clientCapabilities = interactiveClientCapabilities(session, get().health)
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    if (teamReferences.some(reference => reference.recipient_kind !== 'server')) {
      const guard = captureAgentRouteGuard(scope, get)
      try {
        await requireTeamReferenceSupport(scope.client, get().health!, teamReferences,
          () => guard() && teamReferences.every(reference => teamReferenceContractSupported(get().health, reference)))
        if (!guard()) return false
      } catch (error) {
        if (guard()) set({ error: errorMessage(error) })
        return false
      }
    }
    if ([...get().revokingAgentRouteIds].some(key => key.startsWith(`${sessionId}:`))) return false
    const inFlightKey = `${scope.generation}:${sessionId}`
    if (sendPromptInFlight.has(inFlightKey)) return false
    const admissionToken = options?.admissionToken ?? get().beginTurnAdmission(sessionId)
    if (!admissionToken || get().turnAdmissionTokens[sessionId] !== admissionToken) return false
    sendPromptInFlight.add(inFlightKey)
    // Sending returns the selected chat to its live edge. Invalidate even a
    // first older-page request that has not published a history window yet.
    if (get().selectedSessionId === sessionId) historyPagingEpoch += 1
    let consumedDraft = false
    set(state => {
      const sendingSessionIds = new Set(state.sendingSessionIds)
      sendingSessionIds.add(sessionId)
      let drafts = state.drafts
      if (
        consumeComposer
        && state.drafts[sessionId] === originalDraft
        && chatReferencesEqual(state.chatReferencesBySession[sessionId] ?? [], rawReferences)
        && teamReferencesEqual(state.teamReferencesBySession[sessionId] ?? [], rawTeamReferences)
      ) {
        consumedDraft = true
        drafts = { ...state.drafts, [sessionId]: '' }
      }
      return {
        sendingSessionIds,
        drafts,
        chatReferencesBySession: consumedDraft
          ? { ...state.chatReferencesBySession, [sessionId]: [] }
          : state.chatReferencesBySession,
        teamReferencesBySession: consumedDraft
          ? { ...state.teamReferencesBySession, [sessionId]: [] }
          : state.teamReferencesBySession,
        historyWindow: state.historyWindow?.sessionId === sessionId ? null : state.historyWindow,
      }
    })
    if (consumedDraft) void saveCurrentWorkspace(get)
    const queuedBeforeSend = new Set((get().snapshots[sessionId]?.queuedTurns ?? []).map(turn => turn.queued_id))
    const sessionRead = sessionMutations.captureRead()
    const fileIds = files.map(file => file.id)
    const unconfirmedKey = `${scope.profileId}:${sessionId}`
    const unconfirmed = unconfirmedTurnRequests.get(unconfirmedKey)
    const clientRequestId = unconfirmed?.prompt === prompt && unconfirmed.fileIds === fileIds.join('\n') ? unconfirmed.clientRequestId : newIdempotencyKey()
    try {
      const response = await scope.client.sendTurn(
        sessionId,
        prompt,
        fileIds,
        session.model,
        runtimeCurrentEffort(runtime, session.backend, session.model, session.effort),
        clientCapabilities,
        chatReferences,
        teamReferences,
        options?.skillSelection,
        clientRequestId,
      )
      if (!connectionIsCurrent(scope)) return false
      unconfirmedTurnRequests.delete(unconfirmedKey)
      const stateAfterSend = get()
      if (chatReferences.some(reference => reference.action === 'route' && reference.grant_intent === true)) {
        void get().refreshAgentRoutes(sessionId, expectedGeneration)
      }
      // A receipt the socket overtook, or one for a turn this client already saw stop, is not new
      // activity: it enters the live path only when it is newer than everything observed so far.
      const locallyObservedSeq = Math.max(
        snapshotLatestSeq(stateAfterSend.snapshots[sessionId]),
        stateAfterSend.sessions.find(value => value.id === sessionId)?.latest_event_seq ?? 0,
      )
      const sentFileIds = new Set(files.map(file => file.id))
      const responseReportsRunning = response.session?.running === true
        && (response.session.latest_event_seq ?? 0) >= locallyObservedSeq
      let activeHealed = false
      set(state => {
        const healActive = responseReportsRunning && !state.activeSessionIds.has(sessionId)
        activeHealed = healActive
        return {
          uploads: consumeComposer
            ? {
                ...state.uploads,
                [sessionId]: (state.uploads[sessionId] ?? []).filter(file => !sentFileIds.has(file.id)),
              }
            : state.uploads,
          ...(healActive ? { activeSessionIds: new Set([...state.activeSessionIds, sessionId]) } : {}),
          sessions: state.sessions.map(value => value.id === sessionId
            ? sessionMutations.reconcileIncoming(
                value,
                mergeTurnResponseSession(response.session, value),
                sessionRead,
              )
            : value),
          pendingServerUpdate: pendingServerUpdateMatchesScope(state.pendingServerUpdate, scope)
            ? null
            : state.pendingServerUpdate,
          error: pendingServerUpdateMatchesScope(state.pendingServerUpdate, scope)
            ? null
            : state.error,
        }
      })
      if (activeHealed) activeSessionRevision += 1
      if (consumeComposer) void saveCurrentWorkspace(get)
      if (response.event && response.event.seq > locallyObservedSeq) applyLiveEvent(scope, sanitizeTimelineEvent(response.event), set, get)
      const responseQueued = Boolean(response.queued || response.queued_id || response.event?.type === 'turn_queued')
      options?.onAccepted?.({ queued: responseQueued })
      if (steer && responseQueued) {
        try {
          let queuedId = response.queued_id || response.event?.queued_id || null
          if (!queuedId) {
            const turns = await scope.client.queue(sessionId)
            if (!connectionIsCurrent(scope)) return false
            setSnapshotQueue(scope, sessionId, turns, set, get)
            queuedId = resolveNewQueuedTurn(prompt, queuedBeforeSend, turns)
          }
          if (!queuedId) throw new Error('The message was queued, but its queue ID could not be resolved for steering.')
          const ran = await get().runQueuedNow(sessionId, queuedId, scope.generation)
          if (!ran && connectionIsCurrent(scope) && get().selectedSessionId === sessionId) void get().syncSelectedSession('recovery')
        } catch (error) {
          if (!connectionIsCurrent(scope)) return false
          set({ error: errorMessage(error) })
        }
      }
      if (get().selectedSessionId === sessionId) void get().syncSelectedSession('recovery')
      return true
    } catch (error) {
      if (connectionIsCurrent(scope)) unconfirmedTurnRequests.set(unconfirmedKey, { clientRequestId, prompt, fileIds: fileIds.join('\n') })
      if (consumeComposer && consumedDraft && connectionIsCurrent(scope)) {
        set(state => {
          const currentDraft = state.drafts[sessionId] ?? ''
          const currentReferences = state.chatReferencesBySession[sessionId] ?? []
          const restored = restoreFailedChatComposer(
            originalDraft,
            rawReferences,
            currentDraft,
            currentReferences,
            sessionId,
          )
          return {
            drafts: { ...state.drafts, [sessionId]: restored.text },
            chatReferencesBySession: {
              ...state.chatReferencesBySession,
              [sessionId]: restored.references,
            },
            teamReferencesBySession: {
              ...state.teamReferencesBySession,
              [sessionId]: restoreFailedTeamReferences(originalDraft, rawTeamReferences, currentDraft, state.teamReferencesBySession[sessionId] ?? [], restored.text),
            },
          }
        })
        void saveCurrentWorkspace(get)
      }
      if (isStaleConnectionError(error, scope)) return false
      const updatePending = serverUpdatePendingError(error)
      set(state => ({
        error: errorMessage(error),
        pendingServerUpdate: updatePending
          ? serverUpdateNotice(scope, state.health)
          : pendingServerUpdateMatchesScope(state.pendingServerUpdate, scope)
            ? null
            : state.pendingServerUpdate,
      }))
      return false
    } finally {
      sendPromptInFlight.delete(inFlightKey)
      get().endTurnAdmission(sessionId, admissionToken)
      if (connectionIsCurrent(scope)) {
        set(state => {
          const sendingSessionIds = new Set(state.sendingSessionIds)
          sendingSessionIds.delete(sessionId)
          return { sendingSessionIds }
        })
      }
    }
  },

  async stopTurn(expectedGeneration, expectedSessionId) {
    const id = expectedSessionId ?? get().selectedSessionId
    if (!id) return
    if (get().selectedSessionId !== id) return
    await get().stopSessionTurn(id, expectedGeneration)
  },

  async stopSessionTurn(sessionId, expectedGeneration) {
    const id = sessionId.trim()
    if (!id) return
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return
    const inFlightKey = `${scope.generation}:${id}`
    if (stopTurnInFlight.has(inFlightKey)) return
    stopTurnInFlight.add(inFlightKey)
    set(state => {
      const stoppingSessionIds = new Set(state.stoppingSessionIds)
      stoppingSessionIds.add(id)
      return { stoppingSessionIds, error: null }
    })
    try {
      const result = await scope.client.stopTurn(id)
      if (!connectionIsCurrent(scope)) return
      if (!result.stopped) {
        const message = result.message?.trim()
          || (result.pending || result.deferred
            ? 'Stop is still pending. You can retry.'
            : 'The agent did not stop. You can retry.')
        set({ error: message })
        return
      }
      activeSessionRevision += 1
      set(state => {
        const active = new Set(state.activeSessionIds)
        active.delete(id)
        const health = state.health
          ? {
              ...state.health,
              ...(state.health.active ? { active: state.health.active.filter(sid => sid !== id) } : {}),
              ...(state.health.active_sessions ? { active_sessions: state.health.active_sessions.filter(sid => sid !== id) } : {}),
              ...(state.health.active_runs ? { active_runs: state.health.active_runs.filter(run => run.session_id !== id) } : {}),
            }
          : state.health
        return { activeSessionIds: active, health }
      })
    } catch (error) { if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) }) }
    finally {
      stopTurnInFlight.delete(inFlightKey)
      if (connectionIsCurrent(scope)) {
        set(state => {
          const stoppingSessionIds = new Set(state.stoppingSessionIds)
          stoppingSessionIds.delete(id)
          return { stoppingSessionIds }
        })
      }
    }
  },

  async attachFiles(files, expectedGeneration, expectedSessionId) {
    const id = expectedSessionId ?? get().selectedSessionId
    if (!id || !files.length) return
    if (get().selectedSessionId !== id) return
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return
    const pendingUris = new Set((get().uploadPending[id] ?? []).map(file => file.uri))
    const queuedFiles = files.filter((file, index) => !pendingUris.has(file.uri) && files.findIndex(candidate => candidate.uri === file.uri) === index)
    if (!queuedFiles.length) return
    const queuedUris = new Set(queuedFiles.map(file => file.uri))
    set(state => ({
      uploadPending: { ...state.uploadPending, [id]: [...(state.uploadPending[id] ?? []), ...queuedFiles] },
      uploadFailed: { ...state.uploadFailed, [id]: (state.uploadFailed[id] ?? []).filter(file => !queuedUris.has(file.uri)) },
    }))
    // A queued file must always leave uploadPending, even when the connection or
    // profile goes stale mid-flight. Gating this on connectionIsCurrent stranded
    // the chip on "Uploading…" forever after a reconnect, background/foreground,
    // profile change, revoked validation, or canceled fetch. Clearing is scoped
    // to this session's pending row and is a no-op once a different profile has
    // reset it, so it never resurrects state on the now-active scope.
    const clearPending = (uri: string) => {
      if (!get().uploadPending[id]?.some(value => value.uri === uri)) return
      set(state => ({ uploadPending: { ...state.uploadPending, [id]: (state.uploadPending[id] ?? []).filter(value => value.uri !== uri) } }))
    }
    for (let index = 0; index < queuedFiles.length; index++) {
      const file = queuedFiles[index]
      let abortBatch = false
      try {
        const uploaded = await scope.client.upload(id, file)
        if (!connectionIsCurrent(scope) || !get().sessions.some(session => session.id === id)) {
          // The upload may have reached the server, but this client scope is no
          // longer authoritative, so don't mutate the now-active scope's
          // timeline. The file surfaces on the next server-driven sync.
          abortBatch = true
        } else {
          const safeUpload = sanitizeTimelineFile(uploaded) ?? uploaded
          set(state => {
            const snapshot = state.snapshots[id]
            const alreadyInSnapshot = snapshot?.files.some(value => value.id === safeUpload.id) ?? false
            return {
              uploads: { ...state.uploads, [id]: mergeFiles(state.uploads[id] ?? [], [safeUpload]) },
              uploadFailed: { ...state.uploadFailed, [id]: (state.uploadFailed[id] ?? []).filter(value => value.uri !== file.uri) },
              snapshots: snapshot ? snapshotMapWith(state.snapshots, id, {
                ...snapshot,
                files: mergeFiles(snapshot.files, [safeUpload]),
                filesTotal: alreadyInSnapshot ? snapshot.filesTotal : Math.max(snapshot.filesTotal, snapshot.files.length) + 1,
                cachedAt: Date.now(),
              }) : state.snapshots,
            }
          })
        }
      } catch (error) {
        if (isStaleConnectionError(error, scope)) {
          abortBatch = true
        } else {
          const message = errorMessage(error)
          set(state => ({
            error: message,
            uploadFailed: {
              ...state.uploadFailed,
              [id]: [...(state.uploadFailed[id] ?? []).filter(value => value.uri !== file.uri), { ...file, error: message }],
            },
          }))
        }
      } finally {
        clearPending(file.uri)
      }
      if (abortBatch) {
        // Stop the batch on a stale scope, but never leave the files we won't
        // attempt stuck on "Uploading…".
        for (let rest = index + 1; rest < queuedFiles.length; rest++) clearPending(queuedFiles[rest].uri)
        return
      }
    }
  },
  addExistingUploads(files, expectedGeneration, expectedSessionId) {
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return false
    const id = expectedSessionId ?? get().selectedSessionId
    if (!id || (expectedSessionId && get().selectedSessionId !== expectedSessionId)) return false
    const target = get().sessions.find(session => session.id === id)
    if (!target || target.archived) return false
    const owned = files
      .filter(file => !file.session_id || file.session_id === id)
      .map(file => sanitizeTimelineFile(file) ?? file)
    if (!owned.length) return false
    set(state => {
      const snapshot = state.snapshots[id]
      const mergedSnapshotFiles = snapshot ? mergeFiles(snapshot.files, owned) : []
      return {
        uploads: { ...state.uploads, [id]: mergeFiles(state.uploads[id] ?? [], owned) },
        snapshots: snapshot ? snapshotMapWith(state.snapshots, id, {
          ...snapshot,
          files: mergedSnapshotFiles,
          filesTotal: Math.max(snapshot.filesTotal, mergedSnapshotFiles.length),
          cachedAt: Date.now(),
        }) : state.snapshots,
      }
    })
    return true
  },
  removeUpload(fileId, expectedGeneration, expectedSessionId) {
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return
    const id = expectedSessionId ?? get().selectedSessionId
    if (expectedSessionId && get().selectedSessionId !== expectedSessionId) return
    if (id) set(state => ({ uploads: { ...state.uploads, [id]: (state.uploads[id] ?? []).filter(value => value.id !== fileId) } }))
  },
  removeFailedUpload(fileUri, expectedGeneration, expectedSessionId) {
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return
    const id = expectedSessionId ?? get().selectedSessionId
    if (expectedSessionId && get().selectedSessionId !== expectedSessionId) return
    if (id) set(state => ({ uploadFailed: { ...state.uploadFailed, [id]: (state.uploadFailed[id] ?? []).filter(value => value.uri !== fileUri) } }))
  },

  async updateSession(sessionId, patch, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    const before = get().sessions.find(value => value.id === sessionId)
    const nextBackend = patch.backend ?? before?.backend
    const nextModel = patch.model !== undefined ? patch.model : before?.model
    if (nextBackend && (patch.backend !== undefined || patch.model !== undefined || (before?.codex_provider === 'custom' && patch.effort !== undefined))) {
      const runtime = sessionRuntimeCatalog(before?.backend === nextBackend ? before : undefined, get().runtime)
      const selectionError = runtimeSelectionError(get().health, runtime, nextBackend, nextModel)
      if (selectionError) {
        set({ error: selectionError })
        return false
      }
    }
    if (
      before
      && patch.backend != null
      && patch.backend !== before.backend
      && (
        before.backend_locked === true
        || get().activeSessionIds.has(sessionId)
        || Boolean(get().turnAdmissionTokens[sessionId])
        || get().sendingSessionIds.has(sessionId)
      )
    ) {
      set({ error: before.backend_locked === true
        ? 'This chat backend is fixed because its provider session has already started.'
        : 'Wait for the current message or active turn to finish before changing its backend.' })
      return false
    }
    const mutation = before ? sessionMutations.begin(before, patch) : null
    set(state => ({ sessions: state.sessions.map(value => value.id === sessionId ? { ...value, ...patch } : value) }))
    try {
      const updated = await scope.client.updateSession(sessionId, patch)
      if (!connectionIsCurrent(scope)) {
        if (mutation) sessionMutations.abandon(mutation)
        return false
      }
      set(state => ({ sessions: state.sessions.map(value => {
        if (value.id !== sessionId) return value
        return mutation ? sessionMutations.succeed(value, updated, mutation) : updated
      }) }))
      return true
    } catch (error) {
      if (isStaleConnectionError(error, scope)) {
        if (mutation) sessionMutations.abandon(mutation)
        return false
      }
      if (before) set(state => ({
        sessions: state.sessions.map(value => value.id === sessionId
          ? mutation ? sessionMutations.fail(value, mutation) : before
          : value),
        error: errorMessage(error),
      }))
      return false
    }
  },
  async reloadProvider(sessionId, expectedGeneration) {
    if (get().selectedSessionId !== sessionId) return null
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return null
    const state = get()
    if (
      state.activeSessionIds.has(sessionId)
      || Boolean(state.turnAdmissionTokens[sessionId])
      || state.sendingSessionIds.has(sessionId)
      || state.stoppingSessionIds.has(sessionId)
    ) {
      set({ error: 'Wait for the active turn to finish before reloading this chat agent.' })
      return null
    }
    const inFlightKey = `${scope.generation}:${sessionId}`
    if (providerReloadInFlight.has(inFlightKey)) return null
    providerReloadInFlight.add(inFlightKey)
    set({ error: null })
    const sessionRead = sessionMutations.captureRead()
    try {
      const result = await scope.client.reloadProvider(sessionId)
      if (!connectionIsCurrent(scope) || get().selectedSessionId !== sessionId) return null
      let reconciledSession = result.session
      set(current => {
        const snapshot = current.snapshots[sessionId]
        const existingSession = current.sessions.find(value => value.id === sessionId)
          ?? snapshot?.session
          ?? result.session
        reconciledSession = sessionMutations.reconcileIncoming(existingSession, result.session, sessionRead)
        return {
          sessions: current.sessions.map(value => value.id === sessionId ? reconciledSession : value),
          snapshots: snapshot ? snapshotMapWith(current.snapshots, sessionId, {
            ...snapshot,
            session: reconciledSession,
            cachedAt: Date.now(),
          }) : current.snapshots,
          error: null,
        }
      })
      void get().syncSelectedSession('recovery')
      return { ...result, session: reconciledSession }
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return null
    } finally {
      providerReloadInFlight.delete(inFlightKey)
    }
  },
  async createSession(input, expectedGeneration) {
    const selectionError = runtimeSelectionError(get().health, get().runtime, input.backend, input.model)
    if (selectionError) {
      set({ error: selectionError })
      return false
    }
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    try {
      const membership = sessionMembershipSeq
      const session = await scope.client.createSession(input)
      if (!connectionIsCurrent(scope) || (sessionDeletedAtSeq.get(session.id) ?? 0) > membership) return false
      markSessionMembershipCreated(session.id)
      set(state => ({
        // load-bearing: Rust v2 servers broadcast session_summary before POST /api/sessions
        // finishes (and a concurrent list refresh can land first), so upsert by ID instead
        // of appending a duplicate row.
        sessions: upsertSession(state.sessions, session),
        chatDefaults: {
          backend: input.backend,
          model: input.model ?? '',
          effort: input.effort ?? '',
          folder: input.folder.trim() || 'General',
          cwd: input.cwd.trim(),
        },
      }))
      scheduleCurrentWorkspaceSave(get)
      // Selection publishes synchronously before its first cache/network await,
      // so the phone can open the newly-created chat immediately. Keep the
      // slower initial timeline sync in the background instead of making the
      // Create button appear inert.
      void get().selectSession(session.id, scope.generation).catch(error => {
        if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      })
      return true
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return false
    }
  },
  quickCreateSession(expectedGeneration, preset) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return Promise.resolve(false)
    if (quickCreateSessionInFlight?.scope === scope) return quickCreateSessionInFlight.promise
    const state = get()
    // Capture the open chat's location at the tap, while keeping the user's
    // configured runtime defaults independent of that chat's agent settings.
    const selected = state.sessions.find(session => session.id === state.selectedSessionId
      && !session.archived && !isWelcomeSession(session.id))
    // Folder menu preset: its folder and backend win, and the folder's newest
    // chat supplies the working directory.
    const folderSeed = preset ? newestChatInFolder(state.sessions, preset.folder) : undefined
    const defaultCwd = state.health?.default_cwd?.trim() || ''
    const backend = preset?.backend ?? state.chatDefaults.backend
    let model = state.chatDefaults.model
    let effort = state.chatDefaults.effort
    // The stored model/effort belong to the stored backend.
    if (backend !== state.chatDefaults.backend || runtimeSelectionError(state.health, state.runtime, backend, model || null)) {
      model = ''
      effort = ''
    }
    const operation = get().createSession({
      title: 'New chat',
      folder: preset?.folder ?? (selected ? selected.folder?.trim() || 'General' : state.chatDefaults.folder.trim() || 'General'),
      cwd: folderSeed?.cwd?.trim() || (selected ? selected.cwd?.trim() || defaultCwd : state.chatDefaults.cwd.trim() || defaultCwd),
      backend,
      model,
      effort,
    }, scope.generation).finally(() => {
      if (quickCreateSessionInFlight?.promise === operation) quickCreateSessionInFlight = null
    })
    quickCreateSessionInFlight = { scope, promise: operation }
    return operation
  },
  setChatDefaults(patch) {
    set(state => ({ chatDefaults: { ...state.chatDefaults, ...patch } }))
    scheduleCurrentWorkspaceSave(get)
  },
  async forkSession(sessionId, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return
    const state = get()
    const inFlightKey = `${scope.generation}:${sessionId}`
    if (state.activeSessionIds.has(sessionId) || state.stoppingSessionIds.has(sessionId)) {
      set({ error: 'Wait for the active turn to finish before forking this chat.' })
      return
    }
    if (state.turnAdmissionTokens[sessionId] || state.sendingSessionIds.has(sessionId) || queuedRunInFlight.has(inFlightKey)) {
      set({ error: 'Wait for the message to be accepted before forking this chat.' })
      return
    }
    if (forkSessionInFlight.has(inFlightKey)) return
    forkSessionInFlight.add(inFlightKey)
    try {
      const read = sessionMutations.captureRead()
      const membership = sessionMembershipSeq
      const response = await scope.client.forkSession(sessionId)
      if (!connectionIsCurrent(scope) || (sessionDeletedAtSeq.get(response.session.id) ?? 0) > membership) return
      markSessionMembershipCreated(response.session.id)
      set(state => {
        const sessions = response.sessions
          ? mergeSessionState(response.sessions, state.sessions, read, membership)
          : state.sessions
        // The HTTP result includes provider settings omitted by an earlier summary.
        return { sessions: upsertSession(sessions, response.session, response.sessions ? undefined : sessionId) }
      })
      await get().selectSession(response.session.id, scope.generation)
    } catch (error) { if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) }) }
    finally { forkSessionInFlight.delete(inFlightKey) }
  },
  beginEditingTurn(sessionId, runId, prompt, seq, files, chatReferences, teamReferences) {
    const restoredChatReferences = parseStoredChatReferences(chatReferences ?? [], prompt, sessionId)
    const restoredTeamReferences = validTeamReferences(prompt, teamReferences ?? [], restoredChatReferences)
    set(state => ({
      editingTurn: {
        ...state.editingTurn,
        [sessionId]: {
          runId,
          seq,
          previousDraft: state.drafts[sessionId] ?? '',
          previousUploads: state.uploads[sessionId] ?? [],
          previousChatReferences: state.chatReferencesBySession[sessionId] ?? [],
          previousTeamReferences: state.teamReferencesBySession[sessionId] ?? [],
        },
      },
      drafts: { ...state.drafts, [sessionId]: prompt },
      // The edited message's attachments return to the composer, so the resend keeps them.
      uploads: { ...state.uploads, [sessionId]: files ?? [] },
      chatReferencesBySession: { ...state.chatReferencesBySession, [sessionId]: restoredChatReferences },
      teamReferencesBySession: { ...state.teamReferencesBySession, [sessionId]: restoredTeamReferences },
    }))
  },
  cancelEditingTurn(sessionId) {
    set(state => {
      if (state.rewindingSessionIds.has(sessionId)) return state
      const editing = state.editingTurn[sessionId]
      if (!editing) return state
      return {
        editingTurn: { ...state.editingTurn, [sessionId]: null },
        drafts: { ...state.drafts, [sessionId]: editing.previousDraft },
        uploads: { ...state.uploads, [sessionId]: editing.previousUploads },
        chatReferencesBySession: { ...state.chatReferencesBySession, [sessionId]: editing.previousChatReferences ?? [] },
        teamReferencesBySession: { ...state.teamReferencesBySession, [sessionId]: editing.previousTeamReferences ?? [] },
      }
    })
  },
  async rewindSession(sessionId, runId, expectedGeneration, toSeq) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    const state = get()
    const snapshot = state.snapshots[sessionId]
    if (!sessionRewindAvailable(state.health, state.sessions.find(value => value.id === sessionId)?.backend ?? snapshot?.session.backend)) {
      set({ error: SESSION_REWIND_UNAVAILABLE_MESSAGE })
      return false
    }
    const inFlightKey = `${scope.generation}:${sessionId}`
    if (sessionBusyForRewind(state, sessionId, inFlightKey)) {
      set({ error: SESSION_REWIND_BUSY_MESSAGE })
      return false
    }
    if (rewindSessionInFlight.has(inFlightKey)) return false
    rewindSessionInFlight.add(inFlightKey)
    set(current => {
      const rewindingSessionIds = new Set(current.rewindingSessionIds)
      rewindingSessionIds.add(sessionId)
      return { rewindingSessionIds, error: null }
    })
    try {
      // The server guards against a tail it has not shown us yet: send the
      // highest event seq this client has received for the chat.
      const expectedLatestSeq = Math.max(
        snapshot?.latestSeq ?? 0,
        snapshot ? eventsEndSeq(snapshot.events) : 0,
        streamLatestSeqFor(sessionId),
      )
      const result = await scope.client.rewindSession(sessionId, runId, expectedLatestSeq, toSeq)
      if (!connectionIsCurrent(scope)) return false
      set(current => {
        const previous = current.snapshots[sessionId]
        const rewound = previous ? ingestSnapshot(previous, { rewound: [result] }) : undefined
        if (rewound && rewound !== previous) scheduleLiveSnapshotSave(scope, rewound, true)
        return {
          ...(rewound && rewound !== previous ? { snapshots: snapshotMapWith(current.snapshots, sessionId, rewound) } : {}),
          ...(current.editingTurn[sessionId] ? { editingTurn: { ...current.editingTurn, [sessionId]: null } } : {}),
        }
      })
      void get().refreshSessions(scope.generation)
      void get().refreshFiles(sessionId, false, scope.generation)
      return true
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return false
    } finally {
      rewindSessionInFlight.delete(inFlightKey)
      if (connectionIsCurrent(scope)) {
        set(current => {
          if (!current.rewindingSessionIds.has(sessionId)) return current
          const rewindingSessionIds = new Set(current.rewindingSessionIds)
          rewindingSessionIds.delete(sessionId)
          return { rewindingSessionIds }
        })
      }
    }
  },
  async reloadHistory(sessionId, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    const inFlightKey = `${scope.generation}:${sessionId}`
    if (sessionBusyForRewind(get(), sessionId, inFlightKey)) {
      set({ error: HISTORY_RELOAD_BUSY_MESSAGE })
      return false
    }
    if (rewindSessionInFlight.has(inFlightKey)) return false
    rewindSessionInFlight.add(inFlightKey)
    try {
      const result = await scope.client.reloadHistory(sessionId)
      if (!connectionIsCurrent(scope)) return false
      set(current => {
        const previous = current.snapshots[sessionId]
        const rewound = previous ? ingestSnapshot(previous, { rewound: result.removed }) : undefined
        if (rewound && rewound !== previous) scheduleLiveSnapshotSave(scope, rewound, true)
        return rewound && rewound !== previous ? { snapshots: snapshotMapWith(current.snapshots, sessionId, rewound) } : {}
      })
      void get().refreshSessions(scope.generation)
      return true
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return false
    } finally { rewindSessionInFlight.delete(inFlightKey) }
  },
  async restoreCheckpoint(sessionId, runId, expectedGeneration, files) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    const state = get()
    if (!checkpointRestoreAvailable(state.health, state.sessions.find(value => value.id === sessionId)?.backend ?? state.snapshots[sessionId]?.session.backend)) {
      set({ error: SESSION_REWIND_UNAVAILABLE_MESSAGE })
      return false
    }
    const inFlightKey = `${scope.generation}:${sessionId}`
    if (sessionBusyForRewind(state, sessionId, inFlightKey)) {
      set({ error: SESSION_REWIND_BUSY_MESSAGE })
      return false
    }
    if (rewindSessionInFlight.has(inFlightKey)) return false
    rewindSessionInFlight.add(inFlightKey)
    set(current => {
      const rewindingSessionIds = new Set(current.rewindingSessionIds)
      rewindingSessionIds.add(sessionId)
      return { rewindingSessionIds, error: null }
    })
    try {
      const status = await scope.client.workspaceGitStatus(sessionId)
      if (!connectionIsCurrent(scope)) return false
      await scope.client.restoreCheckpoint(sessionId, runId, status.revision)
      if (!connectionIsCurrent(scope)) return false
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return false
    } finally {
      rewindSessionInFlight.delete(inFlightKey)
      if (connectionIsCurrent(scope)) {
        set(current => {
          if (!current.rewindingSessionIds.has(sessionId)) return current
          const rewindingSessionIds = new Set(current.rewindingSessionIds)
          rewindingSessionIds.delete(sessionId)
          return { rewindingSessionIds }
        })
      }
    }
    const rewound = await get().rewindSession(sessionId, runId, scope.generation)
    // The removed message's uploads stay on the server; offer them for the next message.
    if (rewound && files?.length) set(state => ({ uploads: { ...state.uploads, [sessionId]: mergeFiles(state.uploads[sessionId] ?? [], files) } }))
    return rewound
  },
  async deleteSession(sessionId, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return
    try {
      await scope.client.deleteSession(sessionId)
      if (!connectionIsCurrent(scope)) return
      markSessionMembershipDeleted(sessionId)
      scope.pendingDeletions?.delete(sessionId)
      await applyLocalSessionRemovals(scope, new Set([sessionId]), set, get)
    } catch (error) { if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) }) }
  },
  async reorderSession(sessionId, targetId, placement, expectedGeneration, targetFolder) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return
    const read = sessionMutations.captureRead()
    const membership = sessionMembershipSeq
    try {
      const sessions = await scope.client.reorderSession(sessionId, targetId, placement, targetFolder)
      if (connectionIsCurrent(scope)) set(state => ({ sessions: mergeSessionState(sessions, state.sessions, read, membership) }))
    }
    catch (error) { if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) }) }
  },
  async markRead(sessionId, expectedGeneration) {
    const session = get().sessions.find(value => value.id === sessionId)
    if (!session) return
    const seq = session.latest_agent_event_seq ?? get().snapshots[sessionId]?.latestSeq ?? 0
    if (!session.manual_unread && (session.last_read_agent_event_seq ?? 0) >= seq) return
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return
    set(state => {
      const sessions = state.sessions.map(value => value.id === sessionId ? { ...value, manual_unread: false, last_read_agent_event_seq: seq } : value)
      return { sessions, profiles: updateProfileRuntime(state.profiles, scope.profileId, { cachedUnreadCount: unreadCount(sessions) }) }
    })
    void updateBadge(get())
    try {
      const updated = await scope.client.markRead(sessionId, seq)
      if (!connectionIsCurrent(scope)) return
      set(state => {
        const sessions = state.sessions.map(value => value.id === sessionId ? updated : value)
        return { sessions, profiles: updateProfileRuntime(state.profiles, scope.profileId, { cachedUnreadCount: unreadCount(sessions) }) }
      })
    } catch { /* optimistic read marker remains local until refresh */ }
  },
  async markUnread(sessionId, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return
    set(state => {
      const sessions = state.sessions.map(value => value.id === sessionId ? { ...value, manual_unread: true } : value)
      return { sessions, profiles: updateProfileRuntime(state.profiles, scope.profileId, { cachedUnreadCount: unreadCount(sessions) }) }
    })
    void updateBadge(get())
    try {
      const updated = await scope.client.markUnread(sessionId)
      if (!connectionIsCurrent(scope)) return
      set(state => {
        const sessions = state.sessions.map(value => value.id === sessionId ? updated : value)
        return { sessions, profiles: updateProfileRuntime(state.profiles, scope.profileId, { cachedUnreadCount: unreadCount(sessions) }) }
      })
    } catch (error) { if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) }) }
  },
  async acknowledgeEmergency(sessionId, alertId, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    try {
      const updated = await scope.client.acknowledgeEmergency(sessionId, alertId)
      if (!connectionIsCurrent(scope)) return false
      set(state => ({
        sessions: state.sessions.map(candidate => candidate.id === sessionId ? updated : candidate),
        snapshots: state.snapshots[sessionId]
          ? snapshotMapWith(state.snapshots, sessionId, { ...state.snapshots[sessionId], session: updated, cachedAt: Date.now() })
          : state.snapshots,
      }))
      return true
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return false
    }
  },
  async setFolderOrder(order, expectedGeneration) {
    if (captureConnection().namespaceAdopting) return false
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return false
    // This device's own order; also before the first read of the shared folder order, which then replaces it.
    if (!sharesFolderOrder(get().health) || get().folderOrderRevision === null) {
      set({ folderOrder: order })
      void saveCurrentWorkspace(get)
      return true
    }
    // Every device shows the shared folder order: the change shows at once, then the order the server keeps.
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    const { folderOrder: previous, folderOrderRevision: revision } = get()
    set({ folderOrder: order })
    try {
      adoptFolderOrder(scope, await scope.client.putFolderOrder(order))
      return true
    } catch (error) {
      if (isStaleConnectionError(error, scope)) return false
      // Put back the order shown before the change, unless a newer shared folder order arrived meanwhile.
      set(state => ({ error: errorMessage(error), ...(state.folderOrderRevision === revision ? { folderOrder: previous } : {}) }))
      return false
    }
  },
  setCollapsedFolders(folders, expectedGeneration) {
    if (captureConnection().namespaceAdopting) return
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return
    set({ collapsedFolders: [...new Set(folders.filter(Boolean))] })
    void saveCurrentWorkspace(get)
  },
  setFontScale(value) {
    const fontScale = clampAppFontScale(value)
    set({ fontScale })
    void saveProfileSettingsFromState(get)
  },
  setAppearance(appearance) {
    set({ appearance })
    void saveProfileSettingsFromState(get)
  },

  async updateQueued(sessionId, queuedId, prompt, chatReferences, expectedGeneration, teamReferencesInput) {
    const queued = get().snapshots[sessionId]?.queuedTurns.find(turn => turn.queued_id === queuedId)
    if (queued && !isUserQueuedTurn(queued)) {
      set({ error: 'Incoming agent deliveries are immutable and cannot be edited.' })
      return false
    }
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    const normalizedPrompt = prompt.trim()
    if (!normalizedPrompt) {
      set({ error: 'Queued message cannot be empty.' })
      return false
    }
    const leadingWhitespace = prompt.length - prompt.trimStart().length
    const previousPrompt = queued?.display_prompt ?? queued?.prompt ?? ''
    const rawReferences = chatReferences ?? reconcileChatReferences(
      previousPrompt,
      prompt,
      queued?.chat_references ?? [],
    )
    const crossServerAccepted = crossServerChatReferencesAccepted(get().health)
    const requestedReferences = rawReferences
      .filter(reference => crossServerAccepted || reference.target_kind !== 'cross_server')
      .map(reference => ({
        ...reference,
        source_text_start: reference.source_text_start - leadingWhitespace,
        source_text_end: reference.source_text_end - leadingWhitespace,
      }))
    const validReferences = validChatReferences(normalizedPrompt, requestedReferences, sessionId)
    const queuedTeamReferences = queued?.team_references ?? []
    if (validTeamReferences(previousPrompt, queuedTeamReferences).length !== queuedTeamReferences.length) {
      set({ error: 'This queued item has a Team Network reference that Mobile cannot edit. Edit it from Mac.' })
      return false
    }
    const reconciledTeamReferences = teamReferencesInput ?? reconcileTeamReferences(previousPrompt, prompt, queuedTeamReferences)
    if (!teamReferencesInput && queuedTeamReferences.some(reference => (
      !reconciledTeamReferences.some(candidate => candidate.team_id === reference.team_id && candidate.target_id === reference.target_id)
      && teamReferenceTokenPresent(prompt, reference.display_name_snapshot)
    ))) {
      set({ error: 'The queued recipient could not be preserved across these edits. Reopen the queue editor and try again.' })
      return false
    }
    const requestedTeamReferences = reconciledTeamReferences.map(reference => ({
      ...reference,
      source_text_start: reference.source_text_start - leadingWhitespace,
      source_text_end: reference.source_text_end - leadingWhitespace,
    }))
    const teamReferences = validTeamReferences(normalizedPrompt, requestedTeamReferences, validReferences)
    if (teamReferences.length !== requestedTeamReferences.length || (teamReferences.length && !teamMessagesAvailable(get().health))) {
      set({ error: 'This queued Team Network reference is unavailable. Restore the exact @@ recipient text or remove it.' })
      return false
    }
    if (validReferences.length !== requestedReferences.length) {
      set({ error: 'A queued chat reference was edited or is no longer valid. Remove it or restore the exact @chat text.' })
      return false
    }
    const state = get()
    const source = state.sessions.find(session => session.id === sessionId)
    const targetBackends = supportedCrossChatTargetBackends(state.health)
    if (validReferences.length && !routeHintMentionsAvailable(state.health)) {
      set({ error: 'Queued @Chat routes require the complete v7 default-deny contract. Update AgentsServer before editing this queue item.' })
      return false
    }
    if (validReferences.some(reference => {
      if (reference.target_kind === 'cross_server') {
        return state.health?.capabilities?.cross_server_mail_v1?.available !== true
      }
      const target = state.sessions.find(session => session.id === reference.session_id)
      return !localChatReferenceContractSupported(state.health, reference)
        || !target
        || target.archived
        || !targetBackends.includes(target.backend)
        || (reference.action === 'request_reply' && (!source || !targetBackends.includes(source.backend)))
    })) {
      set({ error: 'This server cannot deliver one or more queued cross-chat actions or targets. Change the action or update the server.' })
      return false
    }
    if (teamReferences.some(reference => reference.recipient_kind !== 'server')) {
      const guard = captureAgentRouteGuard(scope, get)
      try {
        await requireTeamReferenceSupport(scope.client, state.health!, teamReferences,
          () => guard() && teamReferences.every(reference => teamReferenceContractSupported(get().health, reference)))
        if (!guard()) return false
      } catch (error) {
        if (guard()) set({ error: errorMessage(error) })
        return false
      }
    }
    return queueAction(
      scope,
      sessionId,
      () => scope.client.updateQueued(
        sessionId,
        queuedId,
        normalizedPrompt,
        validReferences,
        interactiveClientCapabilities(source, state.health),
        teamReferences,
      ),
      set,
      get,
    )
  },
  async removeQueued(sessionId, queuedId, expectedGeneration) {
    const queued = get().snapshots[sessionId]?.queuedTurns.find(turn => turn.queued_id === queuedId)
    if (queued && !isUserQueuedTurn(queued)) {
      set({ error: 'Incoming agent deliveries are immutable and cannot be removed.' })
      return false
    }
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    return scope ? queueAction(scope, sessionId, () => scope.client.removeQueued(sessionId, queuedId), set, get) : false
  },
  async skipQueuedDelivery(sessionId, queuedId, expectedGeneration) {
    if (get().workspaceAdopting) return false
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    const key = `${sessionId}:${queuedId}`
    if (get().skippingQueuedDeliveryIds.has(key)) return false
    const initial = get().snapshots[sessionId]?.queuedTurns.find(turn => turn.queued_id === queuedId)
    const identity = initial && queuedDeliverySkipIdentity(initial, get().health)
    if (!identity) return false
    const guard = captureAgentRouteGuard(scope, get)
    const token = Symbol()
    queuedDeliverySkipTokens.set(key, token)
    const current = () => guard() && queuedDeliverySkipTokens.get(key) === token
    const refresh = async (): Promise<QueuedTurn[] | null> => {
      for (let attempt = 0; attempt < 3; attempt += 1) {
        const before = get().snapshots[sessionId]?.queuedTurns
        const turns = await scope.client.queue(sessionId)
        if (!current()) return null
        // A concurrent queue event invalidates both display and action decisions.
        if (get().snapshots[sessionId]?.queuedTurns !== before) continue
        setSnapshotQueue(scope, sessionId, turns, set, get)
        return turns
      }
      throw new Error('The message queue changed while checking this delivery. Refresh and try again.')
    }
    set(state => ({ skippingQueuedDeliveryIds: new Set(state.skippingQueuedDeliveryIds).add(key) }))
    try {
      const turns = await refresh()
      if (!current() || !turns) return false
      const exact = turns.find(turn => turn.queued_id === queuedId)
      const latestIdentity = exact && queuedDeliverySkipIdentity(exact, get().health)
      if (!latestIdentity || JSON.stringify(latestIdentity) !== JSON.stringify(identity)) {
        throw new Error('This incoming delivery changed or has already started. The queue was refreshed.')
      }
      await scope.client.skipQueuedCrossChatDelivery(sessionId, queuedId, identity)
      if (!current()) return false
      const refreshed = await refresh()
      if (!current() || !refreshed) return false
      if (refreshed.some(turn => turn.queued_id === queuedId)) {
        throw new Error('The server has not confirmed this delivery was skipped. Refresh the queue before retrying.')
      }
      return true
    } catch (error) {
      if (!current()) return false
      await refresh().catch(() => null)
      if (current()) set({ error: errorMessage(error) })
      return false
    } finally {
      if (queuedDeliverySkipTokens.get(key) === token) {
        queuedDeliverySkipTokens.delete(key)
        if (connectionIsCurrent(scope)) set(state => {
          const skippingQueuedDeliveryIds = new Set(state.skippingQueuedDeliveryIds)
          skippingQueuedDeliveryIds.delete(key)
          return { skippingQueuedDeliveryIds }
        })
      }
    }
  },
  async moveQueued(sessionId, queuedId, direction, expectedGeneration) {
    const turns = get().snapshots[sessionId]?.queuedTurns ?? []
    const index = turns.findIndex(turn => turn.queued_id === queuedId)
    if (index >= 0 && !isUserQueuedTurn(turns[index])) {
      set({ error: 'Incoming agent deliveries are immutable and cannot be moved.' })
      return false
    }
    if (index >= 0 && queuedMoveCrossesDeliveryBarrier(turns, queuedId, direction)) {
      set({ error: 'Incoming cross-chat deliveries keep their arrival position.' })
      return false
    }
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    return scope ? queueAction(scope, sessionId, () => scope.client.moveQueued(sessionId, queuedId, direction), set, get) : false
  },
  async runQueuedNow(sessionId, queuedId, expectedGeneration) {
    const queuedTurns = get().snapshots[sessionId]?.queuedTurns ?? []
    const queued = queuedTurns.find(turn => turn.queued_id === queuedId)
    if (queued && !isUserQueuedTurn(queued)) {
      set(state => ({
        queuedRunStatus: queuedRunStatusMap(state.queuedRunStatus, sessionId, {
          queued_id: queuedId,
          tone: 'error',
          message: 'Incoming agent deliveries start automatically and cannot be sent manually.',
        }),
      }))
      return false
    }
    if (queuedTurnHasEarlierDeliveryBarrier(queuedTurns, queuedId)) {
      set(state => ({
        queuedRunStatus: queuedRunStatusMap(state.queuedRunStatus, sessionId, {
          queued_id: queuedId,
          tone: 'error',
          message: 'This message must wait for the earlier incoming agent delivery.',
        }),
      }))
      return false
    }
    let scope: ConnectionScope
    try {
      scope = captureValidatedConnection(get, expectedGeneration)
    } catch (error) {
      if (error instanceof StaleActionScopeError) return false
      set(state => ({
        queuedRunStatus: queuedRunStatusMap(
          state.queuedRunStatus,
          sessionId,
          queuedRunFailureStatus(queuedId, error, true),
        ),
      }))
      return false
    }
    const inFlightKey = `${scope.generation}:${sessionId}`
    const pending = queuedRunInFlight.get(inFlightKey)
    if (pending) return pending.queuedId === queuedId ? pending.promise : false
    set(state => {
      const pendingQueuedRunIds = new Set(state.pendingQueuedRunIds)
      pendingQueuedRunIds.add(queuedId)
      return {
        pendingQueuedRunIds,
        queuedRunStatus: queuedRunStatusMap(state.queuedRunStatus, sessionId),
      }
    })
    const operation = (async (): Promise<boolean> => {
      let response: QueuedRunNowResponse
      try {
        response = await scope.client.runQueuedNow(sessionId, queuedId)
      } catch (error) {
        if (isStaleConnectionError(error, scope)) return false
        const deliveryUncertain = queuedRunDeliveryUncertain(error)
        const reconciledTurns = await scope.client.queue(sessionId).catch(() => null)
        if (!connectionIsCurrent(scope)) return false
        if (reconciledTurns) setSnapshotQueue(scope, sessionId, reconciledTurns, set, get)
        if (deliveryUncertain) {
          set(state => ({
            queuedRunStatus: queuedRunStatusMap(
              state.queuedRunStatus,
              sessionId,
              queuedRunUncertainStatus(queuedId, error),
            ),
          }))
          return false
        }
        if (reconciledTurns && !reconciledTurns.some(value => value.queued_id === queuedId)) {
          markQueuedRunAccepted(scope, sessionId, set, get)
          return true
        }
        set(state => ({
          queuedRunStatus: queuedRunStatusMap(
            state.queuedRunStatus,
            sessionId,
            queuedRunFailureStatus(
              queuedId,
              error,
              Boolean(reconciledTurns?.some(value => value.queued_id === queuedId)),
            ),
          ),
        }))
        return false
      }
      if (!connectionIsCurrent(scope)) return false

      let reconciledTurns: QueuedTurn[]
      try {
        reconciledTurns = await scope.client.queue(sessionId)
      } catch (error) {
        if (isStaleConnectionError(error, scope)) return false
        const message = response.deferred
          ? response.message?.trim() || 'The current turn is not ready to be interrupted. This message is still queued; try again shortly.'
          : `Run now was accepted, but AgentsDock could not refresh the queue. Refresh the chat before retrying. ${errorMessage(error)}`
        set(state => ({
          queuedRunStatus: queuedRunStatusMap(state.queuedRunStatus, sessionId, {
            queued_id: queuedId,
            tone: response.deferred ? 'info' : 'error',
            message,
          }),
        }))
        return false
      }
      if (!connectionIsCurrent(scope)) return false
      setSnapshotQueue(scope, sessionId, reconciledTurns, set, get)

      const remainsQueued = reconciledTurns.some(value => value.queued_id === queuedId)
      if (response.deferred || response.ok === false || remainsQueued) {
        const deferred = response.deferred === true
        set(state => ({
          queuedRunStatus: queuedRunStatusMap(state.queuedRunStatus, sessionId, {
            queued_id: queuedId,
            tone: deferred ? 'info' : 'error',
            message: response.message?.trim() || (deferred
              ? 'The current turn is not ready to be interrupted. This message is still queued; try again shortly.'
              : 'The server did not start this queued message. It is still queued; try again.'),
          }),
        }))
        return false
      }

      markQueuedRunAccepted(scope, sessionId, set, get)
      return true
    })()
    queuedRunInFlight.set(inFlightKey, { queuedId, promise: operation })
    try {
      return await operation
    } finally {
      if (queuedRunInFlight.get(inFlightKey)?.promise === operation) queuedRunInFlight.delete(inFlightKey)
      if (connectionIsCurrent(scope)) {
        set(state => {
          const pendingQueuedRunIds = new Set(state.pendingQueuedRunIds)
          pendingQueuedRunIds.delete(queuedId)
          return { pendingQueuedRunIds }
        })
      }
    }
  },
  clearQueuedRunStatus(sessionId, expectedGeneration) {
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return
    set(state => ({ queuedRunStatus: queuedRunStatusMap(state.queuedRunStatus, sessionId) }))
  },

  async refreshJobs(expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return
    if (refreshJobsInFlight?.scope === scope) {
      refreshJobsInFlight.dirty = true
      return refreshJobsInFlight.promise
    }
    const request = {
      scope,
      dirty: false,
      promise: Promise.resolve(),
    }
    const operation = (async () => {
      do {
        request.dirty = false
        try {
          const mutationRevision = scope.jobsMutationRevision
          const jobs = await scope.client.jobs()
          if (!connectionIsCurrent(scope)) return
          if (mutationRevision !== scope.jobsMutationRevision) {
            request.dirty = true
            continue
          }
          set({ jobs })
        } catch (error) {
          if (isStaleConnectionError(error, scope)) return
          const message = errorMessage(error)
          if (isDefinitiveValidationFailure(error, message)) {
            forceValidationOffline(scope, message, set)
            return
          }
          set({ error: message })
        }
      } while (request.dirty && connectionIsCurrent(scope))
    })()
    request.promise = operation
    refreshJobsInFlight = request
    try {
      await operation
    } finally {
      if (refreshJobsInFlight?.promise === operation) refreshJobsInFlight = null
    }
  },
  async createJob(input, expectedGeneration) {
    const source = get().sessions.find(session => session.id === input.session_id)
    const selectedBackend = input.context_mode === 'chat' || !input.context_mode ? source?.backend ?? input.backend : input.backend ?? source?.backend
    const selectedModel = selectedBackend === source?.backend ? input.model ?? source?.model : input.model
    if (input.enabled && selectedBackend) {
      const runtimeError = runtimeSelectionError(get().health, get().runtime, selectedBackend, selectedModel)
      if (runtimeError) { set({ error: runtimeError }); return false }
    }
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    try {
      const job = await scope.client.createJob(input)
      if (!connectionIsCurrent(scope)) return false
      markJobsMutated(scope)
      set(state => ({ jobs: [...state.jobs.filter(value => value.id !== job.id), job] }))
      return true
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return false
    }
  },
  async updateJob(jobId, patch, expectedGeneration) {
    const existing = get().jobs.find(job => job.id === jobId)
    const source = existing ? get().sessions.find(session => session.id === existing.session_id) : undefined
    const contextMode = patch.context_mode ?? existing?.context_mode ?? 'chat'
    const selectedBackend = contextMode === 'chat' ? source?.backend : patch.backend ?? existing?.backend ?? source?.backend
    const selectedModel = selectedBackend === source?.backend ? source?.model : existing?.model
    if ((patch.enabled ?? existing?.enabled ?? true) && selectedBackend) {
      const runtimeError = runtimeSelectionError(get().health, get().runtime, selectedBackend, selectedModel)
      if (runtimeError) { set({ error: runtimeError }); return false }
    }
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return false
    try {
      const job = await scope.client.updateJob(jobId, patch)
      if (!connectionIsCurrent(scope)) return false
      markJobsMutated(scope)
      set(state => ({
        jobs: state.jobs.some(value => value.id === jobId)
          ? state.jobs.map(value => value.id === jobId ? job : value)
          : [...state.jobs.filter(value => value.id !== job.id), job],
      }))
      return true
    } catch (error) {
      if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) })
      return false
    }
  },
  async deleteJob(jobId, expectedGeneration) { const scope = validatedConnectionOrReport(get, set, expectedGeneration); if (!scope) return; try { await scope.client.deleteJob(jobId); if (connectionIsCurrent(scope)) { markJobsMutated(scope); set(state => ({ jobs: state.jobs.filter(value => value.id !== jobId) })) } } catch (error) { if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) }) } },
  async runJob(jobId, expectedGeneration) {
    const scope = validatedConnectionOrReport(get, set, expectedGeneration)
    if (!scope) return null
    const requestKey = `${scope.generation}:${jobId}`
    const existing = scheduledJobRunInFlight.get(requestKey)
    if (existing?.scope === scope) return existing.promise
    const operation = (async (): Promise<JobRunResponse | null> => {
      set(state => {
        const pendingJobRunIds = new Set(state.pendingJobRunIds)
        pendingJobRunIds.add(jobId)
        return { pendingJobRunIds }
      })
      try {
        const result = await scope.client.runJob(jobId)
        if (!connectionIsCurrent(scope)) return null
        markJobsMutated(scope)
        if (result.job) {
          set(state => ({
            jobs: state.jobs.some(value => value.id === jobId)
              ? state.jobs.map(value => value.id === jobId ? result.job! : value)
              : [...state.jobs.filter(value => value.id !== result.job!.id), result.job!],
          }))
        }
        void get().refreshJobs(scope.generation)
        return result
      } catch (error) {
        if (isStaleConnectionError(error, scope)) return null
        const message = errorMessage(error)
        return { ok: false, job_id: jobId, error: message, message }
      } finally {
        if (connectionIsCurrent(scope)) {
          set(state => {
            const pendingJobRunIds = new Set(state.pendingJobRunIds)
            pendingJobRunIds.delete(jobId)
            return { pendingJobRunIds }
          })
        }
      }
    })()
    scheduledJobRunInFlight.set(requestKey, { scope, promise: operation })
    try {
      return await operation
    } finally {
      if (scheduledJobRunInFlight.get(requestKey)?.promise === operation) {
        scheduledJobRunInFlight.delete(requestKey)
      }
    }
  },

  async search(query, sessionId, expectedGeneration) {
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return
    const request = ++searchRequestRevision
    const clean = serverSearchQuery(query)
    if (!clean) { set({ searchResults: [], searchBusy: false, searchError: null }); return }
    set({ searchResults: [], searchBusy: true, searchError: null })
    const scope = captureConnection()
    try {
      const results = sessionId ? await scope.client.searchTimeline(sessionId, clean) : await scope.client.searchSessions(clean)
      if (!connectionIsCurrent(scope) || request !== searchRequestRevision) return
      set({ searchResults: results, searchBusy: false, searchError: null })
    } catch (error) {
      if (connectionIsCurrent(scope) && request === searchRequestRevision) {
        set({ searchResults: [], searchBusy: false, searchError: errorMessage(error) })
      }
    }
  },
  clearSearch() {
    searchRequestRevision += 1
    set({ searchResults: [], searchBusy: false, searchError: null })
  },

  async pinMessage(sessionId, event, body, expectedGeneration) {
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return false
    const pin: PinnedItem = { id: `message:${event.id}`, sessionId, kind: 'message', eventId: event.id, title: body.split('\n')[0].slice(0, 80) || 'Message', body, createdAt: Date.now() }
    return persistPins([pin, ...get().pins.filter(value => value.id !== pin.id)], set, get)
  },
  async pinFile(sessionId, file, expectedGeneration) {
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return false
    const pin: PinnedItem = { id: `file:${file.id}`, sessionId, kind: 'file', fileId: file.id, title: file.title || file.filename, createdAt: Date.now() }
    return persistPins([pin, ...get().pins.filter(value => value.id !== pin.id)], set, get)
  },
  async removePin(id, expectedGeneration) {
    if (expectedGeneration !== undefined && expectedGeneration !== get().profileGeneration) return false
    return persistPins(get().pins.filter(value => value.id !== id), set, get)
  },
  async inspectProcesses(sessionId = get().selectedSessionId ?? undefined) { const scope = captureConnection(); if (sessionId) try { const value = await scope.client.processes(sessionId); if (connectionIsCurrent(scope)) set(state => ({ processes: { ...state.processes, [sessionId]: value } })) } catch (error) { if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) }) } },
  async inspectTmux(sessionId = get().selectedSessionId ?? undefined, includeAll = false) { const scope = captureConnection(); if (sessionId) try { const value = await scope.client.tmux(sessionId, includeAll); if (connectionIsCurrent(scope)) set(state => ({ tmuxPanes: { ...state.tmuxPanes, [sessionId]: value } })) } catch (error) { if (!isStaleConnectionError(error, scope)) set({ error: errorMessage(error) }) } },
  clearError() { set({ error: null, pendingServerUpdate: null }) },
}))

async function persistPins(
  pins: PinnedItem[],
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
  get: () => AppState,
): Promise<boolean> {
  const previous = get().pins
  const scope = captureConnection()
  if (scope.namespaceAdopting) return false
  set({ pins })
  const write = pinSaveQueue.catch(() => undefined).then(() => savePins(scope.namespace, pins))
  pinSaveQueue = write.catch(() => undefined)
  try {
    await write
    return true
  } catch (error) {
    if (!connectionIsCurrent(scope)) return false
    set(state => ({
      ...(state.pins === pins ? { pins: previous } : {}),
      error: `Could not save pinned items: ${errorMessage(error)}`,
    }))
    return false
  }
}

async function updateServerProfileLocked(
  profileId: string,
  patch: UpdateServerProfileInput,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
  get: () => AppState,
): Promise<boolean> {
  const currentPublic = get().profiles.find(profile => profile.id === profileId)
  if (!currentPublic) throw new Error('Server profile not found.')
  const stored = storedProfiles(get().profiles)
  let updated = applyStoredServerProfileUpdate(currentPublic, patch)
  assertUniqueServerProfile(stored, updated, profileId)
  const connectionChanged = normalizeServerURL(updated.serverURL) !== normalizeServerURL(currentPublic.serverURL)
    || patch.accessToken !== undefined
    || patch.serverIdentity !== undefined
    || Boolean(patch.resetServerIdentity)
  const previousToken = await loadProfileToken(profileId, currentPublic.credentialVersion)
  const nextToken = patch.accessToken === undefined ? previousToken : patch.accessToken ?? ''
  let health: Health | null = null
  const tokenRemovalOnly = patch.accessToken !== undefined
    && !nextToken
    && normalizeServerURL(updated.serverURL) === normalizeServerURL(currentPublic.serverURL)
    && patch.serverIdentity === undefined
    && !patch.resetServerIdentity
  if (connectionChanged && !tokenRemovalOnly) {
    health = await probeServerHealth(updated.serverURL, nextToken)
    const identity = requiredServerIdentity(health)
    const testedIdentity = patch.serverIdentity?.trim()
    if (testedIdentity && testedIdentity !== identity) {
      throw new Error(`The server identity changed after the connection test (expected ${testedIdentity}, received ${identity}). Test the connection again.`)
    }
    if (currentPublic.serverIdentity && currentPublic.serverIdentity !== identity && !patch.resetServerIdentity) {
      throw new Error(`This address reports server identity ${identity}, but the profile is pinned to ${currentPublic.serverIdentity}. Reset the saved identity to accept a replacement server.`)
    }
    updated = { ...updated, serverIdentity: identity, serverConfigured: true, updatedAt: new Date().toISOString() }
    assertUniqueServerProfile(stored, updated, profileId)
  }

  let stagedCredentialVersion: number | null = null
  if (patch.accessToken !== undefined) {
    stagedCredentialVersion = await stageProfileToken(profileId, currentPublic.credentialVersion, nextToken)
    updated = { ...updated, credentialVersion: stagedCredentialVersion }
  }
  // A hub's remotes follow it to its new address, unless the address is now another server (an identity reset). One
  // whose new URL a profile already has (a duplicate a build before 85 made) stays, and the next registry mirror keeps
  // one of the two.
  const previousHub = normalizeServerURL(currentPublic.serverURL)
  const taken = new Set(stored.map(profile => normalizeServerURL(profile.serverURL)))
  const moved = new Map<string, string>()
  if (normalizeServerURL(updated.serverURL) !== previousHub && !patch.resetServerIdentity) {
    for (const profile of stored) {
      const remoteId = hubProxyBaseURL(profile.serverURL) === previousHub ? hubProxyRemoteId(profile.serverURL) : null
      const serverURL = remoteId ? normalizeServerURL(updated.serverURL + HUB_PROXY_PREFIX + remoteId) : null
      if (serverURL && !taken.has(serverURL)) moved.set(profile.id, serverURL)
    }
  }
  // The inactive hub's probe mirrors the registry only when its remote list changed; after a move it has to run once.
  if (moved.size) lastHubRemotesKey = null
  const profiles = stored.map(profile => profile.id === profileId ? updated : moved.has(profile.id) ? { ...profile, serverURL: moved.get(profile.id)! } : profile)
  try {
    await saveProfileSettings({
      schemaVersion: 2,
      activeProfileId: get().activeProfileId ?? profileId,
      profiles,
      fontScale: get().fontScale,
      appearance: get().appearance,
    })
  } catch (error) {
    if (stagedCredentialVersion !== null) {
      await deleteProfileToken(profileId, stagedCredentialVersion).catch(() => undefined)
    }
    throw error
  }
  set(state => ({
    profiles: state.profiles.map(profile => moved.has(profile.id) ? { ...profile, serverURL: moved.get(profile.id)! } : profile.id === profileId ? publicProfile(updated, Boolean(nextToken), {
      connectionState: connectionChanged
        ? profileId === state.activeProfileId ? 'connecting' : health ? 'online' : 'cached'
        : profile.connectionState,
      cachedUnreadCount: profile.cachedUnreadCount,
      lastConnectionError: connectionChanged ? null : profile.lastConnectionError,
      lastConnectionCheckedAt: connectionChanged ? Date.now() : profile.lastConnectionCheckedAt,
      serverVersion: health ? healthVersion(health) : profile.serverVersion,
    }) : profile),
  }))
  if (stagedCredentialVersion !== null) {
    await deleteProfileToken(profileId, currentPublic.credentialVersion).catch(() => undefined)
  }
  return connectionChanged
}

async function activateServerProfile(
  profileId: string,
  force: boolean,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
  get: () => AppState,
): Promise<boolean> {
  if (!force && profileId === get().activeProfileId && !get().switchingProfileId) return true
  let activation: { intent: number; scope: ConnectionScope } | null = null
  try {
    activation = await withProfileMutation(() => withActiveConnectionMutation(
      set,
      get,
      () => prepareServerProfileActivation(profileId, force, set, get),
    ))
    if (!activation) return true
    return completeServerProfileActivation(activation, set, get)
  } catch (error) {
    if (!activation || activation.intent === profileSwitchIntent) {
      const message = errorMessage(error)
      set(state => ({
        switchingProfileId: null,
        error: message,
        profiles: error instanceof SendInFlightServerMutationError
          ? state.profiles
          : updateProfileRuntime(state.profiles, profileId, { connectionState: 'offline', lastConnectionError: message }),
      }))
    }
    throw error
  }
}

async function completeServerProfileActivation(
  activation: { intent: number; scope: ConnectionScope },
  set: (value: Partial<AppState>) => void,
  get: () => AppState,
): Promise<boolean> {
  const success = activation.intent === profileSwitchIntent
    && connectionIsCurrent(activation.scope)
    && get().activeProfileId === activation.scope.profileId
  if (!success) return false
  // Cached state is already installed atomically. Release the selector now and
  // validate in the background so a saved offline server cannot trap the UI in
  // a 30-second health timeout. The health-only client still blocks all remote
  // work until reconnect completes identity validation.
  set({ switchingProfileId: null })
  // The new profile, or the edited one, starts at its primary unless its second address is already proven here.
  void routeActiveConnection()
  void get().reconnect().catch(error => {
    if (activation.intent !== profileSwitchIntent || !connectionIsCurrent(activation.scope)) return
    activation.scope.client.revokeValidation()
    stopSelectedStream()
    const message = errorMessage(error)
    set({ connected: false, connecting: false, liveConnected: false, health: null, error: message })
  })
  return success
}

async function prepareServerProfileActivation(
  profileId: string,
  force: boolean,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
  get: () => AppState,
): Promise<{ intent: number; scope: ConnectionScope } | null> {
  if (!force && profileId === get().activeProfileId && !get().switchingProfileId) return null
  assertNoSendInFlightForServerMutation(set, get)
  const profile = get().profiles.find(value => value.id === profileId)
  if (!profile) throw new Error('Server profile not found.')
  const intent = ++profileSwitchIntent
  cancelSyncRecovery(set)
  set(state => ({
    switchingProfileId: profileId,
    workspaceAdopting: false,
    error: null,
    pendingServerUpdate: null,
    cancelingServerUpdate: false,
    profiles: updateProfileRuntime(state.profiles, profileId, { connectionState: 'connecting', lastConnectionError: null }),
  }))
  try {
    const previousScope = captureConnection()
    if (get().initialized && get().activeProfileId === previousScope.profileId) await saveCurrentWorkspace(get)
    const namespace = profileNamespace(profile)
    const [token, sessions, pins, workspace, cachedModelChoices] = await Promise.all([
      loadProfileToken(profileId, profile.credentialVersion),
      loadCachedSessions(namespace),
      loadPins(namespace),
      loadWorkspacePreferences(namespace),
      loadCachedModelChoices(namespace),
    ])
    const selected = workspace.selectedSessionId && sessions.some(value => value.id === workspace.selectedSessionId)
      ? workspace.selectedSessionId
      : firstListedSession(sessions)?.id ?? null
    const snapshot = selected ? await loadSnapshot(namespace, selected) : null
    await saveProfileSettings({
      schemaVersion: 2,
      activeProfileId: profileId,
      profiles: storedProfiles(get().profiles),
      fontScale: get().fontScale,
      appearance: get().appearance,
    })

    stopSelectedStream()
    selectionEpoch += 1
    syncInFlight = null
    olderPageInFlight.clear()
    subagentsRefreshInFlight.clear()
    subagentFetchLatestToken.clear()
    clearCodeReviewFallbacks()
    sessionMutations.clear()
    clearSessionMembershipTracking()
    foregroundRepairInFlight = null
    if (readReceiptTimer) clearTimeout(readReceiptTimer)
    readReceiptTimer = null
    activeSessionRevision += 1
    const address = profileAddress(profile, get().profiles)
    const scope = installConnection(profileId, address, token, namespace, set)
    const previousUnread = unreadCount(get().sessions)
    surfaceFieldSeqs.clear()
    clearAllTerminalStatuses()
    set(state => ({
      profiles: state.profiles.map(value => value.id === profileId
        ? { ...value, connectionState: sessions.length ? 'cached' : 'connecting', cachedUnreadCount: unreadCount(sessions), lastConnectionError: null }
        : value.id === state.activeProfileId
          ? { ...value, connectionState: 'cached', cachedUnreadCount: previousUnread }
          : value),
      activeProfileId: profileId,
      profileGeneration: scope.generation,
      switchingProfileId: profileId,
      workspaceAdopting: false,
      serverURL: profile.serverURL,
      secondAddressInUse: secondAddressState(profile, get().profiles, address),
      serverConfigured: profile.serverConfigured,
      token,
      connected: false,
      connecting: false,
      liveConnected: false,
      health: null,
      runtime: null,
      cachedModelChoices,
      sessions,
      surfaces: [],
      surfacesRevision: null,
      selectedSurfaceId: null,
      groupChats: [],
      groupChatsRevision: null,
      selectedGroupChatId: null,
      groupChatEvents: {},
      groupChatHasMore: {},
      groupChatLoading: false,
      selectedSessionId: selected,
      snapshots: selected && snapshot ? { [selected]: snapshot } : {},
      subagentsBySession: {},
      reasoningStreams: {},
      subagentSnapshotMetaBySession: {},
      historyWindow: null,
      loadingSessionId: null,
      loadingOlder: {},
      filePaging: {},
      activeSessionIds: new Set(),
      turnAdmissionTokens: {},
      sendingSessionIds: new Set(),
      stoppingSessionIds: new Set(),
      rewindingSessionIds: new Set(),
      pendingQueuedRunIds: new Set(),
      pendingJobRunIds: new Set(),
      queuedRunStatus: {},
      jobs: [],
      drafts: workspace.drafts,
      chatReferencesBySession: workspace.chatReferencesBySession ?? {},
      teamReferencesBySession: workspace.teamReferencesBySession ?? {},
      uploads: {},
      uploadPending: {},
      uploadFailed: {},
      pins,
      folderOrder: rememberedFolderOrder(workspace.folderOrder, sessions),
      folderOrderRevision: null,
      collapsedFolders: workspace.collapsedFolders,
      chatDefaults: workspace.chatDefaults ?? DEFAULT_CHAT_DEFAULTS,
      searchResults: [],
      searchBusy: false,
      searchError: null,
      timelineIndex: {},
      processes: {},
      tmuxPanes: {},
      syncSessionId: selected,
      syncStatus: selected ? 'cached' : 'idle',
      syncError: null,
      lastTimelineSyncAt: null,
      error: null,
      pendingServerUpdate: null,
      cancelingServerUpdate: false,
    }))
    void updateBadge(get())
    return { intent, scope }
  } catch (error) {
    if (intent === profileSwitchIntent) {
      const message = errorMessage(error)
      const activeTarget = get().activeProfileId === profileId
      if (activeTarget) {
        const scope = captureConnection()
        scope.client.revokeValidation()
        stopSelectedStream()
      }
      set(state => ({
        switchingProfileId: null,
        workspaceAdopting: false,
        ...(activeTarget ? {
          connected: false,
          connecting: false,
          liveConnected: false,
          health: null,
          syncStatus: state.selectedSessionId ? 'offline' as const : state.syncStatus,
          syncError: state.selectedSessionId ? message : state.syncError,
        } : {}),
        error: message,
        profiles: updateProfileRuntime(state.profiles, profileId, { connectionState: 'offline', lastConnectionError: message }),
      }))
    }
    throw error
  }
}

/**
 * Hub remote profiles hold a copy of the hub's token (reconcileHubRemoteServers); a new hub token must reach
 * them, or every remote connection fails with 401. Written the way reconcile writes it, without a health probe
 * or identity check per remote, so an unreachable remote does not keep the others on the old token.
 * Resolves with the ids whose token changed.
 */
async function copyHubTokenToRemotes(
  hubURL: string,
  token: string,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
  get: () => AppState,
): Promise<string[]> {
  const prefix = normalizeServerURL(hubURL) + HUB_PROXY_PREFIX
  const staged = new Map<string, { previous: number; next: number }>()
  for (const remote of get().profiles.filter(value => normalizeServerURL(value.serverURL).startsWith(prefix))) {
    if (await loadProfileToken(remote.id, remote.credentialVersion) === token) continue
    staged.set(remote.id, { previous: remote.credentialVersion, next: await stageProfileToken(remote.id, remote.credentialVersion, token) })
  }
  if (!staged.size) return []
  const profiles = storedProfiles(get().profiles).map(profile => {
    const version = staged.get(profile.id)
    return version ? { ...profile, credentialVersion: version.next } : profile
  })
  try {
    await saveProfileSettings({ schemaVersion: 2, activeProfileId: get().activeProfileId ?? profiles[0].id, profiles, fontScale: get().fontScale, appearance: get().appearance })
  } catch (error) {
    for (const [id, version] of staged) await deleteProfileToken(id, version.next).catch(() => undefined)
    throw error
  }
  set(state => ({
    profiles: state.profiles.map(profile => {
      const version = staged.get(profile.id)
      return version ? { ...profile, credentialVersion: version.next, lastConnectionError: null } : profile
    }),
  }))
  for (const [id, version] of staged) await deleteProfileToken(id, version.previous).catch(() => undefined)
  return [...staged.keys()]
}

/** Follows a hub deploy job to its end, forwarding its log. */
async function followHubJob(
  client: AgentServerClient,
  jobId: string,
  onProgress: (entry: RemoteServerDeployLogEntry) => void,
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
      // this id; and on a phone a single request is lost now and then. The poll is repeated for
      // HUB_NO_ANSWER_MS, in every phase. Only the hub's 404 ends the follow at once: that hub does not have the
      // job. The window ends when a poll sent after it gets no answer either, so an app that was suspended
      // through it asks once more.
      if (error instanceof ServerError && error.status === 404) throw error
      unansweredUntil ||= sent + HUB_NO_ANSWER_MS
      if (sent > unansweredUntil) {
        throw new Error(`The hub has not answered for ${HUB_NO_ANSWER_MS / 60_000} minutes (${errorMessage(error)}). Its job may still be running: open Servers again to follow it.`)
      }
      await new Promise(resolve => setTimeout(resolve, 1_500))
      continue
    }
    unansweredUntil = 0
    for (const entry of job.log.slice(seen)) onProgress(entry)
    seen = job.log.length
    if (job.done) return job
    await new Promise(resolve => setTimeout(resolve, 1_500))
  }
}

/** The hub process answering now; null while it does not answer (stopped for a restart). */
function hubInstanceId(client: AgentServerClient): Promise<string | null> {
  return client.health().then(health => health.server_instance_id ?? null, () => null)
}

/**
 * Follows a hub job to its end, and one that ends with the hub's restart (Update & redeploy all on a hub that
 * restarts last) until the hub answers as a new instance. `before`: the hub's instance id while the job ran.
 * `restarted`: the job restarted the hub, at its end or, on a hub that restarts first, before its remotes' redeploys.
 */
async function followHubJobThroughRestart(
  client: AgentServerClient,
  jobId: string,
  before: string | null,
  onProgress: (entry: RemoteServerDeployLogEntry) => void,
): Promise<{ failures: string | null; restarted: boolean }> {
  let lastPhase = ''
  let hubFirst = false
  let job: RemoteServerDeployJob | null = null
  try {
    job = await followHubJob(client, jobId, entry => {
      lastPhase = entry.phase
      // The log is read from its first line, so a job followed only after the restart shows it too.
      hubFirst ||= entry.phase === 'hub-restart'
      onProgress(entry)
    })
  } catch (error) {
    // The hub kickstarts itself a few seconds after its job finishes; on a slow link the poll that would
    // have read the finished job can arrive after the stop. The restart line was already seen, so wait.
    if (lastPhase !== 'restart') throw error
  }
  if (!job || job.restarting) {
    // Only a new instance id proves the restart: the stopping process may still answer. Two minutes: the
    // same wait the hub allows a redeployed remote to come back.
    const deadline = Date.now() + 120_000
    for (;;) {
      const current = await hubInstanceId(client)
      if (current !== null && current !== before) break
      if (Date.now() > deadline) throw new Error('The hub did not come back within 2 minutes of its restart.')
      await new Promise(resolve => setTimeout(resolve, 1_500))
    }
    return { failures: job?.error ?? null, restarted: true }
  }
  return { failures: job.error, restarted: hubFirst }
}

async function probeServerHealth(serverURL: string, token: string): Promise<Health> {
  const probe = new AgentServerClient(normalizeServerURL(serverURL), token)
  try {
    const health = await probe.health()
    if (health.ok !== true) throw new Error('Server health check did not report ready.')
    const contract = health.api_contract_version ?? 0
    if (contract < MIN_API_CONTRACT) throw new Error(`Server upgrade required: app needs API v${MIN_API_CONTRACT}, server reports v${contract}.`)
    requiredServerIdentity(health)
    return health
  } finally {
    probe.dispose()
  }
}

// Bumped by removeServerProfile, reorderServerProfiles, moveHubRemote, setHubRemoteHidden and renameHubRemote: a registry list fetched before the edit is stale.
let hubRegistryEdits = 0
/** The inactive hub's remote ids, hidden ids and names at its last complete mirror (probeInactiveProfiles); null until one after launch. */
let lastHubRemotesKey: string | null = null

/**
 * Mirrors the hub registry while the hub itself is the active server. A proxied
 * remote also advertises the capability, so the decision is made on URL shape.
 */
async function reconcileHubRemoteServers(
  scope: ConnectionScope,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
  get: () => AppState,
): Promise<void> {
  if (!get().health?.capabilities?.remote_servers_v1?.available || hubProxyRemoteId(get().serverURL) !== null) return
  await reconcileHubRegistry(
    { profileId: scope.profileId, serverURL: get().serverURL, client: scope.client },
    () => connectionIsCurrent(scope) && get().activeProfileId === scope.profileId,
    set,
    get,
  )
}

/**
 * Mirrors the hub's remote-server registry into saved profiles: each
 * `/api/remote/{id}` the hub reports gets a profile carrying the hub's token,
 * saved remotes take the hub's name, SSH host and hidden flag for them, and proxied profiles the hub
 * no longer lists are dropped, except the active one. Resolves to whether the
 * registry is now fully mirrored. `quiet` keeps a failure off the error banner.
 */
async function reconcileHubRegistry(
  hubScope: { profileId: string; serverURL: string; client: AgentServerClient },
  isCurrent: () => boolean,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
  get: () => AppState,
  quiet = false,
): Promise<boolean> {
  const edits = hubRegistryEdits
  let remotes: RemoteServer[]
  try {
    remotes = (await hubScope.client.remoteServers()).servers
  } catch (error) {
    if (!quiet && isCurrent() && !isClientGoneError(error)) set({ error: errorMessage(error) })
    return false
  }
  try {
    return await withProfileMutation(async () => {
      // A list fetched before a removal, reorder or move here would recreate the remote, undo the drag or restore the old host; the next refresh reconciles.
      if (!isCurrent() || edits !== hubRegistryEdits) return false
      const stored = storedProfiles(get().profiles)
      const activeProfileId = get().activeProfileId
      const hub = stored.find(profile => profile.id === hubScope.profileId)
      let hubToken: string | undefined
      const loadHubToken = async () => hubToken ??= hub ? await loadProfileToken(hub.id, hub.credentialVersion) : ''
      // Remotes saved under an address the hub had before (builds before 85 left them there when it moved) are its
      // own when they carry its token; another hub's never do, and a hub without a token adopts nothing. Of two
      // profiles for one remote the active one stays, else the one with more on this device: cached chats, unread,
      // pins and drafts.
      const adopted = new Set<string>()
      for (const orphan of hubOrphanCandidates(stored, hubScope.serverURL, remotes)) {
        const token = await loadHubToken()
        if (token && await loadProfileToken(orphan.id, orphan.credentialVersion) === token) adopted.add(orphan.id)
      }
      const keepPriority = new Map<string, number>()
      if (adopted.size) {
        for (const profile of stored.filter(value => hubProxyRemoteId(value.serverURL) !== null)) {
          const namespace = profileNamespace(profile)
          const [summary, workspace] = await Promise.all([cachedServerSummary(namespace), loadWorkspacePreferences(namespace)])
          keepPriority.set(profile.id, profile.id === activeProfileId
            ? Infinity
            : summary.sessionCount + summary.unreadCount + summary.pinnedCount + Object.keys(workspace.drafts).length)
        }
      }
      const { create, update, removeIds } = reconcileHubProfiles(stored, hubScope.serverURL, remotes, adopted, id => keepPriority.get(id) ?? 0)
      // Runs while a remote is active too (a deploy, a move, the inactive hub's probe); the active profile is
      // never removed or readdressed under the user, as on the desktop. A later mirror moves it once it is left.
      const removed = new Set(removeIds.filter(id => id !== activeProfileId))
      const activeMoveDeferred = update.some(entry => entry.id === activeProfileId && entry.serverURL)
      const complete = removed.size === removeIds.length && !activeMoveDeferred
      if (!create.length && !update.length && !removed.size && !hubRemoteProfileOrder(stored, hubScope.serverURL, remotes)) return complete
      const token = await loadHubToken()
      // No health probe and no identity: a remote whose tunnel is down must
      // still get its profile; acceptHealthIdentity pins it on the first switch.
      const created = create.map(entry => createStoredServerProfile({ ...entry, serverConfigured: true }, createProfileId()))
      const updates = new Map(update.map(({ serverURL, ...entry }) => [entry.id, serverURL && entry.id !== activeProfileId ? { ...entry, serverURL } : entry]))
      for (const profile of created) await saveProfileToken(profile.id, profile.credentialVersion, token)
      const merged = [
        ...stored.filter(profile => !removed.has(profile.id)).map(profile => ({ ...profile, ...updates.get(profile.id) })),
        ...created,
      ]
      const order = hubRemoteProfileOrder(merged, hubScope.serverURL, remotes)
      const profiles = order ? order.map(id => merged.find(profile => profile.id === id)!) : merged
      try {
        await saveProfileSettings({
          schemaVersion: 2,
          activeProfileId: get().activeProfileId ?? hubScope.profileId,
          profiles,
          fontScale: get().fontScale,
          appearance: get().appearance,
        })
      } catch (error) {
        for (const profile of created) await deleteProfileToken(profile.id, profile.credentialVersion).catch(() => undefined)
        throw error
      }
      set(state => {
        const current = [
          ...state.profiles.filter(profile => !removed.has(profile.id)).map(profile => ({ ...profile, ...updates.get(profile.id) })),
          ...created.map(profile => publicProfile(profile, Boolean(token))),
        ]
        return { profiles: profiles.map(({ id }) => current.find(profile => profile.id === id)!) }
      })
      for (const profile of stored) {
        if (removed.has(profile.id)) void deleteProfileToken(profile.id, profile.credentialVersion).catch(() => undefined)
      }
      return complete
    })
  } catch (error) {
    if (!quiet && isCurrent()) set({ error: errorMessage(error) })
    return false
  }
}

async function acceptHealthIdentity(
  scope: ConnectionScope,
  health: Health,
  healthValidationRevision: number,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
  get: () => AppState,
): Promise<void> {
  assertHealthValidationCurrent(scope, healthValidationRevision)
  if (health.ok !== true) throw new Error('Server health check did not report ready.')
  const contract = health.api_contract_version ?? 0
  if (contract < MIN_API_CONTRACT) throw new Error(`Server upgrade required: app needs API v${MIN_API_CONTRACT}, server reports v${contract}.`)
  const identity = requiredServerIdentity(health)
  const previousHealth = get().health
  if (previousHealth && (
    previousHealth.server_identity !== health.server_identity
    || previousHealth.server_instance_id !== health.server_instance_id
    || (agentCrossChatRoutesAvailable(previousHealth) && !agentCrossChatRoutesAvailable(health))
  )) set(emptyAgentRouteState())
  await withProfileMutation(async () => {
    if (!connectionIsCurrent(scope)) return
    assertHealthValidationCurrent(scope, healthValidationRevision)
    const profile = get().profiles.find(value => value.id === scope.profileId)
    if (!profile || get().activeProfileId !== scope.profileId) throw new Error('Active server profile is missing.')
    if (profile.serverIdentity && profile.serverIdentity !== identity) {
      // A saved hub decides which server answers at `<hub>/api/remote/{id}`; moving or redeploying that remote
      // installs a fresh server there. Accept it through the same reset as "Allow a new server identity".
      const proxiedByHub = get().profiles.some(hub => normalizeServerURL(profile.serverURL).startsWith(normalizeServerURL(hub.serverURL) + HUB_PROXY_PREFIX))
      if (!proxiedByHub) throw new Error(`Server identity mismatch: expected ${profile.serverIdentity}, received ${identity}.`)
      hubIdentityResetInFlight ??= get().updateServerProfile(profile.id, { resetServerIdentity: true })
        .catch(error => { if (get().activeProfileId === profile.id) set({ error: errorMessage(error) }) })
        .finally(() => { hubIdentityResetInFlight = null })
      throw new Error(`Server identity changed from ${profile.serverIdentity} to ${identity} behind the hub. Reconnecting to the new server.`)
    }
    const duplicate = findDuplicateProfileByIdentity(get().profiles, identity, profile.id)
    if (duplicate) throw new Error(`Server identity ${identity} already belongs to ${duplicate.name}.`)
    if (profile.serverIdentity === identity && profile.serverConfigured) {
      assertHealthValidationCurrent(scope, healthValidationRevision)
      scope.client.markValidated()
      return
    }

    const sourceNamespace = scope.namespace
    // Finish any typing debounce while the source namespace is still active.
    // Otherwise its timer can fire after adoption and overwrite the canonical
    // workspace with the stale pre-migration draft snapshot it captured.
    await saveCurrentWorkspace(get)
    assertHealthValidationCurrent(scope, healthValidationRevision)
    if (!connectionIsCurrent(scope)) return
    scope.namespaceAdopting = true
    if (connectionIsCurrent(scope)) set({ workspaceAdopting: true })
    let fallbackToPurge: { namespace: string; verifiedSourceKeys: string[] } | null = null
    try {
      const workspaceState = get()
      await pinSaveQueue.catch(() => undefined).then(() => savePins(sourceNamespace, workspaceState.pins))
      assertHealthValidationCurrent(scope, healthValidationRevision)
      const updated: StoredServerProfile = { ...profile, serverIdentity: identity, serverConfigured: true, updatedAt: new Date().toISOString() }
      const targetNamespace = profileNamespace(updated)
      const migration = sourceNamespace !== targetNamespace
        ? await migrateCacheNamespace(sourceNamespace, targetNamespace)
        : null
      assertHealthValidationCurrent(scope, healthValidationRevision)
      if (!connectionIsCurrent(scope)) return
      const profiles = storedProfiles(get().profiles).map(value => value.id === profile.id ? updated : value)
      await saveProfileSettings({
        schemaVersion: 2,
        activeProfileId: profile.id,
        profiles,
        fontScale: get().fontScale,
        appearance: get().appearance,
      })
      assertHealthValidationCurrent(scope, healthValidationRevision)
      if (!connectionIsCurrent(scope)) return
      scope.namespace = targetNamespace
      const [sessions, pins, workspace, cachedModelChoices] = await Promise.all([
        loadCachedSessions(targetNamespace),
        loadPins(targetNamespace),
        loadWorkspacePreferences(targetNamespace),
        loadCachedModelChoices(targetNamespace),
      ])
      if (!connectionIsCurrent(scope)) return
      const selected = workspace.selectedSessionId && sessions.some(value => value.id === workspace.selectedSessionId)
        ? workspace.selectedSessionId
        : firstListedSession(sessions)?.id ?? null
      const snapshot = selected ? await loadSnapshot(targetNamespace, selected) : null
      if (!connectionIsCurrent(scope)) return
      subagentsRefreshInFlight.clear()
      subagentFetchLatestToken.clear()
      clearSessionMembershipTracking()
      surfaceFieldSeqs.clear()
      clearAllTerminalStatuses()
      set(state => ({
        profiles: state.profiles.map(value => value.id === profile.id
          ? publicProfile(updated, value.hasAccessToken, {
              connectionState: value.connectionState,
              cachedUnreadCount: unreadCount(sessions),
              lastConnectionError: value.lastConnectionError,
              lastConnectionCheckedAt: value.lastConnectionCheckedAt,
              serverVersion: value.serverVersion,
            })
          : value),
        serverConfigured: true,
        sessions,
        runtime: null,
        cachedModelChoices,
        surfaces: [],
        surfacesRevision: null,
        selectedSurfaceId: null,
        groupChats: [],
        groupChatsRevision: null,
        selectedGroupChatId: null,
        groupChatEvents: {},
        groupChatHasMore: {},
        groupChatLoading: false,
        pins,
        drafts: workspace.drafts,
        chatReferencesBySession: workspace.chatReferencesBySession ?? {},
        teamReferencesBySession: workspace.teamReferencesBySession ?? {},
        folderOrder: rememberedFolderOrder(workspace.folderOrder, sessions),
        folderOrderRevision: null,
        collapsedFolders: workspace.collapsedFolders,
        chatDefaults: workspace.chatDefaults ?? DEFAULT_CHAT_DEFAULTS,
        selectedSessionId: selected,
        snapshots: selected && snapshot ? { [selected]: snapshot } : {},
        subagentsBySession: {},
        reasoningStreams: {},
        subagentSnapshotMetaBySession: {},
        historyWindow: null,
        loadingOlder: {},
        filePaging: {},
        syncSessionId: selected,
        syncStatus: selected ? 'cached' : 'idle',
      }))
      if (connectionIsCurrent(scope)) {
        assertHealthValidationCurrent(scope, healthValidationRevision)
        scope.client.markValidated()
      }
      if (migration) fallbackToPurge = { namespace: sourceNamespace, verifiedSourceKeys: migration.verifiedSourceKeys }
    } finally {
      scope.namespaceAdopting = false
      if (connectionIsCurrent(scope)) set({ workspaceAdopting: false })
    }
    // The canonical copy and selecting profile metadata are already durable.
    // Source deletion is best-effort maintenance and must never keep every
    // chat row disabled or race by rewriting the now-live target namespace.
    if (fallbackToPurge) void purgeCacheNamespace(fallbackToPurge.namespace, fallbackToPurge.verifiedSourceKeys).catch(() => undefined)
  })
}

function assertHealthValidationCurrent(scope: ConnectionScope, healthValidationRevision: number): void {
  if (scope.client.validationRevision !== healthValidationRevision) {
    throw new AgentServerClientUnvalidatedError()
  }
}

function validatedRevisionIsCurrent(scope: ConnectionScope, validationRevision: number): boolean {
  return connectionIsCurrent(scope)
    && scope.client.isValidated
    && scope.client.validationRevision === validationRevision
}

function pauseReconnectForInactiveApp(
  scope: ConnectionScope,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
): boolean {
  if (!connectionIsCurrent(scope)) return true
  if (NativeAppState.currentState === 'active') return false
  // A reconnect paused after identity validation may already have launched
  // authenticated fan-out requests. Invalidate that scope so those requests
  // abort, then force one complete reconnect when the app becomes active.
  scope.client.revokeValidation()
  stopSelectedStream()
  set(state => ({
    ...emptyAgentRouteState(),
    connected: false,
    connecting: false,
    liveConnected: false,
    health: null,
    syncStatus: state.selectedSessionId ? 'cached' : state.syncStatus,
    syncError: null,
    profiles: updateProfileRuntime(state.profiles, scope.profileId, {
      connectionState: 'cached',
    }),
  }))
  return true
}

function forceValidationOffline(
  scope: ConnectionScope,
  message: string,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
): void {
  if (!connectionIsCurrent(scope)) return
  cancelHealthRetry(scope)
  scope.client.revokeValidation()
  stopSelectedStream()
  set(state => ({
    ...emptyAgentRouteState(),
    connected: false,
    connecting: false,
    liveConnected: false,
    health: null,
    error: message,
    pendingServerUpdate: null,
    cancelingServerUpdate: false,
    syncSessionId: state.selectedSessionId,
    syncStatus: state.selectedSessionId ? 'offline' : 'idle',
    syncError: state.selectedSessionId ? message : null,
    profiles: updateProfileRuntime(state.profiles, scope.profileId, {
      connectionState: 'offline',
      lastConnectionError: message,
      lastConnectionCheckedAt: Date.now(),
    }),
  }))
}

function requiredServerIdentity(health: Health): string {
  const identity = typeof health.server_identity === 'string' ? health.server_identity.trim() : ''
  if (!identity) throw new Error('Server health response is missing a stable server identity.')
  return identity
}

function healthVersion(health: Health): string | null {
  const value = health.server_version ?? health.version
  return typeof value === 'string' && value.trim() ? value.trim() : null
}

function isIdentityValidationFailure(message: string): boolean {
  const normalized = message.toLowerCase()
  return normalized.includes('server identity')
    || normalized.includes('server upgrade required')
    || normalized.includes('health contract')
    || normalized.includes('health check did not report ready')
}

function isDefinitiveValidationFailure(error: unknown, message: string): boolean {
  return (error instanceof ServerError && (error.status === 401 || error.status === 403))
    || isIdentityValidationFailure(message)
}

const SERVER_UPDATE_SCHEDULE_ID = /^[0-9a-f]{32}$/
const SERVER_UPDATE_ACTIVE_PHASES = new Set(['starting', 'checking', 'downloading', 'verifying', 'installing', 'restarting'])

function serverErrorCode(error: unknown): string | null {
  if (!(error instanceof ServerError) || !error.detail || typeof error.detail !== 'object') return null
  const code = (error.detail as { code?: unknown }).code
  return typeof code === 'string' ? code : null
}

function serverUpdatePendingError(error: unknown): boolean {
  return serverErrorCode(error) === 'server_update_pending'
}

function serverUpdateCancellationAvailable(health: Health | null): boolean {
  const capability = health?.capabilities?.server_updates
  // v6 owns the cancellation contract. `available` describes whether a new
  // signed update can be launched, not whether an existing reservation may be
  // canceled after launch prerequisites change.
  return typeof capability?.version === 'number' && capability.version >= 6
}

function serverUpdateNotice(scope: ConnectionScope, health: Health | null): PendingServerUpdateNotice {
  return {
    profileId: scope.profileId,
    profileGeneration: scope.generation,
    canCancel: serverUpdateCancellationAvailable(health),
  }
}

function pendingServerUpdateMatchesScope(notice: PendingServerUpdateNotice | null, scope: ConnectionScope): boolean {
  return notice?.profileId === scope.profileId && notice.profileGeneration === scope.generation
}

function cancelableServerUpdateScheduleId(status: ServerUpdateStatus): string | null {
  const scheduleId = typeof status.schedule_id === 'string' ? status.schedule_id.trim() : ''
  return status.phase === 'pending' && status.cancelable === true && SERVER_UPDATE_SCHEDULE_ID.test(scheduleId)
    ? scheduleId
    : null
}

function serverUpdateIsActive(status: ServerUpdateStatus): boolean {
  return SERVER_UPDATE_ACTIVE_PHASES.has(status.phase)
}

function serverUpdateUncancelableMessage(status: ServerUpdateStatus): string | null {
  if (serverUpdateIsActive(status)) {
    return status.message || 'The server update has already started. Wait for AgentsServer to reconnect, then send again.'
  }
  if (status.phase === 'pending') {
    return 'AgentsServer reported a pending update without a valid cancellation reservation. Wait for the update to finish, then send again.'
  }
  return null
}

function createProfileId(): string {
  return `server-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`
}

function storedProfiles(profiles: readonly PublicServerProfile[]): StoredServerProfile[] {
  return profiles.map(profile => ({
    id: profile.id,
    name: profile.name,
    serverURL: profile.serverURL,
    serverIdentity: profile.serverIdentity,
    serverConfigured: profile.serverConfigured,
    credentialVersion: profile.credentialVersion,
    createdAt: profile.createdAt,
    updatedAt: profile.updatedAt,
    ...(profile.sshHost ? { sshHost: profile.sshHost } : {}),
    ...(profile.hidden ? { hidden: true } : {}),
    ...(profile.secondServerURL ? { secondServerURL: profile.secondServerURL } : {}),
    ...(profile.connectProof ? { connectProof: true as const } : {}),
  }))
}

function publicProfile(
  profile: StoredServerProfile,
  hasAccessToken: boolean,
  runtime: Partial<Pick<PublicServerProfile, 'connectionState' | 'cachedUnreadCount' | 'lastConnectionError' | 'lastConnectionCheckedAt' | 'serverVersion'>> = {},
): PublicServerProfile {
  return {
    ...profile,
    hasAccessToken,
    connectionState: runtime.connectionState ?? 'cached',
    cachedUnreadCount: runtime.cachedUnreadCount ?? 0,
    lastConnectionError: runtime.lastConnectionError ?? null,
    lastConnectionCheckedAt: runtime.lastConnectionCheckedAt ?? null,
    serverVersion: runtime.serverVersion ?? null,
  }
}

async function hydratePublicProfiles(profiles: readonly StoredServerProfile[], activeProfileId: string): Promise<PublicServerProfile[]> {
  return Promise.all(profiles.map(async profile => {
    const [token, summary] = await Promise.all([
      loadProfileToken(profile.id, profile.credentialVersion),
      cachedServerSummary(profileNamespace(profile)),
    ])
    return publicProfile(profile, Boolean(token), {
      connectionState: profile.id === activeProfileId ? (summary.sessionCount ? 'cached' : 'connecting') : 'cached',
      cachedUnreadCount: summary.unreadCount,
    })
  }))
}

function updateProfileRuntime(
  profiles: readonly PublicServerProfile[],
  profileId: string,
  patch: Partial<Pick<PublicServerProfile, 'connectionState' | 'cachedUnreadCount' | 'lastConnectionError' | 'lastConnectionCheckedAt' | 'serverVersion'>>,
): PublicServerProfile[] {
  const index = profiles.findIndex(profile => profile.id === profileId)
  if (index < 0) return profiles as PublicServerProfile[]
  const current = profiles[index]
  if (Object.entries(patch).every(([key, value]) => current[key as keyof PublicServerProfile] === value)) {
    return profiles as PublicServerProfile[]
  }
  const next = [...profiles]
  next[index] = { ...current, ...patch }
  return next
}

/** The chat to open when none is chosen. A job run chat is skipped, as the sidebar does not list it. */
function firstListedSession(sessions: readonly Session[]): Session | undefined {
  return sessions.find(session => !session.archived && !session.scheduled_job_run)
}

/** The folder's newest live chat; a chat or terminal created there starts in its directory. */
function newestChatInFolder(sessions: readonly Session[], folder: string): Session | undefined {
  return sessions
    .filter(session => !session.archived && (session.folder?.trim() || 'General') === folder)
    .sort((a, b) => (b.created_at ?? '').localeCompare(a.created_at ?? ''))[0]
}

// Folders learned from loaded or refreshed sessions are persisted, so archiving
// or deleting a folder's last chat leaves the folder in place until Delete folder.
useAppStore.subscribe((state, previous) => {
  if (state.sessions === previous.sessions || state.workspaceAdopting || state.switchingProfileId) return
  // The server adds a chat's new folder to the shared folder order itself and pushes the result.
  if (sharesFolderOrder(state.health)) return
  const remembered = rememberedFolderOrder(state.folderOrder, state.sessions)
  if (remembered !== state.folderOrder) void state.setFolderOrder(remembered, state.profileGeneration)
})

useAppStore.subscribe((state, previous) => {
  if (state.connected === previous.connected && state.profileGeneration === previous.profileGeneration) return
  if (state.connected) startSessionSummaryStream()
  else stopSessionSummaryStream()
})

// One local notification when a chat's agent starts waiting for the user (a question
// or an approval), unless that chat is open in the foreground; the desktop posts the
// same native notice. The first list after a connect or a profile switch is not a change.
useAppStore.subscribe((state, previous) => {
  if (state.sessions === previous.sessions || !previous.sessions.length || state.switchingProfileId
    || state.activeProfileId !== previous.activeProfileId) return
  const wasWaiting = new Map(previous.sessions.map(session => [session.id, sessionNeedsProviderInteraction(session)]))
  for (const session of state.sessions) {
    if (session.archived || wasWaiting.get(session.id) !== false || !sessionNeedsProviderInteraction(session)) continue
    if (NativeAppState.currentState === 'active' && state.onScreenSessionId === session.id) continue
    const scope = captureConnection()
    requestNotificationPermissionOnce()
    Notifications.scheduleNotificationAsync({
      content: {
        title: session.title,
        body: `${session.backend === 'codex' ? 'Codex' : 'Claude'} is waiting for you`,
        data: { profileId: scope.profileId, serverIdentity: scope.namespace, sessionId: session.id },
      },
      trigger: null,
    }).catch(() => { /* permissions can be denied */ })
  }
})

/**
 * A terminal tab's OSC 9/777 notice, posted while the app is not in front. `surface: true` tells the
 * notification route that `sessionId` names a terminal tab, not a chat.
 */
export function notifyTerminalTab(surfaceId: string, title: string, body: string): void {
  const scope = captureConnection()
  requestNotificationPermissionOnce()
  Notifications.scheduleNotificationAsync({
    content: { title, body, data: { profileId: scope.profileId, serverIdentity: scope.namespace, sessionId: surfaceId, surface: true } },
    trigger: null,
  }).catch(() => { /* permissions can be denied */ })
}

function saveCurrentWorkspace(get: () => AppState): Promise<void> {
  const scope = captureConnection()
  if (scope.namespaceAdopting) return Promise.resolve()
  if (pendingWorkspaceSave?.scope === scope) {
    clearTimeout(pendingWorkspaceSave.timer)
    pendingWorkspaceSave = null
  }
  const state = get()
  return saveWorkspacePreferences(scope.namespace, currentWorkspacePreferences(state))
}

function scheduleCurrentWorkspaceSave(get: () => AppState): void {
  const scope = captureConnection()
  if (scope.namespaceAdopting) return
  if (pendingWorkspaceSave) clearTimeout(pendingWorkspaceSave.timer)
  const value = currentWorkspacePreferences(get())
  const timer = setTimeout(() => {
    const pending = pendingWorkspaceSave
    if (!pending || pending.timer !== timer) return
    pendingWorkspaceSave = null
    void saveWorkspacePreferences(pending.scope.namespace, pending.value).catch(() => undefined)
  }, WORKSPACE_SAVE_DEBOUNCE_MS)
  pendingWorkspaceSave = { scope, value, timer }
}

function currentWorkspacePreferences(state: AppState): WorkspacePreferences {
  return {
    selectedSessionId: isWelcomeSession(state.selectedSessionId) ? null : state.selectedSessionId,
    folderOrder: state.folderOrder,
    collapsedFolders: state.collapsedFolders,
    drafts: withoutWelcomeRecord(state.drafts),
    chatReferencesBySession: withoutWelcomeRecord(state.chatReferencesBySession),
    teamReferencesBySession: withoutWelcomeRecord(state.teamReferencesBySession),
    chatDefaults: state.chatDefaults,
  }
}

function saveProfileSettingsFromState(get: () => AppState): Promise<void> {
  return withProfileMutation(async () => {
    const state = get()
    if (!state.activeProfileId || !state.profiles.length) return
    await saveProfileSettings({
      schemaVersion: 2,
      activeProfileId: state.activeProfileId,
      profiles: storedProfiles(state.profiles),
      fontScale: state.fontScale,
      appearance: state.appearance,
    })
  })
}

function withProfileMutation<T>(operation: () => Promise<T>): Promise<T> {
  const result = profileMutationQueue.catch(() => undefined).then(operation)
  profileMutationQueue = result.then(() => undefined, () => undefined)
  return result
}

function serverProfileConnectionChanges(
  profile: Pick<StoredServerProfile, 'serverURL'>,
  patch: UpdateServerProfileInput,
): boolean {
  return (
    (patch.serverURL !== undefined && normalizeServerURL(patch.serverURL) !== normalizeServerURL(profile.serverURL))
    || patch.accessToken !== undefined
    || patch.serverIdentity !== undefined
    || patch.resetServerIdentity === true
  )
}

function assertNoSendInFlightForServerMutation(
  set: (value: Partial<AppState>) => void,
  get: () => AppState,
): void {
  if (
    sendPromptInFlight.size === 0
    && get().sendingSessionIds.size === 0
    && Object.keys(get().turnAdmissionTokens).length === 0
  ) return
  const error = new SendInFlightServerMutationError()
  set({ error: error.message })
  throw error
}

async function withActiveConnectionMutation<T>(
  set: (value: Partial<AppState>) => void,
  get: () => AppState,
  operation: () => Promise<T>,
): Promise<T> {
  if (activeConnectionMutationDepth > 0) return operation()
  assertNoSendInFlightForServerMutation(set, get)
  activeConnectionMutationDepth += 1
  try {
    return await operation()
  } finally {
    activeConnectionMutationDepth -= 1
  }
}

/** Latest record per subagent id wins by seq; returns `bySession` itself when nothing is newer so subscribers keep their reference. */
function withSubagentStates(
  bySession: Record<string, Record<string, Event>>,
  sessionId: string,
  incoming: readonly Event[],
): Record<string, Record<string, Event>> {
  const current = bySession[sessionId] ?? {}
  let next: Record<string, Event> | null = null
  for (const event of incoming) {
    const id = event.subagent_id
    if (!id || event.type !== 'subagent_state') continue
    const existing = (next ?? current)[id]
    // A Cursor record that differs at an equal seq is newer: the sub-agent's type, id, steps and answer come from
    // the CLI's store, between the chat's own events. The desktop's cache replaces such a row the same way.
    if (existing && (existing.seq > event.seq || existing.seq === event.seq
      && (event.backend !== 'cursor' || JSON.stringify(existing) === JSON.stringify(event)))) continue
    next ??= { ...current }
    next[id] = event
  }
  return next ? { ...bySession, [sessionId]: next } : bySession
}

/** The open chat's loaded timeline while a turn of it runs: a child the turn starts shows up there first. */
function openChatEventsWhileActive(state: AppState): Event[] | undefined {
  const sessionId = state.selectedSessionId
  return sessionId && state.activeSessionIds.has(sessionId) ? state.snapshots[sessionId]?.events : undefined
}

function stopSubagentPoll(): void {
  if (!subagentPoll) return
  clearInterval(subagentPoll.timer)
  subagentPoll = null
}

function reconcileSubagentPoll(state: AppState, previous?: AppState): void {
  const sessionId = state.selectedSessionId
  // Polled only while a child runs. During a turn its Agent or spawn_agent tool shows the child first; a child
  // outlives its turn (a Claude background agent, a Codex collaborator), and then the server's states keep the poll.
  const states = sessionId ? Object.values(state.subagentsBySession[sessionId] ?? {}) : []
  const owner = sessionId ? state.snapshots[sessionId]?.session.backend : undefined
  const liveChild = sessionId
    ? subagentsFromEvents([...openChatEventsWhileActive(state) ?? [], ...states], owner === 'claude' || owner === 'codex' || owner === 'cursor' || owner === 'gemini' ? owner : undefined).some(isSubagentActive)
    : false
  const wanted = sessionId && state.connected && liveChild ? sessionId : null
  // When a turn ends or polling stops, fetch once more: final child statuses arrive after either. The turn-end fetch
  // also finds a child the turn's events never showed.
  const turnEnded = previous !== undefined && sessionId !== null && sessionId === previous.selectedSessionId
    && previous.activeSessionIds.has(sessionId) && !state.activeSessionIds.has(sessionId)
  const wasPolling = subagentPoll !== null && subagentPoll.sessionId === sessionId
  if (sessionId && !wanted && (turnEnded || wasPolling)) void state.refreshSubagents(sessionId)
  if (NativeAppState.currentState !== 'active') {
    stopSubagentPoll()
    return
  }
  if (subagentPoll?.sessionId === wanted) return
  stopSubagentPoll()
  if (!wanted) return
  subagentPoll = {
    sessionId: wanted,
    timer: setInterval(() => {
      if (NativeAppState.currentState === 'active') void useAppStore.getState().refreshSubagents(wanted)
    }, SUBAGENT_POLL_MS),
  }
}

// The 5 s subagent poll is a derived effect of (open chat, its children,
// connection); reconcile it from the store rather than from every writer of
// activeSessionIds. Only the open chat has a stream and a strip on screen.
useAppStore.subscribe((state, previous) => {
  if (
    state.selectedSessionId === previous.selectedSessionId
    && state.activeSessionIds === previous.activeSessionIds
    && state.connected === previous.connected
    && state.subagentsBySession === previous.subagentsBySession
    && openChatEventsWhileActive(state) === openChatEventsWhileActive(previous)
  ) return
  reconcileSubagentPoll(state, previous)
})

// Warming (lib/chat-warming): the cached timelines of chats nobody has open follow the server a small page at a time,
// so opening one later reads only its newest rows. One request at a time, paced, only in the foreground, and never
// while the user loads, scrolls or sends. Its reads never mark a chat read.
const WARMING_START_MS = 3_000
const WARMING_QUIET_MS = 3_000
// Reading one cached timeline from disk to learn where it ends; the next one waits this long.
const WARMING_DISK_STEP_MS = 250
// A chat just brought up to the server's newest row waits this long before it is read again, so a chat whose turn
// keeps running is caught up twice a minute, not on every new row, and the other chats get their turn.
const WARMING_CHAT_COOLDOWN_MS = 30_000
/** Where each chat's cached timeline ends, by `namespace\nchat id`; null when this device has none. */
const warmCursors = new Map<string, number | null>()
/** Chats whose last read failed or brought no progress, with the chat list's latest sequence at the time. */
const warmStalled = new Map<string, number>()
/** When each chat was last brought up to the server's newest row. */
const warmCaughtUpAt = new Map<string, number>()
const warming = {
  timer: null as ReturnType<typeof setTimeout> | null,
  running: false,
  /** A chat list change arrived during a step: look again even if that step found nothing. */
  rekick: false,
  /** The connection the pause and the byte budget below belong to. */
  generation: 0,
  pauseMs: 0,
  /** Bytes read and not yet drained by the budget (lib/chat-warming), as of `at`. */
  budget: { level: 0, at: 0 },
}
let lastUserScrollAt = 0

/** A list the user scrolls reports it; warming waits until the scrolling has settled. */
export function noteUserScroll(): void {
  lastUserScrollAt = Date.now()
}

function cancelWarming(): void {
  if (warming.timer) {
    clearTimeout(warming.timer)
    warming.timer = null
  }
  warming.rekick = false
}

function scheduleWarming(delayMs: number): void {
  if (NativeAppState.currentState !== 'active') return
  if (warming.running) warming.rekick = true
  if (warming.timer || warming.running) return
  warming.timer = setTimeout(() => {
    warming.timer = null
    warming.running = true
    warming.rekick = false
    void warmingStep()
      .catch(() => null)
      .then(next => {
        warming.running = false
        if (next !== null) scheduleWarming(next)
        else if (warming.rekick) scheduleWarming(WARMING_START_MS)
      })
  }, delayMs)
  // load-bearing under Node (the store tests): a pending warming step must not keep the process alive.
  ;(warming.timer as { unref?: () => void }).unref?.()
}

/** One step of the warming: the delay before the next step, or null to wait for the next chat list change. */
async function warmingStep(): Promise<number | null> {
  const state = useAppStore.getState()
  const scope = captureConnection()
  if (NativeAppState.currentState !== 'active' || !state.connected || state.switchingProfileId || state.workspaceAdopting || !scope.client.isValidated) return null
  // A server before session_prefetch_v1 would take every warming read for an open.
  if (state.health?.capabilities?.session_prefetch_v1?.available !== true) return null
  // The user's own requests come first.
  if (syncInFlight || olderPageInFlight.size || state.loadingSessionId || state.sendingSessionIds.size
    || Date.now() - lastUserScrollAt < WARMING_QUIET_MS) return WARMING_QUIET_MS
  if (warming.generation !== scope.generation) {
    warming.generation = scope.generation
    warming.pauseMs = 0
    warming.budget = { level: 0, at: 0 }
  }
  const pace = hubProxyRemoteId(scope.client.baseURL) === null ? DIRECT_WARMING_PACE : REMOTE_WARMING_PACE
  const now = Date.now()
  const wait = warmingBudgetWaitMs(warming.budget.level, warming.budget.at, now, pace.bytesPerMinute)
  if (wait > 0) return wait
  // Set when the only chats behind wait out their pause: the step after it reads the first one.
  let cooldownWait: number | null = null
  for (const session of warmChatOrder(state.sessions, state.selectedSessionId)) {
    const key = `${scope.namespace}\n${session.id}`
    const listed = session.latest_event_seq ?? 0
    const loaded = state.snapshots[session.id]
    if (loaded) warmCursors.set(key, snapshotLatestSeq(loaded))
    const cursor = warmCursors.get(key)
    if (cursor === undefined) {
      // Only chats with a timeline on this device are kept warm. Reading one is this step's work.
      const cached = await loadSnapshot(scope.namespace, session.id)
      warmCursors.set(key, cached ? snapshotLatestSeq(cached) : null)
      return WARMING_DISK_STEP_MS
    }
    if (warmTimelineStreams.has(session.id)) continue
    if (cursor === null || listed <= cursor || warmStalled.get(key) === listed) continue
    const caughtUpAt = warmCaughtUpAt.get(key) ?? 0
    if (now - caughtUpAt < WARMING_CHAT_COOLDOWN_MS) {
      cooldownWait = Math.min(cooldownWait ?? Infinity, caughtUpAt + WARMING_CHAT_COOLDOWN_MS - now)
      continue
    }
    const started = Date.now()
    try {
      const { bytes, latestSeq } = await warmChat(scope, session.id, pace)
      const done = Date.now()
      warming.budget = { level: drainedWarmingBytes(warming.budget.level, warming.budget.at, done, pace.bytesPerMinute) + bytes, at: done }
      warming.pauseMs = nextWarmingPause(pace, warming.pauseMs, done - started)
      if (latestSeq <= cursor) warmStalled.set(key, listed)
      if (latestSeq >= listed) warmCaughtUpAt.set(key, done)
    } catch (error) {
      if (isStaleConnectionError(error, scope)) return null
      // The chat waits for its next change, and the next request backs off as after a slow answer.
      warmStalled.set(key, listed)
      warming.pauseMs = nextWarmingPause(pace, warming.pauseMs, pace.slowMs)
    }
    return warming.pauseMs
  }
  return cooldownWait
}

/**
 * Brings one chat's cached timeline closer to the server's: the page after it, or, for a backlog longer than an open
 * merges, the window the chat shows on open (older history stays on demand). Returns the bytes read and the new end.
 */
async function warmChat(scope: ConnectionScope, sessionId: string, pace: WarmingPace): Promise<{ bytes: number; latestSeq: number }> {
  const { getState: get, setState: set } = useAppStore
  const before = get().snapshots[sessionId]
  const cached = before ?? await loadSnapshot(scope.namespace, sessionId)
  if (!cached) return { bytes: 0, latestSeq: 0 }
  const eventIdsAtStart = new Set(cached.events.map(event => event.id))
  const after = snapshotLatestSeq(cached)
  let page = await scope.client.sessionPage(sessionId, { after, limit: pace.pageLimit, tail: false, visible: true, prefetch: true })
  let bytes = JSON.stringify(page).length
  const historyDiverged = timelineHistoryDiverged(cached, page)
  let fetchedFullTail = false
  let fullTailSemanticPaging: boolean | null = null
  if (historyDiverged || (page.latest_seq ?? after) < after || rawEventSpan(page.events) + (page.events_omitted_after ?? 0) > TAIL_LIMIT) {
    if (NativeAppState.currentState !== 'active') return { bytes, latestSeq: after }
    const semantic = supportsSemanticTimelinePaging(get().health, scope.client)
    ;({ page, semanticPaging: fullTailSemanticPaging } = await fetchTimelineTail(scope, sessionId, semantic, { prefetch: true }))
    bytes += JSON.stringify(page).length
    fetchedFullTail = true
  }
  // The open chat's sync owns its timeline, and anything that changed it meanwhile (an open, a send) is newer.
  const current = get().snapshots[sessionId]
  if (!connectionIsCurrent(scope) || get().selectedSessionId === sessionId || current !== before) {
    return { bytes, latestSeq: snapshotLatestSeq(current ?? cached) }
  }
  // The snapshot keeps its own session: a warming read changes nothing the chat list shows, unread included.
  const next = snapshotFromPage(cached, page, { session: cached.session, fetchedFullTail, fullTailSemanticPaging, historyDiverged, eventIdsAtStart })
  // In place and with its time: a warmed chat must not push the open chat, or the one just left, out of memory.
  if (current) set(state => ({ snapshots: { ...state.snapshots, [sessionId]: { ...next, cachedAt: current.cachedAt } } }))
  const latestSeq = snapshotLatestSeq(next)
  warmCursors.set(`${scope.namespace}\n${sessionId}`, latestSeq)
  await saveSnapshot(scope.namespace, next)
  return { bytes, latestSeq }
}

// A new chat list, a connection, or a health check (whose capabilities decide whether warming runs at all).
useAppStore.subscribe((state, previous) => {
  if (state.sessions !== previous.sessions || state.health !== previous.health || (state.connected && !previous.connected)) scheduleWarming(WARMING_START_MS)
})

function stopForegroundRefreshTimer(): void {
  if (refreshTimer) clearInterval(refreshTimer)
  refreshTimer = null
}

async function reloadRuntimeIfUnchanged(
  get: () => AppState,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
  previous: RuntimeCatalog | null = null,
  force = false,
): Promise<void> {
  if (!get().connected || NativeAppState.currentState !== 'active' || get().runtime !== previous) return
  const scope = captureConnection()
  const revision = scope.client.validationRevision
  if (!force && scope.catalogRead?.revision === revision) return scope.catalogRead.promise
  const current = () => scope.catalogRead?.promise === promise && connectionIsCurrent(scope) && NativeAppState.currentState === 'active'
  const activeRevisionAtRequest = activeSessionRevision
  const promise: Promise<void> = (async () => {
    try {
      const health = force ? await scope.client.health() : null
      if (health) {
        if (!current()) return
        await acceptHealthIdentity(scope, health, revision, set, get)
        if (!current()) return
      }
      const acceptedRevision = scope.client.validationRevision
      const runtime = await scope.client.runtimeCatalog(force)
      // A newer Retry owns both live and persisted choices, even on the same connection.
      if (!current() || !validatedRevisionIsCurrent(scope, acceptedRevision) || get().runtime !== previous) return
      runtimeServerInstance = (health ?? get().health)?.server_instance_id
      void saveCachedModelChoices(scope.namespace, runtime).catch(() => undefined)
      if (!health) {
        set({ runtime, cachedModelChoices: null })
        return
      }
      // A recheck's diagnostic is newer than the health snapshot taken before probing.
      const refreshedRuntimes = { ...(health.runtimes ?? {}) }
      for (const [backend, entry] of Object.entries(runtime.backends ?? {})) {
        if (entry?.diagnostic) refreshedRuntimes[backend] = entry.diagnostic
      }
      const nextHealth = Object.keys(refreshedRuntimes).length ? { ...health, runtimes: refreshedRuntimes } : health
      set(state => ({
        runtime,
        cachedModelChoices: null,
        health: nextHealth,
        activeSessionIds: reconcileHealthActiveSessions(nextHealth, state.activeSessionIds, activeRevisionAtRequest, activeSessionRevision),
        error: null,
      }))
    } catch (error) {
      if (!force || !current() || isStaleConnectionError(error, scope)) return
      const message = errorMessage(error)
      if (isDefinitiveValidationFailure(error, message)) forceValidationOffline(scope, message, set)
      else set({ error: message })
    }
  })()
  scope.catalogRead = { revision, promise }
  try { await promise } finally {
    if (scope.catalogRead?.promise === promise) scope.catalogRead = undefined
  }
}

function cancelHealthRetry(scope: ConnectionScope): void {
  if (!scope.healthRetry) return
  clearTimeout(scope.healthRetry.timer)
  scope.healthRetry = undefined
}

// Revoking validation stops the streams' own retries. Probe just this server until it recovers.
function scheduleHealthRetry(scope: ConnectionScope, error: unknown): void {
  if (isDefinitiveValidationFailure(error, errorMessage(error)) || !syncFailureIsTransient(error)) return
  const retry = () => {
    if (!connectionIsCurrent(scope) || scope.healthRetry?.timer !== timer) return
    const state = useAppStore.getState()
    if (NativeAppState.currentState !== 'active' || state.switchingProfileId || !shouldAutoConnectServer(state)) {
      cancelHealthRetry(scope)
      return
    }
    if (state.connected) void state.refreshSessions(scope.generation)
    else void state.reconnect()
  }
  const delay = Math.min(8_000, 1_000 * 2 ** (scope.healthFailures - 1))
  const timer = setTimeout(retry, delay)
  scope.healthRetry = { timer, retry }
}

function startForegroundRefreshTimer(get: () => AppState, set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void): void {
  if (refreshTimer || NativeAppState.currentState !== 'active') return
  refreshTimer = setInterval(() => {
    if (NativeAppState.currentState !== 'active' || !shouldAutoConnectServer(get())) return
    // Separate flags: a slow inactive server must not hold back the active server's refresh.
    // Skip inactive host probes while the active chat is still reconnecting or syncing.
    if (!inactiveProbeInFlight && !reconnectInFlight && !syncInFlight && get().syncStatus !== 'syncing') {
      inactiveProbeInFlight = true
      void get().probeInactiveProfiles().finally(() => { inactiveProbeInFlight = false })
    }
    if (periodicRefreshInFlight || activeConnection.healthRetry || reconnectInFlight) return
    periodicRefreshInFlight = true
    const operation = get().connected ? get().refreshSessions() : get().reconnect()
    reloadRuntimeIfUnchanged(get, set)
    void operation.finally(() => { periodicRefreshInFlight = false })
  }, FOREGROUND_REFRESH_MS)
}

function flushPendingLiveSnapshotSave(): Promise<void> {
  const pending = pendingLiveSnapshotSave
  if (!pending) return Promise.resolve()
  clearTimeout(pending.timer)
  pendingLiveSnapshotSave = null
  return saveSnapshot(pending.scope.namespace, pending.snapshot).catch(() => undefined)
}

function scheduleLiveSnapshotSave(scope: ConnectionScope, snapshot: Snapshot, immediate: boolean): void {
  const pending = pendingLiveSnapshotSave
  if (pending && (pending.scope.namespace !== scope.namespace || pending.snapshot.session.id !== snapshot.session.id)) {
    void flushPendingLiveSnapshotSave()
  }
  if (immediate) {
    if (pendingLiveSnapshotSave) {
      clearTimeout(pendingLiveSnapshotSave.timer)
      pendingLiveSnapshotSave = null
    }
    void saveSnapshot(scope.namespace, snapshot).catch(() => undefined)
    return
  }
  if (pendingLiveSnapshotSave) clearTimeout(pendingLiveSnapshotSave.timer)
  const timer = setTimeout(() => {
    if (pendingLiveSnapshotSave?.timer !== timer) return
    void flushPendingLiveSnapshotSave()
  }, LIVE_SNAPSHOT_SAVE_DEBOUNCE_MS)
  pendingLiveSnapshotSave = { scope, snapshot, timer }
}

function cancelSyncRecovery(set?: (value: Partial<AppState>) => void): void {
  if (syncRecovery?.timer) clearTimeout(syncRecovery.timer)
  syncRecovery = null
  set?.({ syncRetryAttempt: 0, syncRetryAt: null })
}

function scheduleSyncRecovery(
  scope: ConnectionScope,
  sessionId: string,
  epoch: number,
  get: () => AppState,
  set: (value: Partial<AppState>) => void,
): void {
  if (NativeAppState.currentState !== 'active' || !connectionIsCurrent(scope) || get().selectedSessionId !== sessionId || epoch !== selectionEpoch) return
  const key = `${scope.generation}:${sessionId}:${epoch}`
  const attempt = syncRecovery?.key === key ? syncRecovery.attempt : 0
  if (attempt >= SYNC_RECOVERY_DELAYS_MS.length) {
    syncRecovery = null
    set({ syncStatus: 'error', syncRetryAttempt: SYNC_RECOVERY_DELAYS_MS.length, syncRetryAt: null })
    return
  }
  if (syncRecovery?.timer) return
  const baseDelay = SYNC_RECOVERY_DELAYS_MS[attempt]
  const delay = Math.min(30_000, Math.max(500, Math.round(baseDelay * (0.9 + Math.random() * 0.2))))
  const retryAt = Date.now() + delay
  const timer = setTimeout(() => {
    if (syncRecovery?.key !== key || syncRecovery.timer !== timer) return
    syncRecovery = { key, attempt: attempt + 1, timer: null }
    if (NativeAppState.currentState !== 'active' || !connectionIsCurrent(scope) || get().selectedSessionId !== sessionId || epoch !== selectionEpoch) {
      cancelSyncRecovery(set)
      return
    }
    void get().syncSelectedSession('recovery')
  }, delay)
  syncRecovery = { key, attempt, timer }
  set({ syncRetryAttempt: attempt + 1, syncRetryAt: retryAt })
}

function syncFailureIsTransient(error: unknown): boolean {
  if (error instanceof ServerError) return [408, 425, 429].includes(error.status) || error.status >= 500
  if (error instanceof WebSocketConnectionError) {
    if ([4401, 4404, 4409].includes(error.code) || error.fatal) return false
    return true
  }
  if (error instanceof AgentServerClientDisposedError || error instanceof AgentServerClientUnvalidatedError) return false
  if (error instanceof Error && error.name === 'TimeoutError') return true
  const message = errorMessage(error).toLowerCase()
  return /network|timeout|timed out|connection|fetch failed|socket|temporar|offline|unreachable/.test(message)
}

function installAppLifecycle(
  get: () => AppState,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
): void {
  stopForegroundRefreshTimer()
  if (NativeAppState.currentState === 'active') {
    startForegroundRefreshTimer(get, set)
    startSessionSummaryStream()
  } else {
    stopSelectedStream()
    stopSessionSummaryStream()
    set(state => ({
      connecting: false,
      liveConnected: false,
      syncStatus: state.selectedSessionId ? (state.connected ? 'cached' : 'offline') : state.syncStatus,
    }))
  }
  if (appStateSubscription) return
  // NetInfo's first report is the network the app started on, where the second address proves itself first. A later
  // change voids every proven second address: the same LAN address may be another device there.
  NetInfo.addEventListener(network => {
    const details = network.details && 'ipAddress' in network.details ? network.details : null
    const fingerprint = `${network.type}|${network.isConnected}|${details?.ipAddress ?? ''}|${details && 'bssid' in details ? details.bssid ?? '' : ''}`
    if (fingerprint === networkFingerprint) return
    if (networkFingerprint !== null) {
      networkGeneration += 1
      failedSecondAddressProfileIds.clear()
      forgetSecondAddresses()
      if (network.isConnected && NativeAppState.currentState === 'active') {
        activeConnection.healthRetry?.retry()
        activeConnection.client.nudgeStreams()
      }
    }
    networkFingerprint = fingerprint
    void routeActiveConnection()
  })
  appStateSubscription = NativeAppState.addEventListener('change', nextState => {
    if (nextState !== 'active') {
      // The network may change unseen while the app is away: a second address proves itself again on the app's
      // return. Its client is closed (addressOpen) from now on, and requests already on their way there are aborted.
      provenSecondAddresses.clear()
      failedSecondAddressProfileIds.clear()
      const revokedSecondAddress = usesSecondAddress(activeConnection)
      if (revokedSecondAddress) activeConnection.client.revokeValidation()
      cancelHealthRetry(activeConnection)
      cancelSyncRecovery(set)
      stopForegroundRefreshTimer()
      stopSubagentPoll()
      cancelWarming()
      stopSelectedStream()
      stopGroupChatStream()
      if (pendingSessionRowRefresh) {
        clearTimeout(pendingSessionRowRefresh.timer)
        pendingSessionRowRefresh = null
      }
      if (pendingJobsRefreshTimer) {
        clearTimeout(pendingJobsRefreshTimer)
        pendingJobsRefreshTimer = null
      }
      void rustSuspendTransportAsync()
      const state = get()
      if (activeConnection.client.isValidated && !revokedSecondAddress
        && state.health?.capabilities?.session_summary_events_v1?.available) {
        backgroundTurnIds = new Set([...state.activeSessionIds, ...state.sendingSessionIds])
      }
      if (!backgroundTurnIds.size) {
        stopSessionSummaryStream()
      } else {
        // Bound background summary socket lifetime so long-running goals/daemons cannot keep
        // the radio awake overnight; foreground return reconciles missed sessions immediately.
        armBackgroundSummaryCapTimer()
      }
      if (readReceiptTimer) clearTimeout(readReceiptTimer)
      readReceiptTimer = null
      set(state => ({
        connected: revokedSecondAddress ? false : state.connected,
        connecting: false,
        liveConnected: false,
        syncStatus: state.selectedSessionId ? (state.connected && !revokedSecondAddress ? 'cached' : 'offline') : state.syncStatus,
      }))
      if (get().activeProfileId) void saveCurrentWorkspace(get).catch(() => undefined)
      return
    }
    clearBackgroundSummaryCapTimer()
    startForegroundRefreshTimer(get, set)
    reconcileSubagentPoll(get())
    // Nothing waits on a connection at a second address until the address proves itself again.
    if (usesSecondAddress(activeConnection)) set({ connected: false, liveConnected: false })
    startSessionSummaryStream()
    const currentGroupId = get().selectedGroupChatId
    if (currentGroupId && get().connected && activeConnection.client.isValidated) {
      const existingEvents = get().groupChatEvents[currentGroupId] ?? []
      const lastSeq = existingEvents.length ? existingEvents[existingEvents.length - 1]!.seq : 0
      startGroupChatStream(captureConnection(), currentGroupId, lastSeq)
    }
    if (!shouldAutoConnectServer(get())) return
    void (async () => {
      await repairSelectedSnapshotFromCache(get, set)
      // Only a connection at the second address waits for the proof; the primary carries on while it runs.
      if (usesSecondAddress(activeConnection)) await routeActiveConnection()
      else void routeActiveConnection()
      if (NativeAppState.currentState !== 'active') return
      const reconnecting = !get().connected
      if (!reconnecting) {
        // refreshSessions reads the server's health, then the chat list. The open chat's catch-up starts first and
        // holds sync priority so background reads (surfaces, group chats, runtime catalog, files, composer hooks)
        // yield OkHttp's 5-connection host pool until the open chat's timeline page lands and its stream opens.
        // refreshSessions still launches beside it so markRead waits for the list and identity changes still fence.
        void get().syncSelectedSession('recovery')
        await get().refreshSessions()
        reloadRuntimeIfUnchanged(get, set)
      } else await get().reconnect()
      const selectedSessionId = get().selectedSessionId
      const selectedSyncInFlight = Boolean(
        selectedSessionId
        && syncInFlight?.sessionId === selectedSessionId
        && syncInFlight.epoch === selectionEpoch,
      )
      if (
        // Only after a reconnect: the other branch has started the catch-up, and one that failed retries by itself.
        reconnecting
        && NativeAppState.currentState === 'active'
        && get().connected
        && selectedSessionId
        && !hasSelectedStream(selectedSessionId)
        && !selectedSyncInFlight
      ) {
        await get().syncSelectedSession('foreground')
      }
      // After the open chat's catch-up: chats nobody has open may have moved while the app was away.
      scheduleWarming(WARMING_START_MS)
    })()
  })
}

function applyLiveEvent(
  scope: ConnectionScope,
  event: Event,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
  get: () => AppState,
  preceding: Event[] = [],
): void {
  if (!connectionIsCurrent(scope)) return
  const sessionId = event.session_id
  // The turn ran, so a send whose response was lost is confirmed; the same text sent again is a new message.
  if (event.type === 'turn_started') unconfirmedTurnRequests.delete(`${scope.profileId}:${sessionId}`)
  // Subagent state has its own slice; the timeline path below drops it as internal.
  if (event.type === 'subagent_state') set(state => ({ subagentsBySession: withSubagentStates(state.subagentsBySession, sessionId, [event]) }))
  const nativeSteerSupersession = isNativeSteerSupersession(event)
  const terminalEvent = ['turn_finished', 'turn_stopped', 'error'].includes(event.type) && !nativeSteerSupersession
  const standaloneRunSessionId = !isImportedHistoryRecord(event)
    && !isImportedProviderControlMetadata(event)
    && (event.type === 'job_ran' || event.type === 'job_finished')
    && typeof event.run_session_id === 'string'
    && event.run_session_id.trim()
    && event.run_session_id.trim() !== sessionId
    ? event.run_session_id.trim()
    : null
  if (event.type === 'turn_started' || event.type === 'process_started' || terminalEvent || standaloneRunSessionId) {
    activeSessionRevision += 1
  }
  // A tool or control can close a batch after its last visible reply. Keep
  // the reply's unread marker and read receipt independent of that last packet.
  let activity = isAgentActivityEvent(event) ? event : undefined
  for (let i = preceding.length - 1; !activity && i >= 0; i--) {
    if (preceding[i].type === 'assistant_text') activity = preceding[i]
  }
  const metadata = SESSION_METADATA_PASSIVE_EVENT_TYPES.has(event.type) ? activity : event
  set(state => {
    const snapshot = state.snapshots[sessionId]
    let active = state.activeSessionIds
    if ((event.type === 'turn_started' || event.type === 'process_started') && !active.has(sessionId)) {
      active = new Set(active)
      active.add(sessionId)
    } else if (terminalEvent && active.has(sessionId)) {
      active = new Set(active)
      active.delete(sessionId)
    } else if (standaloneRunSessionId && event.type === 'job_ran' && !active.has(standaloneRunSessionId)) {
      active = new Set(active)
      active.add(standaloneRunSessionId)
    } else if (standaloneRunSessionId && event.type === 'job_finished' && active.has(standaloneRunSessionId)) {
      active = new Set(active)
      active.delete(standaloneRunSessionId)
    }
    const updatedSessions = metadata
      ? state.sessions.map(session => session.id === sessionId ? {
          ...session,
          latest_event_seq: Math.max(session.latest_event_seq ?? 0, metadata.seq),
          latest_event_at: metadata.ts,
          latest_event_type: metadata.type,
          ...(activity ? {
            latest_agent_event_seq: Math.max(session.latest_agent_event_seq ?? 0, activity.seq),
            latest_agent_event_at: activity.ts,
            latest_agent_event_type: activity.type,
          } : {}),
        } : session)
      : state.sessions
    // The goal bar of the chat on screen follows its gemini_goal_changed events. A chat off screen gets its goal with
    // its list row, which has every event up to the row's latest.
    const before = state.sessions.find(session => session.id === sessionId)
    const sessions = event.type === 'gemini_goal_changed' && before?.backend === 'gemini' && event.seq > (before.latest_event_seq ?? 0)
      ? updatedSessions.map(session => session.id === sessionId ? { ...session, gemini_goal: event.goal ?? null } : session)
      : updatedSessions
    const profiles = metadata
      ? updateProfileRuntime(state.profiles, scope.profileId, { cachedUnreadCount: unreadCount(sessions) })
      : state.profiles
    const selectedSync = state.selectedSessionId === sessionId ? {
      syncSessionId: sessionId,
      syncStatus: 'live' as const,
      syncError: null,
      liveConnected: true,
      lastTimelineSyncAt: Date.now(),
    } : {}
    if (!snapshot) return { activeSessionIds: active, sessions, profiles, ...selectedSync }
    const next = ingestSnapshot(snapshot, { events: [...preceding, event] })
    const queuedRunStatus = queuedRunStatusForEvent(state.queuedRunStatus, sessionId, next.queuedTurns, event)
    // Queue, job and subagent bookkeeping update their own projections; an event that left the
    // snapshot untouched keeps its reference stable so long chats do not re-render.
    if (next === snapshot) return { queuedRunStatus, activeSessionIds: active, sessions, profiles, ...selectedSync }
    scheduleLiveSnapshotSave(scope, next, terminalEvent || event.type === 'history_rewound')
    return {
      snapshots: snapshotMapWith(state.snapshots, sessionId, next, state.selectedSessionId),
      queuedRunStatus,
      activeSessionIds: active,
      sessions,
      profiles,
      ...selectedSync,
    }
  })
  if (
    event.type.endsWith('_interaction_requested')
    || event.type.endsWith('_interaction_resolved')
    || [
      'turn_finished',
      'artifact_created',
      'file_uploaded',
    ].includes(event.type)
  ) scheduleSessionRowRefresh(scope, sessionId, set, get)
  if (event.type === 'history_rewound') {
    // The removed turns' children are gone server-side; invalidate any pre-rewind in-flight
    // fetch and refetch cleanly for the new history revision (R2-16).
    nextSubagentFetchToken(sessionId)
    subagentsRefreshInFlight.delete(sessionId)
    set(state => {
      const subagentsBySession = { ...state.subagentsBySession }
      delete subagentsBySession[sessionId]
      const subagentSnapshotMetaBySession = { ...state.subagentSnapshotMetaBySession }
      delete subagentSnapshotMetaBySession[sessionId]
      return { subagentsBySession, subagentSnapshotMetaBySession }
    })
    void get().refreshSubagents(sessionId)
  }
  if (event.type.startsWith('job_')) scheduleJobsRefresh(scope, get)
  if (
    (event.type === 'queue_snapshot'
    && event.positions?.length
    && !(get().snapshots[sessionId]?.queuedTurns.length))
    || crossChatQueueRefreshSessionId(event) === sessionId
  ) void refreshQueueAfterSparseSnapshot(scope, sessionId, set, get)
  if (
    NativeAppState.currentState === 'active'
    && get().selectedSessionId === sessionId
    && activity
  ) scheduleReadReceipt(scope, sessionId, get)
  // The chat on screen is the only one with a live stream; its turn ends
  // notify here while the app is in the background. Other chats notify from
  // the health poll transition in refreshSessions.
  if (NativeAppState.currentState !== 'active' && isTurnEndNotificationEvent(event)) {
    const session = get().sessions.find(value => value.id === sessionId)
    if (session) void notifyOnce(scope, session, event.run_id?.trim() || event.id)
  }
}

function scheduleSessionRowRefresh(
  scope: ConnectionScope,
  sessionId: string,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
  get: () => AppState,
): void {
  const pending = pendingSessionRowRefresh?.scope === scope ? pendingSessionRowRefresh : null
  if (pendingSessionRowRefresh) clearTimeout(pendingSessionRowRefresh.timer)
  const sessionIds = pending?.sessionIds ?? new Set<string>()
  sessionIds.add(sessionId)
  const timer = setTimeout(() => {
    if (pendingSessionRowRefresh?.timer !== timer) return
    pendingSessionRowRefresh = null
    for (const id of sessionIds) void refreshSessionRow(scope, id, set, get)
  }, LIVE_EVENT_REFRESH_DEBOUNCE_MS)
  pendingSessionRowRefresh = { scope, sessionIds, timer }
}

/**
 * Re-reads one chat's list row after a live event changed server-side fields
 * the event itself does not carry (title, pending interactions, backend lock).
 * Replaces the whole-list refresh that used to follow each such event.
 */
async function refreshSessionRow(
  scope: ConnectionScope,
  sessionId: string,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
  get: () => AppState,
): Promise<void> {
  if (NativeAppState.currentState !== 'active' || !get().connected || !connectionIsCurrent(scope)) return
  const validationRevision = scope.client.validationRevision
  const sessionRead = sessionMutations.captureRead()
  // GET /api/sessions/{id} is the only route that returns a single session.
  // Paging after the newest known event keeps the response to the session
  // object plus at most one event the stream has already delivered.
  const after = Math.max(get().snapshots[sessionId]?.latestSeq ?? 0, streamLatestSeqFor(sessionId))
  let incoming: Session
  try {
    incoming = (await scope.client.sessionPage(sessionId, { after, limit: 1, tail: false })).session
  } catch (error) {
    if (isStaleConnectionError(error, scope)) return
    const message = errorMessage(error)
    if (isDefinitiveValidationFailure(error, message)) forceValidationOffline(scope, message, set)
    return
  }
  if (!validatedRevisionIsCurrent(scope, validationRevision)) return
  let changed = false
  set(state => {
    const sessions = state.sessions.map(value => value.id === sessionId ? sessionMutations.reconcileIncoming(value, incoming, sessionRead) : value)
    changed = sessions.some((value, index) => value !== state.sessions[index])
    return changed
      ? { sessions, profiles: updateProfileRuntime(state.profiles, scope.profileId, { cachedUnreadCount: unreadCount(sessions) }) }
      : {}
  })
  if (!changed) return
  void saveCachedSessions(scope.namespace, get().sessions)
  void updateBadge(get())
}

function scheduleJobsRefresh(scope: ConnectionScope, get: () => AppState): void {
  if (pendingJobsRefreshTimer) clearTimeout(pendingJobsRefreshTimer)
  const timer = setTimeout(() => {
    if (pendingJobsRefreshTimer !== timer) return
    pendingJobsRefreshTimer = null
    if (connectionIsCurrent(scope)) void get().refreshJobs()
  }, LIVE_EVENT_REFRESH_DEBOUNCE_MS)
  pendingJobsRefreshTimer = timer
}

/** Store mirror of a server history rewind; returns `snapshot` itself when no retained event is in range. */
interface SnapshotIngest {
  /** Events from any source: a socket delivery, a catch-up page, a send receipt. Internal types fold into the queue but are not stored as rows. */
  events?: readonly Event[]
  /** A server page's queue, current as of the page's latest sequence; newer events fold on top. */
  queue?: { turns: QueuedTurn[]; asOfSeq: number }
  /** Ranges a rewind or reload removed, learned from the request's result before the tombstone arrives. */
  rewound?: ReadonlyArray<{ from_seq?: number | null; through_seq?: number | null; history_revision?: number | null }>
}

/**
 * The one way events enter a chat's snapshot. Every source feeds this reducer and it derives
 * the rest: no row or file survives inside a tombstone range either side knows; the queue folds
 * only events newer than the sequence it is current for, so a receipt the socket overtook cannot
 * resurrect a consumed queued turn; a row contributes its file only when newer than the shown
 * tail; the live budget bounds the rows and a pruned range never counts as tail eviction; the
 * server's history revision is remembered from every tombstone seen.
 */
function ingestSnapshot(snapshot: Snapshot, input: SnapshotIngest): Snapshot {
  const incoming = [...(input.events ?? [])].sort((a, b) => a.seq - b.seq)
  const knownTail = snapshotLatestSeq(snapshot)
  const rows = incoming.filter(event => !TIMELINE_INTERNAL_EVENT_TYPES.has(event.type))
  const merged = rows.length ? mergeEvents(snapshot.events, rows) : snapshot.events
  const ranges: Array<[number, number]> = []
  let historyRevision = snapshot.historyRevision
  for (const source of [...merged.filter(event => event.type === 'history_rewound'), ...(input.rewound ?? [])]) {
    if (!Number.isSafeInteger(source.from_seq) || !Number.isSafeInteger(source.through_seq)) continue
    ranges.push([source.from_seq!, source.through_seq!])
    if (Number.isSafeInteger(source.history_revision)) historyRevision = Math.max(historyRevision ?? 0, source.history_revision!)
  }
  const inRange = (seq: number) => ranges.some(([from, through]) => seq >= from && seq <= through)
  const kept = ranges.length ? merged.filter(event => !inRange(event.seq)) : merged
  const events = boundLiveTimelineEvents(kept)
  const eventsChanged = events.length !== snapshot.events.length || events.some((event, index) => event !== snapshot.events[index])
  const trimmed = liveTimelineEventsWereTrimmed(kept, events)

  const carried = filesFromEvents(rows.filter(event => event.seq > knownTail))
  const mergedFiles = carried.length ? mergeFiles(snapshot.files, carried) : snapshot.files
  const keptFiles = ranges.length
    ? mergedFiles.filter(file => { const seq = file.seq ?? file.event_seq; return seq == null || !inRange(seq) })
    : mergedFiles
  const files = keptFiles.length === mergedFiles.length ? mergedFiles : keptFiles

  // Internal packets fold into the queue but advance the snapshot only when they changed it, so
  // bookkeeping bursts (jobs, subagents, queue snapshots) leave a long chat's snapshot untouched.
  const base = input.queue ?? { turns: snapshot.queuedTurns, asOfSeq: snapshot.queuedAsOfSeq ?? knownTail }
  let queuedTurns = base.turns
  let queuedAsOfSeq = base.asOfSeq
  let latestSeq = snapshot.latestSeq
  for (const event of incoming) {
    const stored = !TIMELINE_INTERNAL_EVENT_TYPES.has(event.type)
    const endSeq = eventEndSeq(event)
    if (endSeq > queuedAsOfSeq) {
      const folded = updateQueuedTurns(queuedTurns, event)
      if (stored || folded !== queuedTurns) queuedAsOfSeq = endSeq
      if (stored || folded !== queuedTurns) latestSeq = Math.max(latestSeq ?? 0, endSeq)
      queuedTurns = folded
    } else if (stored) {
      latestSeq = Math.max(latestSeq ?? 0, endSeq)
    }
  }

  const removedRows = ranges.length ? snapshot.events.filter(event => inRange(event.seq)).length : 0
  const total = removedRows && snapshot.total != null ? Math.max(0, snapshot.total - removedRows) : snapshot.total
  const filesTotal = Math.max(files.length, snapshot.filesTotal - (mergedFiles.length - files.length))
  const hasMore = snapshot.hasMore || trimmed
  if (
    !eventsChanged && files === snapshot.files && queuedTurns === snapshot.queuedTurns
    && queuedAsOfSeq === (snapshot.queuedAsOfSeq ?? knownTail) && hasMore === snapshot.hasMore
    && latestSeq === snapshot.latestSeq && total === snapshot.total && filesTotal === snapshot.filesTotal
    && historyRevision === snapshot.historyRevision
  ) return snapshot
  return {
    ...snapshot,
    events: eventsChanged ? events : snapshot.events,
    files, filesTotal, queuedTurns, queuedAsOfSeq, hasMore, latestSeq, total, historyRevision,
    cachedAt: Date.now(),
  }
}

function sessionBusyForRewind(state: AppState, sessionId: string, inFlightKey: string): boolean {
  return state.activeSessionIds.has(sessionId)
    || state.stoppingSessionIds.has(sessionId)
    || Boolean(state.turnAdmissionTokens[sessionId])
    || state.sendingSessionIds.has(sessionId)
    || queuedRunInFlight.has(inFlightKey)
}

function scheduleReadReceipt(scope: ConnectionScope, sessionId: string, get: () => AppState): void {
  if (readReceiptTimer) clearTimeout(readReceiptTimer)
  readReceiptTimer = setTimeout(() => {
    readReceiptTimer = null
    if (connectionIsCurrent(scope) && NativeAppState.currentState === 'active' && get().selectedSessionId === sessionId) void get().markRead(sessionId)
  }, READ_RECEIPT_DEBOUNCE_MS)
}

let summaryStreamStop: (() => void) | null = null
// Keep only the summaries for turns already underway when the app leaves the screen.
let backgroundTurnIds = new Set<string>()
let backgroundSummaryCapTimer: ReturnType<typeof setTimeout> | null = null

function clearBackgroundSummaryCapTimer(): void {
  if (!backgroundSummaryCapTimer) return
  clearTimeout(backgroundSummaryCapTimer)
  backgroundSummaryCapTimer = null
}

function armBackgroundSummaryCapTimer(): void {
  clearBackgroundSummaryCapTimer()
  backgroundSummaryCapTimer = setTimeout(() => {
    backgroundSummaryCapTimer = null
    if (NativeAppState.currentState !== 'active') stopSessionSummaryStream()
  }, BACKGROUND_SUMMARY_STREAM_MAX_MS)
  ;(backgroundSummaryCapTimer as { unref?: () => void }).unref?.()
}

/**
 * Chats without an open timeline learn turn boundaries and provider questions
 * from the server's chat-row stream instead of the 60 s list poll. Each row
 * merges exactly like a polled row, so the sidebar, the waiting banner and both
 * notifications follow within a second.
 */
let groupChatsRefreshToken = 0
let groupChatSelectionToken = 0
let groupChatStreamStop: (() => void) | null = null
let groupChatStreamLastSeq = 0

function upsertMobileGroupChatList(list: GroupChat[], incoming: GroupChat): GroupChat[] {
  const next = list.some(item => item.id === incoming.id)
    ? list.map(item => (item.id === incoming.id ? incoming : item))
    : [incoming, ...list]
  return [...next].sort((a, b) => (b.updated_at || '').localeCompare(a.updated_at || ''))
}

function mergeMobileGroupEvents(existing: GroupChatEvent[], incoming: GroupChatEvent[]): GroupChatEvent[] {
  if (!incoming.length) return existing
  const bySeq = new Map<number, GroupChatEvent>()
  for (const event of existing) bySeq.set(event.seq, event)
  for (const event of incoming) bySeq.set(event.seq, event)
  return [...bySeq.values()].sort((a, b) => a.seq - b.seq)
}

function stopGroupChatStream(): void {
  const stop = groupChatStreamStop
  groupChatStreamStop = null
  groupChatStreamLastSeq = 0
  stop?.()
}

function startGroupChatStream(scope: ConnectionScope, groupId: string, initialLastSeq: number): void {
  stopGroupChatStream()
  groupChatStreamLastSeq = Math.max(0, initialLastSeq)
  groupChatStreamStop = scope.client.groupChatEventStream(
    groupId,
    () => (groupChatStreamLastSeq > 0 ? groupChatStreamLastSeq : undefined),
    {
      canConnect: () => NativeAppState.currentState === 'active',
      onPacket: packet => {
        if (!connectionIsCurrent(scope)) return
        if (packet.event && packet.event.seq > groupChatStreamLastSeq) {
          groupChatStreamLastSeq = packet.event.seq
        }
        useAppStore.setState(state => ({
          groupChats: upsertMobileGroupChatList(state.groupChats, packet.group),
          ...(packet.event
            ? {
                groupChatEvents: {
                  ...state.groupChatEvents,
                  [groupId]: mergeMobileGroupEvents(state.groupChatEvents[groupId] ?? [], [packet.event]),
                },
              }
            : {}),
        }))
        if (useAppStore.getState().selectedGroupChatId === groupId && packet.event && packet.group.unread) {
          void useAppStore.getState().markGroupChatRead(groupId, packet.event.seq, scope.generation)
        }
      },
    },
  )
}

function startSessionSummaryStream(): void {
  stopSessionSummaryStream()
  const get = useAppStore.getState
  if (NativeAppState.currentState !== 'active' || !get().connected) return
  const scope = captureConnection()
  let opened = false
  summaryStreamStop = scope.client.sessionSummaryStream({
    canConnect: () => NativeAppState.currentState === 'active',
    onOpen: () => {
      // A reconnect may have missed rows: one list refresh reconciles them.
      if (opened && connectionIsCurrent(scope) && get().connected) void get().refreshSessions()
      opened = true
    },
    onSession: incoming => applyPushedSessionSummary(scope, incoming),
    onSessionDeleted: (deletedSessionId, packetIdentity) => {
      if (!connectionIsCurrent(scope) || !get().connected || !scope.client.isValidated) return
      const expectedIdentity = scope.client.serverIdentity ?? get().health?.server_identity ?? null
      if (expectedIdentity && packetIdentity !== expectedIdentity) {
        // Identity mismatch or unauthenticated deletion frame: never touch local cache; revalidate first (R2-05).
        void get().refreshSessions(scope.generation)
        return
      }
      if (!deletedSessionId) {
        // Lagged/no-ID deletion notice: if a list poll started before this notice, run a follow-up refresh
        // once it finishes so the authoritative list diff cleans up deleted sessions (R2-04).
        const existingRefresh = refreshSessionsInFlight?.scope === scope ? refreshSessionsInFlight.promise : null
        if (existingRefresh) {
          void existingRefresh.finally(() => {
            if (connectionIsCurrent(scope) && get().connected) void get().refreshSessions(scope.generation)
          })
        } else {
          void get().refreshSessions(scope.generation)
        }
        return
      }
      // Invalidate delayed reads immediately, then coalesce list and cache work
      // over the same 40 ms as incoming summaries.
      markSessionMembershipDeleted(deletedSessionId)
      if (!scope.pendingDeletions) {
        scope.pendingDeletions = new Set()
        setTimeout(() => {
          const removed = scope.pendingDeletions
          scope.pendingDeletions = undefined
          if (removed?.size) void applyLocalSessionRemovals(scope, removed, useAppStore.setState, get)
        }, 40)
      }
      scope.pendingDeletions.add(deletedSessionId)
    },
    onFolderOrder: pushed => {
      if (NativeAppState.currentState === 'active' && pushed.server_identity === get().health?.server_identity) adoptFolderOrder(scope, pushed)
    },
    onGroupChatSummary: group => {
      if (!connectionIsCurrent(scope) || !get().connected) return
      useAppStore.setState(state => ({ groupChats: upsertMobileGroupChatList(state.groupChats, group) }))
    },
    onGroupChatDeleted: groupId => {
      if (!connectionIsCurrent(scope) || !get().connected) return
      if (get().selectedGroupChatId === groupId) stopGroupChatStream()
      useAppStore.setState(state => {
        const nextEvents = { ...state.groupChatEvents }
        const nextHasMore = { ...state.groupChatHasMore }
        delete nextEvents[groupId]
        delete nextHasMore[groupId]
        return {
          groupChats: state.groupChats.filter(item => item.id !== groupId),
          selectedGroupChatId: state.selectedGroupChatId === groupId ? null : state.selectedGroupChatId,
          groupChatEvents: nextEvents,
          groupChatHasMore: nextHasMore,
        }
      })
    },
  })
}

let summaryBatchTimer: ReturnType<typeof setTimeout> | null = null
let summaryCacheSaveTimer: ReturnType<typeof setTimeout> | null = null
let summaryCacheSaveScope: ConnectionScope | null = null
const pendingSummaryBatch = new Map<string, Session>()

function stopSessionSummaryStream(): void {
  clearBackgroundSummaryCapTimer()
  if (summaryBatchTimer) { clearTimeout(summaryBatchTimer); summaryBatchTimer = null }
  if (summaryCacheSaveTimer) {
    clearTimeout(summaryCacheSaveTimer)
    summaryCacheSaveTimer = null
    const pendingScope = summaryCacheSaveScope
    summaryCacheSaveScope = null
    const state = useAppStore.getState()
    if (pendingScope && connectionIsCurrent(pendingScope) && state.connected && pendingScope.client.isValidated) {
      void saveCachedSessions(pendingScope.namespace, state.sessions)
    }
  } else {
    summaryCacheSaveScope = null
  }
  pendingSummaryBatch.clear()
  backgroundTurnIds.clear()
  stopGroupChatStream()
  const stop = summaryStreamStop
  summaryStreamStop = null
  stop?.()
}

function flushPendingSummaryBatch(scope: ConnectionScope): void {
  if (summaryBatchTimer) { clearTimeout(summaryBatchTimer); summaryBatchTimer = null }
  if (!pendingSummaryBatch.size) return
  const batch = Array.from(pendingSummaryBatch.values())
  pendingSummaryBatch.clear()
  const get = useAppStore.getState
  if (!connectionIsCurrent(scope) || !get().connected || !scope.client.isValidated) return
  const sessionRead = sessionMutations.captureRead()
  const background = NativeAppState.currentState !== 'active'
  const newlyTerminalIds: string[] = []
  let changed = false
  let activeChanged = false
  useAppStore.setState(state => {
    const byId = new Map(state.sessions.map(session => [session.id, session]))
    let activeSessionIds = state.activeSessionIds
    let activeCloned = false
    const ensureMutableActive = (): Set<string> => {
      if (!activeCloned) { activeSessionIds = new Set(activeSessionIds); activeCloned = true }
      return activeSessionIds
    }
    for (const incoming of batch) {
      const before = byId.get(incoming.id)
      const transition = classifyPushedSessionSummary(incoming, before)
      const newTerminal = transition.terminal
        && (incoming.latest_agent_event_seq ?? 0) > (before?.latest_agent_event_seq ?? 0)
      if (background && (!backgroundTurnIds.has(incoming.id) || !newTerminal)) continue
      const next = before ? sessionMutations.reconcileIncoming(before, incoming, sessionRead) : incoming
      if (!before) markSessionMembershipCreated(incoming.id)
      if (!before || next !== before) {
        byId.set(incoming.id, next)
        changed = true
      }
      if (newTerminal) newlyTerminalIds.push(incoming.id)
      if (transition.active === true && !activeSessionIds.has(incoming.id)) {
        ensureMutableActive().add(incoming.id)
      } else if (transition.active === false && activeSessionIds.has(incoming.id)) {
        ensureMutableActive().delete(incoming.id)
      }
    }
    activeChanged = activeCloned
    if (!changed && !activeCloned) return {}
    const sessions = Array.from(byId.values())
    return { sessions, activeSessionIds, profiles: updateProfileRuntime(state.profiles, scope.profileId, { cachedUnreadCount: unreadCount(sessions) }) }
  })
  if (activeChanged) activeSessionRevision += 1
  if (!changed) return
  const currentSessions = get().sessions
  const onScreen = get().onScreenSessionId
  for (const id of newlyTerminalIds) {
    const after = currentSessions.find(session => session.id === id)
    if (after && (background || id !== onScreen)) {
      void notifyOnce(scope, after, `poll:${after.latest_event_seq ?? 0}`)
    }
    if (background) {
      backgroundTurnIds.delete(id)
      if (!backgroundTurnIds.size) stopSessionSummaryStream()
    }
  }
  // Debounce full-list AsyncStorage persistence during high-frequency bursts across 1,000 agents.
  if (currentSessions.length < 32 || background) {
    if (summaryCacheSaveTimer) { clearTimeout(summaryCacheSaveTimer); summaryCacheSaveTimer = null }
    summaryCacheSaveScope = null
    void saveCachedSessions(scope.namespace, currentSessions)
  } else if (!summaryCacheSaveTimer) {
    summaryCacheSaveScope = scope
    summaryCacheSaveTimer = setTimeout(() => {
      const pendingScope = summaryCacheSaveScope
      summaryCacheSaveTimer = null
      summaryCacheSaveScope = null
      if (pendingScope && connectionIsCurrent(pendingScope) && get().connected) {
        void saveCachedSessions(pendingScope.namespace, get().sessions)
      }
    }, 400)
  }
  void updateBadge(get())
}

function applyPushedSessionSummary(scope: ConnectionScope, incoming: Session): void {
  const get = useAppStore.getState
  if (!connectionIsCurrent(scope) || !get().connected || !scope.client.isValidated) return
  const state = get()
  if (sessionDeletedAtSeq.has(incoming.id)) return
  const before = state.sessions.find(session => session.id === incoming.id)
  const transition = classifyPushedSessionSummary(incoming, before)
  const background = NativeAppState.currentState !== 'active'
  // Drop irrelevant background frames before touching Zustand or allocating session maps.
  if (background && (!backgroundTurnIds.has(incoming.id) || !transition.terminal)) return
  pendingSummaryBatch.set(incoming.id, incoming)
  const activeChange = (transition.active === true && !state.activeSessionIds.has(incoming.id))
    || (transition.active === false && state.activeSessionIds.has(incoming.id))
  // Coalesce high-frequency bursts across large fleets (>=32 agents) into a 40ms
  // batch while flushing small workspaces, background notices, turn starts, and turn ends immediately.
  if (state.sessions.length < 32 || background || transition.terminal || activeChange) {
    flushPendingSummaryBatch(scope)
    return
  }
  if (!summaryBatchTimer) {
    summaryBatchTimer = setTimeout(() => flushPendingSummaryBatch(scope), 40)
  }
}

/** Shows the shared folder order if it is newer than the one shown; the workspace keeps it for the next cold start. */
function adoptFolderOrder(scope: ConnectionScope, { order, revision }: FolderOrder): void {
  const shown = useAppStore.getState().folderOrderRevision
  if (!connectionIsCurrent(scope) || scope.namespaceAdopting || (shown !== null && revision <= shown)) return
  useAppStore.setState({ folderOrder: order, folderOrderRevision: revision })
  void saveCurrentWorkspace(useAppStore.getState)
}

/**
 * Reads the shared folder order when its revision differs from the one shown: at connect, where none is shown yet,
 * and at each chat-list refresh, for a change a dropped summary socket missed. Until a device sends one the server
 * has none; this device's own order, as its sidebar shows it, then becomes the shared folder order.
 */
async function syncFolderOrder(scope: ConnectionScope, health: Health): Promise<void> {
  const get = useAppStore.getState
  if (!sharesFolderOrder(health) || health.folder_order_revision === get().folderOrderRevision) return
  try {
    const kept = await scope.client.folderOrder()
    if (!connectionIsCurrent(scope) || scope.namespaceAdopting) return
    const { sessions, folderOrder } = get()
    adoptFolderOrder(scope, kept.order === null
      ? await scope.client.putFolderOrder(sidebarFolderOrder(sessions, folderOrder))
      : { order: kept.order, revision: kept.revision })
  } catch { /* the next chat-list refresh reads it again */ }
}

function snapshotNeedsFullTail(state: AppState, sessionId: string, existing: Snapshot | undefined): boolean {
  if (!existing) return true
  const knownSession = state.sessions.find(value => value.id === sessionId)
  const after = snapshotLatestSeq(existing)
  const knownRewind = Boolean(
    existing.events.length
    && knownSession?.history_revision != null
    && knownSession.history_revision > 0
    && (existing.historyRevision ?? 0) < knownSession.history_revision,
  )
  const knownOverflow = Boolean(
    knownSession?.latest_event_seq != null
    && knownSession.latest_event_seq - after > timelineDeltaLimit(state.health),
  )
  return knownRewind || knownOverflow
}

function clearStreamIdleTimer(entry: TimelineStreamEntry): void {
  if (entry.idleTimer) clearTimeout(entry.idleTimer)
  entry.idleTimer = null
}

function closeStreamEntry(entry: TimelineStreamEntry): void {
  // A read racing a discarded socket cannot satisfy the next foreground wake.
  if (syncInFlight?.replaying === entry) syncInFlight = null
  clearStreamIdleTimer(entry)
  entry.stop()
}

function stopTimelineStream(sessionId: string): void {
  if (selectedStream?.sessionId === sessionId) {
    const entry = selectedStream
    selectedStream = null
    void flushPendingLiveSnapshotSave()
    closeStreamEntry(entry)
  }
  const warm = warmTimelineStreams.get(sessionId)
  if (warm) {
    warmTimelineStreams.delete(sessionId)
    closeStreamEntry(warm)
  }
}

function stopAllWarmTimelineStreams(): void {
  if (!warmTimelineStreams.size) return
  const entries = [...warmTimelineStreams.values()]
  warmTimelineStreams.clear()
  for (const entry of entries) closeStreamEntry(entry)
}

function stopSelectedStream(): void {
  void flushPendingLiveSnapshotSave()
  const active = selectedStream
  selectedStream = null
  const warm = [...warmTimelineStreams.values()]
  warmTimelineStreams.clear()
  if (active) closeStreamEntry(active)
  for (const entry of warm) closeStreamEntry(entry)
}

function parkSelectedStream(): void {
  const entry = selectedStream
  selectedStream = null
  void flushPendingLiveSnapshotSave()
  if (!entry) return
  const keepWarm = entry.connected
    && !entry.reconciling
    && NativeAppState.currentState === 'active'
    && useAppStore.getState().connected
    && connectionIsCurrent(entry.scope)
    && !isWelcomeSession(entry.sessionId)
  if (!keepWarm) {
    closeStreamEntry(entry)
    return
  }
  const previous = warmTimelineStreams.get(entry.sessionId)
  if (previous && previous !== entry) closeStreamEntry(previous)
  warmTimelineStreams.delete(entry.sessionId)
  warmTimelineStreams.set(entry.sessionId, entry)
  clearStreamIdleTimer(entry)
  entry.idleTimer = setTimeout(() => {
    entry.idleTimer = null
    if (warmTimelineStreams.get(entry.sessionId) !== entry) return
    warmTimelineStreams.delete(entry.sessionId)
    closeStreamEntry(entry)
  }, WARM_TIMELINE_STREAM_IDLE_MS)
  ;(entry.idleTimer as { unref?: () => void }).unref?.()
  // Cap total open foreground timeline streams (1 selected + parked warm entries) to WARM_TIMELINE_STREAM_LIMIT.
  while (warmTimelineStreams.size >= WARM_TIMELINE_STREAM_LIMIT) {
    const oldestId = warmTimelineStreams.keys().next().value as string | undefined
    if (!oldestId) break
    const oldest = warmTimelineStreams.get(oldestId)
    warmTimelineStreams.delete(oldestId)
    if (oldest) closeStreamEntry(oldest)
  }
}

function detachWarmStream(sessionId: string, scope: ConnectionScope): TimelineStreamEntry | null {
  const entry = warmTimelineStreams.get(sessionId)
  if (!entry) return null
  warmTimelineStreams.delete(sessionId)
  clearStreamIdleTimer(entry)
  if (!entry.connected || !connectionIsCurrent(entry.scope) || entry.scope !== scope) {
    closeStreamEntry(entry)
    return null
  }
  return entry
}

function startSelectedStream(
  sessionId: string,
  after: number,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
  get: () => AppState,
  options?: { reconciling?: boolean },
): void {
  if (selectedStream && selectedStream.sessionId !== sessionId) {
    const stale = selectedStream
    selectedStream = null
    closeStreamEntry(stale)
  }
  stopTimelineStream(sessionId)
  if (NativeAppState.currentState !== 'active') {
    set({ liveConnected: false, syncSessionId: sessionId, syncStatus: get().connected ? 'cached' : 'offline', syncError: null })
    return
  }
  const scope = captureConnection()
  const entry: TimelineStreamEntry = {
    sessionId,
    scope,
    stop: () => undefined,
    connected: false,
    latestSeq: after,
    reconciledThrough: null,
    reconciling: options?.reconciling === true,
    reconcileAppliedCount: 0,
    bufferedDuringReconcile: [],
    idleTimer: null,
  }
  selectedStream = entry
  set({ liveConnected: false, syncSessionId: sessionId, syncStatus: 'syncing', syncError: null })
  const isSelectedEntry = (): boolean => connectionIsCurrent(scope) && selectedStream === entry && get().selectedSessionId === sessionId
  const isParkedEntry = (): boolean => connectionIsCurrent(scope) && warmTimelineStreams.get(sessionId) === entry && NativeAppState.currentState === 'active'
  const isLiveEntry = (): boolean => isSelectedEntry() || isParkedEntry()
  const noticeCanvasComments = () => set(state => ({
    canvasCommentNotices: { ...state.canvasCommentNotices, [sessionId]: (state.canvasCommentNotices[sessionId] ?? 0) + 1 },
  }))
  let pending: Event[] = []
  let batchTimer: ReturnType<typeof setTimeout> | null = null
  let batchStartedAt = 0
  let lastPacketAt = 0
  let lastProgress: { seq: number; at: number } | null = null
  let requestedTail = false
  const flushBatch = (following?: Event) => {
    if (batchTimer) clearTimeout(batchTimer)
    batchTimer = null
    requestedTail = false
    const through = entry.reconciledThrough
    const batch = through === null ? pending : pending.filter(ev => eventEndSeq(ev) > through)
    pending = []
    const last = following ?? batch.pop()
    if (last && isLiveEntry()) applyLiveEvent(scope, last, set, get, batch)
  }
  const settleBatch = () => {
    batchTimer = null
    const now = Date.now()
    // A dense network packet can take longer than a normal live update to
    // arrive. Don't mistake the gap between two packets for an idle stream.
    const quiet = pending.length > PARALLEL_STREAM_MAX_KNOWN_LAG ? TRACE_BURST_QUIET_MS : TRACE_QUIET_MS
    const catchingUp = entry.reconciling || syncInFlight?.replaying === entry
    const deadline = batchStartedAt + (catchingUp ? TRACE_CATCHUP_MAX_WAIT_MS : TRACE_MAX_WAIT_MS)
    const remaining = Math.min(lastPacketAt + quiet, deadline) - now
    if (remaining <= 0) flushBatch()
    else batchTimer = setTimeout(settleBatch, remaining)
  }
  const stop = scope.client.stream(sessionId, after, {
    onEvent: event => {
      if (!isLiveEntry() || event.session_id !== sessionId) return
      entry.latestSeq = Math.max(entry.latestSeq, eventEndSeq(event))
      // A legacy Cursor task receipt advances the wire cursor but must not split a pending tool batch.
      if (event.type === 'raw_event' || event.type === 'task_notification') return
      if (entry.reconciledThrough !== null && eventEndSeq(event) <= entry.reconciledThrough) return
      event = sanitizeTimelineEvent(event)
      if (entry.reconciling && entry.reconcileAppliedCount >= PARALLEL_STREAM_MAX_KNOWN_LAG) {
        entry.bufferedDuringReconcile.push(event)
        return
      }
      // Replayed progress paragraphs can interleave with tools. Rebuilding
      // Markdown per paragraph stalls the same queue as Back. A standalone
      // first message, native deltas and controls still publish immediately.
      const now = Date.now()
      const progress = event.type === 'assistant_text' && !event.delta && !entry.reconciling
      const batchProgress = progress && (pending.length > PARALLEL_STREAM_MAX_KNOWN_LAG
        || (lastProgress && lastProgress.seq > (entry.reconciledThrough ?? 0) && now - lastProgress.at < TRACE_BURST_QUIET_MS))
      if (progress) lastProgress = { seq: eventEndSeq(event), at: now }
      if ((!batchProgress && !BATCHABLE_TRACE_TYPES.has(event.type)) || SUBAGENT_TOOLS.has(event.tool?.name?.toLowerCase() ?? '')) {
        if (entry.reconciling) entry.reconcileAppliedCount += 1
        return flushBatch(event)
      }
      pending.push(event)
      lastPacketAt = now
      if (!batchTimer) {
        batchStartedAt = now
        batchTimer = setTimeout(settleBatch, TRACE_QUIET_MS)
      }
      const overflow = pending.length >= LIVE_TIMELINE_EVENT_LIMIT * 2
      if (overflow) pending = boundLiveTimelineEvents(pending)
      const sustained = pending.length > PARALLEL_STREAM_MAX_KNOWN_LAG && now - batchStartedAt >= TRACE_BURST_QUIET_MS / 2
      if ((overflow || sustained) && !requestedTail && isSelectedEntry()) {
        requestedTail = true
        void get().syncSelectedSession('backlog')
      }
    },
    onReasoningStream: stream => {
      if (!isLiveEntry() || stream.session_id !== sessionId) return
      const previous = get().reasoningStreams[sessionId]
      if (!shouldAcceptReasoningStream(previous, stream)) return
      set(state => {
        const next = { ...state.reasoningStreams }
        if (stream.items.length === 0) delete next[sessionId]
        else next[sessionId] = stream
        return { reasoningStreams: next }
      })
    },
    onState: (connected, detail) => {
      if (!isLiveEntry()) return
      // The transport retries after the last received sequence, not the last paint.
      if (!connected && pending.length) flushBatch()
      entry.connected = connected
      if (isParkedEntry()) {
        if (connected) return
        if (detail?.fatal && detail.code === 4401) {
          const message = detail.error.message || `Live updates closed (${detail.code}).`
          scope.client.revokeValidation()
          set(emptyAgentRouteState())
          cancelSyncRecovery(set)
          stopSelectedStream()
          set(state => ({
            liveConnected: false,
            connected: false,
            syncError: message,
            error: message,
            reasoningStreams: {},
            profiles: updateProfileRuntime(state.profiles, scope.profileId, { connectionState: 'offline', lastConnectionError: message, lastConnectionCheckedAt: Date.now() }),
          }))
          return
        }
        // Never keep a dropped non-selected stream retrying in the background.
        warmTimelineStreams.delete(sessionId)
        closeStreamEntry(entry)
        set(state => {
          if (!(sessionId in state.reasoningStreams)) return {}
          const nextReasoning = { ...state.reasoningStreams }
          delete nextReasoning[sessionId]
          return { reasoningStreams: nextReasoning }
        })
        if (detail?.fatal && detail.code === 4404) void get().refreshSessions()
        return
      }
      if (connected) {
        cancelSyncRecovery(set)
        set({
          liveConnected: true,
          syncSessionId: sessionId,
          syncStatus: 'live',
          syncError: null,
          lastTimelineSyncAt: Date.now(),
        })
        // The stream does not replay a comment side chat's notice sent while it was down.
        noticeCanvasComments()
      } else if (detail?.fatal) {
        const message = detail.error.message || `Live updates closed (${detail.code}).`
        if (detail.code === 4401) {
          scope.client.revokeValidation()
          set(emptyAgentRouteState())
          cancelSyncRecovery(set)
          stopSelectedStream()
        } else {
          cancelSyncRecovery(set)
          stopTimelineStream(sessionId)
        }
        set(state => {
          const nextReasoning = { ...state.reasoningStreams }
          delete nextReasoning[sessionId]
          return {
            liveConnected: false,
            syncSessionId: sessionId,
            syncStatus: 'error',
            syncError: message,
            error: message,
            reasoningStreams: nextReasoning,
            ...(detail.code === 4401 ? {
              connected: false,
              profiles: updateProfileRuntime(state.profiles, scope.profileId, { connectionState: 'offline', lastConnectionError: message, lastConnectionCheckedAt: Date.now() }),
            } : {}),
          }
        })
        if (detail.code === 4404) void get().refreshSessions()
      } else {
        set(state => {
          const nextReasoning = { ...state.reasoningStreams }
          delete nextReasoning[sessionId]
          return {
            liveConnected: false,
            syncSessionId: sessionId,
            syncStatus: 'reconnecting',
            reasoningStreams: nextReasoning,
          }
        })
      }
    },
    onProviderRuntime: event => {
      if (!isSelectedEntry() || event.session_id !== sessionId || event.backend !== 'claude' || event.runtime !== 'context_usage') return
      publishProviderRuntimeChanged({
        connection: scope.client,
        profileId: scope.profileId,
        profileGeneration: scope.generation,
        event,
      })
    },
    onProviderUsage: backend => {
      if (!isSelectedEntry()) return
      publishProviderUsageChanged({
        connection: scope.client,
        profileId: scope.profileId,
        profileGeneration: scope.generation,
        sessionId,
        backend,
      })
    },
    onSideChatChanged: revision => {
      if (!isLiveEntry()) return
      publishSideChatChanged({
        profileId: scope.profileId,
        profileGeneration: scope.generation,
        sessionId,
        revision,
      })
    },
    onCanvasCommentsChanged: () => {
      if (!isLiveEntry()) return
      noticeCanvasComments()
    },
  })
  // If synchronous callbacks closed or superseded this entry before `stream()` returned, stop it immediately.
  if (selectedStream === entry || warmTimelineStreams.get(sessionId) === entry) {
    entry.stop = () => {
      if (batchTimer) clearTimeout(batchTimer)
      stop()
    }
  } else {
    stop()
  }
}

function hasSelectedStream(sessionId: string | null): boolean {
  return Boolean(sessionId && selectedStream?.sessionId === sessionId)
}

function streamLatestSeqFor(sessionId: string): number {
  if (selectedStream?.sessionId === sessionId) return selectedStream.latestSeq
  return warmTimelineStreams.get(sessionId)?.latestSeq ?? 0
}

function queuedRunStatusMap(
  current: Record<string, QueuedRunStatus | undefined>,
  sessionId: string,
  status?: QueuedRunStatus,
): Record<string, QueuedRunStatus | undefined> {
  const next = { ...current }
  if (status) next[sessionId] = status
  else delete next[sessionId]
  return next
}

function queuedRunFailureStatus(queuedId: string, error: unknown, queueConfirmed: boolean): QueuedRunStatus {
  const detail = errorMessage(error).trim()
  const genericInternalError = /^500(?:\s+internal server error)?$/i.test(detail)
  const summary = queueConfirmed
    ? 'Could not run this queued message now. It is still queued.'
    : 'Could not confirm whether this queued message started. Refresh the chat before retrying.'
  return {
    queued_id: queuedId,
    tone: 'error',
    message: genericInternalError ? `${summary} The server reported an internal error.` : `${summary} ${detail}`,
  }
}

function queuedRunDeliveryUncertain(error: unknown): boolean {
  if (!(error instanceof ServerError) || !error.detail || typeof error.detail !== 'object') return false
  const detail = error.detail as { code?: unknown; delivery_uncertain?: unknown }
  return detail.delivery_uncertain === true || detail.code === 'force_send_delivery_uncertain'
}

function queuedRunUncertainStatus(queuedId: string, error: unknown): QueuedRunStatus {
  const detail = errorMessage(error).trim()
  return {
    queued_id: queuedId,
    tone: 'error',
    delivery_uncertain: true,
    message: detail || 'Force Send delivery could not be confirmed. Refresh the chat before retrying.',
  }
}

function markQueuedRunAccepted(
  scope: ConnectionScope,
  sessionId: string,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
  get: () => AppState,
): void {
  if (!connectionIsCurrent(scope)) return
  activeSessionRevision += 1
  set(state => {
    const active = new Set(state.activeSessionIds)
    active.add(sessionId)
    return {
      activeSessionIds: active,
      queuedRunStatus: queuedRunStatusMap(state.queuedRunStatus, sessionId),
    }
  })
  if (get().selectedSessionId === sessionId) void get().syncSelectedSession('recovery')
}

async function queueAction(scope: ConnectionScope, sessionId: string, action: () => Promise<void>, set: (value: Partial<AppState>) => void, get: () => AppState): Promise<boolean> {
  try {
    await action()
    if (!connectionIsCurrent(scope)) return false
    setSnapshotQueue(scope, sessionId, await scope.client.queue(sessionId), set, get)
    if (get().selectedSessionId === sessionId) {
      void get().syncSelectedSession('recovery')
    }
    return true
  } catch (error) {
    if (isStaleConnectionError(error, scope)) return false
    const refreshed = await scope.client.queue(sessionId).catch(() => null)
    if (!connectionIsCurrent(scope)) return false
    if (refreshed) setSnapshotQueue(scope, sessionId, refreshed, set, get)
    set({ error: errorMessage(error) })
    return false
  }
}

function setSnapshotQueue(scope: ConnectionScope, sessionId: string, queuedTurns: QueuedTurn[], set: (value: Partial<AppState>) => void, get: () => AppState): void {
  if (!connectionIsCurrent(scope)) return
  const snapshot = get().snapshots[sessionId]
  if (!snapshot) return
  const next = { ...snapshot, queuedTurns, cachedAt: Date.now() }
  set({
    snapshots: snapshotMapWith(get().snapshots, sessionId, next),
    queuedRunStatus: reconcileQueuedRunStatus(get().queuedRunStatus, sessionId, queuedTurns),
  })
  scheduleLiveSnapshotSave(scope, next, true)
}

function reconcileQueuedRunStatus(
  current: Record<string, QueuedRunStatus | undefined>,
  sessionId: string,
  queuedTurns: QueuedTurn[],
): Record<string, QueuedRunStatus | undefined> {
  const status = current[sessionId]
  if (
    !status
    || status.delivery_uncertain
    || queuedTurns.some(turn => turn.queued_id === status.queued_id)
  ) return current
  return queuedRunStatusMap(current, sessionId)
}

function queuedRunStatusForEvent(
  current: Record<string, QueuedRunStatus | undefined>,
  sessionId: string,
  queuedTurns: QueuedTurn[],
  event: Event,
): Record<string, QueuedRunStatus | undefined> {
  const reconciled = reconcileQueuedRunStatus(current, sessionId, queuedTurns)
  if (event.type !== 'turn_queue_paused' && event.type !== 'turn_queue_delivery_fenced') return reconciled
  const queuedId = event.queued_id
    || event.queued_ids?.find(id => queuedTurns.some(turn => turn.queued_id === id))
    || queuedTurns[0]?.queued_id
  if (!queuedId) return reconciled
  return queuedRunStatusMap(reconciled, sessionId, {
    queued_id: queuedId,
    tone: 'info',
    message: event.message?.trim() || (event.type === 'turn_queue_delivery_fenced'
      ? 'Force Send delivery is paused. Use Run now when you are ready to retry it.'
      : 'Queued messages were kept after the parent turn stopped. Use Run now to continue.'),
  })
}

async function refreshQueueAfterSparseSnapshot(
  scope: ConnectionScope,
  sessionId: string,
  set: (value: Partial<AppState>) => void,
  get: () => AppState,
): Promise<void> {
  const validationRevision = scope.client.validationRevision
  const key = JSON.stringify([scope.generation, validationRevision, get().health?.server_instance_id, sessionId])
  const previous = queueSnapshotRefreshInFlight.get(key)
  if (previous) { previous.dirty = true; return }
  const request = { dirty: false }
  const current = captureAgentRouteGuard(scope, get)
  queueSnapshotRefreshInFlight.set(key, request)
  try {
    do {
      request.dirty = false
      const before = get().snapshots[sessionId]?.queuedTurns
      const turns = await scope.client.queue(sessionId)
      if (!current() || get().selectedSessionId !== sessionId) return
      if (request.dirty || get().snapshots[sessionId]?.queuedTurns !== before) request.dirty = true
      else setSnapshotQueue(scope, sessionId, turns, set, get)
    } while (request.dirty && current())
  } catch (error) {
    if (current() && !isStaleConnectionError(error, scope)) {
      set({ syncError: `Could not refresh the message queue: ${errorMessage(error)}` })
    }
  } finally {
    if (queueSnapshotRefreshInFlight.get(key) === request) queueSnapshotRefreshInFlight.delete(key)
  }
}

async function repairSelectedSnapshotFromCache(
  get: () => AppState,
  set: (value: Partial<AppState> | ((state: AppState) => Partial<AppState>)) => void,
): Promise<void> {
  if (foregroundRepairInFlight) return foregroundRepairInFlight
  const scope = captureConnection()
  const repair = (async () => {
    const sessionId = get().selectedSessionId
    if (!sessionId || get().snapshots[sessionId]) return
    const cached = await loadSnapshot(scope.namespace, sessionId)
    if (!connectionIsCurrent(scope) || !cached || get().selectedSessionId !== sessionId || get().snapshots[sessionId]) return
    set(state => ({
      snapshots: snapshotMapWith(state.snapshots, sessionId, cached),
      syncSessionId: sessionId,
      syncStatus: state.connected ? 'cached' : 'offline',
      loadingSessionId: null,
    }))
  })()
  foregroundRepairInFlight = repair
  try { await repair }
  finally { if (foregroundRepairInFlight === repair) foregroundRepairInFlight = null }
}

function filesFromEvents(events: Event[]): AgentFile[] {
  return events.flatMap(event => [event.file, event.artifact].filter((value): value is AgentFile => Boolean(value)))
}

function upsertSession(sessions: Session[], session: Session, insertAfterId?: string): Session[] {
  const existing = sessions.find(candidate => candidate.id === session.id)
  const merged = existing ? mergeTurnResponseSession(session, existing) : session
  if (insertAfterId !== undefined) {
    const remaining = sessions.filter(candidate => candidate.id !== session.id)
    const parentIndex = remaining.findIndex(candidate => candidate.id === insertAfterId)
    if (parentIndex < 0) return [...remaining, merged]
    return [...remaining.slice(0, parentIndex + 1), merged, ...remaining.slice(parentIndex + 1)]
  }
  if (!existing) return [...sessions, merged]
  let replaced = false
  const next: Session[] = []
  for (const candidate of sessions) {
    if (candidate.id !== session.id) {
      next.push(candidate)
    } else if (!replaced) {
      next.push(merged)
      replaced = true
    }
  }
  return next
}

function mergeSessionState(
  incoming: Session[],
  current: Session[],
  read: SessionReadToken,
  membershipSeqAtRead: number,
): Session[] {
  // Both reconnect and refresh can finish after a local or live creation/deletion.
  if (membershipSeqAtRead !== sessionMembershipSeq) {
    incoming = incoming.filter(item => (sessionDeletedAtSeq.get(item.id) ?? 0) <= membershipSeqAtRead)
    const ids = new Set(incoming.map(item => item.id))
    const created = current.filter(item => !ids.has(item.id) && (sessionCreatedAtSeq.get(item.id) ?? 0) > membershipSeqAtRead)
    if (created.length) incoming = [...created, ...incoming]
  }
  const currentById = new Map(current.map(value => [value.id, value]))
  const merged = incoming.map(value => {
    const previous = currentById.get(value.id)
    if (!previous) return value
    return sessionMutations.reconcileIncoming(previous, value, read)
  })
  return merged.length === current.length && merged.every((session, index) => session === current[index])
    ? current
    : merged
}

function mergeTurnResponseSession(incoming: Session, current: Session): Session {
  const preserveLatestEvent = (current.latest_event_seq ?? 0) > (incoming.latest_event_seq ?? 0)
  const preserveLatestAgentEvent = (current.latest_agent_event_seq ?? 0) > (incoming.latest_agent_event_seq ?? 0)
  const result: Session = {
    ...current,
    ...incoming,
    ...(preserveLatestEvent ? {
      latest_event_seq: current.latest_event_seq,
      latest_event_at: current.latest_event_at,
      latest_event_type: current.latest_event_type,
    } : {}),
    ...(preserveLatestAgentEvent ? {
      latest_agent_event_seq: current.latest_agent_event_seq,
      latest_agent_event_at: current.latest_agent_event_at,
      latest_agent_event_type: current.latest_agent_event_type,
    } : {}),
  }
  clearOmittedPendingInteractions(current, result, incoming)
  return result
}

async function updateBadge(state: Pick<AppState, 'sessions' | 'profiles' | 'activeProfileId'>): Promise<void> {
  const count = unreadCount(state.sessions) + state.profiles
    .filter(profile => profile.id !== state.activeProfileId)
    .reduce((total, profile) => total + profile.cachedUnreadCount, 0)
  if (count === lastBadgeCount) return
  try {
    if (await Notifications.setBadgeCountAsync(count)) lastBadgeCount = count
  } catch { /* badges are best effort */ }
}

function requestNotificationPermissionOnce(): void {
  if (notificationPermissionRequested) return
  notificationPermissionRequested = true
  void Notifications.requestPermissionsAsync().catch(() => { /* unavailable in unsigned simulator builds */ })
}

/**
 * One notification per finished turn: a reconnect can redeliver its terminal event. A job run chat
 * other than the open one does not notify, archived or not: it is reached from the job card in the
 * chat that scheduled it, a job can archive each successful run as it ends, and a job that runs every
 * minute would post one notification per run. An active emergency alert in it still notifies, and so
 * do its questions and approvals, since the run waits for the answer.
 */
async function notifyOnce(scope: ConnectionScope, session: Session, turnKey: string): Promise<void> {
  if (!connectionIsCurrent(scope)) return
  const backgroundRun = Boolean(session.scheduled_job_run) && session.id !== useAppStore.getState().selectedSessionId
  if (backgroundRun && session.emergency_alert?.status !== 'active') return
  const key = `${scope.profileId}:${scope.namespace}:${session.id}:${turnKey}`
  if (notifiedEvents.has(key)) return
  notifiedEvents.add(key)
  if (notifiedEvents.size > 200) notifiedEvents.delete(notifiedEvents.values().next().value ?? '')
  try {
    await Notifications.scheduleNotificationAsync({
      content: {
        title: session.title,
        body: session.backend === 'gemini' ? 'Antigravity turn finished' : session.backend === 'cursor' ? 'Cursor turn finished' : 'Response finished',
        data: { profileId: scope.profileId, serverIdentity: scope.namespace, sessionId: session.id },
      },
      trigger: null,
    })
  } catch { /* permissions can be denied */ }
}
