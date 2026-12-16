// Localized display strings use semantic catalog keys.
import { getLocale } from '@shared/i18n'
import { localeOptions } from '@shared/locales'
import { useLocale } from '../lib/i18n'
import { errorMessage } from '../lib/provider-runtime'
import { acceleratorFromKeyboardEvent, formatAccelerator } from '../lib/hotkey'
import { forwardRef, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type FormEvent, type KeyboardEvent, type ReactNode } from 'react'
import * as Dialog from '@radix-ui/react-dialog'
import { ArrowRight, Check, ChevronDown, ChevronRight, CircleAlert, Clock3, Copy, Download, FileText, FolderOpen, GitFork, Import, KeyRound, LoaderCircle, RefreshCw, RotateCcw, Search, Server, Sparkles, X } from 'lucide-react'
import type { AgentFile, AppUpdateStatus, AppUpdateTrack, Backend, BulkImportSessionItem, BulkImportSessionResult, ChatReference, ChatReferenceAction, CoordinatedServerUpdate, CreateJobInput, Health, Job, JobContextMode, JobScheduleKind, LocalSessionCandidate, ServerRestartBlockerSnapshot, ServerSetupCapabilities, ServerSetupProgress, ServerUpdateStatus, ServerUpdateTrack, Session, TeamReference, UpdateJobInput, WorkspaceProfileScope } from '@shared/types'
import { isHiddenRunChat } from '@shared/chat-visibility'
import { folderOwnName, folderParent, folderPath, folderPathIn, folderSegments, folderTree } from '@shared/folders'
import { fuzzyScore } from '@shared/fuzzy'
import { isImeComposingKeyEvent } from '../lib/ime'
import { LOCAL_SESSION_IMPORT_HARD_LIST_LIMIT, snapshotImportSupported, localSessionImportBackendFilterSupported, localSessionImportCapability, localSessionImportKey, localSessionImportListLimit, localSessionImportSupported } from '@shared/local-session-import'
import { DEFAULT_SERVER_URL } from '@shared/server-url'
import { opencodeBackendAvailable, opencodeBackendUnavailableReason, chatBackendChoice, chatBackendSelection, codexCustomProviderAvailable, cursorBackendAvailable, cursorBackendUnavailableReason, runtimeCatalogOptions, runtimeEffortAfterModelChange, runtimeEffortOptions, runtimeSelectionError, selectableChatBackendChoices, selectableChatBackends, type ChatBackendChoice } from '@shared/runtime-catalog'
import { trackEvent } from '../lib/analytics'
import { colorThemeOptions, readAppearance, readColorThemes, setAppearanceMode, setColorTheme, type AppearanceMode, type ColorThemeChoice, type ResolvedAppearance } from '../lib/appearance'
import { t, useLanguagePreference, type LanguagePreference } from '../lib/i18n'
import { buildHandoverMessage, canonicalizeLocalRouteHints, chatMentionTrigger, chatReferenceDisplayText, currentRouteHintReference, insertChatReference, MAX_HANDOVER_TEMPLATE_CHARS, parseStoredChatReferences, reconcileChatReferences, routeHintMentionsAvailable, supportedCrossChatActions, supportedCrossChatTargetBackends, validChatReferences, validateHandoverTemplate, type ChatMentionTrigger } from '../lib/chat-references'
import { atomicReferenceKeyAction } from '../lib/composer-reference-keys'
import { atomicComposerReferenceCaret, insertTeamReference, orderedComposerReferenceSpans, parseStoredTeamReferences, reconcileTeamReferences, teamMentionTrigger, teamMessagesAvailable, teamReferenceText, validComposerReferences, validTeamReferences, type TeamMentionTrigger } from '../lib/team-references'
import { backendLabel, formatTime, runtimeLabel } from '../lib/format'
import { TEAM_NETWORK_UI_ENABLED } from '../lib/team-network-ui'
import { useProfileSearch } from '../lib/profile-search'
import { historyResultsBySession, openSessionHistoryResult, useSessionHistorySearch } from '../lib/session-history-search'
import { effectiveScheduleKind, formatScheduleWallTime, jobLoopsForever, parseScheduleWallTime, supportedTimezones, validateJobSchedule } from '../lib/job-schedule'
import { digestTargetSections, orderedActiveSessions, rankSessionsForSearch, sessionNameMatchRank, sidebarFolders } from '../lib/sessions'
import { useTransientClose } from '../lib/transient-close'
import { useDocumentVisible } from '../lib/use-document-visible'
import { captureWorkspaceScope, getWorkspacePreference } from '../lib/workspace-preferences'
import { NEW_CHAT_DEFAULTS_PREFERENCE_KEY, resolveNewChatDefaults, saveNewChatDefaults, useAppStore, waitForWorkspaceReady, type NewChatDefaults } from '../store/app-store'
import { BackendMark } from './BackendMark'
import { ChatShareDialog } from './ChatShareDialog'
import { CodexAuthSettings } from './CodexAuthSettings'
import { CodexModelDiscovery } from './CodexModelDiscovery'
import { ReasoningDisplaySettings } from './ReasoningDisplaySettings'
import { CoordinatedServerUpdateRow } from './CoordinatedServerUpdateRow'
import { CodexServerSettings } from './CodexServerSettings'
import { CodexSubagentSettings } from './CodexSubagentSettings'
import { DialogShell } from './DialogShell'
import { RuntimeHealthPanel } from './RuntimeHealth'
import { ServerManagement } from './ServerManagement'
import { KeyboardShortcutsSettings } from './KeyboardShortcutsSettings'
import { TerminalSettings } from './TerminalSettings'
import { ShortcutKey } from './ShortcutTooltip'
import { WorkingDirectoryInput } from './WorkingDirectoryInput'
import { ADD_SERVER_EVENT, MANAGE_SERVERS_EVENT } from './ServerSelector'
import { ChatMentionPalette, TeamMentionPalette, useCrossServerMention, type ChatMentionCandidate, type TeamMentionCandidate } from './Composer'
import { parseServerUpdateIntents, serverUpdateIntentKey, serverUpdateIntentResolved, serverUpdateIntentHealthResolved, serverUpdateStartErrorIsAmbiguous, type ServerUpdateIntent } from '../lib/server-update-intent'

const DEFERRED_SERVER_UPDATES_STORAGE_KEY = 'agentsdock:deferred-server-updates:v1'
const SUBMITTED_SERVER_UPDATES_STORAGE_KEY = 'agentsdock:submitted-server-updates:v1'
const UNKNOWN_SERVER_UPDATE_MESSAGE = 'Update outcome is not confirmed. AgentsDock will check status while Settings is open; it will not submit another update.'

function readSubmittedServerUpdates(): Record<string, ServerUpdateIntent> {
  try { return parseServerUpdateIntents(window.localStorage.getItem(SUBMITTED_SERVER_UPDATES_STORAGE_KEY)) } catch { return {} }
}
const ACTIVE_SERVER_UPDATE_PHASES = new Set<ServerUpdateStatus['phase']>([
  'pending',
  'starting',
  'checking',
  'downloading',
  'verifying',
  'installing',
  'restarting'
])
const PENDING_SERVER_UPDATE_USABILITY_MESSAGE = 'AgentsDock remains usable while this update is pending. Starting new work can defer installation until the server is idle again.'

type ServerSetupIntent = 'setup' | 'update-beta' | 'host-team-network'

interface TeamNetworkHostOrigin {
  profileId: string
  profileGeneration: number
  serverIdentity: string
  serverName: string
}

interface DeferredServerUpdate {
  profileId: string
  serverIdentity: string | null
  serverUrl: string | null
  track: ServerUpdateTrack
  version: string
  queuedAt: string
  /** Compatibility gate for older servers that reject durable queued turns. */
  waitForQueuedTurns: boolean
}

type DeferredServerUpdates = Record<string, DeferredServerUpdate>
type DeferredServerUpdateAttempt = {
  profileId: string
  phase: 'checking' | 'starting'
}

interface ServerRestartTarget {
  profileId: string
  profileGeneration: number
  serverIdentity: string
  serverInstanceId: string
  profileName: string
  serverUrl: string
}

interface PendingServerUpdateReservation {
  scheduleId: string
  targetVersion: string
  track: ServerUpdateTrack
  restartMode: 'verified-legacy' | 'schedule-bound'
}

type RestartAfterUpdateTarget = Pick<
  ServerRestartTarget,
  'profileId' | 'serverIdentity' | 'profileName' | 'serverUrl'
>

const SERVER_RESTART_COUNT_LIMIT = 1_000_000
const SERVER_RESTART_REVISION_PATTERN = /^[0-9a-f]{64}$/
const SERVER_UPDATE_SCHEDULE_ID_PATTERN = /^[0-9a-f]{32}$/

function readDeferredServerUpdates(): DeferredServerUpdates {
  try {
    const parsed = JSON.parse(window.localStorage.getItem(DEFERRED_SERVER_UPDATES_STORAGE_KEY) || '{}') as unknown
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return {}
    const updates: DeferredServerUpdates = {}
    for (const [profileId, candidate] of Object.entries(parsed)) {
      if (!candidate || typeof candidate !== 'object' || Array.isArray(candidate)) continue
      const value = candidate as Partial<DeferredServerUpdate>
      if (
        value.profileId !== profileId
        || (value.track !== 'stable' && value.track !== 'beta')
        || typeof value.version !== 'string'
        || !value.version.trim()
      ) continue
      updates[profileId] = {
        profileId,
        serverIdentity: typeof value.serverIdentity === 'string' ? value.serverIdentity : null,
        serverUrl: typeof value.serverUrl === 'string' ? value.serverUrl : null,
        track: value.track,
        version: value.version.trim(),
        queuedAt: typeof value.queuedAt === 'string' ? value.queuedAt : new Date().toISOString(),
        waitForQueuedTurns: value.waitForQueuedTurns === true
      }
    }
    return updates
  } catch {
    return {}
  }
}

function writeDeferredServerUpdates(updates: DeferredServerUpdates): void {
  try {
    if (Object.keys(updates).length === 0) window.localStorage.removeItem(DEFERRED_SERVER_UPDATES_STORAGE_KEY)
    else window.localStorage.setItem(DEFERRED_SERVER_UPDATES_STORAGE_KEY, JSON.stringify(updates))
  } catch {
    // A denied localStorage write should not prevent a same-process update.
  }
}

function serverUpdateIsActive(status: ServerUpdateStatus | null | undefined): boolean {
  return Boolean(status && ACTIVE_SERVER_UPDATE_PHASES.has(status.phase))
}

function serverUpdateHasStarted(status: ServerUpdateStatus | null | undefined): boolean {
  return Boolean(status && status.phase !== 'pending' && serverUpdateIsActive(status))
}

function matchesPendingUpdateReservation(status: ServerUpdateStatus, reservation: PendingServerUpdateReservation): boolean {
  return status.schedule_id?.trim() === reservation.scheduleId
    && status.target_version?.trim() === reservation.targetVersion
    && status.track === reservation.track
}

function forceUpdateReservationChanged(error: unknown): boolean {
  // Older native bridges preserve the server's message/action, but not its
  // structured error code. Either form permits a status READ, never a retry.
  return /\bserver_force_update_changed\b|scheduled server update changed before force update confirmation/i.test(message(error))
}

function serverTrackForStatus(status: ServerUpdateStatus): ServerUpdateTrack {
  if (status.track) return status.track
  return status.current_version.split('+', 1)[0].includes('-') ? 'beta' : 'stable'
}

function serverUpdateCapabilityVersion(value: unknown): number {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return 0
  const version = (value as { version?: unknown }).version
  return typeof version === 'number' && Number.isFinite(version) ? version : 0
}

function serverSupportsPassiveUpdateReservation(health: Health | null | undefined): boolean {
  return serverUpdateCapabilityVersion(health?.capabilities?.server_updates) >= 7
}

function serverSupportsManagedUpdate(health: Health | null | undefined): boolean {
  const capability = health?.capabilities?.server_updates
  return Boolean(capability && typeof capability === 'object' && !Array.isArray(capability)
    && (capability as { available?: unknown }).available === true)
}

function serverUpdateStartWasAccepted(
  status: ServerUpdateStatus,
  requestedVersion?: string,
  requestedTrack?: ServerUpdateTrack
): boolean {
  if (!requestedVersion) return false
  if (requestedTrack && status.track && status.track !== requestedTrack) return false
  if (serverUpdateIsActive(status)) return status.target_version === requestedVersion
  if (status.phase === 'complete' || status.phase === 'current') {
    return status.current_version === requestedVersion || status.target_version === requestedVersion
  }
  return false
}

function serverWorkCounts(health: Health | null | undefined): { active: number; queued: number } {
  const active = Math.max(
    health?.active_sessions?.length || 0,
    health?.active?.length || 0,
    health?.active_runs?.length || 0
  )
  const queued = Object.values(health?.queued || {}).reduce((total, count) => (
    total + (typeof count === 'number' && Number.isFinite(count) ? Math.max(0, Math.floor(count)) : 0)
  ), 0)
  return { active, queued }
}

function serverUpdateBlockingQueuedTurns(health: Health | null | undefined): number {
  const advertised = health?.update_blocking_queued_count
  const queueSafeUpdates = serverUpdateCapabilityVersion(health?.capabilities?.server_updates) >= 3
  return queueSafeUpdates
    && typeof advertised === 'number'
    && Number.isInteger(advertised)
    && advertised >= 0
    ? advertised
    : serverWorkCounts(health).queued
}

function serverWorkDescription(active: number, queued: number): string {
  return [
    active > 0 ? `${active} active ${active === 1 ? 'turn' : 'turns'}` : '',
    queued > 0 ? `${queued} queued ${queued === 1 ? 'turn' : 'turns'}` : ''
  ].filter(Boolean).join(' and ')
}

function boundedServerRestartCount(value: unknown): number {
  return typeof value === 'number' && Number.isFinite(value) && !Number.isNaN(value)
    ? Math.min(SERVER_RESTART_COUNT_LIMIT, Math.max(0, Math.floor(value)))
    : 0
}

function validatedServerRestartBlockerSnapshot(value: unknown): ServerRestartBlockerSnapshot | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null
  const raw = value as Partial<ServerRestartBlockerSnapshot>
  if (
    raw.version !== 2
    || typeof raw.revision !== 'string'
    || !SERVER_RESTART_REVISION_PATTERN.test(raw.revision)
    || typeof raw.has_forceable_blockers !== 'boolean'
    || typeof raw.has_safety_blockers !== 'boolean'
    || typeof raw.has_blockers !== 'boolean'
    || typeof raw.tmux_server_in_service_cgroup !== 'boolean'
    || typeof raw.tmux_server_cgroup_unknown !== 'boolean'
  ) return null
  const snapshot: ServerRestartBlockerSnapshot = {
    version: 2,
    revision: raw.revision,
    active_count: boundedServerRestartCount(raw.active_count),
    restart_blocking_queued_count: boundedServerRestartCount(raw.restart_blocking_queued_count),
    provider_background_count: boundedServerRestartCount(raw.provider_background_count),
    tmux_server_in_service_cgroup: raw.tmux_server_in_service_cgroup,
    tmux_server_cgroup_unknown: raw.tmux_server_cgroup_unknown,
    server_maintenance_count: boundedServerRestartCount(raw.server_maintenance_count),
    mutation_count: boundedServerRestartCount(raw.mutation_count),
    deleting_session_count: boundedServerRestartCount(raw.deleting_session_count),
    codex_goals_reconfiguring: raw.codex_goals_reconfiguring === true,
    has_forceable_blockers: raw.has_forceable_blockers,
    has_safety_blockers: raw.has_safety_blockers,
    has_blockers: raw.has_blockers
  }
  const hasForceable = snapshot.active_count > 0
    || snapshot.restart_blocking_queued_count > 0
    || snapshot.provider_background_count > 0
    || snapshot.tmux_server_in_service_cgroup
    || snapshot.tmux_server_cgroup_unknown
  const hasSafety = snapshot.server_maintenance_count > 0
    || snapshot.mutation_count > 0
    || snapshot.deleting_session_count > 0
    || snapshot.codex_goals_reconfiguring
  if (
    snapshot.has_forceable_blockers !== hasForceable
    || snapshot.has_safety_blockers !== hasSafety
    || snapshot.has_blockers !== (hasForceable || hasSafety)
  ) return null
  // AgentsServer 0.1.26-beta.30+ advertises that a forced restart overrides
  // every blocker in the snapshot (including safety blockers) and marks
  // best-effort snapshots taken while an admission lock was wedged.
  if (raw.force_restart_available === true) snapshot.force_restart_available = true
  if (raw.snapshot_degraded === true) snapshot.snapshot_degraded = true
  return snapshot
}

/** Whether the server has said Force Restart overrides safety-critical work too. */
function forceRestartOverridesSafety(snapshot: ServerRestartBlockerSnapshot | null | undefined): boolean {
  return snapshot?.force_restart_available === true
}

/**
 * Whether the "Review force restart" path should be offered for a blocker
 * snapshot. Servers that override safety-critical work (beta.30+) allow it for
 * any blocker; older servers only when every blocker is forceable.
 */
function forceRestartReviewAvailable(snapshot: ServerRestartBlockerSnapshot | null | undefined): boolean {
  // beta.30+ makes Force Restart an always-available recovery path. A wedged
  // admission lock can make the bounded status snapshot report no counted
  // blockers even though the ordinary restart just failed, so do not gate the
  // recovery control on has_blockers for that contract.
  if (forceRestartOverridesSafety(snapshot)) return true
  if (!snapshot?.has_blockers) return false
  return snapshot.has_forceable_blockers && !snapshot.has_safety_blockers
}

function serverRestartBlockerDescriptions(snapshot: ServerRestartBlockerSnapshot): string[] {
  const count = (value: number) => value.toLocaleString('en-US')
  return [
    snapshot.active_count > 0
      ? `${count(snapshot.active_count)} active ${snapshot.active_count === 1 ? 'turn' : 'turns'}`
      : '',
    snapshot.restart_blocking_queued_count > 0
      ? `${count(snapshot.restart_blocking_queued_count)} non-durable queued ${snapshot.restart_blocking_queued_count === 1 ? 'turn' : 'turns'}`
      : '',
    snapshot.provider_background_count > 0
      ? `${count(snapshot.provider_background_count)} provider background ${snapshot.provider_background_count === 1 ? 'task' : 'tasks'}`
      : '',
    snapshot.tmux_server_in_service_cgroup
      ? t("ui.Dialogs.serverRestartBlockerDescriptions.tmux_server_is_inside_agents_server_servic_0329fec")
      : '',
    snapshot.tmux_server_cgroup_unknown
      ? t("ui.Dialogs.serverRestartBlockerDescriptions.tmux_server_isolation_could_not_be_verifie_93cfdc6")
      : '',
    snapshot.server_maintenance_count > 0
      ? `${count(snapshot.server_maintenance_count)} server maintenance ${snapshot.server_maintenance_count === 1 ? 'operation' : 'operations'}`
      : '',
    snapshot.mutation_count > 0
      ? `${count(snapshot.mutation_count)} in-flight control ${snapshot.mutation_count === 1 ? 'request' : 'requests'}`
      : '',
    snapshot.deleting_session_count > 0
      ? `${count(snapshot.deleting_session_count)} session ${snapshot.deleting_session_count === 1 ? 'deletion' : 'deletions'}`
      : '',
    snapshot.codex_goals_reconfiguring ? t("ui.Dialogs.serverRestartBlockerDescriptions.codex_goal_reconfiguration_cf6e1ec") : '',
    snapshot.snapshot_degraded
      ? t("ui.Dialogs.serverRestartBlockerDescriptions.blocker_snapshot_was_degraded_some_active__50a6160")
      : ''
  ].filter(Boolean)
}

function deferredServerUpdateMessage(
  version: string,
  track: ServerUpdateTrack,
  active: number,
  queued: number
): string {
  const work = serverWorkDescription(active, queued)
  const verb = active + queued === 1 ? 'finishes' : 'finish'
  const channel = track === 'beta' ? 'Beta' : 'Stable'
  return work
    ? `Waiting to install the latest ${channel} (currently ${version}) after ${work} ${verb}. No work will be stopped. ${PENDING_SERVER_UPDATE_USABILITY_MESSAGE}`
    : t("ui.Dialogs.deferredServerUpdateMessage.installing_the_latest_as_soon_as_the_serve_8417e12", { "channel": String(channel), "usability": String(PENDING_SERVER_UPDATE_USABILITY_MESSAGE) })
}

function serverUpdateMessage(
  status: ServerUpdateStatus | null | undefined,
  health: Health | null | undefined
): string | null {
  if (status?.phase === 'current') return t("ui.Dialogs.serverUpdateMessage.this_is_the_latest_one_0791214")
  const statusMessage = status?.message?.trim() || null
  if (status?.phase !== 'pending') return statusMessage
  const blockerMessage = serverUpdateBlockerMessage(status)
  const usabilityMessage = serverSupportsPassiveUpdateReservation(health)
    && !(statusMessage && /\b(?:remains usable|work remains available|new work can defer)\b/i.test(statusMessage))
    ? PENDING_SERVER_UPDATE_USABILITY_MESSAGE
    : null
  return [statusMessage, blockerMessage, usabilityMessage].filter(Boolean).join(' ') || null
}

function updateCheckedAtLabel(value: string | undefined): string | null {
  if (!value) return null
  const checkedAt = new Date(value)
  if (Number.isNaN(checkedAt.getTime())) return null
  return t("ui.Dialogs.updateCheckedAtLabel.checked_06d1e85", { "time": String(checkedAt.toLocaleTimeString([], { hour: 'numeric', minute: '2-digit', second: '2-digit' })) })
}

function serverUpdateBlockerMessage(status: ServerUpdateStatus | null | undefined): string | null {
  const counts = status?.blocker_counts
  if (!counts) return null
  const item = (count: number, singular: string, plural = `${singular}s`) => (
    `${count} ${count === 1 ? singular : plural}`
  )
  return `Blockers: ${[
    item(counts.active_runs, 'active run'),
    item(counts.queued_turns, 'queued turn'),
    item(counts.provider_background_tasks, 'provider background task'),
    item(counts.in_flight_server_changes, 'in-flight server change')
  ].join(' · ')}.`
}

function guidedServerSetupBlockedMessage(active: number, queued: number): string {
  return `Guided server setup cannot restart while ${serverWorkDescription(active, queued)} are running. Finish that work, then retry.`
}

function serverUpdateWasDeferred(error: unknown): boolean {
  return !serverUpdateStartErrorIsAmbiguous(error)
    && /server update deferred|active agent runs?|queued turns?/i.test(message(error))
}

function serverUpdateRecoveryWarning(
  error: unknown,
  status?: ServerUpdateStatus | null
): string | null {
  const code = status?.error_code
  if (
    status?.retryable === true
    || code === 'unsafe_update_tmux_cgroup'
    || code === 'unsafe_update_service_cgroup'
  ) {
    return [status?.message?.trim(), status?.error_action?.trim()].filter(Boolean).join(' ') || message(error)
  }
  const legacy = message(error)
  return /unsafe_update_(?:tmux|service)_cgroup|detached tmux server is inside agents-server\.service|default tmux server outside agents-server\.service|verify the detached tmux server(?:'s|’s) cgroup|separate user scope|untracked process(?:es)? remain(?:s)? inside agents-server\.service|verify that its service cgroup is free of child processes/i.test(legacy)
    ? legacy
    : null
}

function serverUpdateStartErrorMessage(error: unknown, status?: ServerUpdateStatus | null): string {
  if (status && (serverUpdateIsActive(status) || status.phase === 'failed')) {
    return status.message?.trim() || message(error)
  }
  return message(error)
}

function serverUpdateRejectedQueuedTurns(error: unknown): boolean {
  return /queued turns?/i.test(message(error))
}

function serverUpdateNeedsLegacyQueuedTurnWait(
  health: Health | null | undefined,
  error: unknown
): boolean {
  return serverUpdateRejectedQueuedTurns(error)
    && serverUpdateCapabilityVersion(health?.capabilities?.server_updates) < 3
}

export function Dialogs() {
  useLocale()
  return <>
    <ServerOnboardingDialog />
    <SettingsDialog />
    <SessionDialog mode="newChat" />
    <SessionDialog mode="resume" />
    <ImportChatsDialog />
    <FolderDialog />
    <SearchDialog />
    <DigestDialog />
    <JobDialog />
    <RenameChatDialog />
    <RenameFolderDialog />
    <HandoverChatDialog />
    <ChatShareDialog />
    <ConfirmActionDialog<Session> eventName="agentsdock:confirm-delete" titleKey="ui.Dialogs.ConfirmDeleteDialog.delete_chat_80aaa1b"
      description={session => t("ui.Dialogs.ConfirmDeleteDialog.and_its_agentsdock_history_will_be_removed_19e5a63", { "chat": String(session.title) })}
      cancelKey="ui.Dialogs.ConfirmDeleteDialog.cancel_19766ed" confirmKey="ui.Dialogs.ConfirmDeleteDialog.delete_chat_93291d9"
      run={session => useAppStore.getState().deleteSession(session.id)} />
    <ConfirmActionDialog<{ sessionId: string; runId: string; files?: AgentFile[] }> eventName="agentsdock:confirm-restore-checkpoint" titleKey="timeline.rewind.restoreCheckpoint"
      description={() => t('sessionRewind.confirmRestore')} cancelKey="sessionRewind.cancel" confirmKey="timeline.rewind.restoreCheckpoint"
      run={target => useAppStore.getState().restoreCheckpoint(target.sessionId, target.runId, target.files)} />
    <ConfirmActionDialog<Session> eventName="agentsdock:confirm-reload-history" titleKey="historyReload.title"
      description={() => t('historyReload.description')} cancelKey="sessionRewind.cancel" confirmKey="historyReload.confirm"
      run={session => useAppStore.getState().reloadHistory(session.id)} />
  </>
}

type AppSettingsSection = 'general' | 'terminal' | 'shortcuts' | 'server' | 'updates'

function NewChatDefaultSettings() {
  const catalog = useAppStore(state => state.runtimeCatalog)
  const health = useAppStore(state => state.health)
  const [scope] = useState(() => captureWorkspaceScope(useAppStore.getState()))
  const [defaults, setDefaults] = useState<NewChatDefaults | null>(null)
  const [saving, setSaving] = useState(false)
  const [failed, setFailed] = useState(false)

  useEffect(() => {
    if (!scope || !window.agentsDock.preferences?.getScoped) return
    let current = true
    void getWorkspacePreference<unknown>(scope, NEW_CHAT_DEFAULTS_PREFERENCE_KEY, null).then(value => {
      if (!current) return
      const state = useAppStore.getState()
      setDefaults(resolveNewChatDefaults(value, state, state.selectedSessionId) ?? {
        version: 1, backend: 'codex', model: null, effort: null, folder: 'General', cwd: ''
      })
    }).catch(() => { if (current) setFailed(true) })
    return () => { current = false }
  }, [scope])

  if (!defaults) return failed ? <p role="alert">{t('settings.defaultsError')}</p> : null
  const { backend, model, effort, codex_provider } = defaults
  const choice = chatBackendChoice(defaults)
  const agents = selectableChatBackendChoices(health, catalog)
  if (!agents.includes(choice)) agents.push(choice)
  const models = runtimeCatalogOptions(catalog, backend, 'models', model, codex_provider)
  const levels = runtimeEffortOptions(catalog, backend, model, null, codex_provider)
  const save = async (patch: Partial<NewChatDefaults>) => {
    const next = { ...defaults, ...patch }
    setSaving(true)
    setFailed(false)
    try {
      await saveNewChatDefaults(scope, next)
      setDefaults(next)
    } catch {
      setFailed(true)
    } finally {
      setSaving(false)
    }
  }

  return <section className="new-chat-defaults" aria-labelledby="settings-defaults-title">
    <h3 id="settings-defaults-title">{t('settings.chatDefaults')}</h3>
    <div className="app-settings-list">
      <label className="app-settings-row">
        <strong className="app-settings-row-title">{t('settings.defaultAgent')}</strong>
        <select className="app-settings-select" disabled={saving} value={choice}
          onChange={event => void save({ ...chatBackendSelection(event.target.value as ChatBackendChoice), model: null, effort: null })}>
          {agents.map(agent => {
            const selected = chatBackendSelection(agent)
            return <option key={agent} value={agent} disabled={Boolean(runtimeSelectionError(health, catalog, selected.backend, null, selected.codex_provider))}>
              {backendLabel(selected.backend, selected.codex_provider)}
            </option>
          })}
        </select>
      </label>
      <label className="app-settings-row">
        <strong className="app-settings-row-title">{t('settings.defaultModel')}</strong>
        <select className="app-settings-select" disabled={saving} value={model ?? ''} onChange={event => {
          const next = event.target.value || null
          void save({ model: next, effort: runtimeEffortAfterModelChange(catalog, backend, next, effort, codex_provider) })
        }}>
          {models.map(option => <option key={option.value} value={option.value} disabled={option.locked}>{option.label}</option>)}
        </select>
      </label>
      {backend !== 'cursor' && backend !== 'opencode' && levels.some(option => option.value) && <label className="app-settings-row">
        <strong className="app-settings-row-title">{t('settings.defaultEffort')}</strong>
        <select className="app-settings-select" disabled={saving} value={effort ?? ''}
          onChange={event => void save({ effort: event.target.value || null })}>
          {levels.map(option => <option key={option.value} value={option.value} disabled={option.locked}>{option.label}</option>)}
        </select>
      </label>}
    </div>
    {failed && <p role="alert">{t('settings.defaultsError')}</p>}
  </section>
}

export function AppSettingsDialog({ serverSettings, serverUpdates, onServerUpdatesVisible, onServerReleaseChecksVisible, onCoordinatedServerUpdate }: {
  serverSettings?: ReactNode; serverUpdates?: ReactNode; onServerUpdatesVisible?: (visible: boolean) => void
  onServerReleaseChecksVisible?: (visible: boolean) => void
  onCoordinatedServerUpdate?: (status: CoordinatedServerUpdate | null) => void
} = {}) {
  useLocale()
  const generation = useAppStore(state => state.profileGeneration)
  const language = useLanguagePreference()
  const appSettingsOpen = Boolean(useAppStore(state => state.modals.appSettings))
  const legacyServerSettingsOpen = Boolean(useAppStore(state => state.modals.settings))
  const connected = useAppStore(state => state.connected)
  const health = useAppStore(state => state.health)
  const profiles = useAppStore(state => state.profiles)
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const open = appSettingsOpen || legacyServerSettingsOpen
  const [section, setSection] = useState<AppSettingsSection>('general')
  const [appearance, setAppearance] = useState<AppearanceMode>('system')
  const [colorThemes, setColorThemes] = useState<ColorThemeChoice>(readColorThemes)
  const [update, setUpdate] = useState<AppUpdateStatus | null>(null)
  const [updateTrackBusy, setUpdateTrackBusy] = useState(false)
  const [updateCancelBusy, setUpdateCancelBusy] = useState(false)
  const activeSectionRef = useRef<HTMLButtonElement | null>(null)

  const closeSettings = () => {
    const store = useAppStore.getState()
    store.setModal('settings', false)
    store.setModal('appSettings', false)
  }

  useTransientClose(open, closeSettings)
  useEffect(() => {
    const selectSection = (event: Event) => {
      const next = (event as CustomEvent<AppSettingsSection | 'appearance'>).detail
      if (next === 'appearance') setSection('general')
      else if (next === 'general' || next === 'terminal' || next === 'shortcuts' || next === 'server' || next === 'updates') setSection(next)
    }
    window.addEventListener('agentsdock:app-settings-section', selectSection)
    return () => window.removeEventListener('agentsdock:app-settings-section', selectSection)
  }, [])
  useEffect(() => {
    if (legacyServerSettingsOpen) setSection('server')
  }, [legacyServerSettingsOpen])
  const activeCoordinatedUpdate = update?.serverUpdates?.find(server => server.profileId === activeProfileId) || null
  const manualServerUpdates = !update?.serverUpdates?.length || Boolean(activeProfileId && !activeCoordinatedUpdate)
  useEffect(() => {
    // An app-only release has no paired server operation. Keep the selected
    // server's manual update controls independent of that app release.
    const visible = open && update !== null && manualServerUpdates
    onServerUpdatesVisible?.(visible && (section === 'server' || section === 'updates'))
    onServerReleaseChecksVisible?.(visible && section === 'updates')
  }, [open, section, update !== null, manualServerUpdates, onServerUpdatesVisible, onServerReleaseChecksVisible])
  useEffect(() => {
    onCoordinatedServerUpdate?.(activeCoordinatedUpdate)
  }, [activeCoordinatedUpdate, onCoordinatedServerUpdate])
  useEffect(() => {
    if (!open) return
    let active = true
    setAppearance(readAppearance())
    setColorThemes(readColorThemes())
    const unsubscribe = window.agentsDock.events.on('app:update', status => {
      if (active) setUpdate(status)
    })
    void Promise.resolve(window.agentsDock.updates.status()).then(status => {
      if (!active) return undefined
      if (status) setUpdate(status)
    }).catch(error => {
      if (active) useAppStore.getState().setError(message(error))
    })
    return () => {
      active = false
      unsubscribe()
    }
  }, [open])

  const chooseAppearance = (mode: AppearanceMode) => {
    setAppearance(mode)
    setAppearanceMode(mode)
  }
  const chooseColorTheme = (mode: ResolvedAppearance, id: string) => {
    setColorThemes(current => ({ ...current, [mode]: id }))
    setColorTheme(mode, id)
  }
  const chooseUpdateTrack = async (track: AppUpdateTrack) => {
    if (!update || update.track === track) return
    setUpdateTrackBusy(true)
    try { setUpdate(await window.agentsDock.updates.setTrack(track)) }
    catch (error) { useAppStore.getState().setError(message(error)) }
    finally { setUpdateTrackBusy(false) }
  }
  const checkForUpdates = async () => {
    try { setUpdate(await window.agentsDock.updates.check()) }
    catch (error) { useAppStore.getState().setError(message(error)) }
  }
  const installUpdate = async () => {
    try { await window.agentsDock.updates.install() }
    catch (error) { useAppStore.getState().setError(message(error)) }
  }
  const cancelUpdate = async () => {
    setUpdateCancelBusy(true)
    try { setUpdate(await window.agentsDock.updates.cancel()) }
    catch (error) { useAppStore.getState().setError(message(error)) }
    finally { setUpdateCancelBusy(false) }
  }
  const updateBusy = Boolean(update && (
    update.state === 'checking'
    || (update.channel === 'direct' && ['available', 'downloading'].includes(update.state))
  ))
  const updateTrackLocked = Boolean(update && (
    update.state === 'checking'
    || (update.channel === 'direct' && ['available', 'downloading', 'installing'].includes(update.state))
  ))
  const developmentUpdateCheckEnabled = update?.channel === 'development' && update.state !== 'disabled'
  const appUpdateCheckedAt = updateCheckedAtLabel(update?.checkedAt)
  const serverVersion = health?.server_version || profiles.find(profile => profile.id === activeProfileId)?.serverVersion
  const hasConfiguredServer = connected || Boolean(health?.server_identity) || profiles.some(profile =>
    profile.serverSetupComplete || profile.hasAccessToken || Boolean(profile.serverIdentity)
  )

  return <Dialog.Root open={open} onOpenChange={value => { if (!value) closeSettings() }}>
    <Dialog.Portal>
      <Dialog.Overlay className="dialog-overlay app-settings-overlay" />
      <Dialog.Content className="app-settings-dialog" onOpenAutoFocus={event => {
        event.preventDefault()
        activeSectionRef.current?.focus()
      }}>
        <Dialog.Description className="sr-only">{t('settings.description')}</Dialog.Description>
        <button type="button" className="icon-button app-settings-close" aria-label={t('settings.close')} onClick={closeSettings}><X size={17} /></button>
        <aside className="app-settings-sidebar">
          <Dialog.Title>{t('settings.title')}</Dialog.Title>
          <nav aria-label={t('settings.sections')}>
            <button ref={section === 'general' ? activeSectionRef : undefined} type="button" className={section === 'general' ? 'active' : ''} aria-current={section === 'general' ? 'page' : undefined} onClick={() => setSection('general')}><span>{t('settings.general')}</span></button>
            <button ref={section === 'terminal' ? activeSectionRef : undefined} type="button" className={section === 'terminal' ? 'active' : ''} aria-current={section === 'terminal' ? 'page' : undefined} onClick={() => setSection('terminal')}><span>{t('settings.terminal')}</span></button>
            <button ref={section === 'shortcuts' ? activeSectionRef : undefined} type="button" className={section === 'shortcuts' ? 'active' : ''} aria-current={section === 'shortcuts' ? 'page' : undefined} onClick={() => setSection('shortcuts')}><span>{t('settings.keyboardShortcuts')}</span></button>
            <button ref={section === 'server' ? activeSectionRef : undefined} type="button" className={section === 'server' ? 'active' : ''} aria-current={section === 'server' ? 'page' : undefined} onClick={() => setSection('server')}><span>{t('settings.server')}</span></button>
            <button ref={section === 'updates' ? activeSectionRef : undefined} type="button" className={section === 'updates' ? 'active' : ''} aria-current={section === 'updates' ? 'page' : undefined} onClick={() => setSection('updates')}><span>{t('settings.updates')}</span></button>
          </nav>
        </aside>
        <div className="app-settings-content">
          {section === 'general' && <section className="app-settings-section" aria-labelledby="app-settings-general-title">
            <header><h2 id="app-settings-general-title">{t('settings.general')}</h2></header>
            <div className="app-settings-list">
              <label className="app-settings-row">
                <strong className="app-settings-row-title">{t('language.label')}</strong>
                <select className="app-settings-select" aria-label={t('language.label')} value={language.preference} onChange={event => void language.setPreference(event.currentTarget.value as LanguagePreference)}>
                  <option value="system">{t('language.system')}</option>
                  {localeOptions.map(option => <option key={option.value} value={option.value}>{option.label}</option>)}
                </select>
              </label>
              {language.saveFailed && <p role="status">{t('language.saveFailed')}</p>}
              <label className="app-settings-row">
                <strong className="app-settings-row-title">{t('settings.theme')}</strong>
                <select className="app-settings-select" aria-label={t('settings.appTheme')} value={appearance} onChange={event => chooseAppearance(event.currentTarget.value as AppearanceMode)}>
                  <option value="system">{t('settings.systemTheme')}</option>
                  <option value="light">{t('settings.lightTheme')}</option>
                  <option value="dark">{t('settings.darkTheme')}</option>
                </select>
              </label>
              {(['light', 'dark'] as const).map(mode => <label key={mode} className="app-settings-row">
                <strong className="app-settings-row-title">{t(mode === 'light' ? 'settings.lightColorTheme' : 'settings.darkColorTheme')}</strong>
                <select className="app-settings-select" aria-label={t(mode === 'light' ? 'settings.lightColorTheme' : 'settings.darkColorTheme')} value={colorThemes[mode]} onChange={event => chooseColorTheme(mode, event.currentTarget.value)}>
                  {colorThemeOptions(mode).map(option => <option key={option.id} value={option.id}>{option.label}</option>)}
                </select>
              </label>)}
              <ReasoningDisplaySettings />
              <GlobalHotkeyRow />
              <div className="app-settings-row">
                <strong className="app-settings-row-title">AgentsDock</strong>
                <span className="app-settings-value">{update?.currentVersion ? t('settings.version', { version: update.currentVersion }) : t('settings.versionUnavailable')}</span>
              </div>
              <div className="app-settings-row">
                <strong className="app-settings-row-title">AgentsServer</strong>
                <span className="app-settings-value">{serverVersion ? t('settings.version', { version: serverVersion }) : t('settings.versionUnavailable')}</span>
              </div>
            </div>
            {connected && activeProfileId && <NewChatDefaultSettings key={`${activeProfileId}:${generation}:${health?.server_identity ?? ''}`} />}
          </section>}
          {section === 'terminal' && <TerminalSettings />}
          {section === 'shortcuts' && <KeyboardShortcutsSettings />}
          {section === 'server' && <section className="app-settings-section" aria-labelledby="app-settings-server-title">
            <header><h2 id="app-settings-server-title">{t('settings.server')}</h2></header>
            {serverSettings}
          </section>}
          {section === 'updates' && <section className="app-settings-section" aria-labelledby="app-settings-updates-title">
            <header><h2 id="app-settings-updates-title">{t('settings.updates')}</h2></header>
            <div className="app-settings-list">
              <div className="app-settings-row app-settings-update-row">
                <div className="app-settings-row-copy"><strong>AgentsDock {update?.currentVersion ? <small>v{update.currentVersion}</small> : null}</strong><span role="status" aria-live="polite">{[update?.state === 'not-available' ? t("ui.Dialogs.AppSettingsDialog.this_is_the_latest_one_0791214") : update?.message || t("ui.Dialogs.AppSettingsDialog.checking_for_updates_497a199"), appUpdateCheckedAt].filter(Boolean).join(' · ')}</span></div>
                <div className="app-settings-actions">
                  {(update?.channel === 'direct' || update?.channel === 'development') && <div className="segmented update-track-picker" role="group" aria-label={t("ui.Dialogs.AppSettingsDialog.app_update_channel_95487e7")}>
                    <button type="button" className={update.track === 'stable' ? 'active' : ''} aria-pressed={update.track === 'stable'} disabled={updateTrackBusy || updateTrackLocked || updateCancelBusy} onClick={() => void chooseUpdateTrack('stable')}>{t("ui.Dialogs.AppSettingsDialog.stable_90ee305")}</button>
                    <button type="button" className={update.track === 'beta' ? 'active' : ''} aria-pressed={update.track === 'beta'} disabled={updateTrackBusy || updateTrackLocked || updateCancelBusy} onClick={() => void chooseUpdateTrack('beta')}>{t("ui.Dialogs.AppSettingsDialog.beta_7033903")}</button>
                  </div>}
                  {update?.channel === 'app-store' && <span className="app-settings-value">App Store</span>}
                  {update?.channel === 'development' && <button type="button" className="quiet-button" disabled={!developmentUpdateCheckEnabled || updateBusy || updateTrackBusy} title={developmentUpdateCheckEnabled ? undefined : update.message || t("ui.Dialogs.AppSettingsDialog.app_update_checks_are_unavailable_for_this_86d2da7")} onClick={() => void checkForUpdates()}>{updateBusy || updateTrackBusy ? <LoaderCircle className="spin" size={13} /> : <RefreshCw size={13} />}{updateBusy || updateTrackBusy ? t("ui.Dialogs.AppSettingsDialog.checking_ec963ff") : t("ui.Dialogs.AppSettingsDialog.check_for_updates_f26f327")}</button>}
                  {update?.channel === 'direct' && update.state !== 'downloaded' && update.state !== 'installing' && <button type="button" className="quiet-button" disabled={updateBusy || updateTrackBusy || updateCancelBusy} onClick={() => void checkForUpdates()}>{updateBusy || updateTrackBusy ? <LoaderCircle className="spin" size={13} /> : <RefreshCw size={13} />}{t("ui.Dialogs.AppSettingsDialog.check_for_updates_f26f327")}</button>}
                  {update?.channel === 'direct' && update.state === 'downloaded' && <button type="button" className="primary-button" disabled={updateCancelBusy || updateTrackBusy} onClick={() => void installUpdate()}><Download size={13} />{t("ui.Dialogs.AppSettingsDialog.restart_to_update_451d3a7")}</button>}
                  {update?.channel === 'direct' && update.state === 'installing' && <span className="app-settings-value"><LoaderCircle className="spin" size={13} />{t("ui.Dialogs.AppSettingsDialog.restarting_75d0f14")}</span>}
                  {update?.channel === 'direct' && (update.state === 'downloaded' || update.cancelable) && <button type="button" className="quiet-button" disabled={updateCancelBusy} onClick={() => void cancelUpdate()}>{updateCancelBusy ? <LoaderCircle className="spin" size={13} /> : <X size={13} />}{updateCancelBusy ? t('appUpdate.cancelling') : update.state === 'downloaded' ? t('appUpdate.discard') : t('appUpdate.cancel')}</button>}
                </div>
              </div>
              {update?.state === 'downloading' && <div className="app-settings-update-progress" role="progressbar" aria-label={t("ui.Dialogs.AppSettingsDialog.update_download_1c20b42")} aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.round(update.progress ?? 0)}><span style={{ width: `${update.progress ?? 0}%` }} /></div>}
              {update?.serverUpdates?.map(server => <CoordinatedServerUpdateRow key={server.profileId} server={server} onUpdate={setUpdate} />)}
              {update?.serverUpdateMessage && <p role="status">{update.serverUpdateMessage}</p>}
            </div>
            {manualServerUpdates && serverUpdates}
            <div className="app-settings-server-inventory">
              {profiles.map(profile => {
                const currentVersion = profile.id === activeProfileId
                  ? health?.server_version || profile.serverVersion
                  : profile.serverVersion
                return <div className="app-settings-row" key={profile.id}>
                  <div className="app-settings-row-copy">
                    <strong>{profile.name}</strong>
                    <span>{profile.serverUrl}</span>
                  </div>
                  <span className="app-settings-value">{currentVersion ? `AgentsServer ${currentVersion}` : t('settings.versionUnavailable')}</span>
                </div>
              })}
            </div>
            {!hasConfiguredServer && <div className="app-settings-server-actions">
              <button type="button" className="server-setup-guide compact" onClick={() => {
                closeSettings()
                window.dispatchEvent(new CustomEvent('agentsdock:server-setup', { detail: { intent: 'setup' } }))
              }}>
                <span className="server-setup-icon"><Server size={18} /></span>
                <span><strong>{t('ui.WelcomeChat.WelcomeChat.set_up_your_server_8e99107')}</strong></span>
                <ArrowRight size={15} />
              </button>
            </div>}
          </section>}
        </div>
      </Dialog.Content>
    </Dialog.Portal>
  </Dialog.Root>
}

/** System-wide bring-to-front shortcut: focus the field, press the combination; Backspace clears, Esc cancels. */
function GlobalHotkeyRow() {
  useLocale()
  const [state, setState] = useState<{ accelerator: string | null; error: string | null }>({ accelerator: null, error: null })
  const [recording, setRecording] = useState(false)
  useEffect(() => { void window.agentsDock.native?.getGlobalHotkey?.().then(setState) }, [])
  const apply = (accelerator: string | null) => { void window.agentsDock.native.setGlobalHotkey(accelerator).then(setState) }
  return <div className="app-settings-row">
    <strong className="app-settings-row-title">{t('settings.globalHotkey')}</strong>
    <div className="app-settings-actions">
      <button
        type="button"
        className={`hotkey-recorder${recording ? ' recording' : ''}`}
        title={t('settings.globalHotkeyRecording')}
        onFocus={() => setRecording(true)}
        onBlur={() => setRecording(false)}
        onKeyDown={event => {
          if (event.key === 'Tab') return
          event.preventDefault()
          if (event.key === 'Escape') { event.currentTarget.blur(); return }
          if (event.key === 'Backspace' || event.key === 'Delete') { apply(null); event.currentTarget.blur(); return }
          const next = acceleratorFromKeyboardEvent(event.nativeEvent)
          if (!next) return
          apply(next)
          event.currentTarget.blur()
        }}
      >{recording ? t('settings.globalHotkeyRecording') : state.accelerator ? formatAccelerator(state.accelerator) : t('settings.globalHotkeyNone')}</button>
      {state.accelerator && !recording && <button type="button" className="quiet-button" onClick={() => apply(null)}>{t('settings.globalHotkeyClear')}</button>}
      {state.error && <span className="app-settings-value" role="alert">{t('settings.globalHotkeyError', { accelerator: formatAccelerator(state.error) })}</span>}
    </div>
  </div>
}

export function ServerOnboardingDialog() {
  useLocale()
  const connected = useAppStore(state => state.connected)
  // The app only talks to the local hub; onboarding is needed only while that
  // profile is active, has no token and is not connected.
  const hubNeedsSetup = useAppStore(state => {
    const hub = state.profiles.find(profile => profile.serverUrl === DEFAULT_SERVER_URL)
    return Boolean(hub && hub.id === state.activeProfileId && !hub.hasAccessToken && !state.connected)
  })
  // The server on 7850 answered 401 to the hub profile without a token: ask for the token, not an install. The main
  // process tries the local token files on that same 401, so this can show briefly until that search ends.
  const hubNeedsToken = useAppStore(state => {
    const hub = state.profiles.find(profile => profile.serverUrl === DEFAULT_SERVER_URL)
    return Boolean(hub && !hub.hasAccessToken && hub.lastConnectionError && /\b(?:401|unauthori[sz]ed)\b/i.test(hub.lastConnectionError))
  })
  const [intent, setIntent] = useState<ServerSetupIntent>('setup')
  const [tokenFiles, setTokenFiles] = useState<string[]>([])
  const [pastedToken, setPastedToken] = useState('')
  const [open, setOpen] = useState(false)
  const [teamHubHost, setTeamHubHost] = useState(true)
  const [hostOrigin, setHostOrigin] = useState<TeamNetworkHostOrigin | null>(null)
  const [teamNetworkServerName, setTeamNetworkServerName] = useState('')
  const [installing, setInstalling] = useState(false)
  const [cancelling, setCancelling] = useState(false)
  const [progress, setProgress] = useState<ServerSetupProgress[]>([])
  const [setupError, setSetupError] = useState<string | null>(null)
  const [diagnosticNotice, setDiagnosticNotice] = useState<string | null>(null)
  const [installStartedAt, setInstallStartedAt] = useState<number | null>(null)
  const [elapsedSeconds, setElapsedSeconds] = useState(0)
  const visible = useDocumentVisible()
  const [capabilities, setCapabilities] = useState<ServerSetupCapabilities | null>(null)
  const cancelRequestedRef = useRef(false)
  const roleChangeInFlightRef = useRef(false)

  useEffect(() => {
    let active = true
    void window.agentsDock.setup.capabilities().then(setup => { if (active) setCapabilities(setup) })
    return () => { active = false }
  }, [])
  useEffect(() => {
    if (hubNeedsSetup) setOpen(true)
  }, [hubNeedsSetup])
  useEffect(() => {
    if (!hubNeedsToken) return
    let active = true
    void window.agentsDock.hub.localTokenFiles().then(files => { if (active) setTokenFiles(files) })
    return () => { active = false }
  }, [hubNeedsToken])
  useEffect(() => {
    if (connected && intent === 'setup' && !installing) setOpen(false)
  }, [connected, installing, intent])
  useEffect(() => {
    const show = (event: Event) => {
      // Mirror mode: everything runs on the other Mac, so this Mac never installs or starts a server of its own.
      if (useAppStore.getState().mirrorHubUrl) {
        useAppStore.getState().setError(t('mirror.noLocalSetup'))
        return
      }
      const detail = (event as CustomEvent<{ intent?: ServerSetupIntent; origin?: TeamNetworkHostOrigin }>).detail
      const nextIntent: ServerSetupIntent = detail?.intent === 'update-beta'
        ? 'update-beta'
        : detail?.intent === 'host-team-network'
          ? 'host-team-network'
          : 'setup'
      setIntent(nextIntent)
      setTeamHubHost(nextIntent !== 'update-beta')
      setProgress([])
      setSetupError(null)
      setDiagnosticNotice(null)
      setInstallStartedAt(null)
      setElapsedSeconds(0)
      if (nextIntent === 'host-team-network') {
        const origin = detail?.origin
        const validOrigin = origin
          && typeof origin.profileId === 'string' && Boolean(origin.profileId.trim())
          && Number.isSafeInteger(origin.profileGeneration) && origin.profileGeneration >= 0
          && typeof origin.serverIdentity === 'string' && Boolean(origin.serverIdentity.trim())
          && typeof origin.serverName === 'string' && Boolean(origin.serverName.trim())
        setHostOrigin(validOrigin ? { ...origin } : null)
        setTeamNetworkServerName(validOrigin ? origin.serverName : '')
        if (!validOrigin) setSetupError('The selected server changed. Close this dialog and try again from Team Network.')
      } else {
        setHostOrigin(null)
        setTeamNetworkServerName('')
      }
      setOpen(true)
    }
    window.addEventListener('agentsdock:server-setup', show)
    return () => window.removeEventListener('agentsdock:server-setup', show)
  }, [])
  useEffect(() => window.agentsDock.events.on('server:setup-progress', value => {
    setProgress(current => [...current.slice(-49), value])
  }), [])
  useEffect(() => {
    if (!installing || installStartedAt === null || !visible) return
    const updateElapsed = () => setElapsedSeconds(Math.max(0, Math.floor((Date.now() - installStartedAt) / 1000)))
    updateElapsed()
    const timer = window.setInterval(updateElapsed, 1_000)
    return () => window.clearInterval(timer)
  }, [installStartedAt, installing, visible])

  const install = async () => {
    cancelRequestedRef.current = false
    setInstalling(true)
    setCancelling(false)
    setProgress([])
    setSetupError(null)
    setDiagnosticNotice(null)
    setInstallStartedAt(Date.now())
    setElapsedSeconds(0)
    try {
      await window.agentsDock.setup.run({
        target: 'local',
        port: 7850,
        track: intent === 'update-beta' ? 'beta' : 'stable',
        ...(intent === 'update-beta' && !teamHubHost ? {} : { teamHubHost: TEAM_NETWORK_UI_ENABLED && teamHubHost })
      })
      if (cancelRequestedRef.current) throw new Error('AgentsServer setup was cancelled.')
      setProgress(current => [...current.slice(-49), { phase: 'complete', message: 'Connecting AgentsDock…' }])
      // The installer wrote the token file; the main process reads it, stores it and reconnects.
      if (!await window.agentsDock.hub.adoptLocalToken()) throw new Error(t('hub.onboarding.tokenMissing'))
      setOpen(false)
    } catch (error) {
      setSetupError(cancelRequestedRef.current ? 'Setup cancelled. You can retry without losing existing chats.' : message(error))
    } finally {
      setInstalling(false)
      setCancelling(false)
    }
  }

  // The user started the local server by hand: re-read its token files. Or they pasted its token: check that one.
  const retry = async (token?: string) => {
    setSetupError(null)
    try {
      if (!await window.agentsDock.hub.adoptLocalToken(token)) setSetupError(t(token ? 'hub.onboarding.tokenRejected' : 'hub.onboarding.stillMissing'))
    } catch (error) {
      setSetupError(message(error))
    }
  }

  const configureTeamNetworkServer = async () => {
    if (!hostOrigin || roleChangeInFlightRef.current) return
    const origin = { ...hostOrigin }
    const serverName = teamNetworkServerName.trim()
    if (!serverName || new TextEncoder().encode(serverName).byteLength > 160) return
    roleChangeInFlightRef.current = true
    setInstalling(true)
    setSetupError(null)
    try {
      const status = await window.agentsDock.teamHub.configureServerRole({
        profileId: origin.profileId,
        profileGeneration: origin.profileGeneration,
        serverIdentity: origin.serverIdentity
      }, {
        role: 'host',
        serverName,
        networkName: serverName
      })
      if (
        status.profileId !== origin.profileId
        || status.profileGeneration !== origin.profileGeneration
        || status.serverIdentity !== origin.serverIdentity
        || status.designatedHost !== true
      ) throw new Error('The selected server did not apply the requested Team Network role.')
      if (status.bootstrapRequired || status.connectionState === 'needs-bootstrap') {
        throw new Error('The host was enabled, but the Team Network was not created. Update this AgentsServer and retry.')
      }
      setOpen(false)
      queueMicrotask(() => window.dispatchEvent(new CustomEvent('agentsdock:open-teamspace')))
    } catch (error) {
      setSetupError(message(error))
    } finally {
      roleChangeInFlightRef.current = false
      setInstalling(false)
    }
  }

  const cancelInstall = async () => {
    cancelRequestedRef.current = true
    setCancelling(true)
    setDiagnosticNotice(null)
    try {
      const cancelled = await window.agentsDock.setup.cancel()
      if (!cancelled) {
        cancelRequestedRef.current = false
        setSetupError(t("ui.Dialogs.cancelInstall.agentsdock_could_not_find_the_active_setup_a69cd06"))
        setCancelling(false)
      }
    } catch (error) {
      cancelRequestedRef.current = false
      setSetupError(t("ui.Dialogs.cancelInstall.could_not_cancel_setup_63a0a5b", { "detail": String(message(error)) }))
      setCancelling(false)
    }
  }

  const copySetupDiagnostics = async () => {
    setDiagnosticNotice(null)
    try {
      const diagnostics = await window.agentsDock.setup.diagnostics()
      const report = [
        'AgentsDock AgentsServer setup diagnostics',
        `State: ${diagnostics.state}`,
        diagnostics.target ? `Target: ${diagnostics.target}` : '',
        diagnostics.startedAt ? `Started: ${diagnostics.startedAt}` : '',
        diagnostics.updatedAt ? `Updated: ${diagnostics.updatedAt}` : '',
        `Elapsed: ${formatElapsed(elapsedSeconds)}`,
        setupError ? `Error: ${setupError}` : '',
        diagnostics.logPath ? `Log: ${diagnostics.logPath}` : '',
        diagnostics.tail.length > 0 ? `Recent output:\n${diagnostics.tail.join('\n')}` : ''
      ].filter(Boolean).join('\n')
      await window.agentsDock.native.writeClipboard(report)
      setDiagnosticNotice(t("ui.Dialogs.copySetupDiagnostics.diagnostics_copied_71c9986"))
    } catch (error) {
      setDiagnosticNotice(t("ui.Dialogs.copySetupDiagnostics.could_not_copy_diagnostics_ed7e222", { "detail": String(message(error)) }))
    }
  }

  const openSetupLog = async () => {
    setDiagnosticNotice(null)
    try {
      await window.agentsDock.setup.openLog()
      setDiagnosticNotice(t("ui.Dialogs.openSetupLog.opened_the_setup_log_606f440"))
    } catch (error) {
      setDiagnosticNotice(t("ui.Dialogs.openSetupLog.could_not_open_the_setup_log_c91a6ac", { "detail": String(message(error)) }))
    }
  }

  const currentProgress = progress.at(-1)

  const betaUpdate = intent === 'update-beta'
  const hostSetup = intent === 'host-team-network'
  // A freshly installed server answers 401 until install() adopts its token; keep the progress view meanwhile.
  const tokenPrompt = intent === 'setup' && hubNeedsToken && !installing
  const validTeamNetworkServerName = Boolean(teamNetworkServerName.trim())
    && new TextEncoder().encode(teamNetworkServerName.trim()).byteLength <= 160
    && !/[\u0000-\u001f\u007f]/.test(teamNetworkServerName.trim())
  const dialogTitle = hostSetup ? t('teamNetwork.setup.title') : betaUpdate ? t('mergeDialogs.setup.betaTitle') : t('mergeDialogs.setup.title')
  const dialogDescription = hostSetup ? t('teamNetwork.setup.description') : betaUpdate ? t('mergeDialogs.setup.betaDescription') : t('mergeDialogs.setup.description')
  const primaryActionLabel = installing
    ? betaUpdate ? t('ui.Dialogs.ServerOnboardingDialog.updating_dfe40ef') : t('ui.Dialogs.ServerOnboardingDialog.setting_up_c894bba')
    : setupError
      ? t('ui.Dialogs.ServerOnboardingDialog.retry_setup_8e08720')
      : betaUpdate ? t('ui.Dialogs.ServerOnboardingDialog.update_this_computer_3f5f0b1') : t('ui.Dialogs.ServerOnboardingDialog.install_here_6066729')

  return <DialogShell open={open} onOpenChange={value => { if (!installing) setOpen(value) }} title={dialogTitle} description={dialogDescription} className="server-onboarding-dialog" closeDisabled={installing}>
    <div className="server-setup-body">
      <div className="server-setup-flow">
        {hostSetup ? <>
          <section className="server-setup-intro">
            <span><Server size={13} /> {t('teamNetwork.setup.selectedServer')}</span>
            <h3>{hostOrigin?.serverName || t('teamNetwork.setup.unavailable')}</h3>
            <p>{t('teamNetwork.setup.liveRole')}</p>
          </section>
          <div className="server-setup-fields server-role-fields">
            <label><span>{t('teamNetwork.setup.serverName')}</span><input autoFocus required value={teamNetworkServerName} disabled={installing} onChange={event => setTeamNetworkServerName(event.target.value)} aria-invalid={teamNetworkServerName.length > 0 && !validTeamNetworkServerName} /></label>
          </div>
          <p className="server-setup-help">{t('teamNetwork.setup.hostHint')}</p>
          {setupError && <div className="server-setup-error" role="alert">
            <CircleAlert size={17} />
            <div><strong>{t('teamNetwork.setup.failed')}</strong><p>{setupError}</p></div>
          </div>}
          <footer>
            <button type="button" className="quiet-button" disabled={installing} onClick={() => setOpen(false)}>{t('teamNetwork.cancel')}</button>
            <button type="button" className="primary-button" disabled={installing || !hostOrigin || !validTeamNetworkServerName} onClick={() => void configureTeamNetworkServer()}>
              {installing ? <LoaderCircle className="spin" size={14} /> : setupError ? <RefreshCw size={14} /> : <Server size={14} />}
              {installing ? t('teamNetwork.setup.creating') : setupError ? t('teamNetwork.retry') : t('teamNetwork.setup.create')}
            </button>
          </footer>
        </> : tokenPrompt ? <>
          <section className="server-setup-intro">
            <h3>{t('hub.onboarding.tokenTitle')}</h3>
            <p>{t('hub.onboarding.tokenBody')}</p>
            <ul>{tokenFiles.map(file => <li key={file}><code>{file}</code></li>)}</ul>
          </section>
          <div className="server-setup-fields token-fields">
            <label><span>{t('hub.onboarding.tokenLabel')}</span><input type="password" autoFocus autoComplete="off" spellCheck={false} value={pastedToken} onChange={event => setPastedToken(event.target.value)} /></label>
          </div>
          {setupError && <div className="server-setup-error" role="alert">
            <CircleAlert size={17} />
            <div><p>{setupError}</p></div>
          </div>}
          <footer>
            <button type="button" className="quiet-button" onClick={() => setOpen(false)}>{t("ui.Dialogs.ServerOnboardingDialog.not_now_a0e63d7")}</button>
            <div className="server-setup-footer-actions">
              <button type="button" className="primary-button" disabled={!pastedToken.trim()} onClick={() => void retry(pastedToken.trim())}><KeyRound size={14} /> {t('hub.onboarding.connect')}</button>
            </div>
          </footer>
        </> : <>
          <section className="server-setup-intro">
            {betaUpdate
              ? <><span><Sparkles size={13} /> {t("ui.Dialogs.ServerOnboardingDialog.signed_beta_update_0664ad0")}</span><p>{t("ui.Dialogs.ServerOnboardingDialog.agentsdock_installs_the_verified_beta_pinn_d42fc02")}</p></>
              : <><h3>{t('hub.onboarding.title')}</h3><p>{t('hub.onboarding.body')}</p></>}
          </section>
          {!capabilities?.available && capabilities?.reason && <div className="server-setup-note"><Server size={15} /><span>{capabilities.reason}</span></div>}
          {TEAM_NETWORK_UI_ENABLED && <label className="server-setup-team-hub"><input type="checkbox" checked={teamHubHost} disabled={installing} onChange={event => setTeamHubHost(event.target.checked)} /><span><strong>{t('teamNetwork.setup.start')}</strong><small>{betaUpdate ? t('teamNetwork.setup.preserveRole') : t('teamNetwork.setup.privateHost')}</small></span></label>}
          {installStartedAt !== null && <div className={`server-setup-status ${setupError ? 'failed' : installing ? 'running' : 'stopped'}`} role="status" aria-live="polite">
            <span className="server-setup-status-icon">{setupError ? <CircleAlert size={15} /> : installing ? <LoaderCircle className="spin" size={15} /> : <Clock3 size={15} />}</span>
            <span><strong>{setupError ? t("ui.Dialogs.ServerOnboardingDialog.setup_needs_attention_39d845b") : installing ? setupPhaseLabel(currentProgress?.phase) : t("ui.Dialogs.ServerOnboardingDialog.setup_stopped_2b28514")}</strong><small>{currentProgress?.message || t("ui.Dialogs.ServerOnboardingDialog.preparing_setup_305121e")}</small></span>
            <time>{formatElapsed(elapsedSeconds)}</time>
          </div>}
          {progress.length > 0 && <div className="server-setup-progress" aria-label={t("ui.Dialogs.ServerOnboardingDialog.setup_progress_e9b4495")}>
            {progress.slice(-12).map((item, index, visible) => <div key={`${item.phase}-${progress.length - visible.length + index}`} className={item.phase === 'complete' ? 'complete' : ''}>{item.phase === 'complete' || index < visible.length - 1 ? <Check size={13} /> : installing ? <LoaderCircle className="spin" size={13} /> : <Clock3 size={13} />}<span>{item.message}</span></div>)}
          </div>}
          {installStartedAt !== null && !setupError && <div className="server-setup-live-actions">
            <button type="button" className="quiet-button" onClick={() => void copySetupDiagnostics()}><Copy size={12} />{" "}{t("ui.Dialogs.ServerOnboardingDialog.copy_diagnostics_46fa69e")}</button>
            <button type="button" className="quiet-button" onClick={() => void openSetupLog()}><FileText size={12} />{" "}{t("ui.Dialogs.ServerOnboardingDialog.open_log_7230e6f")}</button>
            {diagnosticNotice && <small aria-live="polite">{diagnosticNotice}</small>}
          </div>}
          {setupError && <div className="server-setup-error" role="alert">
            <CircleAlert size={17} />
            <div><strong>{t("ui.Dialogs.ServerOnboardingDialog.setup_did_not_finish_0aa2be2")}</strong><p>{setupError}</p>
              <div className="server-setup-diagnostic-actions">
                <button type="button" className="quiet-button" onClick={() => void copySetupDiagnostics()}><Copy size={12} />{" "}{t("ui.Dialogs.ServerOnboardingDialog.copy_diagnostics_46fa69e")}</button>
                <button type="button" className="quiet-button" onClick={() => void openSetupLog()}><FileText size={12} />{" "}{t("ui.Dialogs.ServerOnboardingDialog.open_log_7230e6f")}</button>
              </div>
              {diagnosticNotice && <small aria-live="polite">{diagnosticNotice}</small>}
            </div>
          </div>}
          <div className="server-setup-note"><Server size={16} /><span>{t('ui.setup.historyBefore')}<code>~/.agentsdock</code>{t('ui.setup.historyAfter')}</span></div>
          <footer>
            <button type="button" className="quiet-button" disabled={installing} onClick={() => setOpen(false)}>{t("ui.Dialogs.ServerOnboardingDialog.not_now_a0e63d7")}</button>
            <div className="server-setup-footer-actions">
              {installing && <button type="button" className="quiet-button danger" disabled={cancelling} onClick={() => void cancelInstall()}>{cancelling ? <LoaderCircle className="spin" size={13} /> : <X size={13} />} {cancelling ? t("ui.Dialogs.ServerOnboardingDialog.cancelling_91b104d") : t("ui.Dialogs.ServerOnboardingDialog.cancel_setup_c17bac1")}</button>}
              {!betaUpdate && <button type="button" className="quiet-button" disabled={installing} onClick={() => void retry()}><RefreshCw size={13} /> {t('hub.onboarding.retry')}</button>}
              <button type="button" className="primary-button" disabled={installing || !capabilities?.available} onClick={() => void install()}>{installing ? <LoaderCircle className="spin" size={14} /> : setupError ? <RefreshCw size={14} /> : <Download size={14} />} {primaryActionLabel}</button>
            </div>
          </footer>
        </>}
      </div>
    </div>
  </DialogShell>
}

export function FolderDialog() {
  useLocale()
  const open = useAppStore(state => state.modals.folder)
  const sessions = useAppStore(state => state.sessions)
  const folderOrder = useAppStore(state => state.folderOrder)
  const sharedFolderOrder = useAppStore(state => state.sharedFolderOrder)
  const [name, setName] = useState('')
  // The new folder's parent: set by New Subfolder in a folder's menu; null from the sidebar's New folder button,
  // which opens this dialog through the store.
  const [parent, setParent] = useState<string | null>(null)
  useEffect(() => {
    const openIn = (event: Event) => {
      setParent((event as CustomEvent<{ parent: string }>).detail.parent)
      useAppStore.getState().setModal('folder', true)
    }
    window.addEventListener('agentsdock:new-subfolder', openIn)
    return () => window.removeEventListener('agentsdock:new-subfolder', openIn)
  }, [])
  useEffect(() => { if (open) setName(''); else setParent(null) }, [open])
  const submit = (event: FormEvent) => {
    event.preventDefault()
    // Without an own name the path would be the parent's.
    if (!folderSegments(name).length) return
    const path = folderPathIn(parent, name)
    // folderTree adds the parents that exist only in a subfolder's path: such a folder is listed already.
    const existing = new Set(folderTree([
      ...folderOrder,
      ...sessions.map(session => session.folder?.trim() || 'General'),
      ...useAppStore.getState().surfaces.map(surface => surface.folder?.trim() || 'General')
    ]).map(folder => folder.toLocaleLowerCase()))
    if (existing.has(path.toLocaleLowerCase())) {
      useAppStore.getState().setError(`Folder “${path}” already exists.`)
      return
    }
    // The shared folder order gets the sidebar's folder list (without tab-only folders it does not list), the new one last.
    useAppStore.getState().setFolderOrder([...(sharedFolderOrder ? sidebarFolders(sessions, folderOrder) : folderOrder), path])
    // A collapsed folder would hide the subfolder just created in it.
    if (parent !== null && useAppStore.getState().collapsedFolders.has(parent)) useAppStore.getState().toggleFolder(parent)
    trackEvent('folder_created')
    useAppStore.getState().setModal('folder', false)
  }
  return <DialogShell open={open} onOpenChange={value => useAppStore.getState().setModal('folder', value)} title={parent === null ? t("ui.Dialogs.FolderDialog.new_folder_cf28f49") : t('ui.Dialogs.FolderDialog.newFolderIn', { folder: parent })} description={t("ui.Dialogs.FolderDialog.create_an_empty_chat_folder_then_drag_or_m_b438439")}>
    <form onSubmit={submit} className="dialog-form">
      <label><span>{t("ui.Dialogs.FolderDialog.folder_name_14d34ed")}</span><input autoFocus value={name} onChange={event => setName(event.target.value)} /></label>
      <footer><button type="button" className="quiet-button" onClick={() => useAppStore.getState().setModal('folder', false)}>{t("ui.Dialogs.FolderDialog.cancel_19766ed")}</button><button className="primary-button" disabled={!folderSegments(name).length}>{t("ui.Dialogs.FolderDialog.create_folder_82b9e1e")}</button></footer>
    </form>
  </DialogShell>
}

/** A confirmation opened by a window event carrying its subject; the confirm button has focus so Enter confirms, like a macOS default button. */
function ConfirmActionDialog<T>({ eventName, titleKey, description, cancelKey, confirmKey, run }: {
  eventName: string; titleKey: string; description: (detail: T) => string; cancelKey: string; confirmKey: string; run: (detail: T) => Promise<boolean>
}) {
  useLocale()
  const [detail, setDetail] = useState<T | null>(null)
  const [busy, setBusy] = useState(false)
  const confirmButtonRef = useRef<HTMLButtonElement>(null)
  useEffect(() => {
    const open = (event: Event) => setDetail((event as CustomEvent<T>).detail)
    window.addEventListener(eventName, open)
    return () => window.removeEventListener(eventName, open)
  }, [eventName])
  const confirm = async () => {
    if (detail === null) return; setBusy(true)
    const done = await run(detail)
    setBusy(false)
    if (done) setDetail(null)
  }
  return <DialogShell open={detail !== null} onOpenChange={open => { if (!open) setDetail(null) }} title={t(titleKey)} description={detail === null ? '' : description(detail)} className="confirm-dialog" initialFocusRef={confirmButtonRef}><div className="confirm-actions"><button type="button" className="quiet-button" onClick={() => setDetail(null)}>{t(cancelKey)}</button><button ref={confirmButtonRef} type="button" className="danger-button" disabled={busy} onClick={() => void confirm()}>{busy && <LoaderCircle className="spin" size={13} />}{" "}{t(confirmKey)}</button></div></DialogShell>
}

export function RenameChatDialog() {
  useLocale()
  const [session, setSession] = useState<Session | null>(null)
  const [title, setTitle] = useState('')
  const [saving, setSaving] = useState(false)
  const savingRef = useRef(false)
  useEffect(() => {
    const open = (event: Event) => {
      if (savingRef.current) return
      const next = (event as CustomEvent<Session>).detail
      setSession(next)
      setTitle(next.title)
      savingRef.current = false
      setSaving(false)
    }
    window.addEventListener('agentsdock:rename-chat', open)
    return () => window.removeEventListener('agentsdock:rename-chat', open)
  }, [])
  const close = () => {
    if (savingRef.current) return
    setSession(null)
  }
  const submit = async (event: FormEvent) => {
    event.preventDefault()
    if (!session || savingRef.current) return
    const clean = title.trim()
    if (!clean) return
    if (clean === session.title) {
      setSession(null)
      return
    }
    savingRef.current = true
    setSaving(true)
    await useAppStore.getState().updateSession(session.id, { title: clean })
    const updated = useAppStore.getState().sessions.find(candidate => candidate.id === session.id)
    savingRef.current = false
    setSaving(false)
    if (updated?.title === clean) setSession(null)
  }
  return <DialogShell open={Boolean(session)} onOpenChange={open => { if (!open) close() }} title={t("ui.Dialogs.RenameChatDialog.rename_chat_2607624")} description={t("ui.Dialogs.RenameChatDialog.choose_a_clear_name_for_this_conversation_a448152")} closeDisabled={saving}>
    <form onSubmit={event => void submit(event)} className="dialog-form">
      <label><span>{t("ui.Dialogs.RenameChatDialog.chat_name_09c3e4c")}</span><input autoFocus disabled={saving} value={title} onChange={event => setTitle(event.target.value)} onFocus={event => event.currentTarget.select()} /></label>
      <footer><button type="button" className="quiet-button" disabled={saving} onClick={close}>{t("ui.Dialogs.RenameChatDialog.cancel_19766ed")}</button><button className="primary-button" disabled={saving || !title.trim()}>{saving && <LoaderCircle className="spin" size={14} />}{" "}{t("ui.Dialogs.RenameChatDialog.rename_3064d79")}</button></footer>
    </form>
  </DialogShell>
}

const EMPTY_STRING_SET = new Set<string>()
const EMPTY_GRANTED_ROUTES: readonly never[] = []
const NOOP_REVOKE = async () => false

export function HandoverChatDialog() {
  useLocale()
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const health = useAppStore(state => state.health)
  const [source, setSource] = useState<Session | null>(null)
  const [query, setQuery] = useState('')
  const [selectedIndex, setSelectedIndex] = useState(0)
  const [candidates, setCandidates] = useState<ChatMentionCandidate[]>([])
  const [feedbackError, setFeedbackError] = useState<string | null>(null)
  const [sendingTarget, setSendingTarget] = useState<string | null>(null)
  const [customTemplate, setCustomTemplate] = useState<string | null>(null)
  const templateLoadRef = useRef<Promise<{ ok: true; value: string | null } | { ok: false; error: string }> | null>(null)
  const sendingRef = useRef(false)
  const scopeKeyRef = useRef(`${activeProfileId}:${profileGeneration}`)
  scopeKeyRef.current = `${activeProfileId}:${profileGeneration}`

  const loadCustomTemplate = useCallback((capturedScope: string): Promise<{ ok: true; value: string | null } | { ok: false; error: string }> => {
    const read = window.agentsDock.preferences?.handoverTemplate
    if (typeof read !== 'function') {
      setCustomTemplate(null)
      const resolved = Promise.resolve<{ ok: true; value: string | null }>({ ok: true, value: null })
      templateLoadRef.current = resolved
      return resolved
    }
    const promise = read().then(pref => {
      const value = pref?.template?.trim() || null
      if (scopeKeyRef.current === capturedScope) setCustomTemplate(value)
      return { ok: true as const, value }
    }).catch(error => {
      const message = error instanceof Error ? error.message : String(error)
      if (scopeKeyRef.current === capturedScope) {
        setCustomTemplate(null)
        setFeedbackError(t('ui.handover.templateLoadFailed', { error: message }))
      }
      return { ok: false as const, error: message }
    })
    templateLoadRef.current = promise
    return promise
  }, [])

  useEffect(() => {
    const open = (event: Event) => {
      if (sendingRef.current) return
      const next = (event as CustomEvent<Session>).detail
      setSource(next)
      setQuery('')
      setSelectedIndex(0)
      setCandidates([])
      setFeedbackError(null)
      setSendingTarget(null)
      void loadCustomTemplate(scopeKeyRef.current)
    }
    window.addEventListener('agentsdock:handover-chat', open)
    return () => window.removeEventListener('agentsdock:handover-chat', open)
  }, [loadCustomTemplate])

  // Close cleanly if the user switches server profile while the handover picker is open.
  useEffect(() => {
    setSource(null)
    setFeedbackError(null)
    setSendingTarget(null)
    setCustomTemplate(null)
    templateLoadRef.current = null
    sendingRef.current = false
  }, [activeProfileId, profileGeneration])

  const liveSource = useAppStore(state => source ? state.sessions.find(candidate => candidate.id === source.id) ?? source : null)
  const routeHintsSupported = routeHintMentionsAvailable(health)
  const supportedChatActions = useMemo(() => supportedCrossChatActions(health), [health])
  const supportedTargetBackends = useMemo(() => supportedCrossChatTargetBackends(health), [health])
  const crossChatSupported = routeHintsSupported
    && supportedChatActions.includes('route')
    && supportedTargetBackends.length > 0
  const crossServerAvailable = crossChatSupported && health?.capabilities?.cross_server_mail_v1?.available === true
  const crossServer = useCrossServerMention(Boolean(source), crossServerAvailable)
  const mention = useMemo<ChatMentionTrigger>(() => ({ kind: '@', start: 0, end: query.length, query }), [query])

  const handleCandidates = useCallback((next: ChatMentionCandidate[]) => {
    setCandidates(next)
    setSelectedIndex(current => next.length ? Math.min(current, next.length - 1) : 0)
  }, [])

  const close = () => {
    if (sendingRef.current) return
    setSource(null)
    setFeedbackError(null)
  }

  const selectCandidate = useCallback(async (candidate: ChatMentionCandidate) => {
    if (sendingRef.current || !source) return
    if (candidate.kind === 'remote') {
      setFeedbackError(t('ui.handover.crossServerUnsupported', { server: candidate.server.name || candidate.server.server_identity }))
      return
    }
    if (candidate.kind !== 'local') return
    const state = useAppStore.getState()
    const currentSource = state.sessions.find(item => item.id === source.id)
    if (!currentSource || currentSource.archived) {
      setFeedbackError(t('ui.handover.unavailableSource'))
      return
    }
    if (currentSource.backend === 'opencode') {
      setFeedbackError(t('opencode.crossChatUnavailable'))
      return
    }
    if (!supportedTargetBackends.includes(currentSource.backend)) {
      setFeedbackError(t('ui.handover.unavailableSource'))
      return
    }
    const capturedScope = scopeKeyRef.current
    const targetTitle = candidate.session.title
    sendingRef.current = true
    setSendingTarget(targetTitle)
    setFeedbackError(null)
    state.setError(null)
    let templateResult = templateLoadRef.current
      ? await templateLoadRef.current
      : { ok: true as const, value: customTemplate }
    if (!templateResult.ok) {
      templateResult = await loadCustomTemplate(capturedScope)
    }
    if (scopeKeyRef.current !== capturedScope) {
      sendingRef.current = false
      return
    }
    if (!templateResult.ok) {
      sendingRef.current = false
      setSendingTarget(null)
      setFeedbackError(t('ui.handover.templateLoadFailed', { error: templateResult.error }))
      return
    }
    const activeCustomTemplate = templateResult.value
    let handover: { prompt: string; reference: ChatReference }
    try {
      const handoverArchiveSupported = state.health?.capabilities?.cross_chat_handoffs_v1?.features?.handover_archive_routes === true
      handover = buildHandoverMessage(
        currentSource,
        activeCustomTemplate || t('ui.handover.prompt'),
        { handoverArchive: handoverArchiveSupported }
      )
    } catch (error) {
      sendingRef.current = false
      setSendingTarget(null)
      setFeedbackError(error instanceof Error ? error.message : String(error))
      return
    }
    let acceptedQueued = false
    const accepted = await state.sendPromptForSession(candidate.session.id, handover.prompt, false, {
      consumeComposer: false,
      allowBackgroundSession: true,
      chatReferences: [handover.reference],
      onAccepted: ({ queued }) => { acceptedQueued = queued }
    })
    sendingRef.current = false
    if (scopeKeyRef.current !== capturedScope) return
    setSendingTarget(null)
    if (accepted) {
      setSource(null)
      setFeedbackError(null)
      window.dispatchEvent(new CustomEvent('agentsdock:status-notice', {
        detail: {
          message: acceptedQueued
            ? t('ui.handover.queuedNotice', { target: targetTitle })
            : t('ui.handover.sentNotice', { target: targetTitle })
        }
      }))
      return
    }
    const storeError = useAppStore.getState().error
    if (storeError) useAppStore.getState().setError(null)
    setFeedbackError(storeError || t('ui.handover.failed', { target: targetTitle }))
  }, [customTemplate, loadCustomTemplate, source, supportedTargetBackends])

  const handleKeyDown = (event: KeyboardEvent<HTMLInputElement>) => {
    if (isImeComposingKeyEvent(event)) return
    if (event.key === 'ArrowDown' && candidates.length) {
      event.preventDefault()
      setSelectedIndex(current => (current + 1) % candidates.length)
    } else if (event.key === 'ArrowUp' && candidates.length) {
      event.preventDefault()
      setSelectedIndex(current => (current - 1 + candidates.length) % candidates.length)
    } else if (event.key === 'Enter' && candidates.length && !sendingRef.current) {
      event.preventDefault()
      const chosen = candidates[Math.min(selectedIndex, candidates.length - 1)]
      if (chosen) void selectCandidate(chosen)
    }
  }

  const sourceTitle = liveSource?.title || source?.title || ''
  return <DialogShell
    open={Boolean(source)}
    onOpenChange={open => { if (!open) close() }}
    title={t('ui.handover.dialogTitle', { chat: sourceTitle })}
    description={t('ui.handover.dialogHint', { chat: sourceTitle })}
    className="handover-dialog"
    closeDisabled={Boolean(sendingTarget)}
  >
    {source && <div className="handover-picker-body">
      <label className="handover-search-field">
        <Search size={14} aria-hidden="true" />
        <input
          autoFocus
          type="text"
          value={query}
          disabled={Boolean(sendingTarget)}
          placeholder={t('ui.handover.searchPlaceholder')}
          aria-label={t('ui.handover.searchPlaceholder')}
          aria-controls="handover-chat-mention-palette"
          aria-activedescendant={candidates[selectedIndex] ? `handover-chat-mention-palette-${candidates[selectedIndex].id}` : undefined}
          onChange={event => {
            setQuery(event.target.value)
            setSelectedIndex(0)
            setFeedbackError(null)
          }}
          onKeyDown={handleKeyDown}
        />
      </label>
      {sendingTarget && <div className="handover-status-inline" role="status"><LoaderCircle className="spin" size={14} /><span>{t('ui.handover.sending', { target: sendingTarget })}</span></div>}
      {feedbackError && <div className="handover-error-inline" role="alert"><CircleAlert size={14} /><span>{feedbackError}</span></div>}
      <ChatMentionPalette
        id="handover-chat-mention-palette"
        mode="handover"
        mention={mention}
        selectedId={source.id}
        selectedIndex={selectedIndex}
        supported={crossChatSupported}
        localSupported={crossChatSupported}
        newAgentSupported={false}
        supportedTargetBackends={supportedTargetBackends}
        requestReplySupportedForSource={false}
        maximumReferencesSelected={Boolean(sendingTarget)}
        pendingGrantTargetIds={EMPTY_STRING_SET}
        remainingNewRouteCapacity={null}
        grantedRoutes={EMPTY_GRANTED_ROUTES}
        grantsLoading={false}
        grantsError={null}
        revokingRouteIds={EMPTY_STRING_SET}
        crossServer={crossServer}
        onCandidates={handleCandidates}
        onHighlight={setSelectedIndex}
        onSelect={candidate => { void selectCandidate(candidate) }}
        onRevoke={NOOP_REVOKE}
      />
    </div>}
  </DialogShell>
}

export function RenameFolderDialog() {
  useLocale()
  const [folder, setFolder] = useState<string | null>(null)
  const [name, setName] = useState('')
  const [saving, setSaving] = useState(false)
  const savingRef = useRef(false)
  useEffect(() => {
    const open = (event: Event) => {
      if (savingRef.current) return
      const next = (event as CustomEvent<{ folder: string }>).detail.folder
      setFolder(next)
      // Only the own name is edited; submit puts it back in the parent.
      setName(folderOwnName(next))
      savingRef.current = false
      setSaving(false)
    }
    window.addEventListener('agentsdock:rename-folder', open)
    return () => window.removeEventListener('agentsdock:rename-folder', open)
  }, [])
  const close = () => {
    if (savingRef.current) return
    setFolder(null)
  }
  const submit = async (event: FormEvent) => {
    event.preventDefault()
    if (folder === null || savingRef.current) return
    if (!folderSegments(name).length) return
    const path = folderPathIn(folderParent(folder), name)
    // By path: a folder stored as "Work / Papers" is unchanged when its own name still reads "Papers".
    if (path === folderPath(folder)) {
      setFolder(null)
      return
    }
    savingRef.current = true
    setSaving(true)
    const renamed = await useAppStore.getState().renameFolder(folder, path)
    savingRef.current = false
    setSaving(false)
    if (renamed) setFolder(null)
  }
  return <DialogShell open={folder !== null} onOpenChange={open => { if (!open) close() }} title={t('ui.Dialogs.RenameFolderDialog.title')} description={t('ui.Dialogs.RenameFolderDialog.description')} closeDisabled={saving}>
    <form onSubmit={event => void submit(event)} className="dialog-form">
      <label><span>{t('ui.Dialogs.RenameFolderDialog.folderName')}</span><input autoFocus disabled={saving} value={name} onChange={event => setName(event.target.value)} onFocus={event => event.currentTarget.select()} /></label>
      <footer><button type="button" className="quiet-button" disabled={saving} onClick={close}>{t('ui.Dialogs.RenameFolderDialog.cancel')}</button><button className="primary-button" disabled={saving || !folderSegments(name).length}>{saving && <LoaderCircle className="spin" size={14} />}{" "}{t('ui.Dialogs.RenameFolderDialog.rename')}</button></footer>
    </form>
  </DialogShell>
}

export function HandoverTemplateSettings({ connected, profileId, profileGeneration }: {
  connected: boolean
  profileId: string | null
  profileGeneration: number
}) {
  useLocale()
  const localeDefault = t('ui.handover.prompt')
  const [supported, setSupported] = useState(true)
  const [loading, setLoading] = useState(false)
  const [saving, setSaving] = useState(false)
  const [storedTemplate, setStoredTemplate] = useState<string | null>(null)
  const [draft, setDraft] = useState(localeDefault)
  const [statusMessage, setStatusMessage] = useState<string | null>(null)
  const [errorMessage, setErrorMessage] = useState<string | null>(null)
  const requestRef = useRef(0)

  useEffect(() => {
    const request = ++requestRef.current
    setStatusMessage(null)
    setErrorMessage(null)
    setSaving(false)
    setStoredTemplate(null)
    setDraft(localeDefault)
    if (!connected) {
      setLoading(false)
      setSupported(false)
      return
    }
    const read = window.agentsDock.preferences?.handoverTemplate
    if (typeof read !== 'function') {
      setSupported(false)
      setLoading(false)
      return
    }
    setSupported(true)
    setLoading(true)
    void read().then(pref => {
      if (request !== requestRef.current) return
      const isSupported = pref.supported !== false
      setSupported(isSupported)
      const saved = pref.template?.trim() || null
      setStoredTemplate(saved)
      setDraft(saved ?? localeDefault)
    }).catch(error => {
      if (request !== requestRef.current) return
      setErrorMessage(error instanceof Error ? error.message : String(error))
    }).finally(() => {
      if (request === requestRef.current) setLoading(false)
    })
    return () => { requestRef.current += 1 }
  }, [connected, localeDefault, profileGeneration, profileId])

  const save = async () => {
    if (!supported || saving) return
    const check = validateHandoverTemplate(draft)
    if (!check.ok) {
      setErrorMessage(
        check.reason === 'too_long'
          ? t('ui.handover.templateTooLong', { max: MAX_HANDOVER_TEMPLATE_CHARS })
          : t('ui.handover.templateMissingChat')
      )
      setStatusMessage(null)
      return
    }
    const write = window.agentsDock.preferences?.setHandoverTemplate
    if (typeof write !== 'function') return
    const request = ++requestRef.current
    setSaving(true)
    setErrorMessage(null)
    setStatusMessage(null)
    try {
      const next = await write(check.value)
      if (request !== requestRef.current) return
      const saved = next.template?.trim() || null
      setStoredTemplate(saved)
      setDraft(saved ?? localeDefault)
      setStatusMessage(t('ui.handover.templateSaved'))
    } catch (error) {
      if (request === requestRef.current) setErrorMessage(error instanceof Error ? error.message : String(error))
    } finally {
      if (request === requestRef.current) setSaving(false)
    }
  }

  const reset = async () => {
    if (!supported || saving) return
    const write = window.agentsDock.preferences?.setHandoverTemplate
    if (typeof write !== 'function') return
    const request = ++requestRef.current
    setSaving(true)
    setErrorMessage(null)
    setStatusMessage(null)
    try {
      await write(null)
      if (request !== requestRef.current) return
      setStoredTemplate(null)
      setDraft(localeDefault)
      setStatusMessage(t('ui.handover.templateResetDone'))
    } catch (error) {
      if (request === requestRef.current) setErrorMessage(error instanceof Error ? error.message : String(error))
    } finally {
      if (request === requestRef.current) setSaving(false)
    }
  }

  const dirty = draft.trim() !== (storedTemplate ?? localeDefault).trim()
  return <div className="handover-template-settings">
    <div className="handover-template-header">
      <strong>{t('ui.handover.templateTitle')}</strong>
      {loading && <LoaderCircle size={13} className="spin" aria-hidden="true" />}
    </div>
    <p className="handover-template-desc">{t('ui.handover.templateDescription')}</p>
    {!supported && connected ? (
      <p className="handover-template-meta">{t('ui.handover.templateUnsupported')}</p>
    ) : <>
      <textarea
        className="handover-template-input"
        aria-label={t('ui.handover.templateTitle')}
        rows={5}
        value={draft}
        disabled={!connected || loading || saving}
        onChange={event => {
          setDraft(event.target.value)
          setErrorMessage(null)
          setStatusMessage(null)
        }}
      />
      <small className="handover-template-meta">{t('ui.handover.templatePlaceholders')}</small>
      {errorMessage && <p className="handover-template-error" role="alert">{errorMessage}</p>}
      {statusMessage && <p className="handover-template-status" role="status">{statusMessage}</p>}
      <div className="handover-template-actions">
        <button
          type="button"
          className="quiet-button"
          disabled={!connected || loading || saving || (storedTemplate === null && !dirty)}
          onClick={() => void reset()}
        >{t('ui.handover.templateReset')}</button>
        <button
          type="button"
          className="primary-button"
          disabled={!connected || loading || saving || !dirty}
          onClick={() => void save()}
        >{saving ? t('ui.handover.templateSaving') : t('ui.handover.templateSave')}</button>
      </div>
    </>}
  </div>
}

export function SettingsDialog() {
  useLocale()
  const open = useAppStore(state => state.modals.settings)
  const appSettingsOpen = Boolean(useAppStore(state => state.modals.appSettings))
  const [legacyServerUpdatesVisible, setLegacyServerUpdatesVisible] = useState(false)
  const legacyServerReleaseChecksVisible = useRef(false)
  const setLegacyServerReleaseChecksVisible = useCallback((visible: boolean) => {
    legacyServerReleaseChecksVisible.current = visible
  }, [])
  const connected = useAppStore(state => state.connected)
  const health = useAppStore(state => state.health)
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const switchingProfileId = useAppStore(state => state.switchingProfileId)
  const activeProfile = useAppStore(state => state.profiles.find(profile => profile.id === state.activeProfileId) || null)
  const activeProfileServerUrl = useAppStore(state => state.profiles.find(profile => profile.id === state.activeProfileId)?.serverUrl || null)
  const activeConnectionState = useAppStore(state => state.profiles.find(profile => profile.id === state.activeProfileId)?.connectionState)
  const degraded = connected && activeConnectionState === 'degraded'
  const { active: activeServerTurns, queued: queuedServerTurns } = serverWorkCounts(health)
  const queuedServerUpdateBlockers = serverUpdateBlockingQueuedTurns(health)
  const serverRestartBlocked = activeServerTurns > 0 || queuedServerUpdateBlockers > 0
  const [serverUpdate, setServerUpdate] = useState<ServerUpdateStatus | null>(null)
  const [serverUpdateTrack, setServerUpdateTrack] = useState<ServerUpdateTrack>('stable')
  const [serverUpdateBusy, setServerUpdateBusy] = useState(false)
  const [serverUpdateWarning, setServerUpdateWarning] = useState<string | null>(null)
  const [coordinatedServerUpdate, setCoordinatedServerUpdate] = useState<CoordinatedServerUpdate | null>(null)
  const [submittedServerUpdates, setSubmittedServerUpdates] = useState(readSubmittedServerUpdates)
  const submittedServerUpdatesRef = useRef(submittedServerUpdates)
  const submittedUpdateChecksRef = useRef(new Set<string>())
  const [submittedUpdateChecking, setSubmittedUpdateChecking] = useState(false)
  const [restartConfirmationOpen, setRestartConfirmationOpen] = useState(false)
  const [restartConfirmationMode, setRestartConfirmationMode] = useState<'safe' | 'force'>('safe')
  const [restartTarget, setRestartTarget] = useState<ServerRestartTarget | null>(null)
  const [restartBlockerSnapshot, setRestartBlockerSnapshot] = useState<ServerRestartBlockerSnapshot | null>(null)
  const [restartDialogError, setRestartDialogError] = useState<string | null>(null)
  const [restartInspectionBusy, setRestartInspectionBusy] = useState(false)
  const [updateNowConfirmationOpen, setUpdateNowConfirmationOpen] = useState(false)
  const [updateNowTarget, setUpdateNowTarget] = useState<ServerRestartTarget | null>(null)
  const [updateNowReservation, setUpdateNowReservation] = useState<PendingServerUpdateReservation | null>(null)
  const [updateNowBlockerSnapshot, setUpdateNowBlockerSnapshot] = useState<ServerRestartBlockerSnapshot | null>(null)
  const [updateNowDialogError, setUpdateNowDialogError] = useState<string | null>(null)
  const [updateNowInspectionBusy, setUpdateNowInspectionBusy] = useState(false)
  const [restartingServer, setRestartingServer] = useState(false)
  const [restartNotice, setRestartNotice] = useState<{ kind: 'success' | 'error'; message: string; source?: 'force-update-recovery' } | null>(null)
  const clearForceUpdateRecoveryNotice = () => setRestartNotice(current => (
    current?.source === 'force-update-recovery' ? null : current
  ))
  const [restartAfterUpdateTarget, setRestartAfterUpdateTarget] = useState<RestartAfterUpdateTarget | null>(null)
  const [restartAfterUpdateRetry, setRestartAfterUpdateRetry] = useState(0)
  const [deferredServerUpdates, setDeferredServerUpdates] = useState<DeferredServerUpdates>(readDeferredServerUpdates)
  const [deferredServerUpdateRetry, setDeferredServerUpdateRetry] = useState(0)
  const [deferredServerUpdateAttempt, setDeferredServerUpdateAttempt] = useState<DeferredServerUpdateAttempt | null>(null)
  const [addServerRequest, setAddServerRequest] = useState(0)
  const [manageServersRequest, setManageServersRequest] = useState(0)
  const serverUpdateRequestRef = useRef(0)
  const serverUpdateSurfaceRef = useRef<string | null>(null)
  const serverUpdatePollRef = useRef(0)
  const deferredServerUpdateAttemptRef = useRef<string | null>(null)
  const deferredServerUpdateGenerationRef = useRef(0)
  const deferredServerUpdateRetryTimerRef = useRef<number | null>(null)
  const restartCancelRef = useRef<HTMLButtonElement | null>(null)
  const restartInspectionRef = useRef(0)
  const updateNowCancelRef = useRef<HTMLButtonElement | null>(null)
  const updateNowInspectionRef = useRef(0)
  const restartAfterUpdateAttemptRef = useRef<string | null>(null)
  const restartAfterUpdateRetryTimerRef = useRef<number | null>(null)
  const restartDecisionRef = useRef(false)
  const serverUpdateOperationsRef = useRef<Set<Promise<void>>>(new Set())
  const settingsOpen = open || appSettingsOpen
  const updateSurfaceOpen = settingsOpen && legacyServerUpdatesVisible
  const serverUpdateScopeId = activeProfileId || ''
  const updateBindingIdentity = activeProfile?.serverIdentity || health?.server_identity || ''
  const submittedUpdateKey = serverUpdateIntentKey(serverUpdateScopeId, updateBindingIdentity, activeProfileServerUrl || '')
  const coordinatedServerUpdateRevision = coordinatedServerUpdate?.profileId === activeProfileId
    && coordinatedServerUpdate.serverIdentity === updateBindingIdentity
    ? JSON.stringify([
        coordinatedServerUpdate.phase, coordinatedServerUpdate.targetVersion,
        coordinatedServerUpdate.operationId, coordinatedServerUpdate.scheduleId,
        coordinatedServerUpdate.serverInstanceId, coordinatedServerUpdate.gatewayVersion,
        coordinatedServerUpdate.executionVersion
      ])
    : ''
  const submittedServerUpdate = submittedServerUpdates[submittedUpdateKey] || null
  const deferredServerUpdate = serverUpdateScopeId ? deferredServerUpdates[serverUpdateScopeId] || null : null
  const deferredQueuedServerUpdateBlockers = deferredServerUpdate?.waitForQueuedTurns
    && serverUpdateCapabilityVersion(health?.capabilities?.server_updates) < 3
    ? queuedServerTurns
    : queuedServerUpdateBlockers
  const activeDeferredServerUpdateAttempt = deferredServerUpdateAttempt?.profileId === serverUpdateScopeId
    ? deferredServerUpdateAttempt
    : null
  const trackServerUpdateOperation = <T,>(operation: () => Promise<T>): Promise<T> => {
    const pending = operation()
    const settled = pending.then(() => undefined, () => undefined)
    serverUpdateOperationsRef.current.add(settled)
    void settled.finally(() => serverUpdateOperationsRef.current.delete(settled))
    return pending
  }
  const writeSubmittedServerUpdates = (next: Record<string, ServerUpdateIntent>) => {
    // A lost durable latch must never make a second start look safe after a
    // window closes. Refuse the mutation if persistence is unavailable.
    const serialized = JSON.stringify(next)
    window.localStorage.setItem(SUBMITTED_SERVER_UPDATES_STORAGE_KEY, serialized)
    if (window.localStorage.getItem(SUBMITTED_SERVER_UPDATES_STORAGE_KEY) !== serialized) {
      throw new Error('AgentsDock could not preserve the update request safely. No update was submitted.')
    }
    submittedServerUpdatesRef.current = next
    setSubmittedServerUpdates(next)
  }
  const submittedUpdateIsCurrent = (intent: ServerUpdateIntent, generation = profileGeneration) => {
    const state = useAppStore.getState()
    const profile = state.profiles.find(candidate => candidate.id === state.activeProfileId)
    return state.activeProfileId === intent.profileId
      && state.profileGeneration === generation
      && !state.switchingProfileId
      && profile?.serverUrl === intent.serverUrl
      && (profile.serverIdentity || state.health?.server_identity) === intent.serverIdentity
      && (!state.health?.server_identity || state.health.server_identity === intent.serverIdentity)
      && submittedServerUpdatesRef.current[serverUpdateIntentKey(intent.profileId, intent.serverIdentity, intent.serverUrl)]?.attemptId === intent.attemptId
  }
  const clearSubmittedServerUpdate = (intent: ServerUpdateIntent) => {
    const key = serverUpdateIntentKey(intent.profileId, intent.serverIdentity, intent.serverUrl)
    if (submittedServerUpdatesRef.current[key]?.attemptId !== intent.attemptId) return
    const next = { ...submittedServerUpdatesRef.current }
    delete next[key]
    try { writeSubmittedServerUpdates(next) } catch {
      setServerUpdateWarning('AgentsDock could not save the verified update outcome. Check status again before submitting another update.')
    }
  }
  const beginSubmittedServerUpdate = (version: string, track: ServerUpdateTrack, baseline: ServerUpdateStatus | null) => {
    const state = useAppStore.getState()
    const profile = state.profiles.find(candidate => candidate.id === state.activeProfileId)
    const identity = state.health?.server_identity?.trim()
    if (!profile || !identity || (profile.serverIdentity && profile.serverIdentity !== identity)) {
      throw new Error('AgentsDock must verify the server profile identity before submitting an update.')
    }
    const key = serverUpdateIntentKey(profile.id, identity, profile.serverUrl)
    const current = { ...readSubmittedServerUpdates(), ...submittedServerUpdatesRef.current }
    if (current[key]) throw new Error(UNKNOWN_SERVER_UPDATE_MESSAGE)
    const baselineTimestamp = [baseline?.checked_at, baseline?.updated_at, baseline?.finished_at, baseline?.started_at, baseline?.pending_at]
      .filter((value): value is string => Boolean(value && Number.isFinite(Date.parse(value))))
      .sort((a, b) => Date.parse(b) - Date.parse(a))[0]
    const intent: ServerUpdateIntent = {
      attemptId: crypto.randomUUID(), profileId: profile.id, serverIdentity: identity,
      serverUrl: profile.serverUrl, version, track, submittedAt: Date.now(),
      startingVersion: state.health?.server_version || baseline?.current_version || '',
      ...(baseline?.update_id ? { baselineUpdateId: baseline.update_id } : {}),
      ...(baseline?.schedule_id ? { baselineScheduleId: baseline.schedule_id } : {}),
      ...(baselineTimestamp ? { baselineTimestamp } : {})
    }
    writeSubmittedServerUpdates({ ...current, [key]: intent })
    return intent
  }
  const applySubmittedUpdateStatus = (intent: ServerUpdateIntent, status: ServerUpdateStatus | null | undefined) => {
    const state = useAppStore.getState()
    if (!status || !(state.modals.settings || state.modals.appSettings) || !submittedUpdateIsCurrent(intent)
      || (status.server_identity && status.server_identity !== intent.serverIdentity)) return false
    setServerUpdate(status)
    if (!serverUpdateIntentResolved(intent, status)) return false
    clearSubmittedServerUpdate(intent)
    const deferred = readDeferredServerUpdates()[intent.profileId]
    if (deferred?.serverIdentity === intent.serverIdentity && deferred.serverUrl === intent.serverUrl && deferred.track === intent.track) {
      clearDeferredServerUpdate(intent.profileId)
    }
    setServerUpdateWarning(null)
    return true
  }
  const checkSubmittedUpdateStatus = async (intent: ServerUpdateIntent, isCurrent: () => boolean) => {
    const state = useAppStore.getState()
    if (!state.connected || !(state.modals.settings || state.modals.appSettings) || !submittedUpdateIsCurrent(intent) || submittedUpdateChecksRef.current.has(intent.attemptId)) return
    submittedUpdateChecksRef.current.add(intent.attemptId)
    setSubmittedUpdateChecking(true)
    try {
      const status = await window.agentsDock.serverUpdates.status()
      if (isCurrent() && submittedUpdateIsCurrent(intent)) applySubmittedUpdateStatus(intent, status)
    } catch {
      // Losing a status response proves neither acceptance nor failure.
    } finally {
      submittedUpdateChecksRef.current.delete(intent.attemptId)
      if (isCurrent()) setSubmittedUpdateChecking(false)
    }
  }
  const settleServerUpdateOperations = async () => {
    while (serverUpdateOperationsRef.current.size > 0) {
      await Promise.all([...serverUpdateOperationsRef.current])
    }
  }
  const serverUpdateStatusWarning = serverUpdate?.retryable === true
    ? [serverUpdate.message?.trim(), serverUpdate.error_action?.trim()].filter(Boolean).join(' ')
    : null
  const serverRequestIsCurrent = (requestId: number) => {
    const state = useAppStore.getState()
    return (
      serverUpdateRequestRef.current === requestId
      && state.activeProfileId === activeProfileId
      && state.profileGeneration === profileGeneration
      && !state.switchingProfileId
    )
  }
  const serverPollIsCurrent = (requestId: number) => {
    const state = useAppStore.getState()
    return (
      serverUpdatePollRef.current === requestId
      && state.activeProfileId === activeProfileId
      && state.profileGeneration === profileGeneration
      && !state.switchingProfileId
    )
  }
  const restartTargetIsCurrent = (target: ServerRestartTarget): boolean => {
    const state = useAppStore.getState()
    const profile = state.profiles.find(candidate => candidate.id === state.activeProfileId)
    return state.activeProfileId === target.profileId
      && state.profileGeneration === target.profileGeneration
      && !state.switchingProfileId
      && profile?.serverIdentity === target.serverIdentity
      && profile.serverUrl === target.serverUrl
      && state.health?.server_identity === target.serverIdentity
      && state.health?.server_instance_id === target.serverInstanceId
  }
  const closeRestartConfirmation = () => {
    restartInspectionRef.current += 1
    setRestartConfirmationOpen(false)
    setRestartConfirmationMode('safe')
    setRestartTarget(null)
    setRestartBlockerSnapshot(null)
    setRestartDialogError(null)
    setRestartInspectionBusy(false)
  }
  const closeUpdateNowConfirmation = () => {
    updateNowInspectionRef.current += 1
    setUpdateNowConfirmationOpen(false)
    setUpdateNowTarget(null)
    setUpdateNowReservation(null)
    setUpdateNowBlockerSnapshot(null)
    setUpdateNowDialogError(null)
    setUpdateNowInspectionBusy(false)
  }
  const inspectRestartBlockers = async (
    target: ServerRestartTarget,
    fallbackMessage?: string,
    allowIdleForce = false
  ): Promise<boolean> => {
    const requestId = ++restartInspectionRef.current
    setRestartInspectionBusy(true)
    setRestartDialogError(null)
    try {
      const scope: WorkspaceProfileScope = {
        profileId: target.profileId,
        profileGeneration: target.profileGeneration,
        serverIdentity: target.serverIdentity
      }
      const status = await window.agentsDock.servers.restartStatus(scope)
      if (restartInspectionRef.current !== requestId || !restartTargetIsCurrent(target)) return false
      if (
        status.server_identity !== target.serverIdentity
        || status.server_instance_id !== target.serverInstanceId
      ) throw new Error('The active AgentsServer changed while restart blockers were being checked. Reopen Settings and try again.')
      if (status.phase === 'accepted' || status.phase === 'signaling') {
        throw new Error(status.message || 'AgentsServer is already restarting.')
      }
      const currentCapability = useAppStore.getState().health?.capabilities?.server_restart
      const snapshot = validatedServerRestartBlockerSnapshot(status.blocker_snapshot)
      const forceSupported = serverUpdateCapabilityVersion(currentCapability) >= 2
        && currentCapability?.available === true
        && currentCapability.force_restart === true
        && currentCapability.force_confirmation_required === true
      // beta.30+ servers override every blocker on force; older servers only
      // the forceable ones. Either way the snapshot is shown for review.
      const forceAllowed = forceSupported && (
        forceRestartOverridesSafety(snapshot)
          ? true
          : Boolean(snapshot && (allowIdleForce || snapshot.has_forceable_blockers)) && !snapshot?.has_safety_blockers
      )
      if (!forceAllowed) {
        setRestartBlockerSnapshot(snapshot)
        setRestartDialogError(
          fallbackMessage
          || status.message
          || (
            snapshot?.has_safety_blockers && !forceRestartOverridesSafety(snapshot)
              ? 'AgentsServer reports safety-critical work that Force Restart cannot bypass.'
              : 'AgentsServer no longer reports forceable restart blockers. Use the normal Restart server action.'
          )
        )
        return false
      }
      setRestartBlockerSnapshot(snapshot)
      setRestartConfirmationMode('force')
      setRestartDialogError(fallbackMessage || null)
      return true
    } catch (error) {
      if (restartInspectionRef.current === requestId && restartTargetIsCurrent(target)) {
        setRestartBlockerSnapshot(null)
        setRestartDialogError(fallbackMessage || message(error))
      }
      return false
    } finally {
      if (restartInspectionRef.current === requestId) setRestartInspectionBusy(false)
    }
  }
  const updateDeferredServerUpdates = (mutate: (current: DeferredServerUpdates) => DeferredServerUpdates) => {
    setDeferredServerUpdates(current => {
      const next = mutate(current)
      writeDeferredServerUpdates(next)
      return next
    })
  }
  const clearDeferredServerUpdate = (scopeId = serverUpdateScopeId) => {
    if (scopeId === serverUpdateScopeId) {
      deferredServerUpdateGenerationRef.current += 1
      if (deferredServerUpdateRetryTimerRef.current !== null) {
        window.clearTimeout(deferredServerUpdateRetryTimerRef.current)
        deferredServerUpdateRetryTimerRef.current = null
      }
      setDeferredServerUpdateRetry(0)
    }
    updateDeferredServerUpdates(current => {
      if (!current[scopeId]) return current
      const next = { ...current }
      delete next[scopeId]
      return next
    })
  }
  const queueDeferredServerUpdate = (
    version: string,
    track: ServerUpdateTrack,
    waitForQueuedTurns = false
  ) => {
    if (!serverUpdateScopeId) {
      useAppStore.getState().setError('The active server profile is still loading. Retry in a moment.')
      return
    }
    if (deferredServerUpdateRetryTimerRef.current !== null) {
      window.clearTimeout(deferredServerUpdateRetryTimerRef.current)
      deferredServerUpdateRetryTimerRef.current = null
    }
    setDeferredServerUpdateRetry(0)
    const next: DeferredServerUpdate = {
      profileId: serverUpdateScopeId,
      serverIdentity: health?.server_identity?.trim() || null,
      serverUrl: activeProfileServerUrl,
      track,
      version,
      queuedAt: new Date().toISOString(),
      waitForQueuedTurns
    }
    updateDeferredServerUpdates(current => ({ ...current, [serverUpdateScopeId]: next }))
    setServerUpdateTrack(track)
  }
  const scheduleDeferredServerUpdateRetry = (minimumDelayMs = 5_000) => {
    if (deferredServerUpdateRetryTimerRef.current !== null) window.clearTimeout(deferredServerUpdateRetryTimerRef.current)
    const backoffMs = Math.min(60_000, 5_000 * (2 ** Math.min(deferredServerUpdateRetry, 4)))
    deferredServerUpdateRetryTimerRef.current = window.setTimeout(() => {
      deferredServerUpdateRetryTimerRef.current = null
      setDeferredServerUpdateRetry(value => value + 1)
    }, Math.max(minimumDelayMs, backoffMs))
  }
  const clearRestartAfterUpdateRetry = (resetAttempts = true) => {
    if (restartAfterUpdateRetryTimerRef.current !== null) {
      window.clearTimeout(restartAfterUpdateRetryTimerRef.current)
      restartAfterUpdateRetryTimerRef.current = null
    }
    if (resetAttempts) setRestartAfterUpdateRetry(0)
  }
  const scheduleRestartAfterUpdateRetry = () => {
    if (restartAfterUpdateRetryTimerRef.current !== null) return
    const backoffMs = Math.min(60_000, 5_000 * (2 ** Math.min(restartAfterUpdateRetry, 4)))
    restartAfterUpdateRetryTimerRef.current = window.setTimeout(() => {
      restartAfterUpdateRetryTimerRef.current = null
      restartAfterUpdateAttemptRef.current = null
      setRestartAfterUpdateRetry(value => value + 1)
    }, backoffMs)
  }
  useEffect(() => {
    const add = () => {
      setAddServerRequest(value => value + 1)
    }
    const manage = () => {
      setManageServersRequest(value => value + 1)
    }
    window.addEventListener(ADD_SERVER_EVENT, add)
    window.addEventListener(MANAGE_SERVERS_EVENT, manage)
    return () => {
      window.removeEventListener(ADD_SERVER_EVENT, add)
      window.removeEventListener(MANAGE_SERVERS_EVENT, manage)
    }
  }, [])
  useEffect(() => {
    if (settingsOpen) {
      closeRestartConfirmation()
      closeUpdateNowConfirmation()
      setRestartNotice(null)
    }
  }, [settingsOpen])
  useEffect(() => {
    restartInspectionRef.current += 1
    updateNowInspectionRef.current += 1
    clearForceUpdateRecoveryNotice()
    setRestartConfirmationOpen(false)
    setRestartConfirmationMode('safe')
    setRestartTarget(null)
    setRestartBlockerSnapshot(null)
    setRestartDialogError(null)
    setRestartInspectionBusy(false)
    setUpdateNowConfirmationOpen(false)
    setUpdateNowTarget(null)
    setUpdateNowReservation(null)
    setUpdateNowBlockerSnapshot(null)
    setUpdateNowDialogError(null)
    setUpdateNowInspectionBusy(false)
  }, [activeProfileId, activeProfile?.serverIdentity, activeProfileServerUrl, profileGeneration, health?.server_instance_id])
  useEffect(() => {
    setRestartNotice(null)
  }, [activeProfileId, activeProfile?.serverIdentity, activeProfileServerUrl])
  useEffect(() => {
    if (restartConfirmationOpen && restartConfirmationMode === 'force' && !restartingServer && !restartInspectionBusy) {
      restartCancelRef.current?.focus({ preventScroll: true })
    }
  }, [restartConfirmationMode, restartConfirmationOpen, restartInspectionBusy, restartingServer])
  useEffect(() => {
    if (!updateSurfaceOpen) {
      serverUpdateSurfaceRef.current = null
      return
    }
    const surface = JSON.stringify([activeProfileId, activeProfileServerUrl, updateBindingIdentity, profileGeneration])
    const refreshOnly = serverUpdateSurfaceRef.current === surface
    serverUpdateSurfaceRef.current = surface
    const requestId = ++serverUpdateRequestRef.current
    const deferredGeneration = deferredServerUpdateGenerationRef.current
    // Keep failure evidence visible until an authoritative status replaces it.
    // A new worker or coordinated retry must not silently run a mutating check.
    if (!refreshOnly) setServerUpdate(null)
    setServerUpdateWarning(null)
    setServerUpdateTrack(String(health?.server_version || '').split('+', 1)[0].includes('-') ? 'beta' : 'stable')
    const unresolved = submittedServerUpdatesRef.current[submittedUpdateKey]
    if (unresolved) {
      setServerUpdateTrack(unresolved.track)
      setServerUpdateBusy(false)
      return
    }
    setServerUpdateBusy(Boolean(health?.managed_updates))
    if (health?.managed_updates) void trackServerUpdateOperation(async () => {
      const status = await window.agentsDock.serverUpdates.status()
      if (
        !serverRequestIsCurrent(requestId)
        || deferredServerUpdateAttemptRef.current
        || deferredServerUpdateGenerationRef.current !== deferredGeneration
      ) return
      setServerUpdate(status)
      const track = serverTrackForStatus(status)
      setServerUpdateTrack(track)
      // Legacy checks replace the durable failed row. Opening recovery must
      // preserve that evidence; only the explicit Check server action may check.
      if (!legacyServerReleaseChecksVisible.current || refreshOnly || status.phase === 'failed' || serverUpdateIsActive(status) || deferredServerUpdate || submittedServerUpdatesRef.current[submittedUpdateKey]) return
      try {
        const checked = await window.agentsDock.serverUpdates.check(track)
        if (
          !serverRequestIsCurrent(requestId)
          || deferredServerUpdateAttemptRef.current
          || deferredServerUpdateGenerationRef.current !== deferredGeneration
        ) return
        if (!checked) return
        setServerUpdate(checked)
        setServerUpdateTrack(serverTrackForStatus(checked))
        setServerUpdateWarning(null)
      } catch (error) {
        if (
          serverRequestIsCurrent(requestId)
          && !deferredServerUpdateAttemptRef.current
          && deferredServerUpdateGenerationRef.current === deferredGeneration
        ) setServerUpdateWarning(`Could not check for updates: ${message(error)}`)
      }
    })
      .catch(() => {
        if (
          !serverRequestIsCurrent(requestId)
          || deferredServerUpdateAttemptRef.current
          || deferredServerUpdateGenerationRef.current !== deferredGeneration
        ) return
        if (!refreshOnly || !serverUpdate) {
          setServerUpdate(null)
          setServerUpdateWarning('Could not load update status. Choose a channel or Check server to retry.')
        }
      })
      .finally(() => {
        if (serverRequestIsCurrent(requestId)) setServerUpdateBusy(false)
      })
    return () => {
      if (serverUpdateRequestRef.current === requestId) serverUpdateRequestRef.current += 1
    }
  }, [activeProfileId, activeProfileServerUrl, updateBindingIdentity, updateSurfaceOpen, health?.managed_updates,
    health?.server_instance_id, health?.server_version, coordinatedServerUpdateRevision, profileGeneration])
  useEffect(() => {
    setSubmittedUpdateChecking(false)
  }, [activeProfileId, activeProfileServerUrl, updateBindingIdentity, profileGeneration, updateSurfaceOpen])
  useEffect(() => {
    const intent = submittedServerUpdate
    if (!updateSurfaceOpen || !intent || !submittedUpdateIsCurrent(intent)) return
    if (serverUpdateIntentHealthResolved(intent, health, connected)) {
      clearSubmittedServerUpdate(intent)
      setServerUpdate({ phase: 'current', current_version: intent.version, track: intent.track, update_available: false })
      setServerUpdateWarning(null)
    }
  }, [submittedServerUpdate?.attemptId, updateSurfaceOpen, connected, health?.server_identity, health?.server_version, activeProfileServerUrl, profileGeneration])
  useEffect(() => () => {
    if (deferredServerUpdateRetryTimerRef.current !== null) {
      window.clearTimeout(deferredServerUpdateRetryTimerRef.current)
      deferredServerUpdateRetryTimerRef.current = null
    }
    if (restartAfterUpdateRetryTimerRef.current !== null) {
      window.clearTimeout(restartAfterUpdateRetryTimerRef.current)
      restartAfterUpdateRetryTimerRef.current = null
    }
  }, [])
  useEffect(() => {
    if (!deferredServerUpdate || switchingProfileId) return
    const identityChanged = Boolean(
      deferredServerUpdate.serverIdentity
      && health?.server_identity
      && deferredServerUpdate.serverIdentity !== health.server_identity
    )
    const identityUnavailableAndURLChanged = Boolean(
      !deferredServerUpdate.serverIdentity
      && deferredServerUpdate.serverUrl
      && activeProfileServerUrl
      && deferredServerUpdate.serverUrl !== activeProfileServerUrl
    )
    const updateHasNoServerBinding = !deferredServerUpdate.serverIdentity && !deferredServerUpdate.serverUrl
    if (identityChanged || identityUnavailableAndURLChanged || updateHasNoServerBinding) {
      clearDeferredServerUpdate(serverUpdateScopeId)
    }
  }, [
    activeProfileServerUrl,
    deferredServerUpdate?.serverIdentity,
    deferredServerUpdate?.serverUrl,
    health?.server_identity,
    serverUpdateScopeId,
    switchingProfileId
  ])
  useEffect(() => {
    const durableReservation = serverSupportsPassiveUpdateReservation(health)
    if (
      !deferredServerUpdate
      || submittedServerUpdatesRef.current[submittedUpdateKey]
      || !connected
      || Boolean(switchingProfileId)
      || restartingServer
      || restartDecisionRef.current
      || (!durableReservation && activeServerTurns > 0)
      || (!durableReservation && deferredQueuedServerUpdateBlockers > 0)
      || (
        deferredServerUpdate.serverIdentity
        && deferredServerUpdate.serverIdentity !== health?.server_identity
      )
      || (
        !deferredServerUpdate.serverIdentity
        && deferredServerUpdate.serverUrl
        && deferredServerUpdate.serverUrl !== activeProfileServerUrl
      )
      || (!deferredServerUpdate.serverIdentity && !deferredServerUpdate.serverUrl)
    ) return
    const attemptKey = [
      serverUpdateScopeId,
      profileGeneration,
      deferredServerUpdate.track,
      deferredServerUpdate.version,
      deferredServerUpdateRetry
    ].join(':')
    if (deferredServerUpdateAttemptRef.current === attemptKey) return
    serverUpdateRequestRef.current += 1
    deferredServerUpdateGenerationRef.current += 1
    const attemptGeneration = deferredServerUpdateGenerationRef.current
    deferredServerUpdateAttemptRef.current = attemptKey
    setDeferredServerUpdateAttempt({ profileId: serverUpdateScopeId, phase: 'checking' })
    let cancelled = false
    const attemptWasCancelled = () => (
      cancelled
      || deferredServerUpdateGenerationRef.current !== attemptGeneration
    )
    let requestedVersion = deferredServerUpdate.version
    let startAttempted = false
    let submittedIntent: ServerUpdateIntent | null = null
    const run = async () => {
      try {
        // Re-check the signed channel at execution time so a queued request
        // never installs a release that has since been superseded.
        const checked = await window.agentsDock.serverUpdates.check(deferredServerUpdate.track)
        if (attemptWasCancelled()) return
        const state = useAppStore.getState()
        if (state.activeProfileId !== activeProfileId || state.profileGeneration !== profileGeneration || state.switchingProfileId) return
        setServerUpdate(checked)
        setServerUpdateTrack(serverTrackForStatus(checked))
        const legacyStableMatch = (
          deferredServerUpdate.track === 'stable'
          && !checked.track
          && serverTrackForStatus(checked) === 'stable'
        )
        if (checked.track !== deferredServerUpdate.track && !legacyStableMatch) {
          clearDeferredServerUpdate(serverUpdateScopeId)
          useAppStore.getState().setError('This AgentsServer version cannot switch update channels in place. Open guided server setup after current work finishes.')
          return
        }
        if (checked.phase === 'current' || checked.current_version === checked.latest_version) {
          clearDeferredServerUpdate(serverUpdateScopeId)
          return
        }
        if (!checked.update_available || !checked.latest_version) {
          useAppStore.getState().setError(checked.message || 'The signed server release is temporarily unavailable. AgentsDock will retry.')
          scheduleDeferredServerUpdateRetry(30_000)
          return
        }
        requestedVersion = checked.latest_version
        setDeferredServerUpdateAttempt({ profileId: serverUpdateScopeId, phase: 'starting' })
        submittedIntent = beginSubmittedServerUpdate(requestedVersion, deferredServerUpdate.track, checked)
        startAttempted = true
        const next = durableReservation
          ? await window.agentsDock.serverUpdates.start(
              requestedVersion,
              deferredServerUpdate.track,
              true
            )
          : await window.agentsDock.serverUpdates.start(
              requestedVersion,
              deferredServerUpdate.track
            )
        if (attemptWasCancelled()) return
        if (!submittedUpdateIsCurrent(submittedIntent)) return
        clearDeferredServerUpdate(serverUpdateScopeId)
        applySubmittedUpdateStatus(submittedIntent, next)
      } catch (error) {
        if (attemptWasCancelled()) return
        if (startAttempted && submittedIntent) {
          if (!submittedUpdateIsCurrent(submittedIntent)) return
          if (serverUpdateWasDeferred(error)) {
            clearSubmittedServerUpdate(submittedIntent)
            if (serverUpdateNeedsLegacyQueuedTurnWait(useAppStore.getState().health, error) && !deferredServerUpdate.waitForQueuedTurns) {
              updateDeferredServerUpdates(current => {
                const pending = current[serverUpdateScopeId]
                return pending ? { ...current, [serverUpdateScopeId]: { ...pending, waitForQueuedTurns: true } } : current
              })
            }
            scheduleDeferredServerUpdateRetry()
          } else {
            // Once submitted, an unacknowledged legacy attempt is no longer a
            // request to retry. Preserve only its durable, status-only intent.
            clearDeferredServerUpdate(serverUpdateScopeId)
            if (!serverUpdateStartErrorIsAmbiguous(error)) {
              clearSubmittedServerUpdate(submittedIntent)
              const warning = serverUpdateRecoveryWarning(error)
              if (warning) setServerUpdateWarning(warning)
              else useAppStore.getState().setError(message(error))
            }
          }
          return
        }
        let reconciled: ServerUpdateStatus | null = null
        try {
          reconciled = await window.agentsDock.serverUpdates.status()
          if (!attemptWasCancelled()) setServerUpdate(reconciled)
        } catch {
          // A restart can temporarily make status unavailable. Keep the
          // queued intent and reconcile again after health reconnects.
        }
        if (attemptWasCancelled()) return
        if (!startAttempted) {
          scheduleDeferredServerUpdateRetry()
          return
        }
        if (reconciled && serverUpdateStartWasAccepted(
          reconciled,
          requestedVersion,
          deferredServerUpdate.track
        )) {
          clearDeferredServerUpdate(serverUpdateScopeId)
          return
        }
        if (serverUpdateWasDeferred(error) || (reconciled && serverUpdateIsActive(reconciled))) {
          if (
            serverUpdateNeedsLegacyQueuedTurnWait(useAppStore.getState().health, error)
            && !deferredServerUpdate.waitForQueuedTurns
          ) {
            updateDeferredServerUpdates(current => {
              const pending = current[serverUpdateScopeId]
              return pending
                ? { ...current, [serverUpdateScopeId]: { ...pending, waitForQueuedTurns: true } }
                : current
            })
          }
          scheduleDeferredServerUpdateRetry()
          return
        }
        const recoveryWarning = serverUpdateRecoveryWarning(error, reconciled)
        if (recoveryWarning) {
          clearDeferredServerUpdate(serverUpdateScopeId)
          setServerUpdateWarning(recoveryWarning)
          return
        }
        if (!reconciled) {
          scheduleDeferredServerUpdateRetry()
          return
        }
        if (reconciled.phase === 'failed' || reconciled.phase === 'available' || reconciled.phase === 'current' || reconciled.phase === 'unavailable') {
          clearDeferredServerUpdate(serverUpdateScopeId)
          useAppStore.getState().setError(reconciled.message || message(error))
          return
        }
        scheduleDeferredServerUpdateRetry()
      } finally {
        if (deferredServerUpdateAttemptRef.current === attemptKey) {
          deferredServerUpdateAttemptRef.current = null
          deferredServerUpdateGenerationRef.current += 1
        }
        setDeferredServerUpdateAttempt(current => current?.profileId === serverUpdateScopeId ? null : current)
      }
    }
    void trackServerUpdateOperation(run)
    return () => { cancelled = true }
  }, [
    activeProfileId,
    activeProfileServerUrl,
    activeServerTurns,
    connected,
    deferredServerUpdate?.queuedAt,
    deferredServerUpdate?.serverIdentity,
    deferredServerUpdate?.serverUrl,
    deferredServerUpdate?.track,
    deferredServerUpdate?.version,
    deferredServerUpdate?.waitForQueuedTurns,
    deferredServerUpdateRetry,
    health?.server_identity,
    serverUpdateCapabilityVersion(health?.capabilities?.server_updates),
    profileGeneration,
    restartingServer,
    deferredQueuedServerUpdateBlockers,
    serverUpdateScopeId,
    switchingProfileId
  ])
  useEffect(() => {
    if (submittedServerUpdate) {
      if (!updateSurfaceOpen || !connected || serverUpdateBusy || activeDeferredServerUpdateAttempt || !submittedUpdateIsCurrent(submittedServerUpdate)) return
      const intent = submittedServerUpdate
      const requestId = ++serverUpdatePollRef.current
      let cancelled = false
      let timer: number | undefined
      const isCurrent = () => !cancelled && serverPollIsCurrent(requestId)
      const poll = async () => {
        if (!isCurrent()) return
        await checkSubmittedUpdateStatus(intent, isCurrent)
        if (isCurrent() && submittedUpdateIsCurrent(intent)) timer = window.setTimeout(() => void poll(), 5_000)
      }
      timer = window.setTimeout(() => void poll(), 1_500)
      return () => {
        cancelled = true
        if (timer !== undefined) window.clearTimeout(timer)
        if (serverUpdatePollRef.current === requestId) serverUpdatePollRef.current += 1
      }
    }
    if ((!updateSurfaceOpen && !restartAfterUpdateTarget) || !serverUpdateIsActive(serverUpdate)) return
    const requestId = ++serverUpdatePollRef.current
    let cancelled = false
    let timer: number | undefined
    const poll = async () => {
      try {
        const next = await window.agentsDock.serverUpdates.status()
        if (cancelled || !serverPollIsCurrent(requestId)) return
        setServerUpdate(next)
        setServerUpdateTrack(serverTrackForStatus(next))
        if (next.phase !== 'pending') clearForceUpdateRecoveryNotice()
        if (serverUpdateIsActive(next)) timer = window.setTimeout(() => void poll(), 1_500)
      } catch {
        if (cancelled || !serverPollIsCurrent(requestId)) return
        setServerUpdate(current => current ? { ...current, phase: 'restarting', message: 'AgentsServer is restarting; reconnecting…' } : current)
        timer = window.setTimeout(() => void poll(), 3_000)
      }
    }
    timer = window.setTimeout(() => void poll(), 1_500)
    return () => {
      cancelled = true
      if (timer !== undefined) window.clearTimeout(timer)
      if (serverUpdatePollRef.current === requestId) serverUpdatePollRef.current += 1
    }
  }, [activeProfileId, activeProfileServerUrl, updateBindingIdentity, connected, updateSurfaceOpen, profileGeneration, restartAfterUpdateTarget, serverUpdate?.phase, submittedServerUpdate?.attemptId, serverUpdateBusy, activeDeferredServerUpdateAttempt,
    health?.server_instance_id, health?.server_version, coordinatedServerUpdateRevision])
  const openServerSetup = (intent: ServerSetupIntent = 'setup') => {
    const store = useAppStore.getState()
    store.setModal('settings', false)
    store.setModal('appSettings', false)
    window.dispatchEvent(new CustomEvent('agentsdock:server-setup', { detail: { intent } }))
  }
  const openServerSetupWhenSafe = (intent: ServerSetupIntent = 'setup') => {
    const { active, queued } = serverWorkCounts(useAppStore.getState().health)
    if (active > 0 || queued > 0) {
      useAppStore.getState().setError(guidedServerSetupBlockedMessage(active, queued))
      return false
    }
    openServerSetup(intent)
    return true
  }
  const applyCheckedServerUpdate = (next: ServerUpdateStatus, track: ServerUpdateTrack) => {
    clearForceUpdateRecoveryNotice()
    setServerUpdateWarning(null)
    setServerUpdate(next)
    const legacyStableCurrent = (
      track === 'stable'
      && !next.track
      && serverTrackForStatus(next) === 'stable'
    )
    if (next.track === track || legacyStableCurrent) {
      setServerUpdateTrack(track)
      return
    }
    // Older AgentsServer releases ignore the additive track field and can
    // discover stable releases only. Take the user directly to the signed
    // guided installer instead of leaving a channel button that appears active.
    setServerUpdateTrack(serverTrackForStatus(next))
    useAppStore.getState().setError('This AgentsServer version cannot switch channels in place yet. Use guided setup to install the signed channel-aware beta without deleting chats, then choose Stable or Beta here.')
    openServerSetupWhenSafe(track === 'beta' ? 'update-beta' : 'setup')
  }
  const checkServerUpdate = (track: ServerUpdateTrack = serverUpdateTrack) => trackServerUpdateOperation(async () => {
    const requestId = ++serverUpdateRequestRef.current
    setServerUpdateBusy(true)
    try {
      const next = await window.agentsDock.serverUpdates.check(track)
      if (serverRequestIsCurrent(requestId)) applyCheckedServerUpdate(next, track)
    }
    catch (error) {
      if (serverRequestIsCurrent(requestId)) useAppStore.getState().setError(message(error))
    }
    finally {
      if (serverRequestIsCurrent(requestId)) setServerUpdateBusy(false)
    }
  })
  const chooseServerUpdateTrack = (track: ServerUpdateTrack) => trackServerUpdateOperation(async () => {
    if (track === serverUpdateTrack && serverUpdate?.track === track) return
    const requestId = ++serverUpdateRequestRef.current
    setServerUpdateBusy(true)
    try {
      const next = await window.agentsDock.serverUpdates.check(track)
      if (serverRequestIsCurrent(requestId)) applyCheckedServerUpdate(next, track)
    } catch (error) {
      if (serverRequestIsCurrent(requestId)) useAppStore.getState().setError(message(error))
    } finally {
      if (serverRequestIsCurrent(requestId)) setServerUpdateBusy(false)
    }
  })
  const installServerUpdate = () => trackServerUpdateOperation(async () => {
    if (serverUpdateBusy || submittedServerUpdatesRef.current[submittedUpdateKey]) return
    const requestId = ++serverUpdateRequestRef.current
    setServerUpdateBusy(true)
    const requestedVersion = serverUpdate?.latest_version
    if (!requestedVersion) {
      setServerUpdateBusy(false)
      return
    }
    const currentHealth = useAppStore.getState().health
    if (!serverSupportsManagedUpdate(currentHealth)) {
      setServerUpdateBusy(false)
      openServerSetupWhenSafe(serverUpdateTrack === 'beta' ? 'update-beta' : 'setup')
      return
    }
    const durableReservation = serverSupportsPassiveUpdateReservation(currentHealth)
    const work = serverWorkCounts(currentHealth)
    const blockingQueued = serverUpdateBlockingQueuedTurns(currentHealth)
    if (!durableReservation && (work.active > 0 || blockingQueued > 0)) {
      queueDeferredServerUpdate(
        requestedVersion,
        serverUpdateTrack,
        blockingQueued > 0
          && serverUpdateCapabilityVersion(currentHealth?.capabilities?.server_updates) < 3
      )
      setServerUpdateBusy(false)
      return
    }
    let intent: ServerUpdateIntent | null = null
    try {
      setServerUpdateWarning(null)
      intent = beginSubmittedServerUpdate(requestedVersion, serverUpdateTrack, serverUpdate)
      const next = durableReservation
        ? await window.agentsDock.serverUpdates.start(
            requestedVersion,
            serverUpdateTrack,
            true
          )
        : await window.agentsDock.serverUpdates.start(
            requestedVersion,
            serverUpdateTrack
          )
      if (serverRequestIsCurrent(requestId) && submittedUpdateIsCurrent(intent)) applySubmittedUpdateStatus(intent, next)
    }
    catch (error) {
      if (!intent) {
        if (serverRequestIsCurrent(requestId)) useAppStore.getState().setError(message(error))
        return
      }
      if (!serverRequestIsCurrent(requestId) || !submittedUpdateIsCurrent(intent)) return
      let reconciled: ServerUpdateStatus | null = null
      const state = useAppStore.getState()
      if (state.connected && (state.modals.settings || state.modals.appSettings)) {
        try {
          reconciled = await window.agentsDock.serverUpdates.status()
          if (serverRequestIsCurrent(requestId) && submittedUpdateIsCurrent(intent)) {
            if (applySubmittedUpdateStatus(intent, reconciled)) return
          }
        } catch {
          // Keep the durable latch. A temporarily unavailable status endpoint
          // cannot establish whether the start was accepted.
        }
      }
      if (serverRequestIsCurrent(requestId) && submittedUpdateIsCurrent(intent)) {
        if (serverUpdateWasDeferred(error)) {
          clearSubmittedServerUpdate(intent)
          queueDeferredServerUpdate(
            requestedVersion,
            serverUpdateTrack,
            serverUpdateNeedsLegacyQueuedTurnWait(useAppStore.getState().health, error)
          )
        }
        else if (!serverUpdateStartErrorIsAmbiguous(error)) {
          clearSubmittedServerUpdate(intent)
          const recoveryWarning = serverUpdateRecoveryWarning(error, reconciled)
          if (recoveryWarning) setServerUpdateWarning(recoveryWarning)
          else useAppStore.getState().setError(serverUpdateStartErrorMessage(error, reconciled))
        }
      }
    }
    finally {
      if (serverRequestIsCurrent(requestId)) setServerUpdateBusy(false)
    }
  })
  const cancelPendingServerUpdate = () => trackServerUpdateOperation(async () => {
    const scheduleId = serverUpdate?.phase === 'pending'
      ? serverUpdate.schedule_id?.trim()
      : ''
    if (!scheduleId) {
      useAppStore.getState().setError('The queued server update changed. Refresh its status before cancelling.')
      return
    }
    const requestId = ++serverUpdateRequestRef.current
    setServerUpdateBusy(true)
    try {
      const next = await window.agentsDock.serverUpdates.cancel(scheduleId)
      if (serverRequestIsCurrent(requestId)) setServerUpdate(next)
    } catch (error) {
      if (serverRequestIsCurrent(requestId)) {
        try {
          setServerUpdate(await window.agentsDock.serverUpdates.status())
        } catch {
          // Keep the exact cancellation error when status cannot be reconciled.
        }
        useAppStore.getState().setError(message(error))
      }
    } finally {
      if (serverRequestIsCurrent(requestId)) setServerUpdateBusy(false)
    }
  })
  const restartCapability = health?.capabilities?.server_restart
  const restartCapabilityVersion = restartCapability && typeof restartCapability.version === 'number'
    && Number.isFinite(restartCapability.version)
    ? restartCapability.version
    : 0
  const restartAdvertised = restartCapabilityVersion >= 1
  const forceRestartAdvertised = restartCapabilityVersion >= 2
    && restartCapability?.available === true
    && restartCapability.force_restart === true
    && restartCapability.force_confirmation_required === true
  const advertisedRestartBlockers = validatedServerRestartBlockerSnapshot(restartCapability?.blocker_snapshot)
  const activeServerIdentity = health?.server_identity?.trim() || null
  const activeServerInstanceId = health?.server_instance_id?.trim() || null
  const serverControlBusy = restartingServer || restartInspectionBusy || updateNowInspectionBusy || Boolean(switchingProfileId)
  const serverUpdateControlsBusy = serverControlBusy || restartConfirmationOpen || updateNowConfirmationOpen
  const guidedServerUpdateRequired = !serverSupportsManagedUpdate(health)
  const restartDisabledReason = !restartCapability?.available
    ? restartCapability?.message || 'Managed restart is unavailable on this server.'
    : !connected
      ? 'Reconnect to this server before restarting it.'
      : serverControlBusy
        ? 'AgentsDock is already changing the server connection.'
        : !activeServerIdentity || activeProfile?.serverIdentity !== activeServerIdentity
          ? 'AgentsDock must verify this server profile identity before restarting.'
          : !activeServerInstanceId
            ? 'AgentsDock could not verify this server instance. Refresh Settings and try again.'
            : null
  const pendingUpdateScheduleId = serverUpdate?.phase === 'pending'
    ? serverUpdate.schedule_id?.trim() || ''
    : ''
  const pendingUpdateTargetVersion = serverUpdate?.phase === 'pending'
    ? serverUpdate.target_version?.trim() || ''
    : ''
  const serverUpdatesCapabilityVersion = serverUpdateCapabilityVersion(health?.capabilities?.server_updates)
  const updateNowRestartMode = serverUpdatesCapabilityVersion >= 11
    ? 'schedule-bound'
    : serverUpdatesCapabilityVersion === 10
      ? 'verified-legacy'
      : null
  const updateNowDisabledReason = !updateNowRestartMode
    ? t('mergeDialogs.update.verifiedUpdateRequired')
    : !forceRestartAdvertised
      ? 'This AgentsServer does not support an audited force restart.'
      : restartDisabledReason
        || (serverUpdateBusy ? 'AgentsDock is still reconciling the queued update.' : null)
        || (!SERVER_UPDATE_SCHEDULE_ID_PATTERN.test(pendingUpdateScheduleId) ? 'AgentsDock could not verify the exact queued update reservation.' : null)
        || (!pendingUpdateTargetVersion ? 'AgentsDock could not verify the queued update target.' : null)
  useEffect(() => {
    const target = restartAfterUpdateTarget
    if (!target) return
    const state = useAppStore.getState()
    const profile = state.profiles.find(candidate => candidate.id === target.profileId)
    const currentIdentity = state.health?.server_identity?.trim() || null
    if (
      !profile
      || state.activeProfileId !== target.profileId
      || profile.serverUrl !== target.serverUrl
      || (currentIdentity && currentIdentity !== target.serverIdentity)
    ) {
      clearRestartAfterUpdateRetry()
      restartAfterUpdateAttemptRef.current = null
      setRestartAfterUpdateTarget(null)
      setRestartNotice({
        kind: 'error',
        message: 'The queued restart was canceled because the active server profile changed.'
      })
      return
    }
    if (
      !connected
      || switchingProfileId
      || restartingServer
      || restartConfirmationOpen
      || restartInspectionBusy
      || serverUpdateBusy
      || activeDeferredServerUpdateAttempt
      || serverUpdateHasStarted(serverUpdate)
      || serverUpdate?.phase === 'pending'
    ) return
    const cachedInstanceId = state.health?.server_instance_id?.trim() || ''
    if (!cachedInstanceId) return
    const attemptKey = `${target.profileId}:${state.profileGeneration}:${cachedInstanceId}`
    if (
      restartAfterUpdateAttemptRef.current === attemptKey
      || restartAfterUpdateAttemptRef.current?.startsWith(`blocked:${target.profileId}:`)
    ) return

    restartAfterUpdateAttemptRef.current = attemptKey
    let restartRequestAttempted = false
    let preRequestFailureIsRetryable = true
    setRestartingServer(true)
    setRestartNotice({
      kind: 'success',
      message: 'The server update finished. Verifying the new server instance before restarting…'
    })
    void (async () => {
      const generation = state.profileGeneration
      const payload = await window.agentsDock.servers.refresh(target.profileId, generation)
      const current = useAppStore.getState()
      const refreshedProfile = payload.profiles.find(candidate => candidate.id === target.profileId)
      const refreshedIdentity = payload.health?.server_identity?.trim()
        || refreshedProfile?.serverIdentity?.trim()
        || null
      if (
        current.activeProfileId !== target.profileId
        || current.profileGeneration !== generation
        || current.switchingProfileId
        || payload.activeProfileId !== target.profileId
        || payload.profileGeneration !== generation
        || refreshedProfile?.serverUrl !== target.serverUrl
        || refreshedIdentity !== target.serverIdentity
      ) {
        preRequestFailureIsRetryable = false
        throw new Error('The queued restart was canceled because the active server profile changed.')
      }
      const instanceId = payload.health?.server_instance_id?.trim() || ''
      if (!instanceId) {
        throw new Error('AgentsDock could not verify the updated server instance yet.')
      }
      // A refresh emits the same authoritative health to the renderer. Record
      // that identity now so the resulting connection update cannot schedule a
      // second restart attempt for the same instance.
      restartAfterUpdateAttemptRef.current = `${target.profileId}:${generation}:${instanceId}`
      restartRequestAttempted = true
      const restarted = await current.restartServer(instanceId)
      if (!restarted) {
        throw new Error('The queued restart could not be confirmed.')
      }
      clearRestartAfterUpdateRetry()
      restartAfterUpdateAttemptRef.current = null
      setRestartAfterUpdateTarget(null)
      setRestartNotice({ kind: 'success', message: 'AgentsServer restarted and reconnected.' })
    })()
      .catch(error => {
        const current = useAppStore.getState()
        const profileStillMatches = current.activeProfileId === target.profileId
          && current.profiles.some(candidate => (
            candidate.id === target.profileId
            && candidate.serverIdentity === target.serverIdentity
            && candidate.serverUrl === target.serverUrl
          ))
        if (!profileStillMatches || !preRequestFailureIsRetryable) {
          clearRestartAfterUpdateRetry()
          restartAfterUpdateAttemptRef.current = null
          setRestartAfterUpdateTarget(null)
          setRestartNotice({
            kind: 'error',
            message: 'The queued restart was canceled because the active server profile changed.'
          })
          return
        }
        if (restartRequestAttempted) {
          // A rejected or disconnected restart request can still have taken
          // effect. Keep the user's intent visible, but never auto-submit a
          // second restart against the replacement instance.
          clearRestartAfterUpdateRetry()
          restartAfterUpdateAttemptRef.current = `blocked:${target.profileId}:${Date.now()}`
        } else {
          scheduleRestartAfterUpdateRetry()
        }
        setRestartNotice({
          kind: 'error',
          message: restartRequestAttempted
            ? `Restart is still queued. ${message(error)} Use Restart server to retry.`
            : `Restart is still queued. ${message(error)} AgentsDock will retry automatically.`
        })
      })
      .finally(() => {
        setRestartingServer(false)
      })
  }, [
    activeDeferredServerUpdateAttempt,
    connected,
    restartAfterUpdateTarget,
    restartAfterUpdateRetry,
    restartConfirmationOpen,
    restartInspectionBusy,
    restartingServer,
    activeServerInstanceId,
    serverUpdate?.phase,
    serverUpdateBusy,
    switchingProfileId
  ])
  const openRestartConfirmation = (mode: 'safe' | 'force' = 'safe') => {
    if (
      restartDisabledReason
      || (mode === 'force' && !forceRestartAdvertised)
      || !activeProfileId
      || !activeProfile
      || !activeServerIdentity
      || !activeServerInstanceId
    ) return
    restartInspectionRef.current += 1
    const target: ServerRestartTarget = {
      profileId: activeProfileId,
      profileGeneration,
      serverIdentity: activeServerIdentity,
      serverInstanceId: activeServerInstanceId,
      profileName: activeProfile.name,
      serverUrl: activeProfile.serverUrl
    }
    setRestartTarget(target)
    setRestartConfirmationMode(mode)
    setRestartBlockerSnapshot(advertisedRestartBlockers)
    setRestartDialogError(null)
    setRestartNotice(null)
    setRestartConfirmationOpen(true)
    // Pre-beta.30 force APIs require a matching revision. Refresh only on the
    // user's click; modern recovery must not wait on a possibly wedged status.
    if (mode === 'force' && !forceRestartOverridesSafety(advertisedRestartBlockers)) {
      void inspectRestartBlockers(target, undefined, true)
    }
  }
  // Capability v2 also covers older APIs that require an exact revision. Only
  // a proven emergency contract may proceed without a status snapshot.
  const forceRestartDisabledReason = restartDisabledReason
    || (!forceRestartAdvertised ? 'This AgentsServer does not support force restart.' : null)
    || (forceRestartOverridesSafety(restartBlockerSnapshot) || (!restartBlockerSnapshot && forceRestartOverridesSafety(advertisedRestartBlockers))
      ? null
      : !restartBlockerSnapshot
        ? 'AgentsDock could not verify restart information for this server.'
        : restartBlockerSnapshot.has_safety_blockers
          ? 'Force restart cannot bypass server maintenance, in-flight control requests, session deletion, or Codex goal reconfiguration.'
          : null)
  const updateNowForceDisabledReason = updateNowInspectionBusy
    ? 'AgentsDock is checking current restart blockers.'
    : updateNowDialogError
      || (!updateNowBlockerSnapshot
        ? 'AgentsDock could not verify a fresh restart blocker snapshot.'
        : !forceRestartReviewAvailable(updateNowBlockerSnapshot)
          ? 'AgentsServer does not currently permit a force restart for this blocker snapshot.'
          : null)
  const openUpdateNowConfirmation = async () => {
    if (
      updateNowDisabledReason
      || !updateNowRestartMode
      || serverUpdate?.phase !== 'pending'
      || !activeProfileId
      || !activeProfile
      || !activeServerIdentity
      || !activeServerInstanceId
      || !pendingUpdateScheduleId
      || !pendingUpdateTargetVersion
    ) return

    const target: ServerRestartTarget = {
      profileId: activeProfileId,
      profileGeneration,
      serverIdentity: activeServerIdentity,
      serverInstanceId: activeServerInstanceId,
      profileName: activeProfile.name,
      serverUrl: activeProfile.serverUrl
    }
    const reservation: PendingServerUpdateReservation = {
      scheduleId: pendingUpdateScheduleId,
      targetVersion: pendingUpdateTargetVersion,
      track: serverTrackForStatus(serverUpdate),
      restartMode: updateNowRestartMode
    }
    const requestId = ++updateNowInspectionRef.current
    setUpdateNowTarget(target)
    setUpdateNowReservation(reservation)
    setUpdateNowBlockerSnapshot(null)
    setUpdateNowDialogError(null)
    setRestartNotice(null)
    setUpdateNowInspectionBusy(true)
    setUpdateNowConfirmationOpen(true)

    try {
      const scope: WorkspaceProfileScope = {
        profileId: target.profileId,
        profileGeneration: target.profileGeneration,
        serverIdentity: target.serverIdentity
      }
      const status = await window.agentsDock.servers.restartStatus(scope)
      if (updateNowInspectionRef.current !== requestId || !restartTargetIsCurrent(target)) return
      if (
        status.server_identity !== target.serverIdentity
        || status.server_instance_id !== target.serverInstanceId
      ) throw new Error('The active AgentsServer changed while restart blockers were being checked. Close this confirmation and try again.')
      if (status.phase === 'accepted' || status.phase === 'signaling') {
        throw new Error(status.message || 'AgentsServer is already restarting.')
      }
      const snapshot = validatedServerRestartBlockerSnapshot(status.blocker_snapshot)
      if (!snapshot || !forceRestartReviewAvailable(snapshot)) {
        throw new Error(
          status.message
          || 'AgentsServer did not provide a force-restart blocker snapshot that can be explicitly confirmed.'
        )
      }
      setUpdateNowBlockerSnapshot(snapshot)
    } catch (error) {
      if (updateNowInspectionRef.current === requestId && restartTargetIsCurrent(target)) {
        setUpdateNowBlockerSnapshot(null)
        setUpdateNowDialogError(message(error))
      }
    } finally {
      if (updateNowInspectionRef.current === requestId) setUpdateNowInspectionBusy(false)
    }
  }
  const confirmPendingUpdateNow = async () => {
    const target = updateNowTarget
    const reservation = updateNowReservation
    const snapshot = updateNowBlockerSnapshot
    const inspectionId = updateNowInspectionRef.current
    if (
      !target
      || !reservation
      || !snapshot
      || updateNowForceDisabledReason
      || !restartTargetIsCurrent(target)
    ) return

    setRestartNotice({
      kind: 'success',
      message: `Restarting AgentsServer for ${reservation.targetVersion}. The queued update remains reserved; reconnecting…`
    })
    setUpdateNowDialogError(null)
    setRestartingServer(true)
    let restartAttempted = false
    try {
      await settleServerUpdateOperations()
      if (!restartTargetIsCurrent(target)) {
        throw new Error('The active AgentsServer changed while the queued update was being verified.')
      }

      const reconciled = await window.agentsDock.serverUpdates.status()
      if (!restartTargetIsCurrent(target)) {
        throw new Error('The active AgentsServer changed while the queued update was being verified.')
      }
      setServerUpdate(reconciled)
      setServerUpdateTrack(serverTrackForStatus(reconciled))
      if (
        serverUpdateHasStarted(reconciled)
        && matchesPendingUpdateReservation(reconciled, reservation)
      ) {
        closeUpdateNowConfirmation()
        setRestartNotice(null)
        return
      }
      const reconciledScheduleId = reconciled.phase === 'pending'
        ? reconciled.schedule_id?.trim() || ''
        : ''
      const reconciledTargetVersion = reconciled.target_version?.trim() || ''
      const reconciledTrack = reconciled.track || reservation.track
      if (
        reconciled.phase !== 'pending'
        || reconciledScheduleId !== reservation.scheduleId
        || reconciledTargetVersion !== reservation.targetVersion
        || reconciledTrack !== reservation.track
      ) {
        throw new Error('The queued update reservation changed before restart. Review the current update status and try again.')
      }

      const currentState = useAppStore.getState()
      const currentUpdateCapabilityVersion = serverUpdateCapabilityVersion(
        currentState.health?.capabilities?.server_updates
      )
      const currentRestartMode = currentUpdateCapabilityVersion >= 11
        ? 'schedule-bound'
        : currentUpdateCapabilityVersion === 10
          ? 'verified-legacy'
          : null
      if (!currentState.connected || currentRestartMode !== reservation.restartMode) {
        throw new Error(t('mergeDialogs.update.capabilityChanged'))
      }

      // Deliberately preserve the exact pending reservation: unlike the normal
      // Restart server workflow, Update now never calls serverUpdates.cancel.
      // v11+ binds that reservation inside restart admission. v10 predates the
      // additive field, so send its supported blocker revision only after the
      // exact schedule, target, and track have been reconciled immediately above.
      restartAttempted = true
      const restarted = await useAppStore.getState().restartServer(target.serverInstanceId, {
        force: true,
        forceConfirmed: true,
        expectedBlockerRevision: snapshot.revision,
        ...(reservation.restartMode === 'schedule-bound'
          ? { expectedUpdateScheduleId: reservation.scheduleId }
          : {})
      })
      if (!restarted) throw new Error('The force restart request could not be confirmed.')
      closeUpdateNowConfirmation()
      setRestartNotice({
        kind: 'success',
        message: `AgentsServer restarted and reconnected. The preserved ${reservation.targetVersion} update will install automatically.`
      })
    } catch (error) {
      const detail = message(error)
      if (!restartTargetIsCurrent(target) || updateNowInspectionRef.current !== inspectionId) return
      if (restartAttempted && forceUpdateReservationChanged(error)) {
        // The idle waiter can advance the SAME reservation between the read
        // above and restart admission. A refusal proves no restart occurred;
        // it does not prove that installing the approved update failed.
        // Do not leave a sticky transient notice: the server may legitimately
        // reboot during this read and invalidate the old response entirely.
        setRestartNotice(null)
        // The store also reports restart errors globally. This refusal is
        // handled here; do not leave its obsolete message outside the dialog.
        const state = useAppStore.getState()
        if (state.error && message(state.error) === detail) state.setError(null)
        try {
          const latest = await window.agentsDock.serverUpdates.status()
          if (!restartTargetIsCurrent(target) || updateNowInspectionRef.current !== inspectionId) return
          if (!latest
            || (latest.server_identity && latest.server_identity !== target.serverIdentity)
            || (latest.server_instance_id && latest.server_instance_id !== target.serverInstanceId)) {
            throw new Error('Mismatched update status')
          }
          setServerUpdate(latest)
          setServerUpdateTrack(serverTrackForStatus(latest))
          setServerUpdateWarning(null)
          closeUpdateNowConfirmation()
          const exactReservation = matchesPendingUpdateReservation(latest, reservation)
          const installed = (latest.phase === 'complete' || latest.phase === 'current')
            && latest.current_version === reservation.targetVersion
          if (exactReservation && (serverUpdateHasStarted(latest) || installed)) {
            // Let the live update status remain visible; a sticky restart
            // notice would mask subsequent progress, completion or failure.
            setRestartNotice(null)
          } else if (latest.phase === 'failed' || latest.error_code) {
            setRestartNotice({ kind: 'error', source: 'force-update-recovery', message: [latest.message || t('serverUpdate.failed'), latest.error_action].filter(Boolean).join(' ') })
          } else {
            setRestartNotice({ kind: 'error', source: 'force-update-recovery', message: t('serverUpdate.forceChangedReview') })
          }
        } catch {
          if (!restartTargetIsCurrent(target) || updateNowInspectionRef.current !== inspectionId) return
          closeUpdateNowConfirmation()
          // Do not keep a stale pending state/spinner disabling Check server
          // after the server explicitly rejected that reservation.
          setServerUpdate(null)
          setRestartNotice({ kind: 'error', source: 'force-update-recovery', message: t('serverUpdate.forceStateUnknown') })
        }
      } else if (restartAttempted) {
        closeUpdateNowConfirmation()
        setRestartNotice({
          kind: 'error',
          message: `${detail} AgentsDock did not cancel the queued update. Check server update status before retrying.`
        })
      } else {
        setUpdateNowDialogError(detail)
        setRestartNotice({ kind: 'error', message: detail })
      }
    } finally {
      setRestartingServer(false)
    }
  }
  const confirmServerRestart = async () => {
    const target = restartTarget
    if (restartDisabledReason || !target || !restartTargetIsCurrent(target)) {
      closeRestartConfirmation()
      return
    }
    restartDecisionRef.current = true
    setRestartNotice(null)
    setRestartDialogError(null)
    setRestartingServer(true)
    let restartAttempted = false
    try {
      // A visible busy flag is not an ordering primitive. Settle the exact
      // check/start/cancel promises first, then ask AgentsServer for fresh
      // updater state before choosing cancel, queue-after-update, or restart.
      await settleServerUpdateOperations()
      if (!restartTargetIsCurrent(target)) {
        throw new Error('The active AgentsServer changed while update state was being reconciled. Reopen Settings and try again.')
      }

      const currentDeferredUpdate = readDeferredServerUpdates()[target.profileId] || null
      if (currentDeferredUpdate) clearDeferredServerUpdate(target.profileId)
      let reconciledUpdate: ServerUpdateStatus | null = null
      if (useAppStore.getState().health?.managed_updates) {
        reconciledUpdate = await window.agentsDock.serverUpdates.status()
        if (!reconciledUpdate) {
          throw new Error('AgentsDock could not verify the current server update state. Retry Restart server in a moment.')
        }
        if (!restartTargetIsCurrent(target)) {
          throw new Error('The active AgentsServer changed while update state was being reconciled. Reopen Settings and try again.')
        }
        setServerUpdate(reconciledUpdate)
        setServerUpdateTrack(serverTrackForStatus(reconciledUpdate))
      }

      if (serverUpdateHasStarted(reconciledUpdate)) {
        clearRestartAfterUpdateRetry()
        setRestartAfterUpdateTarget({
          profileId: target.profileId,
          serverIdentity: target.serverIdentity,
          profileName: target.profileName,
          serverUrl: target.serverUrl
        })
        restartAfterUpdateAttemptRef.current = null
        closeRestartConfirmation()
        setRestartNotice({
          kind: 'success',
          message: 'Restart queued. It will run as soon as the active server update reaches a safe terminal state.'
        })
        return
      }

      if (reconciledUpdate?.phase === 'pending') {
        const scheduleId = reconciledUpdate.schedule_id?.trim() || ''
        if (reconciledUpdate.cancelable !== true || !scheduleId) {
          throw new Error('The scheduled update cannot be canceled safely. Refresh its status, then retry Restart server.')
        }
        const next = await trackServerUpdateOperation(
          () => window.agentsDock.serverUpdates.cancel(scheduleId)
        )
        setServerUpdate(next)
        if (next.phase === 'pending') {
          throw new Error('The scheduled update is still pending. Refresh its status before restarting the server.')
        }
        if (serverUpdateHasStarted(next)) {
          clearRestartAfterUpdateRetry()
          setRestartAfterUpdateTarget({
            profileId: target.profileId,
            serverIdentity: target.serverIdentity,
            profileName: target.profileName,
            serverUrl: target.serverUrl
          })
          restartAfterUpdateAttemptRef.current = null
          closeRestartConfirmation()
          setRestartNotice({
            kind: 'success',
            message: 'The update started before cancellation completed. Restart is queued for its next safe terminal state.'
          })
          return
        }
      }
      restartAttempted = true
      const restarted = await useAppStore.getState().restartServer(target.serverInstanceId)
      if (!restarted) {
        throw new Error('The restart request could not be confirmed.')
      }
      clearRestartAfterUpdateRetry()
      restartAfterUpdateAttemptRef.current = null
      setRestartAfterUpdateTarget(null)
      closeRestartConfirmation()
      setRestartNotice({ kind: 'success', message: 'AgentsServer restarted and reconnected.' })
    } catch (error) {
      const detail = message(error)
      const offeredForceRestart = restartAttempted && restartTargetIsCurrent(target)
        ? await inspectRestartBlockers(target, detail)
        : false
      if (!restartTargetIsCurrent(target)) {
        closeRestartConfirmation()
        setRestartNotice({ kind: 'error', message: detail })
      } else if (!offeredForceRestart) {
        setRestartDialogError(detail)
        setRestartNotice({ kind: 'error', message: detail })
      }
    } finally {
      restartDecisionRef.current = false
      setRestartingServer(false)
    }
  }
  const reviewForceRestart = async () => {
    const target = restartTarget
    if (!target || !restartTargetIsCurrent(target)) {
      closeRestartConfirmation()
      return
    }
    await inspectRestartBlockers(target)
  }
  const confirmForceRestart = async () => {
    const target = restartTarget
    const snapshot = restartBlockerSnapshot
    if (
      !target
      || restartingServer
      || restartInspectionBusy
      || forceRestartDisabledReason
      || !restartTargetIsCurrent(target)
    ) return
    setRestartNotice(null)
    setRestartDialogError(null)
    setRestartingServer(true)
    // This explicit recovery replaces an earlier queued restart intent, even
    // if its response is ambiguous. Never restart the replacement boot again.
    // The queued update itself remains untouched.
    clearRestartAfterUpdateRetry()
    restartAfterUpdateAttemptRef.current = null
    setRestartAfterUpdateTarget(null)
    try {
      const restarted = await useAppStore.getState().restartServer(target.serverInstanceId, {
        force: true,
        forceConfirmed: true,
        // Null when the server could not serve a snapshot; beta.30+ audits the
        // omission instead of refusing the emergency restart.
        expectedBlockerRevision: snapshot?.revision ?? null
      })
      if (!restarted) throw new Error('The force restart request could not be confirmed.')
      closeRestartConfirmation()
      setRestartNotice({ kind: 'success', message: 'AgentsServer force restarted and reconnected. Active work was interrupted.' })
    } catch (error) {
      closeRestartConfirmation()
      setRestartNotice({ kind: 'error', message: message(error) })
    } finally {
      setRestartingServer(false)
    }
  }
  const restartBlockerDescriptions = restartBlockerSnapshot
    ? serverRestartBlockerDescriptions(restartBlockerSnapshot)
    : []
  const updateNowBlockerDescriptions = updateNowBlockerSnapshot
    ? serverRestartBlockerDescriptions(updateNowBlockerSnapshot)
    : []
  const restartUpdateExplanation = serverUpdateHasStarted(serverUpdate) || activeDeferredServerUpdateAttempt?.phase === 'starting'
    ? 'A server update is already active. Confirming will queue this restart and run it as soon as the updater reaches a safe terminal state.'
    : serverUpdate?.phase === 'pending'
      ? 'The scheduled idle update will be canceled first, then AgentsServer will restart now.'
      : deferredServerUpdate
        ? 'The locally queued idle update will be canceled first, then AgentsServer will restart now.'
        : restartAfterUpdateTarget
          ? 'A restart is already queued for the end of the active server update.'
          : null
  const serverUpdateCheckedAt = updateCheckedAtLabel(serverUpdate?.checked_at)
  const retryFailedServerUpdate = serverUpdate?.phase === 'failed'
    && serverUpdate.update_available === true
    && Boolean(serverUpdate.latest_version?.trim())
  const showServerUpdateControls = Boolean(health?.managed_updates || serverUpdate || deferredServerUpdate || submittedServerUpdate)
  // Updates exposes recovery directly, without first trying a safe restart or
  // cancelling an idle update. Never pretend legacy safe-only APIs can force.
  const restartServerButton = (force = false) => restartAdvertised && <button type="button" className="quiet-button server-restart-button" disabled={Boolean(restartDisabledReason)} title={restartDisabledReason || (force ? `Force restart ${activeProfile?.name || 'the active server'}. Active work will be interrupted.` : t("ui.Dialogs.SettingsDialog.safely_restart_2340480", { "server": String(activeProfile?.name || 'the active server') }))} onClick={() => openRestartConfirmation(force ? 'force' : 'safe')}>{serverControlBusy ? <LoaderCircle className="spin" size={13} /> : <RotateCcw size={13} />} {restartingServer ? t("ui.Dialogs.SettingsDialog.restarting_75d0f14") : force ? 'Force restart server' : t("ui.Dialogs.SettingsDialog.restart_server_51cd293")}</button>
  const serverUpdatesContent = <div className="app-settings-server-updates">
    {activeProfile && <div className="app-settings-row app-settings-update-row server-update-panel">
      <div className="app-settings-row-copy"><strong>AgentsServer <small>{serverUpdate?.current_version || String(health?.server_version || activeProfile.serverVersion || t("ui.Dialogs.SettingsDialog.version_unknown_ff5a99f"))}</small></strong><span className={restartNotice
        ? `server-restart-notice ${restartNotice.kind}`
        : submittedServerUpdate || serverUpdateWarning || serverUpdateStatusWarning
          ? 'server-update-warning'
          : serverUpdate?.phase === 'pending'
            ? 'server-update-pending'
            : undefined} role={restartNotice?.kind === 'error' ? 'alert' : 'status'} aria-live="polite">{restartNotice?.message || (submittedServerUpdate ? `${submittedServerUpdate.version}: ${UNKNOWN_SERVER_UPDATE_MESSAGE}` : null) || serverUpdateWarning || serverUpdateStatusWarning || (deferredServerUpdate
        ? deferredServerUpdateMessage(
            deferredServerUpdate.version,
            deferredServerUpdate.track,
            activeServerTurns,
            deferredQueuedServerUpdateBlockers
          )
        : [serverUpdateMessage(serverUpdate, health) || (showServerUpdateControls ? 'Ready to check' : restartCapability?.message), serverUpdateCheckedAt].filter(Boolean).join(' · '))}</span></div>
      <div className="app-settings-actions">
        {showServerUpdateControls && <>
        <div className="segmented update-track-picker" role="group" aria-label={t("ui.Dialogs.SettingsDialog.server_update_channel_e0e5ffe")}>
          <button type="button" className={serverUpdateTrack === 'stable' ? 'active' : ''} aria-pressed={serverUpdateTrack === 'stable'} disabled={serverUpdateControlsBusy || serverUpdateBusy || serverUpdateIsActive(serverUpdate) || Boolean(deferredServerUpdate) || Boolean(submittedServerUpdate)} onClick={() => void chooseServerUpdateTrack('stable')}>{t("ui.Dialogs.SettingsDialog.stable_90ee305")}</button>
          <button type="button" className={serverUpdateTrack === 'beta' ? 'active' : ''} aria-pressed={serverUpdateTrack === 'beta'} disabled={serverUpdateControlsBusy || serverUpdateBusy || serverUpdateIsActive(serverUpdate) || Boolean(deferredServerUpdate) || Boolean(submittedServerUpdate)} onClick={() => void chooseServerUpdateTrack('beta')}>{t("ui.Dialogs.SettingsDialog.beta_7033903")}</button>
        </div>
        {submittedServerUpdate
          ? <button type="button" className="quiet-button" disabled={serverUpdateControlsBusy || serverUpdateBusy || submittedUpdateChecking || !connected} onClick={() => void checkSubmittedUpdateStatus(submittedServerUpdate, () => submittedUpdateIsCurrent(submittedServerUpdate) && Boolean(useAppStore.getState().modals.settings || useAppStore.getState().modals.appSettings))}>{submittedUpdateChecking ? <LoaderCircle className="spin" size={13} /> : <RefreshCw size={13} />} Check status</button>
          : <button type="button" className="quiet-button" disabled={serverUpdateControlsBusy || serverUpdateBusy || serverUpdateIsActive(serverUpdate) || Boolean(deferredServerUpdate)} onClick={() => void checkServerUpdate()}>{serverUpdateBusy || serverUpdateIsActive(serverUpdate) ? <LoaderCircle className="spin" size={13} /> : <RefreshCw size={13} />} {serverUpdateBusy ? 'Checking server…' : t("ui.Dialogs.SettingsDialog.check_server_7ff0135")}</button>}
        </>}
        {restartServerButton(forceRestartAdvertised)}
        {submittedServerUpdate
          ? null
          : deferredServerUpdate
          ? activeDeferredServerUpdateAttempt
            ? <button type="button" className="quiet-button" disabled><LoaderCircle className="spin" size={13} /> {activeDeferredServerUpdateAttempt.phase === 'starting' ? t("ui.Dialogs.SettingsDialog.starting_update_ca9f052") : t("ui.Dialogs.SettingsDialog.checking_update_e152bb6")}</button>
            : <button type="button" className="quiet-button" disabled={serverUpdateControlsBusy} onClick={() => clearDeferredServerUpdate()}><X size={13} />{" "}{t("ui.Dialogs.SettingsDialog.cancel_queued_update_babd18f")}</button>
          : serverUpdate?.phase === 'pending'
          ? <div className="server-update-actions">
            <button type="button" className="danger-button compact" disabled={Boolean(updateNowDisabledReason) || updateNowConfirmationOpen} title={updateNowDisabledReason || t("ui.Dialogs.SettingsDialog.interrupt_current_work_and_install_now_86b0006", { "version": String(pendingUpdateTargetVersion) })} onClick={() => void openUpdateNowConfirmation()}>{updateNowInspectionBusy || restartingServer ? <LoaderCircle className="spin" size={13} /> : <CircleAlert size={13} />} {updateNowInspectionBusy ? t("ui.Dialogs.SettingsDialog.checking_blockers_72d4294") : restartingServer ? t("ui.Dialogs.SettingsDialog.updating_now_efb6c62") : 'Update now'}</button>
            <button type="button" className="quiet-button" disabled={serverUpdateControlsBusy || serverUpdateBusy || serverUpdate.cancelable !== true || !serverUpdate.schedule_id} onClick={() => void cancelPendingServerUpdate()}>{serverUpdateBusy ? <LoaderCircle className="spin" size={13} /> : <X size={13} />}{" "}{t("ui.Dialogs.SettingsDialog.cancel_queued_update_babd18f")}</button>
          </div>
          : serverUpdate?.phase === 'available' || retryFailedServerUpdate
          ? <button type="button" className="primary-button" disabled={serverUpdateControlsBusy || serverUpdateBusy} onClick={() => void installServerUpdate()}>{serverUpdateBusy ? <LoaderCircle className="spin" size={13} /> : guidedServerUpdateRequired ? <ArrowRight size={13} /> : serverRestartBlocked ? <Clock3 size={13} /> : <Download size={13} />} {guidedServerUpdateRequired ? t("ui.Dialogs.SettingsDialog.open_guided_update_d9b2001", { "target": String(serverUpdateTrack === 'beta' ? t("ui.Dialogs.SettingsDialog.beta_7033903") : t("ui.Dialogs.SettingsDialog.stable_90ee305")) }) : retryFailedServerUpdate ? t(serverRestartBlocked ? 'serverUpdate.retryWhenIdle' : 'serverUpdate.retry', { version: String(serverUpdate?.latest_version) }) : serverRestartBlocked ? t("ui.Dialogs.SettingsDialog.install_latest_when_idle_dab442a", { "target": String(serverUpdateTrack === 'beta' ? t("ui.Dialogs.SettingsDialog.beta_7033903") : t("ui.Dialogs.SettingsDialog.stable_90ee305")) }) : t('serverUpdate.install', { version: String(serverUpdate?.latest_version) })}</button>
          : null}
      </div>
    </div>}
    {restartNotice && !showServerUpdateControls && !restartAdvertised && <div className={`app-settings-server-notice ${restartNotice.kind}`} role={restartNotice.kind === 'error' ? 'alert' : 'status'} aria-live="polite">{restartNotice.message}</div>}
  </div>
  const closeSettings = () => {
    const store = useAppStore.getState()
    store.setModal('settings', false)
    store.setModal('appSettings', false)
  }
  const serverSettingsContent = <div className="dialog-form settings-dialog-body app-settings-server-page">
    <ServerManagement addRequest={addServerRequest} manageRequest={manageServersRequest} />
    <div className={`server-health ${connected ? degraded ? 'degraded' : 'online' : 'offline'}`}><span /><div className="server-health-copy"><strong>{connected ? degraded ? t("ui.Dialogs.SettingsDialog.connected_limited_a6733ca") : t("ui.Dialogs.SettingsDialog.connected_2296556") : t("ui.Dialogs.SettingsDialog.offline_a179478")}</strong><small>{health?.server_identity || t("ui.Dialogs.SettingsDialog.connection_settings_are_stored_on_this_mac_7348bfb")}</small>{restartNotice && <small className={`server-restart-notice ${restartNotice.kind}`} role={restartNotice.kind === 'error' ? 'alert' : 'status'} aria-live="polite">{restartNotice.message}</small>}</div>{restartServerButton()}</div>
    <RuntimeHealthPanel />
    <CodexAuthSettings connected={connected} profileId={activeProfileId} profileGeneration={profileGeneration} serverTitle={activeProfile?.name} />
    <CodexServerSettings
      connected={connected}
      profileId={activeProfileId}
      profileGeneration={profileGeneration}
    />
    <CodexSubagentSettings connected={connected} profileId={activeProfileId} profileGeneration={profileGeneration} />
    <HandoverTemplateSettings connected={connected} profileId={activeProfileId} profileGeneration={profileGeneration} />
    <footer><button type="button" className="primary-button" onClick={closeSettings}>{t("ui.Dialogs.SettingsDialog.done_11a6767")}</button></footer>
  </div>
  return <>
  <AppSettingsDialog serverSettings={serverSettingsContent} serverUpdates={serverUpdatesContent} onServerUpdatesVisible={setLegacyServerUpdatesVisible} onServerReleaseChecksVisible={setLegacyServerReleaseChecksVisible} onCoordinatedServerUpdate={setCoordinatedServerUpdate} />
  <DialogShell
    open={updateNowConfirmationOpen}
    onOpenChange={value => { if (!value && !restartingServer) closeUpdateNowConfirmation() }}
    title={t("ui.Dialogs.SettingsDialog.update_agentsserver_now_caba87a")}
    description={updateNowTarget && updateNowReservation
      ? t("ui.Dialogs.SettingsDialog.install_on_at_2fb6b22", { "version": String(updateNowReservation.targetVersion), "profile": String(updateNowTarget.profileName), "url": String(updateNowTarget.serverUrl) })
      : t("ui.Dialogs.SettingsDialog.install_the_queued_agentsserver_update_now_944121e")}
    className="confirm-dialog"
    closeDisabled={restartingServer}
    initialFocusRef={updateNowCancelRef}
  >
    <div className="server-restart-confirmation">
      <p><strong>{t("ui.Dialogs.SettingsDialog.update_now_force_restarts_agentsserver_and_d6058b4")}</strong>{t('ui.update.forceWarning')}</p>
      <p className="server-restart-update-note" role="status">{t(updateNowReservation?.restartMode === 'verified-legacy' ? 'mergeDialogs.update.verifiedReservation' : 'mergeDialogs.update.atomicReservation', { version: updateNowReservation?.targetVersion || t("ui.Dialogs.SettingsDialog.the_selected_release_074a7dd") })}</p>
      {updateNowInspectionBusy && <p role="status"><LoaderCircle className="spin" size={13} />{" "}{t("ui.Dialogs.SettingsDialog.checking_a_fresh_identity_bound_blocker_sn_c4b2031")}</p>}
      {updateNowBlockerSnapshot && <div className="server-restart-blockers" role="status">
        <strong>{t("ui.Dialogs.SettingsDialog.fresh_blocker_snapshot_e35dd71")}</strong>
        {updateNowBlockerDescriptions.length > 0
          ? <ul>{updateNowBlockerDescriptions.map(item => <li key={item}>{item}</li>)}</ul>
          : <p>{t("ui.Dialogs.SettingsDialog.no_blockers_were_counted_force_restart_can_7879740")}</p>}
      </div>}
      {updateNowDialogError && <p className="server-restart-dialog-error" role="alert">{updateNowDialogError}</p>}
      <div className="confirm-actions">
        <button ref={updateNowCancelRef} type="button" className="quiet-button" disabled={restartingServer} onClick={closeUpdateNowConfirmation}>{t("ui.Dialogs.SettingsDialog.cancel_19766ed")}</button>
        <button type="button" className="danger-button" title={updateNowForceDisabledReason || t("ui.Dialogs.SettingsDialog.interrupt_work_and_install_1ba2a06", { "version": String(updateNowReservation?.targetVersion || 'the queued update') })} disabled={Boolean(updateNowForceDisabledReason) || restartingServer} onClick={() => void confirmPendingUpdateNow()}>{restartingServer ? <LoaderCircle className="spin" size={13} /> : <CircleAlert size={13} />} {restartingServer ? t("ui.Dialogs.SettingsDialog.restarting_for_update_fba3b52") : t("ui.Dialogs.SettingsDialog.interrupt_work_and_update_now_4a6311b")}</button>
      </div>
    </div>
  </DialogShell>
  <DialogShell
    open={restartConfirmationOpen}
    onOpenChange={value => { if (!value && !restartingServer) closeRestartConfirmation() }}
    title={restartConfirmationMode === 'force' ? t("ui.Dialogs.SettingsDialog.force_restart_agentsserver_d12d70b") : t("ui.Dialogs.SettingsDialog.restart_agentsserver_19f4139")}
    description={restartTarget
      ? t("ui.Dialogs.SettingsDialog.at_ec50d54", { "action": String(restartConfirmationMode === 'force' ? 'Force restart' : t("ui.Dialogs.SettingsDialog.restart_6b983a8")), "profile": String(restartTarget.profileName), "url": String(restartTarget.serverUrl) })
      : t("ui.Dialogs.SettingsDialog.restart_the_active_agentsserver_99f571d")}
    className="confirm-dialog"
    closeDisabled={restartingServer}
    initialFocusRef={restartCancelRef}
  >
    <div className="server-restart-confirmation">
      {restartConfirmationMode === 'safe'
        ? <>
          <p>{t("ui.Dialogs.SettingsDialog.all_connected_clients_will_briefly_go_offl_82baed8")}</p>
          {restartUpdateExplanation && <p className="server-restart-update-note" role="status">{restartUpdateExplanation}</p>}
          {restartBlockerSnapshot?.has_blockers && <div className="server-restart-blockers" role="status">
            <strong>{t("ui.Dialogs.SettingsDialog.agentsserver_currently_reports_cc2ee46")}</strong>
            <ul>{restartBlockerDescriptions.map(item => <li key={item}>{item}</li>)}</ul>
          </div>}
          {restartBlockerSnapshot?.has_safety_blockers && !forceRestartOverridesSafety(restartBlockerSnapshot) && <p className="server-restart-dialog-error" role="alert">{t("ui.Dialogs.SettingsDialog.force_restart_is_unavailable_while_safety__e15d497")}</p>}
          {restartDialogError && <p className="server-restart-dialog-error" role="alert">{restartDialogError}</p>}
          <div className="confirm-actions">
            <button ref={restartCancelRef} type="button" className="quiet-button" disabled={restartingServer} onClick={closeRestartConfirmation}>{t("ui.Dialogs.SettingsDialog.cancel_19766ed")}</button>
            {forceRestartAdvertised && forceRestartReviewAvailable(restartBlockerSnapshot) && <button type="button" className="danger-button" disabled={restartingServer || restartInspectionBusy} onClick={() => void reviewForceRestart()}>{restartInspectionBusy ? <LoaderCircle className="spin" size={13} /> : <CircleAlert size={13} />}{" "}{t("ui.Dialogs.SettingsDialog.review_force_restart_399b57f")}</button>}
            <button type="button" className="primary-button" disabled={Boolean(restartDisabledReason) || restartingServer || restartInspectionBusy} onClick={() => void confirmServerRestart()}>{restartingServer ? <LoaderCircle className="spin" size={13} /> : <RotateCcw size={13} />} {restartingServer ? t("ui.Dialogs.SettingsDialog.restarting_75d0f14") : t("ui.Dialogs.SettingsDialog.restart_server_51cd293")}</button>
          </div>
        </>
        : <>
          <p><strong>{t("ui.Dialogs.SettingsDialog.force_restart_stops_agentsserver_even_whil_16ec26e")}</strong>{t('ui.restart.forceWarning', { name: restartTarget?.profileName ?? '', url: restartTarget?.serverUrl ?? '' })}</p>
          {restartBlockerSnapshot && <div className="server-restart-blockers" role="status">
            <strong>{t("ui.Dialogs.SettingsDialog.agentsserver_currently_reports_cc2ee46")}</strong>
            <ul>{restartBlockerDescriptions.map(item => <li key={item}>{item}</li>)}</ul>
          </div>}
          {restartBlockerSnapshot?.has_safety_blockers && !forceRestartOverridesSafety(restartBlockerSnapshot) && <p className="server-restart-dialog-error" role="alert">{t("ui.Dialogs.SettingsDialog.force_restart_cannot_bypass_safety_critica_087f3db")}</p>}
          {restartDialogError && <p className="server-restart-dialog-error" role="alert">{restartDialogError}</p>}
          <div className="confirm-actions">
            <button ref={restartCancelRef} type="button" className="quiet-button" disabled={restartingServer} onClick={closeRestartConfirmation}>{t("ui.Dialogs.SettingsDialog.cancel_19766ed")}</button>
            <button type="button" className="danger-button" title={forceRestartDisabledReason || `Force restart ${restartTarget?.profileName || 'the active server'}`} disabled={Boolean(forceRestartDisabledReason) || restartingServer || restartInspectionBusy} onClick={() => void confirmForceRestart()}>{restartingServer ? <LoaderCircle className="spin" size={13} /> : <CircleAlert size={13} />} {restartingServer ? t("ui.Dialogs.SettingsDialog.force_restarting_d5fea99") : 'Force Restart'}</button>
          </div>
        </>}
    </div>
  </DialogShell>
  </>
}

export function SessionDialog({ mode }: { mode: 'newChat' | 'resume' }) {
  useLocale()
  const open = useAppStore(state => state.modals[mode])
  const catalog = useAppStore(state => state.runtimeCatalog)
  const health = useAppStore(state => state.health)
  const defaultCwd = useAppStore(state => state.health?.default_cwd?.trim() || '')
  const directoryCompletionAvailable = useAppStore(state => state.health ? state.health.capabilities?.working_directory_completion?.available === true : null)
  const importSupported = useAppStore(state => localSessionImportSupported(state.health))
  const sessions = useAppStore(state => state.sessions)
  const [title, setTitle] = useState('')
  const [folder, setFolder] = useState('General')
  const [cwd, setCwd] = useState('')
  const [providerId, setProviderId] = useState('')
  const [backendChoice, setBackendChoice] = useState<ChatBackendChoice>('codex')
  const { backend, codex_provider } = chatBackendSelection(backendChoice)
  const [model, setModel] = useState('')
  const [manualModel, setManualModel] = useState(false)
  const [effort, setEffort] = useState('')
  const [systemPrompt, setSystemPrompt] = useState('')
  const [saving, setSaving] = useState(false)
  const folders = useMemo(() => [...new Set(sessions.map(session => session.folder || 'General'))].sort(), [sessions])
  const backendOptions = useMemo(() => selectableChatBackendChoices(health, catalog).filter(choice => mode !== 'resume' || (choice !== 'opencode' && (choice !== 'gemini' || health?.capabilities?.gemini_backend?.native_resume === true))), [catalog, health, mode])
  useEffect(() => {
    if (!open) return
    setTitle(mode === 'newChat' ? 'New chat' : 'Resumed chat')
    setProviderId('')
    setModel('')
    setEffort('')
    setSystemPrompt('')
    setManualModel(false)
    setCwd(defaultCwd)
  }, [defaultCwd, mode, open])
  useEffect(() => {
    if (!open || backendOptions.includes(backendChoice)) return
    setBackendChoice('codex')
    setModel('')
    setEffort('')
  }, [backendChoice, backendOptions, open])
  const submit = async (event: FormEvent) => {
    event.preventDefault(); setSaving(true)
    try {
      const state = useAppStore.getState()
      const preferenceScope = captureWorkspaceScope(state)
      if (!selectableChatBackends(state.health, state.runtimeCatalog).includes(backend)) throw new Error(`${backendLabel(backend)} is unavailable on this AgentsServer.`)
      const runtimeError = runtimeSelectionError(state.health, state.runtimeCatalog, backend, model, codex_provider)
      if (runtimeError) throw new Error(runtimeError)
      const input = { title: title.trim() || 'New chat', folder: folder.trim() || 'General', cwd: cwd.trim(), backend, codex_provider, model: model || null, effort: effort || null, system_prompt: systemPrompt.trim() || null }
      const session = mode === 'resume' ? await window.agentsDock.sessions.resume({ ...input, providerId: providerId.trim() }) : await window.agentsDock.sessions.create(input)
      if (mode === 'newChat') {
        trackEvent('chat_created')
        await saveNewChatDefaults(preferenceScope, input).catch(() => undefined)
      } else {
        trackEvent('chat_resumed')
      }
      const current = useAppStore.getState()
      if (current.switchingProfileId || current.activeProfileId !== state.activeProfileId || current.profileGeneration !== state.profileGeneration
        || captureWorkspaceScope(current)?.serverIdentity !== preferenceScope?.serverIdentity) return
      void current.refreshSessions(session)
      current.setModal(mode, false)
      await current.selectSession(session.id)
    } catch (error) { useAppStore.getState().setError(message(error)) } finally { setSaving(false) }
  }
  const modelOptions = runtimeCatalogOptions(catalog, backend, 'models', model, codex_provider)
  const effortOptions = runtimeEffortOptions(catalog, backend, model, effort, codex_provider)
  const hasReasoning = backend !== 'cursor' && backend !== 'opencode' && effortOptions.some(option => Boolean(option.value))
  const selectModel = (value: string) => {
    setModel(value)
    setEffort(runtimeEffortAfterModelChange(catalog, backend, value || null, effort, codex_provider) || '')
  }
  const runtimeError = runtimeSelectionError(health, catalog, backend, model, codex_provider)
  const cursorAvailable = cursorBackendAvailable(health, catalog)
  const cursorUnavailableReason = cursorBackendUnavailableReason(health, catalog)
  const resumeDescription = backend === 'gemini' ? t('gemini.resumeDescription') : backend === 'cursor'
    ? 'Continue an existing Cursor provider session. Earlier provider messages stay in Cursor and are not imported into this timeline.'
    : 'Import a rough transcript and continue from an existing Claude or Codex provider session.'
  return <DialogShell open={open} onOpenChange={value => useAppStore.getState().setModal(mode, value)} title={mode === 'newChat' ? t("ui.Dialogs.SessionDialog.new_chat_db18382") : t("ui.Dialogs.SessionDialog.resume_a_provider_session_424066b")} description={mode === 'resume' ? resumeDescription : t("ui.Dialogs.SessionDialog.choose_the_workspace_and_runtime_for_this__0b9283f")}>
    <form onSubmit={submit} className="dialog-form two-column-form">
      {importSupported && <button type="button" className="import-chats-entry span-two" onClick={() => { const store = useAppStore.getState(); store.setModal(mode, false); store.setModal('importChats', true) }}>
        <Import size={16} aria-hidden="true" />
        <span className="import-chats-entry-copy"><strong>{t("ui.Dialogs.SessionDialog.import_an_existing_chat_from_your_computer_d8901ee")}</strong><small>{snapshotImportSupported(health, 'gemini') ? t('gemini.browseHistory') : snapshotImportSupported(health, 'cursor') ? t('ui.Dialogs.ImportChatsDialog.supported_cli_history') : mode === 'resume' ? t("ui.Dialogs.SessionDialog.pick_from_your_local_claude_code_codex_his_15e10b3") : t("ui.Dialogs.SessionDialog.bring_in_your_local_claude_code_codex_hist_9108394")}</small></span>
        <ArrowRight size={14} aria-hidden="true" />
      </button>}
      {mode === 'resume' && <label className="span-two"><span>{backendOptions.includes('gemini') ? t('ui.Dialogs.SessionDialog.session_id_cb9ac5c') : backendOptions.includes('cursor') ? t("ui.Dialogs.SessionDialog.claude_session_codex_thread_or_cursor_sess_d3b661c") : t("ui.Dialogs.SessionDialog.claude_session_or_codex_thread_id_55530f4")}</span><input value={providerId} onChange={event => setProviderId(event.target.value)} placeholder={t("ui.Dialogs.SessionDialog.session_id_cb9ac5c")} required /></label>}
      <label className="span-two"><span>{t("ui.Dialogs.SessionDialog.chat_name_09c3e4c")}</span><input value={title} onChange={event => setTitle(event.target.value)} autoFocus /></label>
      <label><span>{t("ui.Dialogs.SessionDialog.folder_74ccd43")}</span><input value={folder} onChange={event => setFolder(event.target.value)} list="folder-list" /><datalist id="folder-list">{folders.map(item => <option key={item}>{item}</option>)}</datalist></label>
      <WorkingDirectoryInput value={cwd} onChange={setCwd} defaultCwd={defaultCwd} available={directoryCompletionAvailable} showBrowseButton />
      <fieldset className="span-two"><legend>{t("ui.Dialogs.SessionDialog.backend_2fb4019")}</legend><div className="segmented session-backend-choices">{backendOptions.map(value => {
        const selection = chatBackendSelection(value)
        const needsConfiguration = value === 'codex-custom' && !codexCustomProviderAvailable(health, catalog)
        const unavailable = value === 'gemini' && Boolean(runtimeSelectionError(health, catalog, value)) || value === 'cursor' && !cursorAvailable || value === 'opencode' && !opencodeBackendAvailable(health, catalog)
        return <button type="button" className={backendChoice === value ? 'active' : ''} key={value} aria-pressed={backendChoice === value} title={needsConfiguration ? t('codexProvider.configure') : unavailable ? (value === 'gemini' ? runtimeSelectionError(health, catalog, value) : value === 'opencode' ? opencodeBackendUnavailableReason(health, catalog) : cursorUnavailableReason) ?? undefined : undefined} onClick={() => {
          if (needsConfiguration) {
            useAppStore.getState().setModal(mode, false)
            window.dispatchEvent(new CustomEvent('agentsdock:app-settings-section', { detail: 'server' }))
            useAppStore.getState().setModal('appSettings', true)
            return
          }
          setBackendChoice(value); setModel(''); setEffort(''); setManualModel(false)
        }}><BackendMark backend={selection.backend} size={16} />{backendLabel(selection.backend, selection.codex_provider)}{needsConfiguration ? ` · ${t('codexProvider.configure')}` : unavailable ? t("ui.Dialogs.unavailable_77649d6") : ''}</button>
      })}</div></fieldset>
      <label className={hasReasoning ? undefined : 'span-two'}><span>{t("ui.Dialogs.SessionDialog.model_5e2c614")}</span><select value={manualModel ? '__manual__' : model} onChange={event => {
        const value = event.target.value
        setManualModel(value === '__manual__')
        if (value !== '__manual__') selectModel(value)
      }}>{modelOptions.map(option => <option value={option.value} key={option.value || 'default'} disabled={option.locked} title={option.locked ? option.locked_reason ?? undefined : undefined}>{option.label}{option.locked && codex_provider !== 'custom' ? t("ui.Dialogs.upgrade_required_d38f0e0") : ''}</option>)}{codex_provider === 'custom' && <option value="__manual__">{t('codexProvider.manualModel')}</option>}</select></label>
      {hasReasoning && <label><span>Reasoning</span><select value={effort} onChange={event => setEffort(event.target.value)}>{effortOptions.map(option => <option value={option.value} key={option.value || 'default'}>{option.label}</option>)}</select></label>}
      {codex_provider === 'custom' && <div className="span-two">
        {manualModel && <label><span>{t('codexAuth.model')}</span><input aria-label={t('codexAuth.model')} value={model} maxLength={256} autoComplete="off" spellCheck={false} onChange={event => selectModel(event.target.value)} /><small>{t('codexProvider.manualModelHelp')}</small></label>}
        <CodexModelDiscovery />
      </div>}
      {runtimeError && <small className="span-two schedule-validation error" role="alert">{runtimeError}</small>}
      <label className="span-two"><span>{t("ui.Dialogs.SessionDialog.system_prompt_561257c")}</span><textarea rows={4} value={systemPrompt} onChange={event => setSystemPrompt(event.target.value)} placeholder={t("ui.Dialogs.SessionDialog.optional_per_chat_instructions_454671b")} /></label>
      <footer className="span-two"><button type="button" className="quiet-button" onClick={() => useAppStore.getState().setModal(mode, false)}>{t("ui.Dialogs.SessionDialog.cancel_19766ed")}</button><button className="primary-button" disabled={saving || Boolean(runtimeError) || mode === 'resume' && !providerId.trim()}>{saving && <LoaderCircle className="spin" size={14} />}{mode === 'newChat' ? t("ui.Dialogs.SessionDialog.create_chat_35e51d6") : t("ui.Dialogs.SessionDialog.resume_chat_790e1b9")}</button></footer>
    </form>
  </DialogShell>
}

interface ImportDialogScope {
  activeProfileId: string | null
  profileGeneration: number
  serverIdentity: string | null
}

function currentImportDialogScope(origin: ImportDialogScope, epoch: number, currentEpoch: number): boolean {
  if (epoch !== currentEpoch) return false
  const state = useAppStore.getState()
  const serverIdentity = state.profiles.find(profile => profile.id === state.activeProfileId)?.serverIdentity ?? null
  return state.modals.importChats
    && state.activeProfileId === origin.activeProfileId
    && state.profileGeneration === origin.profileGeneration
    && serverIdentity === origin.serverIdentity
}

function currentImportDialogRequest(origin: ImportDialogScope, epoch: number, currentEpoch: number): boolean {
  return currentImportDialogScope(origin, epoch, currentEpoch)
    && localSessionImportSupported(useAppStore.getState().health)
}

function importDialogRequestContextKey(state: ReturnType<typeof useAppStore.getState>): string {
  const serverIdentity = state.profiles.find(profile => profile.id === state.activeProfileId)?.serverIdentity ?? null
  return JSON.stringify([
    state.modals.importChats,
    localSessionImportSupported(state.health),
    state.activeProfileId,
    state.profileGeneration,
    serverIdentity
  ])
}

function importFolderName(cwd: string): string {
  return cwd.split('/').filter(Boolean).pop() || cwd
}

interface ResumeByIdMatch {
  key: string
  kind: 'existing' | 'candidate'
  backend: Backend
  providerId: string
  label: string
  cwd: string | null
  sessionId?: string
}

function sessionProviderIds(session: Session): string[] {
  return [session.session_id, session.claude_session_id, session.codex_thread_id, session.cursor_session_id, session.gemini_session_id, session.opencode_session_id]
    .map(value => value?.trim())
    .filter((value): value is string => Boolean(value))
}

export function ImportChatsDialog() {
  useLocale()
  const open = useAppStore(state => state.modals.importChats)
  const health = useAppStore(state => state.health)
  const sessions = useAppStore(state => state.sessions)
  const selectedSessionId = useAppStore(state => state.selectedSessionId)
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const serverIdentity = useAppStore(state => state.profiles.find(profile => profile.id === state.activeProfileId)?.serverIdentity ?? null)
  const supported = localSessionImportSupported(health)
  const dialogScope = useMemo(() => ({ activeProfileId, profileGeneration, serverIdentity }), [activeProfileId, profileGeneration, serverIdentity])
  const requestEpoch = useRef(0)
  const activeOperationEpoch = useRef<number | null>(null)
  const requestContextKey = useRef(importDialogRequestContextKey(useAppStore.getState()))
  const [candidates, setCandidates] = useState<LocalSessionCandidate[]>([])
  const [selected, setSelected] = useState<Set<string>>(new Set())
  const [loading, setLoading] = useState(false)
  const [importing, setImporting] = useState(false)
  const [loadError, setLoadError] = useState<string | null>(null)
  const [results, setResults] = useState<BulkImportSessionResult[]>([])
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set())
  const [query, setQuery] = useState('')
  const [filterBackend, setFilterBackend] = useState<'all' | Backend>('all')
  const searchRef = useRef<HTMLInputElement>(null)
  const [resumeId, setResumeId] = useState('')
  const [resumeBackend, setResumeBackend] = useState<Backend>('codex')
  const [resumeCwd, setResumeCwd] = useState('')
  const [resumeNeedsDetails, setResumeNeedsDetails] = useState(false)
  const [resumeNeedsChoice, setResumeNeedsChoice] = useState(false)
  // The sidebar's summary rows carry no provider IDs; owners found through the
  // full rows are kept here so the matches below can name them.
  const [ownerRows, setOwnerRows] = useState<Session[]>([])
  const [resumeError, setResumeError] = useState<string | null>(null)
  const [resumingById, setResumingById] = useState(false)

  useEffect(() => useAppStore.subscribe(state => {
    const next = importDialogRequestContextKey(state)
    if (next === requestContextKey.current) return
    requestContextKey.current = next
    requestEpoch.current += 1
  }), [])

  useEffect(() => {
    const epoch = ++requestEpoch.current
    activeOperationEpoch.current = null
    setSelected(new Set())
    setResults([])
    setLoadError(null)
    setCandidates([])
    setImporting(false)
    setLoading(false)
    setCollapsed(new Set())
    setQuery('')
    setFilterBackend('all')
    setResumeId('')
    setResumeNeedsDetails(false)
    setResumeNeedsChoice(false)
    setResumeError(null)
    setResumingById(false)
    if (!open) return () => { requestEpoch.current += 1 }
    const state = useAppStore.getState()
    const seed = state.sessions.find(session => session.id === state.selectedSessionId && !session.archived)
    const availableBackends = selectableChatBackends(state.health, state.runtimeCatalog).filter(backend => backend !== 'opencode' && (backend !== 'gemini' || health?.capabilities?.gemini_backend?.native_resume === true))
    setResumeBackend(seed && seed.backend !== 'opencode' && availableBackends.includes(seed.backend) ? seed.backend : availableBackends.includes('codex') ? 'codex' : availableBackends[0] ?? 'codex')
    setResumeCwd(seed?.cwd?.trim() || state.health?.default_cwd?.trim() || '')
    if (!supported) {
      setLoadError('Import Chat requires AgentsServer API 15 with local session import support.')
      return () => { requestEpoch.current += 1 }
    }
    setLoading(true)
    window.agentsDock.sessions.listLocal()
      .then(list => {
        if (currentImportDialogRequest(dialogScope, epoch, requestEpoch.current)) setCandidates(list)
      })
      .catch((error: unknown) => {
        if (currentImportDialogRequest(dialogScope, epoch, requestEpoch.current)) setLoadError(message(error))
      })
      .finally(() => {
        if (currentImportDialogRequest(dialogScope, epoch, requestEpoch.current)) setLoading(false)
      })
    return () => { requestEpoch.current += 1 }
  }, [dialogScope, open, supported])

  const toggle = (key: string) => {
    if (activeOperationEpoch.current !== null) return
    setSelected(prev => {
      const next = new Set(prev)
      if (next.has(key)) next.delete(key)
      else next.add(key)
      return next
    })
  }

  const resultFor = (candidate: LocalSessionCandidate) => results.find(result => (
    result.provider_session_id === candidate.provider_session_id && result.backend === candidate.backend
  ))

  const resumeMatches = useMemo<ResumeByIdMatch[]>(() => {
    const providerId = resumeId.trim()
    if (!providerId) return []
    const exactSession = sessions.find(session => session.id === providerId)
    if (exactSession) return [{
      key: `existing:${exactSession.id}`,
      kind: 'existing',
      backend: exactSession.backend,
      providerId,
      label: exactSession.title,
      cwd: exactSession.cwd ?? null,
      sessionId: exactSession.id
    }]
    const matches: ResumeByIdMatch[] = [...ownerRows, ...sessions.filter(session => !ownerRows.some(owner => owner.id === session.id))]
      .filter(session => sessionProviderIds(session).includes(providerId))
      .map(session => ({
        key: `existing:${session.id}`,
        kind: 'existing',
        backend: session.backend,
        providerId,
        label: session.title,
        cwd: session.cwd ?? null,
        sessionId: session.id
      }))
    const existingKeys = new Set(matches.map(match => localSessionImportKey(match.backend, match.providerId)))
    for (const candidate of candidates) {
      const key = localSessionImportKey(candidate.backend, candidate.provider_session_id)
      if (candidate.provider_session_id !== providerId || existingKeys.has(key)) continue
      matches.push({
        key: `candidate:${key}`,
        kind: 'candidate',
        backend: candidate.backend,
        providerId,
        label: candidate.label,
        cwd: candidate.cwd
      })
    }
    return matches
  }, [candidates, ownerRows, resumeId, sessions])

  const includeCursor = snapshotImportSupported(health, 'cursor')
  const includeGemini = snapshotImportSupported(health, 'gemini')
  const backendFilterSupported = localSessionImportBackendFilterSupported(health)
  const filterBackends = useMemo<Backend[]>(() => [
    'claude',
    'codex',
    ...(includeCursor ? (['cursor'] as const) : []),
    ...(includeGemini ? (['gemini'] as const) : [])
  ], [includeCursor, includeGemini])

  const selectFilterBackend = (next: 'all' | Backend) => {
    if (next === filterBackend || activeOperationEpoch.current !== null) return
    setFilterBackend(next)
    setSelected(new Set())
    setResults([])
    if (!backendFilterSupported || !supported) return
    const epoch = ++requestEpoch.current
    const origin = dialogScope
    setLoading(true)
    setLoadError(null)
    setCandidates([])
    const request = next === 'all'
      ? window.agentsDock.sessions.listLocal()
      : window.agentsDock.sessions.listLocal(next)
    request
      .then(list => {
        if (currentImportDialogRequest(origin, epoch, requestEpoch.current)) setCandidates(list)
      })
      .catch((error: unknown) => {
        if (currentImportDialogRequest(origin, epoch, requestEpoch.current)) setLoadError(message(error))
      })
      .finally(() => {
        if (currentImportDialogRequest(origin, epoch, requestEpoch.current)) setLoading(false)
      })
  }

  const filteredCandidates = useMemo(() => (
    filterBackend === 'all'
      ? candidates
      : candidates.filter(candidate => candidate.backend === filterBackend)
  ), [candidates, filterBackend])

  const searching = query.trim().length > 0
  // One haystack per row (label, folder, provider) so a query such as
  // "codex parser" can span fields; the "\n" separators never match because
  // fuzzyScore drops whitespace from the query. Sorting is stable, so equal
  // scores keep the server's updated_at order.
  const { visible, highlights } = useMemo(() => {
    if (!searching) return { visible: filteredCandidates, highlights: new Map<string, Set<number>>() }
    const matches: { candidate: LocalSessionCandidate; score: number; hits: Set<number> }[] = []
    for (const candidate of filteredCandidates) {
      const match = fuzzyScore(query, `${candidate.label}\n${candidate.cwd ?? ''}\n${backendLabel(candidate.backend)}`)
      if (!match) continue
      const labelLength = Array.from(candidate.label).length
      matches.push({ candidate, score: match.score, hits: new Set(match.indices.filter(index => index < labelLength)) })
    }
    matches.sort((a, b) => b.score - a.score)
    return {
      visible: matches.map(match => match.candidate),
      highlights: new Map(matches.map(match => [localSessionImportKey(match.candidate.backend, match.candidate.provider_session_id), match.hits]))
    }
  }, [filteredCandidates, query, searching])
  // The server caps the scan at min(max_list_items, client hard limit); a
  // list that fills the cap may be missing older chats, so say so next to
  // the search box.
  const capability = localSessionImportCapability(health)
  const listLimit = capability ? localSessionImportListLimit(capability) : LOCAL_SESSION_IMPORT_HARD_LIST_LIMIT

  // Local Claude/Codex transcripts have no AgentsDock "folder"; their only
  // folder-like grouping is the working directory (cwd) the session ran in,
  // which is exactly how Claude Code lays them out on disk. Group by cwd,
  // preserving the updated_at ordering so the most recent project leads.
  const groups = useMemo(() => {
    const byCwd = new Map<string, { cwd: string | null; items: LocalSessionCandidate[] }>()
    for (const candidate of visible) {
      const key = candidate.cwd ?? '\0'
      const existing = byCwd.get(key)
      if (existing) existing.items.push(candidate)
      else byCwd.set(key, { cwd: candidate.cwd, items: [candidate] })
    }
    return [...byCwd.values()]
  }, [visible])
  // Show the folder headers whenever at least one real working directory is
  // present, so the "we sorted these into folders" structure is obvious even
  // when everything happens to sit in one project.
  const showGroupHeaders = groups.some(group => group.cwd)
  const folderCount = groups.filter(group => group.cwd).length

  // Collapse folders by default so the folder structure is the first thing
  // users see — they expand the ones they want. Only when there are real
  // folders to expand (a flat, folderless list must stay visible). A search
  // must show its matches, so folders open while a query is active and go
  // back to the collapsed default once it is cleared.
  useEffect(() => {
    if (!filteredCandidates.some(candidate => candidate.cwd)) return
    setCollapsed(searching || filterBackend !== 'all' ? new Set() : new Set(filteredCandidates.map(candidate => candidate.cwd ?? '__none__')))
  }, [filterBackend, filteredCandidates, searching])

  const submit = async () => {
    if (activeOperationEpoch.current !== null) return
    const items: BulkImportSessionItem[] = candidates
      .filter(candidate => selected.has(localSessionImportKey(candidate.backend, candidate.provider_session_id)))
      .map(candidate => ({ provider_session_id: candidate.provider_session_id, backend: candidate.backend, cwd: candidate.cwd }))
    if (!items.length) return
    const epoch = ++requestEpoch.current
    const origin = dialogScope
    if (!currentImportDialogRequest(origin, epoch, requestEpoch.current)) return
    activeOperationEpoch.current = epoch
    setImporting(true)
    try {
      const outcome = await window.agentsDock.sessions.bulkImport(items)
      if (!currentImportDialogRequest(origin, epoch, requestEpoch.current)) return
      setResults(outcome)
      if (outcome.some(result => result.ok)) trackEvent('chats_bulk_imported', { success: true })
      if (outcome.every(result => result.ok)) {
        setImporting(false)
        useAppStore.getState().setModal('importChats', false)
      } else {
        const importedKeys = new Set(outcome.filter(result => result.ok).map(result => localSessionImportKey(result.backend, result.provider_session_id)))
        try {
          const refreshed = filterBackend !== 'all' && backendFilterSupported
            ? await window.agentsDock.sessions.listLocal(filterBackend)
            : await window.agentsDock.sessions.listLocal()
          if (!currentImportDialogRequest(origin, epoch, requestEpoch.current)) return
          const remaining = refreshed.filter(candidate => !importedKeys.has(localSessionImportKey(candidate.backend, candidate.provider_session_id)))
          const retryableKeys = new Set(remaining.map(candidate => localSessionImportKey(candidate.backend, candidate.provider_session_id)))
          setCandidates(remaining)
          setResults(outcome.filter(result => result.code !== 'client_status_unknown' || !retryableKeys.has(localSessionImportKey(result.backend, result.provider_session_id))))
        } catch {
          if (!currentImportDialogRequest(origin, epoch, requestEpoch.current)) return
          setCandidates(prev => prev.filter(candidate => !importedKeys.has(localSessionImportKey(candidate.backend, candidate.provider_session_id))))
        }
        if (!currentImportDialogRequest(origin, epoch, requestEpoch.current)) return
        setSelected(new Set())
      }
    } catch (error) {
      if (currentImportDialogRequest(origin, epoch, requestEpoch.current)) useAppStore.getState().setError(message(error))
    } finally {
      if (currentImportDialogRequest(origin, epoch, requestEpoch.current)) setImporting(false)
      if (activeOperationEpoch.current === epoch) activeOperationEpoch.current = null
    }
  }

  const finishResumeById = async (resumed: Session | string, origin: ImportDialogScope, epoch: number) => {
    // Bulk import only returns an ID. Selecting it needs the corresponding row.
    if (typeof resumed === 'string') await useAppStore.getState().refreshSessions()
    else void useAppStore.getState().refreshSessions(resumed)
    if (!currentImportDialogScope(origin, epoch, requestEpoch.current)) return
    setResumingById(false)
    useAppStore.getState().setModal('importChats', false)
    await useAppStore.getState().selectSession(typeof resumed === 'string' ? resumed : resumed.id)
  }

  const resumeMatch = async (match: ResumeByIdMatch) => {
    if (activeOperationEpoch.current !== null) return
    const epoch = ++requestEpoch.current
    const origin = dialogScope
    if (!currentImportDialogScope(origin, epoch, requestEpoch.current)) return
    activeOperationEpoch.current = epoch
    setResumeError(null)
    setResumingById(true)
    try {
      if (match.kind === 'existing' && match.sessionId) {
        setResumingById(false)
        if (match.sessionId === useAppStore.getState().selectedSessionId) {
          // Opening the chat that is already open changes nothing on screen; say so.
          setResumeError(t('importChats.resume.alreadyOpen', { title: match.label }))
          return
        }
        useAppStore.getState().setModal('importChats', false)
        await useAppStore.getState().selectSession(match.sessionId)
        return
      }
      const outcome = await window.agentsDock.sessions.bulkImport([{
        provider_session_id: match.providerId,
        backend: match.backend,
        cwd: match.cwd
      }])
      if (!currentImportDialogScope(origin, epoch, requestEpoch.current)) return
      const result = outcome[0]
      if (!result?.ok || !result.session_id) throw new Error(result?.error || 'The selected provider session could not be resumed.')
      trackEvent('chat_resumed')
      await finishResumeById(result.session_id, origin, epoch)
    } catch (error) {
      if (currentImportDialogScope(origin, epoch, requestEpoch.current)) setResumeError(message(error))
    } finally {
      if (currentImportDialogScope(origin, epoch, requestEpoch.current)) setResumingById(false)
      if (activeOperationEpoch.current === epoch) activeOperationEpoch.current = null
    }
  }

  const submitResumeById = async (event: FormEvent) => {
    event.preventDefault()
    const providerId = resumeId.trim()
    if (!providerId || activeOperationEpoch.current !== null) return
    setResumeError(null)
    if (resumeMatches.length === 1) {
      await resumeMatch(resumeMatches[0])
      return
    }
    if (resumeMatches.length > 1) {
      setResumeNeedsChoice(true)
      setResumeNeedsDetails(false)
      return
    }
    if (!resumeNeedsDetails) {
      // No match among the rows on hand. The sidebar rows omit provider IDs, so an
      // owner is only known once the full rows are read (2026-10-08: an owned thread
      // went to the create step and the server made a second chat on it).
      let owners: Session[] = []
      try {
        owners = (await window.agentsDock.sessions.listWithProviderIds()).filter(session => sessionProviderIds(session).includes(providerId))
      } catch (error) {
        setResumeError(message(error))
        return
      }
      if (owners.length === 1) {
        setOwnerRows(owners)
        await resumeMatch({ key: `existing:${owners[0].id}`, kind: 'existing', backend: owners[0].backend, providerId, label: owners[0].title, cwd: owners[0].cwd ?? null, sessionId: owners[0].id })
        return
      }
      if (owners.length > 1) {
        setOwnerRows(owners)
        setResumeNeedsChoice(true)
        setResumeNeedsDetails(false)
        return
      }
      setResumeNeedsDetails(true)
      setResumeNeedsChoice(false)
      return
    }
    const state = useAppStore.getState()
    const runtimeError = runtimeSelectionError(state.health, state.runtimeCatalog, resumeBackend, null)
    if (runtimeError) {
      setResumeError(runtimeError)
      return
    }
    const epoch = ++requestEpoch.current
    const origin = dialogScope
    if (!currentImportDialogScope(origin, epoch, requestEpoch.current)) return
    activeOperationEpoch.current = epoch
    setResumingById(true)
    try {
      const seed = state.sessions.find(session => session.id === selectedSessionId && !session.archived)
      const session = await window.agentsDock.sessions.resume({
        title: `Resumed ${backendLabel(resumeBackend)} ${providerId.slice(0, 8)}`,
        folder: seed?.folder?.trim() || 'General',
        cwd: resumeCwd.trim() || state.health?.default_cwd?.trim() || '',
        backend: resumeBackend,
        model: null,
        effort: null,
        system_prompt: null,
        providerId
      })
      if (!currentImportDialogScope(origin, epoch, requestEpoch.current)) return
      trackEvent('chat_resumed')
      await finishResumeById(session, origin, epoch)
    } catch (error) {
      if (currentImportDialogScope(origin, epoch, requestEpoch.current)) setResumeError(message(error))
    } finally {
      if (currentImportDialogScope(origin, epoch, requestEpoch.current)) setResumingById(false)
      if (activeOperationEpoch.current === epoch) activeOperationEpoch.current = null
    }
  }

  const operationBusy = importing || resumingById

  return <DialogShell open={open} onOpenChange={value => useAppStore.getState().setModal('importChats', value)} initialFocusRef={searchRef} title={t("ui.Dialogs.ImportChatsDialog.import_chat_ed32942")} description={snapshotImportSupported(health, 'gemini') ? t('gemini.snapshotHistory') : snapshotImportSupported(health, 'cursor') ? t('ui.Dialogs.ImportChatsDialog.cursor_snapshot_history') : t("ui.Dialogs.ImportChatsDialog.bring_in_your_local_claude_code_and_codex__0ffcba9")}>
    <div className="dialog-form import-chats-dialog">
      <form className="import-chats-resume" onSubmit={event => void submitResumeById(event)}>
        <div className="import-chats-resume-heading">
          <KeyRound size={15} aria-hidden="true" />
          <span><strong>{t("ui.Dialogs.ImportChatsDialog.resume_by_session_id_33d3af1")}</strong><small>{t("ui.Dialogs.ImportChatsDialog.detected_chats_reuse_their_original_agent__ba332c1")}</small></span>
        </div>
        <div className="import-chats-resume-controls">
          <input
            value={resumeId}
            disabled={operationBusy}
            onChange={event => {
              setResumeId(event.target.value)
              setResumeNeedsDetails(false)
              setResumeNeedsChoice(false)
              setResumeError(null)
              setOwnerRows([])
            }}
            aria-label={t("ui.Dialogs.ImportChatsDialog.session_id_cb9ac5c")}
            placeholder={t('ui.Dialogs.SessionDialog.session_id_cb9ac5c')}
            maxLength={256}
          />
          <button type="submit" className="primary-button" disabled={!resumeId.trim() || operationBusy || loading}>
            {resumingById && <LoaderCircle className="spin" size={13} />}
            {resumingById ? t("ui.Dialogs.ImportChatsDialog.resuming_c494e3c") : t("ui.Dialogs.ImportChatsDialog.resume_d640c74")}
          </button>
        </div>
        {resumeNeedsChoice && resumeMatches.length > 1 && <div className="import-chats-resume-matches" role="group" aria-label={t("ui.Dialogs.ImportChatsDialog.matching_sessions_467df30")}>
          <small>{t("ui.Dialogs.ImportChatsDialog.choose_the_matching_agent_b4392a9")}</small>
          {resumeMatches.map(match => <button type="button" key={match.key} disabled={operationBusy} onClick={() => void resumeMatch(match)}>
            <BackendMark backend={match.backend} size={14} />
            <span><strong>{backendLabel(match.backend)} · {match.label}</strong><small>{match.kind === 'existing' ? t("ui.Dialogs.already_in_agentsdock_0094bb3") : match.cwd || t("ui.Dialogs.default_working_directory_6a5868b")}</small></span>
            <ArrowRight size={13} aria-hidden="true" />
          </button>)}
        </div>}
        {resumeNeedsDetails && resumeMatches.length === 0 && <div className="import-chats-resume-details">
          <small>{t("ui.Dialogs.ImportChatsDialog.this_id_was_not_found_in_local_history_con_dca866c")}</small>
          <label><span>Agent</span><select aria-label="Agent" value={resumeBackend} disabled={operationBusy} onChange={event => setResumeBackend(event.target.value as Backend)}>{selectableChatBackends(health, useAppStore.getState().runtimeCatalog).filter(backend => backend !== 'opencode' && (backend !== 'gemini' || health?.capabilities?.gemini_backend?.native_resume === true)).map(backend => <option value={backend} key={backend}>{backendLabel(backend)}</option>)}</select></label>
          <label><span>{t("ui.Dialogs.ImportChatsDialog.working_directory_865e85c")}</span><input aria-label={t("ui.Dialogs.ImportChatsDialog.working_directory_865e85c")} value={resumeCwd} disabled={operationBusy} onChange={event => setResumeCwd(event.target.value)} placeholder={health?.default_cwd || '/path/to/project'} /></label>
        </div>}
        {resumeError && <small className="import-chats-resume-error" role="alert">{resumeError}</small>}
      </form>
      <div className="import-chats-resume-heading"><Import size={15} aria-hidden="true" /><strong>{t('ui.import.localHistory')}</strong></div>
      {!loadError && <div className="import-chats-search">
        <Search size={14} aria-hidden="true" />
        <input ref={searchRef} type="search" value={query} onChange={event => setQuery(event.target.value)} aria-label={t('ui.Dialogs.ImportChatsDialog.search_local_chats')} placeholder={t('ui.Dialogs.ImportChatsDialog.search_local_chats')} maxLength={256} />
      </div>}
      {supported && <div className="import-chats-filters" role="group" aria-label={t('ui.Dialogs.ImportChatsDialog.filter_by_agent')}>
        <button type="button" className={`import-chats-filter${filterBackend === 'all' ? ' active' : ''}`} aria-pressed={filterBackend === 'all'} disabled={operationBusy} onClick={() => selectFilterBackend('all')}>
          {t('ui.Dialogs.ImportChatsDialog.filter_all')}
        </button>
        {filterBackends.map(backend => <button key={backend} type="button" className={`import-chats-filter${filterBackend === backend ? ' active' : ''}`} aria-pressed={filterBackend === backend} disabled={operationBusy} onClick={() => selectFilterBackend(backend)}>
          <BackendMark backend={backend} size={13} />
          <span>{backendLabel(backend)}</span>
        </button>)}
      </div>}
      {loading && <p className="import-chats-status"><LoaderCircle className="spin" size={14} />{" "}{t("ui.Dialogs.ImportChatsDialog.scanning_local_chat_history_9b94771")}</p>}
      {!loading && loadError && <p className="import-chats-status" role="alert">{loadError}</p>}
      {!loading && !loadError && filteredCandidates.length === 0 && <p className="import-chats-status">{t("ui.Dialogs.ImportChatsDialog.no_un_imported_local_chats_found_93e16e7")}</p>}
      {!loading && !loadError && candidates.length >= listLimit && <p className="import-chats-status">{t('ui.Dialogs.ImportChatsDialog.list_truncated', { count: candidates.length })}</p>}
      {!loading && !loadError && filteredCandidates.length > 0 && visible.length === 0 && <p className="import-chats-status">{t('ui.Dialogs.ImportChatsDialog.no_matching_local_chats')}</p>}
      {!loading && !loadError && visible.length > 0 && <>
        <div className="import-chats-toolbar">
          <span>{showGroupHeaders
            ? t('ui.import.groupedCounts', { count: visible.length, chats: visible.length === 1 ? 'chat' : 'chats', folders: folderCount, folderLabel: folderCount === 1 ? 'folder' : 'folders', selected: selected.size })
            : t('ui.import.selectedCounts', { selected: selected.size, count: visible.length })}</span>
          <div>
            {showGroupHeaders && groups.length > 1 && <button type="button" className="quiet-button" disabled={operationBusy} onClick={() => setCollapsed(prev => prev.size ? new Set() : new Set(groups.map(group => group.cwd ?? '__none__')))}>{collapsed.size ? t("ui.Dialogs.ImportChatsDialog.expand_all_a3e586b") : t("ui.Dialogs.ImportChatsDialog.collapse_all_25f7b37")}</button>}
            <button type="button" className="quiet-button" disabled={operationBusy} onClick={() => setSelected(new Set(visible
              .filter(candidate => resultFor(candidate)?.code !== 'client_status_unknown')
              .map(candidate => localSessionImportKey(candidate.backend, candidate.provider_session_id))))}>{t("ui.Dialogs.ImportChatsDialog.select_all_1fc9a38")}</button>
            <button type="button" className="quiet-button" disabled={operationBusy} onClick={() => setSelected(new Set())}>{t("ui.Dialogs.ImportChatsDialog.select_none_41afe0e")}</button>
          </div>
        </div>
        <div className="import-chats-groups">
          {groups.map(group => {
            const groupKey = group.cwd ?? '__none__'
            const isCollapsed = collapsed.has(groupKey)
            const groupSelected = group.items.filter(candidate => selected.has(localSessionImportKey(candidate.backend, candidate.provider_session_id))).length
            const groupSelectable = group.items.filter(candidate => resultFor(candidate)?.code !== 'client_status_unknown')
            const allSelected = groupSelectable.length > 0 && groupSelectable.every(candidate => selected.has(localSessionImportKey(candidate.backend, candidate.provider_session_id)))
            return <div className={`import-chats-group${isCollapsed ? ' collapsed' : ''}`} key={groupKey}>
              {showGroupHeaders && <div className="import-chats-group-header">
                <button type="button" className="import-chats-group-title" aria-expanded={!isCollapsed} onClick={() => setCollapsed(prev => { const next = new Set(prev); if (next.has(groupKey)) next.delete(groupKey); else next.add(groupKey); return next })}>
                  {isCollapsed ? <ChevronRight size={14} aria-hidden="true" /> : <ChevronDown size={14} aria-hidden="true" />}
                  <FolderOpen size={13} aria-hidden="true" />
                  <span className="import-chats-group-name" title={group.cwd ?? undefined}>{group.cwd ? importFolderName(group.cwd) : t("ui.Dialogs.other_f97e9da")}</span>
                  <span className="import-chats-group-count">{groupSelected ? `${groupSelected}/` : ''}{group.items.length}</span>
                </button>
                <button type="button" className="import-chats-group-toggle" disabled={importing || resumingById || groupSelectable.length === 0} onClick={() => setSelected(prev => {
                  const next = new Set(prev)
                  for (const candidate of groupSelectable) {
                    const key = localSessionImportKey(candidate.backend, candidate.provider_session_id)
                    if (allSelected) next.delete(key); else next.add(key)
                  }
                  return next
                })}>{allSelected ? t("ui.Dialogs.deselect_142174c") : t("ui.Dialogs.select_2a78025")}</button>
              </div>}
              {!isCollapsed && <ul className="import-chats-list">
                {group.items.map(candidate => {
                  const key = localSessionImportKey(candidate.backend, candidate.provider_session_id)
                  const result = resultFor(candidate)
                  const retryBlocked = result?.code === 'client_status_unknown'
                  const hits = highlights.get(key)
                  return <li key={key} className="import-chats-item">
                    <label>
                      <input type="checkbox" checked={selected.has(key)} disabled={operationBusy || retryBlocked} onChange={() => toggle(key)} />
                      <BackendMark backend={candidate.backend} size={14} />
                      <span className="import-chats-item-copy">
                        <strong>{hits ? Array.from(candidate.label).map((char, index) => hits.has(index) ? <mark key={index}>{char}</mark> : char) : candidate.label}</strong>
                        <small>{formatTime(candidate.updated_at)}</small>
                      </span>
                    </label>
                    {result && (result.ok
                      ? <span className="import-chats-item-result ok"><Check size={13} /></span>
                      : <span className="import-chats-item-result error" title={result.error}><CircleAlert size={13} /></span>)}
                  </li>
                })}
              </ul>}
            </div>
          })}
        </div>
      </>}
      <footer className="span-two">
        <button type="button" className="quiet-button" onClick={() => useAppStore.getState().setModal('importChats', false)}>{t("ui.Dialogs.ImportChatsDialog.close_7d9eb7a")}</button>
        <button type="button" className="primary-button" disabled={operationBusy || selected.size === 0} onClick={() => void submit()}>
          {importing && <LoaderCircle className="spin" size={14} />}
          {importing ? t("ui.Dialogs.ImportChatsDialog.importing_c01c432") : selected.size ? t('mergeDialogs.import.count', { count: selected.size }) : t('mergeDialogs.import.action')}
        </button>
      </footer>
    </div>
  </DialogShell>
}

export function SearchDialog() {
  useLocale()
  const open = useAppStore(state => state.modals.search)
  const sessions = useAppStore(state => state.sessions)
  const selectedSessionId = useAppStore(state => state.selectedSessionId)
  const profiles = useAppStore(state => state.profiles)
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const [query, setQuery] = useState('')
  const [selectedResultKey, setSelectedResultKey] = useState<string | null>(null)
  const searchInputRef = useRef<HTMLInputElement | null>(null)
  const resultRefs = useRef<Array<HTMLButtonElement | null>>([])
  const searchWasOpenRef = useRef(false)
  useEffect(() => {
    if (open && !searchWasOpenRef.current) trackEvent('search_opened')
    searchWasOpenRef.current = open
  }, [open])
  const historySearch = useSessionHistorySearch(query)
  const profileSearch = useProfileSearch(query)
  const historyResults = useMemo(() => historyResultsBySession(historySearch.results), [historySearch.results])
  const filtered = useMemo(() => {
    const currentProfile = profiles.find(profile => profile.id === activeProfileId)
    const cached = new Map(profileSearch.results.map(result => [`${result.profileId}\u0000${result.session.id}`, result]))
    const current = rankSessionsForSearch(sessions.filter(session => !isHiddenRunChat(session, selectedSessionId)), query, new Set(historyResults.keys())).map(session => {
      const global = activeProfileId ? cached.get(`${activeProfileId}\u0000${session.id}`) : undefined
      return {
        key: `${activeProfileId ?? 'active'}\u0000${session.id}`,
        profileId: activeProfileId,
        profileName: currentProfile?.name ?? 'Current server',
        serverIdentity: currentProfile?.serverIdentity ?? null,
        session,
        match: sessionNameMatchRank(session, query) == null ? historyResults.get(session.id) ?? global?.history : undefined
      }
    })
    const seen = new Set(current.map(result => result.key))
    const additional = profileSearch.results.flatMap(result => {
      const key = `${result.profileId}\u0000${result.session.id}`
      if (seen.has(key) || isHiddenRunChat(result.session, result.profileId === activeProfileId ? selectedSessionId : null)) return []
      seen.add(key)
      return [{ key, profileId: result.profileId, profileName: result.profileName, serverIdentity: result.serverIdentity ?? null, session: result.session, match: result.history }]
    })
    return [...current, ...additional].slice(0, 18)
  }, [activeProfileId, historyResults, profileSearch.results, profiles, query, selectedSessionId, sessions, getLocale()])
  const selectedIndex = Math.max(0, selectedResultKey ? filtered.findIndex(result => result.key === selectedResultKey) : 0)
  useEffect(() => { if (open) { setQuery(''); setSelectedResultKey(null) } }, [open])
  useEffect(() => {
    const focusSearch = () => {
      if (open) searchInputRef.current?.focus({ preventScroll: true })
    }
    window.addEventListener('agentsdock:focus-chat-switcher', focusSearch)
    return () => window.removeEventListener('agentsdock:focus-chat-switcher', focusSearch)
  }, [open])
  useEffect(() => {
    if (!filtered.length) { setSelectedResultKey(null); return }
    if (!selectedResultKey || !filtered.some(result => result.key === selectedResultKey)) setSelectedResultKey(filtered[0].key)
  }, [filtered, selectedResultKey])
  useEffect(() => {
    resultRefs.current[selectedIndex]?.scrollIntoView?.({ block: 'nearest' })
  }, [selectedIndex])
  const openSession = (result: (typeof filtered)[number]) => {
    void (async () => {
      try {
        const state = useAppStore.getState()
        const target = result.profileId ? state.profiles.find(profile => profile.id === result.profileId) : null
        const crossProfile = Boolean(result.profileId && result.profileId !== state.activeProfileId)
        const startingIdentity = target?.serverIdentity ?? null
        if (result.profileId && (crossProfile && !target || target && (target.serverIdentity ?? null) !== result.serverIdentity)) {
          throw new Error(`The identity for “${result.profileName}” changed after this search result was loaded. Search again before opening it.`)
        }
        if (result.profileId && result.profileId !== state.activeProfileId && !await state.switchServer(result.profileId)) {
          throw new Error(`Could not switch to ${result.profileName}. The cached chat was not opened.`)
        }
        if (useAppStore.getState().switchingProfileId || crossProfile && startingIdentity == null) await waitForWorkspaceReady()
        const current = useAppStore.getState()
        const currentTarget = result.profileId ? current.profiles.find(profile => profile.id === result.profileId) : null
        const currentIdentity = currentTarget?.serverIdentity ?? null
        const adoptedCanonicalIdentity = result.serverIdentity == null && startingIdentity == null && currentIdentity != null
        const identityChanged = Boolean(currentTarget && currentIdentity !== result.serverIdentity && !adoptedCanonicalIdentity)
        if (result.profileId && (current.activeProfileId !== result.profileId || crossProfile && !currentTarget || current.switchingProfileId || identityChanged)) {
          throw new Error(`Could not safely open the cached result from ${result.profileName}. Search again and retry.`)
        }
        if (!current.sessions.some(session => session.id === result.session.id)) {
          throw new Error(`That chat is no longer available in ${result.profileName}.`)
        }
        if (!await openSessionHistoryResult(result.session.id, result.match)) {
          throw new Error(`The server workspace changed before “${result.session.title}” could be opened.`)
        }
        useAppStore.getState().setModal('search', false)
      } catch (error) {
        useAppStore.getState().setError(message(error))
      }
    })()
  }
  return <DialogShell open={open} onOpenChange={value => useAppStore.getState().setModal('search', value)} title={t("ui.Dialogs.SearchDialog.search_chats_02a39c4")} className="command-dialog">
    <label className="command-search">{historySearch.loading || profileSearch.loading ? <LoaderCircle className="spin" size={16} /> : <Search size={16} />}<input ref={searchInputRef} autoFocus role="combobox" aria-autocomplete="list" aria-controls="command-search-results" aria-activedescendant={filtered.length ? `command-search-option-${selectedIndex}` : undefined} aria-expanded={open} value={query} onChange={event => { setQuery(event.target.value); setSelectedResultKey(null) }} onKeyDown={event => {
      if (isImeComposingKeyEvent(event)) return
      if (!filtered.length) return
      if (event.key === 'ArrowDown') { event.preventDefault(); setSelectedResultKey(filtered[(selectedIndex + 1) % filtered.length].key) }
      else if (event.key === 'ArrowUp') { event.preventDefault(); setSelectedResultKey(filtered[(selectedIndex - 1 + filtered.length) % filtered.length].key) }
      else if (event.key === 'Home') { event.preventDefault(); setSelectedResultKey(filtered[0].key) }
      else if (event.key === 'End') { event.preventDefault(); setSelectedResultKey(filtered.at(-1)!.key) }
      else if (event.key === 'Enter') { event.preventDefault(); openSession(filtered[selectedIndex] ?? filtered[0]) }
    }} placeholder={t("ui.Dialogs.SearchDialog.search_chats_and_projects_efc21e5")} /></label>
    <div className="command-results" id="command-search-results" role="listbox" aria-label={t("ui.Dialogs.SearchDialog.chats_and_message_matches_9a4e17e")}>{filtered.map((result, index) => {
      const otherProfile = Boolean(result.profileId && result.profileId !== activeProfileId)
      return <button ref={element => { resultRefs.current[index] = element }} id={`command-search-option-${index}`} role="option" aria-selected={index === selectedIndex} className={index === selectedIndex ? 'selected' : ''} key={result.key} onMouseEnter={() => setSelectedResultKey(result.key)} onPointerDown={event => { if (event.button === 0) { setSelectedResultKey(result.key); event.currentTarget.setPointerCapture?.(event.pointerId) } }} onClick={() => openSession(result)}><BackendMark backend={result.session.backend} size={18} /><span><strong>{result.session.title}{otherProfile && <em>{result.profileName}</em>}</strong><small>{result.session.folder || 'General'}{otherProfile ? ` · ${result.profileName}` : ` · ${runtimeLabel(result.session, useAppStore.getState().runtimeCatalog)}`}</small>{result.match && <small className="history-match">{result.match.snippet}</small>}</span></button>
    })}{!filtered.length && <p>{historySearch.loading || profileSearch.loading ? t("ui.Dialogs.SearchDialog.searching_cached_servers_8073967") : t("ui.Dialogs.SearchDialog.no_matching_chats_5e89d87")}</p>}</div>
    <div className="command-hint"><ShortcutKey shortcut="findChat" />{" "}{t("ui.Dialogs.SearchDialog.searches_selects_return_opens_control_tab__d5cdf92")}</div>
  </DialogShell>
}

export function DigestDialog() {
  useLocale()
  const open = useAppStore(state => state.modals.digest)
  const sessions = useAppStore(state => state.sessions)
  const sourceId = useAppStore(state => state.selectedSessionId)
  const [target, setTarget] = useState('')
  const [detail, setDetail] = useState('normal')
  const [prompt, setPrompt] = useState('')
  const [preview, setPreview] = useState('')
  const [targetQuery, setTargetQuery] = useState('')
  const [phase, setPhase] = useState<'idle' | 'preview' | 'send'>('idle')
  const [status, setStatus] = useState('')
  const folderOrder = useAppStore(state => state.folderOrder)
  const source = sessions.find(session => session.id === sourceId) ?? null
  const allSections = useMemo(() => digestTargetSections(sessions, folderOrder, sourceId), [folderOrder, sessions, sourceId, getLocale()])
  const allChoices = useMemo(() => allSections.flatMap(section => section.sessions), [allSections])
  const targetSections = useMemo(
    () => digestTargetSections(sessions, folderOrder, sourceId, targetQuery),
    [folderOrder, sessions, sourceId, targetQuery, getLocale()]
  )
  const resolvedTarget = allChoices.some(session => session.id === target) ? target : allChoices[0]?.id ?? ''
  const targetSession = allChoices.find(session => session.id === resolvedTarget) ?? null
  const busy = phase !== 'idle'
  const digestWasOpenRef = useRef(false)
  useEffect(() => {
    if (open && !digestWasOpenRef.current) trackEvent('digest_opened')
    digestWasOpenRef.current = open
  }, [open])

  useEffect(() => {
    if (!open) return
    setDetail('normal')
    setPrompt('')
    setPreview('')
    setTargetQuery('')
    setStatus('')
    setPhase('idle')
  }, [open, sourceId])

  useEffect(() => {
    if (!open) return
    if (!allChoices.some(session => session.id === target)) setTarget(allChoices[0]?.id ?? '')
  }, [allChoices, open, target])

  const previewDigest = async () => {
    if (!sourceId || !resolvedTarget) return
    setPhase('preview'); setStatus(t("ui.Dialogs.previewDigest.summarizing_source_chat_with_the_llm_e19f273"))
    try {
      const result = await window.agentsDock.digest.preview({ sourceSessionId: sourceId, targetSessionId: resolvedTarget, detail, userPrompt: prompt.trim() })
      setPreview(result)
      setStatus(t("ui.Dialogs.previewDigest.character_preview_86d4394", { "count": String(result.length.toLocaleString()) }))
    } catch (error) {
      setStatus(message(error))
    } finally {
      setPhase('idle')
    }
  }
  const submit = async (event: FormEvent) => {
    event.preventDefault(); if (!sourceId || !resolvedTarget) return
    setPhase('send'); setStatus(t("ui.Dialogs.submit.starting_digest_in_the_source_chat_c6fc56d"))
    try {
      const accepted = await window.agentsDock.digest.send({ sourceSessionId: sourceId, targetSessionId: resolvedTarget, detail, userPrompt: prompt.trim() })
      if (!accepted) throw new Error('The server did not accept the digest request.')
      useAppStore.getState().setModal('digest', false)
    } catch (error) {
      setStatus(message(error))
    } finally {
      setPhase('idle')
    }
  }
  return <DialogShell open={open} onOpenChange={value => useAppStore.getState().setModal('digest', value)} title={t("ui.Dialogs.DigestDialog.create_context_digest_b30ae4d")} description={t("ui.Dialogs.DigestDialog.the_source_chat_agent_creates_one_focused__22208de")} className="digest-dialog">
    <form onSubmit={submit} className="dialog-form digest-form">
      <section className="digest-route" aria-label={t("ui.Dialogs.DigestDialog.digest_route_1d434d4")}>
        <div className="digest-route-chat source"><small>{t("ui.Dialogs.DigestDialog.source_0e570ca")}</small><span><BackendMark backend={source?.backend || 'codex'} size={18} /><strong>{source?.title || t("ui.Dialogs.DigestDialog.no_source_chat_988609d")}</strong></span><em>{source ? runtimeLabel(source, useAppStore.getState().runtimeCatalog) : t("ui.Dialogs.DigestDialog.select_a_chat_first_780f37f")}</em></div>
        <ArrowRight size={18} />
        <div className={`digest-route-chat target ${targetSession ? 'selected' : ''}`}><small>{t("ui.Dialogs.DigestDialog.target_978354d")}</small><span>{targetSession ? <BackendMark backend={targetSession.backend} size={18} /> : <GitFork size={18} />}<strong>{targetSession?.title || t("ui.Dialogs.DigestDialog.choose_a_chat_71a5855")}</strong></span><em>{targetSession ? `${targetSession.folder || 'General'} · ${runtimeLabel(targetSession, useAppStore.getState().runtimeCatalog)}` : t("ui.Dialogs.DigestDialog.no_active_target_available_4159b4c")}</em></div>
      </section>

      <div className="digest-workspace">
        <section className="digest-target-browser">
          <header><strong>{t("ui.Dialogs.DigestDialog.target_chat_2968cca")}</strong><small>{allChoices.length}{" "}{t("ui.Dialogs.DigestDialog.available_ddd9818")}</small></header>
          <label className="digest-target-search"><Search size={14} /><input value={targetQuery} onChange={event => setTargetQuery(event.target.value)} placeholder={t("ui.Dialogs.DigestDialog.filter_chats_a7edc4b")} aria-label={t("ui.Dialogs.DigestDialog.filter_target_chats_ff2b27b")} /></label>
          <div className="digest-target-list" role="listbox" aria-label={t("ui.Dialogs.DigestDialog.digest_target_chat_e4c5827")}>
            {targetSections.map(section => <section key={section.id}><h3>{section.title}</h3>{section.sessions.map(session => <button type="button" role="option" aria-selected={resolvedTarget === session.id} className={resolvedTarget === session.id ? 'selected' : ''} key={session.id} onClick={() => setTarget(session.id)}><BackendMark backend={session.backend} size={17} /><span><strong>{session.title}</strong><small>{runtimeLabel(session, useAppStore.getState().runtimeCatalog)}</small></span>{resolvedTarget === session.id && <Check size={15} />}</button>)}</section>)}
            {!targetSections.length && <p>{t("ui.Dialogs.DigestDialog.no_matching_active_chats_4b0e386")}</p>}
          </div>
        </section>

        <section className="digest-builder">
          <fieldset className="digest-detail"><legend>{t("ui.Dialogs.DigestDialog.detail_fb5f27d")}</legend><div className="segmented">{[
            ['short', t("ui.Dialogs.DigestDialog.short_f5d61ea")], ['normal', t("ui.Dialogs.DigestDialog.normal_a7248ee")], ['deep', t("ui.Dialogs.DigestDialog.deep_c54e362")]
          ].map(([value, label]) => <button type="button" className={detail === value ? 'active' : ''} key={value} onClick={() => { setDetail(value); setPreview(''); setStatus('') }}>{label}</button>)}</div></fieldset>
          <label><span>{t("ui.Dialogs.DigestDialog.prompt_for_target_agent_2a56d9c")}</span><textarea value={prompt} onChange={event => { setPrompt(event.target.value); if (preview) setStatus('Prompt changed · refresh preview before sending') }} rows={5} placeholder={t("ui.Dialogs.DigestDialog.what_should_the_target_agent_focus_on_1deceef")} /></label>
          <section className={`digest-preview ${preview ? 'has-content' : ''}`}>
            <header><span><FileText size={14} /><strong>{t("ui.Dialogs.DigestDialog.preview_324b134")}</strong></span>{preview && <small>{t('ui.digest.characters', { count: preview.length.toLocaleString(getLocale()) })}</small>}</header>
            {preview ? <pre>{preview}</pre> : <div className="digest-preview-empty"><Sparkles size={22} /><strong>{t("ui.Dialogs.DigestDialog.no_preview_yet_67e6061")}</strong><span>{t("ui.Dialogs.DigestDialog.preview_runs_the_llm_without_sending_the_h_067f0e5")}</span></div>}
          </section>
        </section>
      </div>

      <footer className="digest-footer">
        <div className={`digest-status ${status && !busy && !preview ? 'error' : ''}`}>{busy && <LoaderCircle className="spin" size={14} />}<span>{status || t("ui.Dialogs.DigestDialog.ready_5fa7aac")}</span></div>
        <span className="dialog-spacer" />
        <button type="button" className="quiet-button" onClick={() => useAppStore.getState().setModal('digest', false)}>{t("ui.Dialogs.DigestDialog.cancel_19766ed")}</button>
        <button type="button" className="quiet-button" disabled={busy || !sourceId || !resolvedTarget} onClick={() => void previewDigest()}>{phase === 'preview' && <LoaderCircle className="spin" size={14} />}{" "}{t("ui.Dialogs.DigestDialog.preview_324b134")}</button>
        <button className="primary-button" disabled={!sourceId || !resolvedTarget || busy}>{phase === 'send' && <LoaderCircle className="spin" size={14} />}{" "}{t("ui.Dialogs.DigestDialog.send_to_chat_6798b9b")}</button>
      </footer>
    </form>
  </DialogShell>
}

function scheduledJobChatReferencesAvailable(health: Health | null | undefined): boolean {
  const capability = health?.capabilities?.scheduled_jobs
  return capability?.available === true
    && Number(capability.version ?? 1) >= 3
    && capability.features?.chat_references === true
}

function scheduledJobChatReferenceActionAvailable(
  health: Health | null | undefined,
  action: ChatReferenceAction
): boolean {
  if (action !== 'route' || !scheduledJobChatReferencesAvailable(health)) return false
  const capability = health?.capabilities?.scheduled_jobs
  return routeHintMentionsAvailable(health)
    && Number(capability?.version ?? 1) >= 5
    && capability?.features?.route_hint_mentions === true
}

function scheduledJobMentionActionsAvailable(health: Health | null | undefined): boolean {
  return scheduledJobChatReferenceActionAvailable(health, 'route')
}

const MAX_SCHEDULED_CHAT_REFERENCES = 16
const MAX_SCHEDULED_CHAT_REFERENCES_MESSAGE = 'Maximum 16 chats can be selected for a scheduled job.'

function sameServerScheduledChatReferences(
  text: string,
  references: readonly ChatReference[],
  sourceSessionId: string
): ChatReference[] {
  return validChatReferences(text, references, sourceSessionId)
    .filter(reference => reference.target_kind === undefined)
    // A scheduled job owns an independent exact route grant. Never carry the
    // ordinary composer's durable source-chat grant intent into job storage.
    .map(reference => {
      const scheduledReference = { ...reference }
      delete scheduledReference.grant_intent
      return scheduledReference
    })
    .slice(0, MAX_SCHEDULED_CHAT_REFERENCES)
}

function canonicalScheduledReferences(
  text: string,
  chatReferences: readonly ChatReference[],
  teamReferences: readonly TeamReference[],
  sourceSessionId: string
): { text: string; chatReferences: ChatReference[]; teamReferences: TeamReference[] } {
  const valid = validComposerReferences(
    text,
    sameServerScheduledChatReferences(text, chatReferences, sourceSessionId),
    teamReferences,
    (value, candidates) => validChatReferences(value, candidates, sourceSessionId)
  )
  const canonical = canonicalizeLocalRouteHints(text, valid.chatReferences, sourceSessionId)
  const shiftedTeamReferences = reconcileTeamReferences(text, canonical.text, valid.teamReferences)
  const final = validComposerReferences(
    canonical.text,
    canonical.references,
    shiftedTeamReferences,
    (value, candidates) => sameServerScheduledChatReferences(value, candidates, sourceSessionId)
  )
  return {
    text: canonical.text,
    chatReferences: final.chatReferences,
    teamReferences: final.teamReferences
  }
}

function JobPromptEditor({
  sourceSession,
  health,
  sessions,
  folderOrder,
  chatSupported,
  teamSupported,
  value,
  chatReferences,
  teamReferences,
  onChange,
  onPaletteOpenChange
}: {
  sourceSession: Session
  health: Health | null | undefined
  sessions: Session[]
  folderOrder: string[]
  chatSupported: boolean
  teamSupported: boolean
  value: string
  chatReferences: ChatReference[]
  teamReferences: TeamReference[]
  onChange: (value: string, chatReferences: ChatReference[], teamReferences: TeamReference[]) => void
  onPaletteOpenChange: (open: boolean) => void
}) {
  useLocale()
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const serverIdentity = useAppStore(state => state.profiles.find(profile => profile.id === state.activeProfileId)?.serverIdentity ?? null)
  const editorRef = useRef<HTMLDivElement | null>(null)
  const textareaRef = useRef<HTMLTextAreaElement | null>(null)
  const mirrorRef = useRef<HTMLDivElement | null>(null)
  const [mention, setMention] = useState<ChatMentionTrigger | null>(null)
  const [selectedIndex, setSelectedIndex] = useState(0)
  const [teamMention, setTeamMention] = useState<TeamMentionTrigger | null>(null)
  const [teamMentionCandidates, setTeamMentionCandidates] = useState<TeamMentionCandidate[]>([])
  const [teamMentionIndex, setTeamMentionIndex] = useState(0)
  const selectedSameServerCount = chatReferences.filter(reference => reference.target_kind === undefined).length
  const maximumChatsSelected = selectedSameServerCount >= MAX_SCHEDULED_CHAT_REFERENCES
  const supportedBackends = supportedCrossChatTargetBackends(health)
  const routeHintsSupported = chatSupported && scheduledJobChatReferenceActionAvailable(health, 'route')
  const candidates = useMemo(() => {
    if (!mention || !chatSupported) return []
    const active = orderedActiveSessions(sessions, folderOrder).filter(candidate => (
      candidate.id !== sourceSession.id
      && !candidate.archived
      && supportedBackends.includes(candidate.backend)
    ))
    return rankSessionsForSearch(active, mention.query, new Set())
  }, [chatSupported, folderOrder, mention, sessions, sourceSession.id, supportedBackends])

  useEffect(() => {
    setSelectedIndex(index => Math.max(0, Math.min(index, Math.max(0, candidates.length - 1))))
  }, [candidates.length])

  useEffect(() => () => onPaletteOpenChange(false), [onPaletteOpenChange])

  useEffect(() => {
    if (!mention && !teamMention) return
    const closeOnOutsidePointer = (event: PointerEvent) => {
      const target = event.target
      if (target instanceof Node && editorRef.current?.contains(target)) return
      setMention(null)
      setTeamMention(null)
      setTeamMentionCandidates([])
      onPaletteOpenChange(false)
    }
    document.addEventListener('pointerdown', closeOnOutsidePointer, true)
    return () => document.removeEventListener('pointerdown', closeOnOutsidePointer, true)
  }, [mention, onPaletteOpenChange, teamMention])

  useLayoutEffect(() => {
    syncJobPromptEditorScroll(textareaRef.current, mirrorRef.current)
  }, [chatReferences, teamReferences, value])

  const closeMentions = () => {
    setMention(null)
    setTeamMention(null)
    setTeamMentionCandidates([])
    onPaletteOpenChange(false)
  }
  const openMentionAt = (
    text: string,
    caret: number,
    currentChatReferences: ChatReference[],
    currentTeamReferences: TeamReference[]
  ) => {
    // @@ is a distinct authority namespace and must win before the @Chat parser.
    const nextTeamMention = teamSupported
      ? teamMentionTrigger(text, caret, currentChatReferences, currentTeamReferences)
      : null
    const nextMention = nextTeamMention || !routeHintsSupported
      ? null
      : chatMentionTrigger(text, caret, currentChatReferences)
    setTeamMention(nextTeamMention)
    setTeamMentionCandidates([])
    setTeamMentionIndex(0)
    setMention(nextMention)
    onPaletteOpenChange(Boolean(nextTeamMention || nextMention))
    setSelectedIndex(0)
  }

  const updateText = (nextValue: string, caret: number) => {
    const nextReferences = validComposerReferences(
      nextValue,
      reconcileChatReferences(value, nextValue, chatReferences),
      reconcileTeamReferences(value, nextValue, teamReferences),
      (text, references) => validChatReferences(text, references, sourceSession.id)
    )
    onChange(nextValue, nextReferences.chatReferences, nextReferences.teamReferences)
    openMentionAt(nextValue, caret, nextReferences.chatReferences, nextReferences.teamReferences)
  }
  const chooseTarget = (target: Session) => {
    if (!mention || !routeHintsSupported) return
    const action: ChatReferenceAction = 'route'
    if (!scheduledJobChatReferenceActionAvailable(health, action)) {
      useAppStore.getState().setError('Update AgentsServer to use @Chat route hints in scheduled jobs.')
      closeMentions()
      return
    }
    if (chatReferences.some(reference => reference.session_id === target.id && reference.action === action)) {
      useAppStore.getState().setError(`A route hint for ${target.title} is already selected.`)
      closeMentions()
      return
    }
    if (maximumChatsSelected) {
      useAppStore.getState().setError(MAX_SCHEDULED_CHAT_REFERENCES_MESSAGE)
      return
    }
    let inserted: ReturnType<typeof insertChatReference>
    try {
      inserted = insertChatReference(value, mention, target, action)
    } catch (error) {
      useAppStore.getState().setError(error instanceof Error ? error.message : String(error))
      closeMentions()
      return
    }
    const nextReferences = validComposerReferences(
      inserted.text,
      [...reconcileChatReferences(value, inserted.text, chatReferences), inserted.reference],
      reconcileTeamReferences(value, inserted.text, teamReferences),
      (text, references) => validChatReferences(text, references, sourceSession.id)
    )
    onChange(inserted.text, nextReferences.chatReferences, nextReferences.teamReferences)
    closeMentions()
    setSelectedIndex(0)
    window.requestAnimationFrame(() => {
      textareaRef.current?.focus()
      textareaRef.current?.setSelectionRange(inserted.caret, inserted.caret)
    })
  }
  const chooseTeamTarget = (candidate: TeamMentionCandidate) => {
    if (!teamMention || !teamSupported) return
    const duplicate = teamReferences.some(reference => (
      reference.kind === candidate.target.kind
      && (candidate.target.kind !== 'recipient'
        || (reference.kind === 'recipient' && reference.recipient_kind === candidate.target.recipient_kind))
      && reference.team_id === candidate.target.team_id
      && reference.target_id === candidate.target.target_id
    ))
    if (duplicate) {
      useAppStore.getState().setError(`${candidate.label} is already selected.`)
      closeMentions()
      return
    }
    try {
      const inserted = insertTeamReference(value, teamMention, candidate.target)
      const nextReferences = validComposerReferences(
        inserted.text,
        reconcileChatReferences(value, inserted.text, chatReferences),
        [...reconcileTeamReferences(value, inserted.text, teamReferences), inserted.reference],
        (text, references) => validChatReferences(text, references, sourceSession.id)
      )
      onChange(inserted.text, nextReferences.chatReferences, nextReferences.teamReferences)
      closeMentions()
      window.requestAnimationFrame(() => {
        textareaRef.current?.focus()
        textareaRef.current?.setSelectionRange(inserted.caret, inserted.caret)
      })
    } catch (error) {
      useAppStore.getState().setError(error instanceof Error ? error.message : String(error))
      closeMentions()
    }
  }
  const handleKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (isImeComposingKeyEvent(event)) return
    const atomicEdit = atomicReferenceKeyAction(
      event,
      value,
      orderedComposerReferenceSpans(chatReferences, teamReferences),
      event.currentTarget.selectionStart ?? 0,
      event.currentTarget.selectionEnd ?? 0
    )
    if (atomicEdit) {
      event.preventDefault()
      if ('text' in atomicEdit) {
        updateText(atomicEdit.text, atomicEdit.caret)
        window.requestAnimationFrame(() => textareaRef.current?.setSelectionRange(atomicEdit.caret, atomicEdit.caret))
      } else {
        event.currentTarget.setSelectionRange(atomicEdit.caret, atomicEdit.caret)
      }
      return
    }
    if (teamMention) {
      if (event.key === 'Escape') {
        event.preventDefault()
        event.stopPropagation()
        closeMentions()
        return
      }
      if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
        event.preventDefault()
        const direction = event.key === 'ArrowDown' ? 1 : -1
        if (teamMentionCandidates.length) setTeamMentionIndex(index => (
          index + direction + teamMentionCandidates.length
        ) % teamMentionCandidates.length)
        return
      }
      if (event.key === 'Enter' || event.key === 'Tab') {
        event.preventDefault()
        const candidate = teamMentionCandidates[teamMentionIndex]
        if (candidate) chooseTeamTarget(candidate)
        return
      }
    }
    if (!mention) return
    if (event.key === 'Escape') {
      event.preventDefault()
      event.stopPropagation()
      closeMentions()
      return
    }
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault()
      const direction = event.key === 'ArrowDown' ? 1 : -1
      setSelectedIndex(index => candidates.length ? (index + direction + candidates.length) % candidates.length : 0)
      return
    }
    if (event.key === 'Tab' && maximumChatsSelected) return
    if ((event.key === 'Enter' || event.key === 'Tab') && candidates[selectedIndex]) {
      event.preventDefault()
      chooseTarget(candidates[selectedIndex])
    }
  }
  const referenceSupported = (reference: ChatReference) => {
    const target = sessions.find(candidate => candidate.id === reference.session_id)
    return Boolean(
      routeHintsSupported
      && currentRouteHintReference(value, reference)
      && target
      && !target.archived
      && supportedBackends.includes(target.backend)
    )
  }

  return <div ref={editorRef} className="job-prompt-editor">
    <label><span>Prompt</span><div className="job-reference-editor">
      <JobPromptMirror
        ref={mirrorRef}
        text={value}
        chatReferences={chatReferences}
        teamReferences={teamReferences}
        referenceSupported={referenceSupported}
        teamReferencesSupported={teamSupported}
      />
      <textarea
        ref={textareaRef}
        aria-label="Prompt"
        rows={10}
        value={value}
        onChange={event => updateText(event.target.value, event.target.selectionStart ?? event.target.value.length)}
        onKeyDown={handleKeyDown}
        onFocus={event => openMentionAt(value, event.currentTarget.selectionStart ?? value.length, chatReferences, teamReferences)}
        onClick={event => {
          const rawCaret = event.currentTarget.selectionStart ?? value.length
          const caret = event.currentTarget.selectionStart === event.currentTarget.selectionEnd
            ? atomicComposerReferenceCaret(rawCaret, orderedComposerReferenceSpans(chatReferences, teamReferences))
            : rawCaret
          if (caret !== rawCaret) event.currentTarget.setSelectionRange(caret, caret)
          openMentionAt(value, caret, chatReferences, teamReferences)
        }}
        onBlur={closeMentions}
        onScroll={event => syncJobPromptEditorScroll(event.currentTarget, mirrorRef.current)}
        aria-autocomplete="list"
        aria-expanded={Boolean(teamMention || mention)}
        aria-controls={teamMention ? 'job-team-mention-palette' : mention ? 'job-chat-mention-palette' : undefined}
        aria-activedescendant={teamMention && teamMentionCandidates[teamMentionIndex]
          ? `job-team-mention-palette-${teamMentionCandidates[teamMentionIndex].id}`
          : mention && candidates[selectedIndex]
            ? `job-chat-target-${selectedIndex}`
            : undefined}
        required
      />
    </div></label>
    {teamMention && <TeamMentionPalette
      id="job-team-mention-palette"
      sourceSessionId={sourceSession.id}
      mention={teamMention}
      selectedIndex={teamMentionIndex}
      supported={teamSupported}
      profileId={activeProfileId}
      profileGeneration={profileGeneration}
      serverIdentity={serverIdentity}
      onCandidates={setTeamMentionCandidates}
      onHighlight={setTeamMentionIndex}
      onSelect={chooseTeamTarget}
    />}
    {mention && <div id="job-chat-mention-palette" className="chat-mention-palette job-chat-mention-palette" role="listbox" aria-label={t("ui.Dialogs.JobPromptEditor.scheduled_job_chats_6d03bc7")}>
      {maximumChatsSelected && <div className="chat-mention-empty" role="status"><span><strong>{t("ui.Dialogs.JobPromptEditor.maximum_16_chats_daacd7c")}</strong><small>{t("ui.Dialogs.JobPromptEditor.remove_a_scheduled_target_before_selecting_c81f62b")}</small></span></div>}
      {candidates.length
        ? candidates.map((candidate, index) => <button
          id={`job-chat-target-${index}`}
          key={candidate.id}
          type="button"
          role="option"
          aria-selected={index === selectedIndex}
          disabled={maximumChatsSelected}
          className={index === selectedIndex ? 'selected' : ''}
          onMouseDown={event => event.preventDefault()}
          onMouseEnter={() => setSelectedIndex(index)}
          onClick={() => chooseTarget(candidate)}
        ><BackendMark backend={candidate.backend} size={15} /><span><strong>{candidate.title}</strong><small>{candidate.folder || 'General'} · {backendLabel(candidate.backend)}</small></span><code>{candidate.id.slice(-8)}</code></button>)
        : <div className="chat-mention-empty"><span><strong>{t("ui.Dialogs.JobPromptEditor.no_matching_chats_27e7713")}</strong><small>{t("ui.Dialogs.JobPromptEditor.try_a_title_folder_or_session_id_50d6f13")}</small></span></div>}
    </div>}
    <small className="job-chat-target-hint">
      {routeHintsSupported
        ? t("ui.Dialogs.JobPromptEditor.chat_gives_the_scheduled_agent_that_route__1146d61")
        : health ? t("ui.Dialogs.JobPromptEditor.update_agentsserver_to_add_scheduled_chat__01e862a") : t('serverConnection.availableOnceConnected')}
      {' '}
      {teamSupported
        ? t('teamNetwork.reference.scheduledHint')
        : TEAM_NETWORK_UI_ENABLED && health && t('teamNetwork.reference.updateScheduled')}
    </small>
  </div>
}

const JobPromptMirror = forwardRef<HTMLDivElement, {
  text: string
  chatReferences: readonly ChatReference[]
  teamReferences: readonly TeamReference[]
  referenceSupported: (reference: ChatReference) => boolean
  teamReferencesSupported: boolean
}>(function JobPromptMirror({ text, chatReferences, teamReferences, referenceSupported, teamReferencesSupported }, ref) {
  useLocale()
  const valid = validComposerReferences(
    text,
    chatReferences,
    teamReferences,
    (value, references) => validChatReferences(value, references)
  )
  const entries = [
    ...valid.chatReferences.map(reference => ({ kind: 'chat' as const, reference })),
    ...valid.teamReferences.map(reference => ({ kind: 'team' as const, reference }))
  ].sort((left, right) => left.reference.source_text_start - right.reference.source_text_start)
  const content: ReactNode[] = []
  let offset = 0
  for (const entry of entries) {
    const { reference } = entry
    if (reference.source_text_start > offset) content.push(text.slice(offset, reference.source_text_start))
    content.push(<span
      key={entry.kind === 'chat'
        ? `chat:${entry.reference.session_id}:${reference.source_text_start}:${entry.reference.action}`
        : `team:${entry.reference.team_id}:${entry.reference.target_id}:${reference.source_text_start}`}
      className={entry.kind === 'chat'
        ? `composer-inline-reference action-${entry.reference.action}${referenceSupported(entry.reference) ? '' : ' unsupported'}`
        : `composer-inline-reference action-route team-reference${teamReferencesSupported ? '' : ' unsupported'}`}
      data-team-reference-kind={entry.kind === 'team' ? entry.reference.kind : undefined}
      title={entry.kind === 'chat'
        ? `${chatReferenceDisplayText(text, entry.reference)} · ${entry.reference.action === 'route' ? 'Route hint' : 'Legacy reference'}`
        : `${teamReferenceText(entry.reference)} · ${scheduledTeamReferenceLabel(entry.reference)}`}
    >{text.slice(reference.source_text_start, reference.source_text_end)}</span>)
    offset = reference.source_text_end
  }
  if (offset < text.length) content.push(text.slice(offset))
  return <div ref={ref} className="job-reference-editor-mirror" aria-hidden="true">{content}</div>
})

function scheduledTeamReferenceLabel(reference: TeamReference): string {
  if (reference.kind === 'skill') return t('teamNetwork.reference.skill')
  if (reference.recipient_kind === 'all') return t('teamNetwork.bulletin')
  if (reference.recipient_kind === 'all_servers') return t('teamNetwork.reference.allInboxes')
  return t(reference.recipient_kind === 'server' ? 'teamNetwork.reference.server' : 'teamNetwork.reference.member')
}

function syncJobPromptEditorScroll(textarea: HTMLTextAreaElement | null, mirror: HTMLDivElement | null): void {
  if (!textarea || !mirror) return
  mirror.scrollTop = textarea.scrollTop
  mirror.scrollLeft = textarea.scrollLeft
}

type JobStartMode = 'keep' | 'immediate' | 'interval' | 'time'

export function JobDialog() {
  useLocale()
  const open = useAppStore(state => state.modals.job)
  const session = useAppStore(state => state.sessions.find(candidate => candidate.id === state.selectedSessionId) ?? null)
  const sessions = useAppStore(state => state.sessions)
  const folderOrder = useAppStore(state => state.folderOrder)
  const health = useAppStore(state => state.health)
  const catalog = useAppStore(state => state.runtimeCatalog)
  const supportedContextModes = useAppStore(state => state.health?.capabilities?.scheduled_jobs?.context_modes)
  const [editing, setEditing] = useState<Job | null>(null)
  const [title, setTitle] = useState('')
  const [prompt, setPrompt] = useState('')
  const [chatReferences, setChatReferences] = useState<ChatReference[]>([])
  const [teamReferences, setTeamReferences] = useState<TeamReference[]>([])
  const [interval, setIntervalValue] = useState(3600)
  const [scheduleKind, setScheduleKind] = useState<JobScheduleKind>('interval')
  const [cronExpression, setCronExpression] = useState('0 * * * *')
  const [rrule, setRRule] = useState('FREQ=DAILY;BYHOUR=9;BYMINUTE=0;BYSECOND=0')
  const [timezone, setTimezone] = useState(() => Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC')
  const [startMode, setStartMode] = useState<JobStartMode>('interval')
  const [firstRun, setFirstRun] = useState('')
  const [loop, setLoop] = useState(true)
  const [maxRuns, setMaxRuns] = useState(1)
  const [enabled, setEnabled] = useState(true)
  const [contextMode, setContextMode] = useState<JobContextMode>('chat')
  const [archiveSuccessfulRuns, setArchiveSuccessfulRuns] = useState(false)
  const [backend, setBackend] = useState<Backend>('codex')
  const [promptPaletteOpen, setPromptPaletteOpen] = useState(false)
  const [saving, setSaving] = useState(false)
  const timezones = useMemo(supportedTimezones, [])
  const wasOpenRef = useRef(false)
  useEffect(() => {
    if (open && !wasOpenRef.current) trackEvent('job_schedule_opened')
    wasOpenRef.current = open
  }, [open])
  const supportsIndependentRuns = supportedContextModes?.includes('standalone') === true || editing?.context_mode === 'standalone'
  const scheduledJobFeatures = health?.capabilities?.scheduled_jobs?.features
  const archiveSuccessfulRunsAvailable = scheduledJobFeatures?.archive_successful_runs === true
  const independentHelpKey = scheduledJobFeatures?.standalone_runs_open_new_chat === true ? 'ui.job.independentEveryRunNewChatHelp'
    : scheduledJobFeatures?.standalone_runs_open_new_chat_when_busy === true ? 'ui.job.independentNewChatHelp'
      : 'ui.job.independentHelp'
  const preservesChatReferences = scheduledJobChatReferencesAvailable(health)
    || Boolean(editing?.chat_references?.length)
    || chatReferences.length > 0
  const preservesTeamReferences = teamMessagesAvailable(health)
    || Boolean(editing?.team_references?.length)
    || teamReferences.length > 0
  const availableBackends = selectableChatBackends(health, catalog)
  const cursorUnavailableReason = cursorBackendUnavailableReason(health, catalog)
  const selectableBackends: Backend[] = contextMode === 'standalone'
    ? availableBackends.includes(backend) ? availableBackends : [...availableBackends, backend]
    : [session?.backend ?? backend]
  useEffect(() => {
    const edit = (event: Event) => { const job = (event as CustomEvent<Job>).detail; setEditing(job); fill(job); useAppStore.getState().setModal('job', true) }
    window.addEventListener('agentsdock:edit-job', edit)
    return () => window.removeEventListener('agentsdock:edit-job', edit)
  }, [])
  useEffect(() => {
    if (!open || editing) return
    setTitle('')
    const state = useAppStore.getState()
    const draft = session ? state.drafts[session.id] ?? '' : ''
    const initial = session
      ? canonicalScheduledReferences(
        draft,
        scheduledJobChatReferencesAvailable(state.health) ? state.chatReferencesBySession[session.id] ?? [] : [],
        teamMessagesAvailable(state.health) ? state.teamReferencesBySession[session.id] ?? [] : [],
        session.id
      )
      : { text: draft, chatReferences: [], teamReferences: [] }
    setPrompt(initial.text)
    setChatReferences(initial.chatReferences)
    setTeamReferences(initial.teamReferences)
    setIntervalValue(3600)
    setScheduleKind('interval')
    setCronExpression('0 * * * *')
    setRRule('FREQ=DAILY;BYHOUR=9;BYMINUTE=0;BYSECOND=0')
    setTimezone(Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC')
    setStartMode('interval')
    setFirstRun('')
    setLoop(true)
    setMaxRuns(1)
    setEnabled(true)
    setContextMode('chat')
    setArchiveSuccessfulRuns(false)
    setBackend(session?.backend ?? 'codex')
  }, [open, editing, session?.id])
  const fill = (job: Job) => {
    const parentBackend = useAppStore.getState().sessions.find(candidate => candidate.id === job.session_id)?.backend ?? 'codex'
    setTitle(job.title)
    const initial = canonicalScheduledReferences(
      job.prompt,
      parseStoredChatReferences(job.chat_references, job.prompt, job.session_id),
      parseStoredTeamReferences(job.team_references, job.prompt),
      job.session_id
    )
    setPrompt(initial.text)
    setChatReferences(initial.chatReferences)
    setTeamReferences(initial.teamReferences)
    setIntervalValue(job.interval_seconds || 3600)
    setScheduleKind(effectiveScheduleKind(job))
    setCronExpression(job.cron_expression || '0 * * * *')
    setRRule(job.rrule || 'FREQ=DAILY;BYHOUR=9;BYMINUTE=0;BYSECOND=0')
    setTimezone(job.timezone || Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC')
    const kind = effectiveScheduleKind(job)
    setFirstRun(formatScheduleWallTime(job.next_run_at_iso || job.next_run_at, kind, job.timezone))
    setStartMode('keep')
    setLoop(jobLoopsForever(job))
    setMaxRuns(job.max_runs || 1)
    setEnabled(job.enabled !== false)
    const jobContextMode = job.context_mode ?? 'chat'
    setContextMode(jobContextMode)
    setArchiveSuccessfulRuns(job.archive_successful_runs === true)
    setBackend(jobContextMode === 'standalone' ? (job.backend || parentBackend) : parentBackend)
  }
  const selectStartMode = (value: JobStartMode) => {
    setStartMode(value)
    if (value === 'time' && !parseScheduleWallTime(firstRun, scheduleKind)) {
      const defaultRun = new Date(Date.now() + 5 * 60 * 1000)
      defaultRun.setSeconds(0, 0)
      setFirstRun(formatScheduleWallTime(defaultRun.toISOString(), scheduleKind, timezone))
    }
    if (value !== 'keep') setEnabled(true)
  }
  const selectContextMode = (value: JobContextMode) => {
    setContextMode(value)
    if (value === 'chat' && session) setBackend(session.backend)
  }
  const close = () => { setPromptPaletteOpen(false); setEditing(null); useAppStore.getState().setModal('job', false) }
  const scheduleError = validateJobSchedule(scheduleKind, { intervalSeconds: interval, cronExpression, rrule, timezone })
  const nextRunError = startMode === 'time' && !parseScheduleWallTime(firstRun, scheduleKind)
    ? 'Choose a valid date and time.'
    : editing && startMode !== 'keep' && !enabled
      ? 'Enable the job to change its next run.'
      : !editing && (startMode === 'time' || startMode === 'immediate') && !enabled
        ? 'Enable the job to use an exact first run time.'
        : null
  const selectedBackend = contextMode === 'chat' ? session?.backend ?? backend : backend
  const runtimeError = runtimeSelectionError(
    health,
    catalog,
    selectedBackend,
    selectedBackend === session?.backend ? session?.model : null,
    selectedBackend === session?.backend ? session?.codex_provider : undefined, session?.codex_provider_catalog
  )
  const submit = async (event: FormEvent) => {
    event.preventDefault(); if (!session || scheduleError || nextRunError) return; setSaving(true)
    const cleanInterval = Math.max(10, Number.isFinite(interval) ? interval : 3600)
    const nextInterval = scheduleKind === 'interval' ? cleanInterval : null
    const nextCron = scheduleKind === 'cron' ? cronExpression.trim() : null
    const nextRRule = scheduleKind === 'rrule' ? rrule.trim() : null
    const nextTimezone = scheduleKind === 'interval' ? null : timezone.trim()
    const nextArchiveSuccessfulRuns = contextMode === 'standalone' && archiveSuccessfulRuns
    const scheduledTime = startMode === 'immediate' ? new Date().toISOString() : startMode === 'time' ? parseScheduleWallTime(firstRun, scheduleKind) : null
    const currentState = useAppStore.getState()
    const currentSession = currentState.sessions.find(candidate => candidate.id === session.id)
    if (!currentSession) {
      currentState.setError('The chat for this scheduled job is no longer available.')
      setSaving(false)
      return
    }
    const selectedBackend = contextMode === 'chat' ? currentSession.backend : backend
    const currentRuntimeError = runtimeSelectionError(
      currentState.health,
      currentState.runtimeCatalog,
      selectedBackend,
      selectedBackend === currentSession.backend ? currentSession.model : null,
      selectedBackend === currentSession.backend ? currentSession.codex_provider : undefined, currentSession.codex_provider_catalog
    )
    if (enabled && currentRuntimeError) {
      currentState.setError(currentRuntimeError)
      setSaving(false)
      return
    }
    const leadingWhitespace = prompt.length - prompt.trimStart().length
    const cleanPrompt = prompt.trim()
    const sameServerChatReferences = chatReferences.filter(reference => reference.target_kind === undefined)
    if (selectedBackend === 'opencode' && sameServerChatReferences.length) {
      currentState.setError(t('opencode.crossChatUnavailable'))
      setSaving(false)
      return
    }
    if (preservesChatReferences && sameServerChatReferences.length > MAX_SCHEDULED_CHAT_REFERENCES) {
      useAppStore.getState().setError(MAX_SCHEDULED_CHAT_REFERENCES_MESSAGE)
      setSaving(false)
      return
    }
    if (sameServerChatReferences.length > 0 && !scheduledJobChatReferenceActionAvailable(currentState.health, 'route')) {
      useAppStore.getState().setError('Update AgentsServer before saving scheduled @Chat route hints.')
      setSaving(false)
      return
    }
    if (teamReferences.length > 0 && !teamMessagesAvailable(currentState.health)) {
      useAppStore.getState().setError('Update AgentsServer before saving scheduled @@ Team Network hints.')
      setSaving(false)
      return
    }
    const invalidRouteHint = sameServerChatReferences.find(reference => !currentRouteHintReference(prompt, reference))
    if (invalidRouteHint) {
      useAppStore.getState().setError('Scheduled jobs accept only current @Chat route hints. Remove the legacy reference and select @Chat again.')
      setSaving(false)
      return
    }
    const shiftedChatReferences = sameServerChatReferences.map(reference => ({
      ...reference,
      source_text_start: reference.source_text_start - leadingWhitespace,
      source_text_end: reference.source_text_end - leadingWhitespace
    }))
    const shiftedTeamReferences = teamReferences.map(reference => ({
      ...reference,
      source_text_start: reference.source_text_start - leadingWhitespace,
      source_text_end: reference.source_text_end - leadingWhitespace
    }))
    const normalizedReferences = validComposerReferences(
      cleanPrompt,
      preservesChatReferences
        ? sameServerScheduledChatReferences(cleanPrompt, shiftedChatReferences, session.id)
        : [],
      preservesTeamReferences
        ? validTeamReferences(cleanPrompt, shiftedTeamReferences)
        : [],
      (value, references) => sameServerScheduledChatReferences(value, references, session.id)
    )
    const normalizedChatReferences = normalizedReferences.chatReferences
    const normalizedTeamReferences = normalizedReferences.teamReferences
    if (preservesChatReferences && normalizedChatReferences.length !== sameServerChatReferences.length) {
      useAppStore.getState().setError('A scheduled @Chat route hint was edited. Remove it and select the chat again.')
      setSaving(false)
      return
    }
    if (preservesTeamReferences && normalizedTeamReferences.length !== teamReferences.length) {
      useAppStore.getState().setError('A scheduled @@ Team Network hint was edited. Remove it and select the recipient or skill again.')
      setSaving(false)
      return
    }
    try {
      if (editing) {
        const patch: UpdateJobInput = {}
        if (title.trim() !== editing.title) patch.title = title.trim()
        const promptChanged = cleanPrompt !== editing.prompt
        if (promptChanged) patch.prompt = cleanPrompt
        if (preservesChatReferences) {
          const previousReferences = parseStoredChatReferences(editing.chat_references, editing.prompt, editing.session_id)
          if (promptChanged || JSON.stringify(normalizedChatReferences) !== JSON.stringify(previousReferences)) {
            patch.chat_references = normalizedChatReferences
          }
        }
        if (preservesTeamReferences) {
          const previousReferences = parseStoredTeamReferences(editing.team_references, editing.prompt)
          if (promptChanged || JSON.stringify(normalizedTeamReferences) !== JSON.stringify(previousReferences)) {
            patch.team_references = normalizedTeamReferences
          }
        }
        const scheduleKindChanged = scheduleKind !== effectiveScheduleKind(editing)
        if (scheduleKindChanged) patch.schedule_kind = scheduleKind
        if (nextInterval !== editing.interval_seconds) patch.interval_seconds = nextInterval
        if (nextCron !== (editing.cron_expression ?? null)) patch.cron_expression = nextCron
        if (nextRRule !== (editing.rrule ?? null)) patch.rrule = nextRRule
        const currentTimezone = effectiveScheduleKind(editing) === 'interval' ? null : (editing.timezone ?? null)
        if (nextTimezone !== currentTimezone) patch.timezone = nextTimezone
        if (scheduleKind === 'interval' && (scheduleKindChanged || loop !== Boolean(editing.loop))) patch.loop = loop
        if ((loop ? null : Math.max(1, maxRuns)) !== (editing.max_runs ?? null)) patch.max_runs = loop ? null : Math.max(1, maxRuns)
        if (enabled !== (editing.enabled !== false)) patch.enabled = enabled
        if (supportsIndependentRuns && contextMode !== (editing.context_mode ?? 'chat')) patch.context_mode = contextMode
        if (archiveSuccessfulRunsAvailable && nextArchiveSuccessfulRuns !== (editing.archive_successful_runs === true)) patch.archive_successful_runs = nextArchiveSuccessfulRuns
        if (selectedBackend !== (editing.backend || session.backend)) patch.backend = selectedBackend
        if (startMode === 'immediate' || startMode === 'time') patch.next_run_at = scheduledTime
        else if (startMode === 'interval' && scheduleKind === 'interval') patch.next_run_at = new Date(Date.now() + cleanInterval * 1000).toISOString()
        else if (startMode === 'interval') {
          // Omitted means preserve the current occurrence; explicit null means
          // discard an override and recompute the next cron/RRULE match.
          patch.next_run_at = null
          // Older calendar-capable servers use this as their recompute signal.
          patch.enabled = true
        }
        await window.agentsDock.jobs.update(editing.id, patch)
        if (Object.keys(patch).length > 0) trackEvent('scheduled_job_updated')
      } else {
        const input: CreateJobInput = {
          session_id: session.id, title: title.trim(), prompt: cleanPrompt, schedule_kind: scheduleKind,
          ...(preservesChatReferences ? { chat_references: normalizedChatReferences } : {}),
          ...(preservesTeamReferences ? { team_references: normalizedTeamReferences } : {}),
          interval_seconds: nextInterval, cron_expression: nextCron, rrule: nextRRule, timezone: nextTimezone,
          first_run_at: scheduledTime, loop, max_runs: loop ? null : Math.max(1, maxRuns), enabled,
          ...(supportsIndependentRuns ? { context_mode: contextMode } : {}),
          ...(archiveSuccessfulRunsAvailable ? { archive_successful_runs: nextArchiveSuccessfulRuns } : {}),
          backend: selectedBackend
        }
        await window.agentsDock.jobs.create(input)
        trackEvent('scheduled_job_created')
      }
      close()
    }
    catch (error) { useAppStore.getState().setError(message(error)) } finally { setSaving(false) }
  }
  return <DialogShell open={open} onOpenChange={value => { if (!value) close() }} onEscapeKeyDown={event => {
    if (promptPaletteOpen) event.preventDefault()
  }} title={editing ? t("ui.Dialogs.JobDialog.edit_scheduled_job_457a92b") : t("ui.Dialogs.JobDialog.schedule_a_job_53f5ca4")} description={t("ui.Dialogs.JobDialog.run_a_prompt_in_this_chat_on_your_schedule_f34b88d")}>
    <form onSubmit={submit} className="dialog-form job-form">
      <label><span>{t("ui.Dialogs.JobDialog.title_7e8cd20")}</span><input value={title} onChange={event => setTitle(event.target.value)} required /></label>
      <fieldset><legend>{t("ui.Dialogs.JobDialog.backend_2fb4019")}</legend><div className="segmented">{selectableBackends.map(value => {
        const unavailable = value === 'gemini' && Boolean(runtimeSelectionError(health, catalog, value)) || value === 'cursor' && !cursorBackendAvailable(health, catalog) || value === 'opencode' && !opencodeBackendAvailable(health, catalog)
        return <button type="button" key={value} className={backend === value ? 'active' : ''} aria-pressed={backend === value} aria-describedby={unavailable ? `job-${value}-runtime-help` : undefined} disabled={unavailable} title={unavailable ? (value === 'gemini' ? runtimeSelectionError(health, catalog, value) : value === 'opencode' ? opencodeBackendUnavailableReason(health, catalog) : cursorUnavailableReason) ?? undefined : undefined} onClick={() => setBackend(value)}><BackendMark backend={value} size={14} />{backendLabel(value, value === session?.backend ? session.codex_provider : undefined)}{unavailable ? t("ui.Dialogs.unavailable_77649d6") : ''}</button>
      })}</div>{selectableBackends.includes('cursor') && !cursorBackendAvailable(health, catalog) && cursorUnavailableReason
        ? <small id="job-cursor-runtime-help" className="runtime-option-help">{cursorUnavailableReason}</small>
        : null}{selectableBackends.includes('opencode') && !opencodeBackendAvailable(health, catalog)
          && <small id="job-opencode-runtime-help" className="runtime-option-help">{opencodeBackendUnavailableReason(health, catalog)}</small>}</fieldset>
      <fieldset className="job-context-fieldset"><legend>{t("ui.Dialogs.JobDialog.run_context_20887b3")}</legend><div className={`job-context-picker${supportsIndependentRuns ? '' : ' single'}`} role="group" aria-label={t("ui.Dialogs.JobDialog.run_context_20887b3")}>
        <button type="button" className={contextMode === 'chat' ? 'active' : ''} aria-pressed={contextMode === 'chat'} onClick={() => selectContextMode('chat')}><strong>{t("ui.Dialogs.JobDialog.continue_in_this_chat_eed3ae3")}</strong><small>{t("ui.Dialogs.JobDialog.use_this_chat_s_existing_context_and_add_e_d7db2e4")}</small></button>
        {supportsIndependentRuns && <button type="button" className={contextMode === 'standalone' ? 'active' : ''} aria-pressed={contextMode === 'standalone'} onClick={() => selectContextMode('standalone')}><strong>{t("ui.Dialogs.JobDialog.independent_runs_3d32d40")}</strong><small>{t(independentHelpKey, { backend: backendLabel(backend, backend === session?.backend ? session.codex_provider : undefined) })}</small></button>}
      </div>{!supportsIndependentRuns && <small className="job-context-unavailable">{health ? t("ui.Dialogs.JobDialog.update_agentsserver_to_add_independent_run_6138641") : t('serverConnection.availableOnceConnected')}</small>}</fieldset>
      {contextMode === 'standalone' && archiveSuccessfulRunsAvailable && <label className="checkbox-row" title={t('ui.job.archiveSuccessfulRunsHelp')}><input type="checkbox" checked={archiveSuccessfulRuns} onChange={event => setArchiveSuccessfulRuns(event.target.checked)} />{t('ui.job.archiveSuccessfulRuns')}</label>}
      {runtimeError && <small className="schedule-validation error" role="alert">{runtimeError}{enabled ? t("ui.Dialogs.JobDialog.pause_this_job_or_choose_an_available_runt_1d574aa") : ''}</small>}
      <fieldset className="schedule-builder"><legend>{t("ui.Dialogs.JobDialog.schedule_f4830a1")}</legend><div className="segmented schedule-kind">{(['interval', 'cron', 'rrule'] as JobScheduleKind[]).map(kind => <button type="button" key={kind} className={scheduleKind === kind ? 'active' : ''} aria-pressed={scheduleKind === kind} onClick={() => setScheduleKind(kind)}>{kind === 'rrule' ? 'RRULE' : kind[0].toUpperCase() + kind.slice(1)}</button>)}</div>
        {scheduleKind === 'interval' && <div className="form-row"><label><span>{t("ui.Dialogs.JobDialog.interval_6f45b00")}</span><select value={interval} onChange={event => setIntervalValue(Number(event.target.value))}><option value={60}>{t("ui.Dialogs.JobDialog.1_minute_e67b6f6")}</option><option value={300}>{t("ui.Dialogs.JobDialog.5_minutes_3170543")}</option><option value={900}>{t("ui.Dialogs.JobDialog.15_minutes_2f18bc2")}</option><option value={1800}>{t("ui.Dialogs.JobDialog.30_minutes_f01a042")}</option><option value={3600}>{t("ui.Dialogs.JobDialog.1_hour_f8b8883")}</option><option value={7200}>{t("ui.Dialogs.JobDialog.2_hours_9808e0e")}</option><option value={14400}>{t("ui.Dialogs.JobDialog.4_hours_e5bc992")}</option><option value={28800}>{t("ui.Dialogs.JobDialog.8_hours_1ee36a4")}</option><option value={43200}>{t("ui.Dialogs.JobDialog.12_hours_ff62720")}</option><option value={86400}>{t("ui.Dialogs.JobDialog.24_hours_f0514e8")}</option><option value={604800}>{t("ui.Dialogs.JobDialog.1_week_c8cc522")}</option></select></label><label><span>{t("ui.Dialogs.JobDialog.seconds_381a8e9")}</span><input aria-label={t("ui.Dialogs.JobDialog.interval_seconds_5f0f5b8")} type="number" min={10} value={interval} onChange={event => setIntervalValue(Number(event.target.value))} /></label></div>}
        {scheduleKind === 'cron' && <label><span>{t("ui.Dialogs.JobDialog.cron_expression_9e6e7de")}</span><input aria-label={t("ui.Dialogs.JobDialog.cron_expression_9e6e7de")} className="schedule-expression" value={cronExpression} onChange={event => setCronExpression(event.target.value)} placeholder="0 9 * * 1-5" spellCheck={false} /><small>{t("ui.Dialogs.JobDialog.standard_5_field_unix_cron_optional_6_7_fi_779d620")}</small></label>}
        {scheduleKind === 'rrule' && <label><span>RRULE</span><textarea aria-label="RRULE" className="schedule-expression" rows={3} value={rrule} onChange={event => setRRule(event.target.value)} placeholder="FREQ=WEEKLY;BYDAY=MO,WE,FR;BYHOUR=9;BYMINUTE=0;BYSECOND=0" spellCheck={false} /><small>{t("ui.Dialogs.JobDialog.rfc_5545_recurrence_rule_rrule_prefix_is_o_6af4e55")}</small></label>}
        {scheduleKind !== 'interval' && <label><span>{t("ui.Dialogs.JobDialog.timezone_4ceca1d")}</span><input aria-label={t("ui.Dialogs.JobDialog.timezone_4ceca1d")} list="job-timezones" value={timezone} onChange={event => setTimezone(event.target.value)} placeholder="America/Los_Angeles" spellCheck={false} /><datalist id="job-timezones">{timezones.map(zone => <option key={zone} value={zone} />)}</datalist></label>}
        <small className={scheduleError ? 'schedule-validation error' : 'schedule-validation'}>{scheduleError || (scheduleKind === 'interval' ? t("ui.Dialogs.JobDialog.runs_relative_to_the_previous_scheduled_ti_7bacf5f") : t("ui.Dialogs.JobDialog.server_validates_full_syntax_when_you_save_1837506"))}</small>
      </fieldset>
      <fieldset><legend>{editing ? t("ui.Dialogs.JobDialog.next_run_b3c0ab9") : t("ui.Dialogs.JobDialog.first_run_4f35f7e")}</legend><div className="segmented">{editing && <button type="button" className={startMode === 'keep' ? 'active' : ''} onClick={() => selectStartMode('keep')}>{t("ui.Dialogs.JobDialog.keep_current_1c215e3")}</button>}<button type="button" className={startMode === 'immediate' ? 'active' : ''} onClick={() => selectStartMode('immediate')}>{scheduleKind === 'interval' ? 'Now' : t("ui.Dialogs.JobDialog.now_then_schedule_af0bc66")}</button><button type="button" className={startMode === 'interval' ? 'active' : ''} onClick={() => selectStartMode('interval')}>{scheduleKind === 'interval' ? t("ui.Dialogs.JobDialog.after_interval_23bcefd") : t("ui.Dialogs.JobDialog.next_match_825e5ab")}</button><button type="button" className={startMode === 'time' ? 'active' : ''} onClick={() => selectStartMode('time')}>{scheduleKind === 'interval' ? t("ui.Dialogs.JobDialog.at_a_time_d9e68a2") : t("ui.Dialogs.JobDialog.at_a_time_then_schedule_c224828")}</button></div>{startMode === 'time' && <input aria-label={editing ? t("ui.Dialogs.JobDialog.next_run_time_09a9f41") : t("ui.Dialogs.JobDialog.first_run_time_8c872d6")} type="datetime-local" value={firstRun} onChange={event => setFirstRun(event.target.value)} />}{nextRunError && <small className="schedule-validation error" role="alert">{nextRunError}</small>}</fieldset>
      <fieldset><legend>{t("ui.Dialogs.JobDialog.mode_5e23ec6")}</legend><div className="segmented"><button type="button" className={!loop ? 'active' : ''} onClick={() => setLoop(false)}>{scheduleKind === 'interval' ? t("ui.Dialogs.JobDialog.run_fixed_times_60c342d") : t("ui.Dialogs.JobDialog.limit_total_runs_3c85864")}</button><button type="button" className={loop ? 'active' : ''} onClick={() => setLoop(true)}>{scheduleKind === 'interval' ? t("ui.Dialogs.JobDialog.loop_forever_beba352") : t("ui.Dialogs.JobDialog.no_extra_run_limit_706ba59")}</button></div>{!loop && <label className="run-count"><span>{t("ui.Dialogs.JobDialog.runs_848f54e")}</span><input type="number" min={1} max={999} value={maxRuns} onChange={event => setMaxRuns(Number(event.target.value))} /></label>}</fieldset>
      <label className="checkbox-row"><input type="checkbox" checked={enabled} onChange={event => setEnabled(event.target.checked)} />{t("ui.Dialogs.JobDialog.enabled_92c1cdf")}</label>
      {session && <JobPromptEditor
        sourceSession={session}
        health={health}
        sessions={sessions}
        folderOrder={folderOrder}
        chatSupported={selectedBackend !== 'opencode' && scheduledJobMentionActionsAvailable(health)}
        teamSupported={teamMessagesAvailable(health)}
        value={prompt}
        chatReferences={chatReferences}
        teamReferences={teamReferences}
        onChange={(nextPrompt, nextChatReferences, nextTeamReferences) => {
          setPrompt(nextPrompt)
          setChatReferences(nextChatReferences)
          setTeamReferences(nextTeamReferences)
        }}
        onPaletteOpenChange={setPromptPaletteOpen}
      />}
      <footer><button type="button" className="quiet-button" onClick={close}>{t("ui.Dialogs.JobDialog.cancel_19766ed")}</button><button className="primary-button" disabled={saving || !title.trim() || !prompt.trim() || Boolean(scheduleError) || Boolean(nextRunError) || Boolean(enabled && runtimeError)}>{saving && <LoaderCircle className="spin" size={14} />}{" "}{t("ui.Dialogs.JobDialog.save_job_f4b557c")}</button></footer>
    </form>
  </DialogShell>
}

function message(error: unknown): string {
  return errorMessage(error)
}

function formatElapsed(totalSeconds: number): string {
  const minutes = Math.floor(totalSeconds / 60)
  const seconds = totalSeconds % 60
  return minutes > 0 ? t("ui.Dialogs.formatElapsed.m_s_c452161", { "minutes": String(minutes), "seconds": String(String(seconds).padStart(2, '0')) }) : t("ui.Dialogs.formatElapsed.s_5307d20", { "seconds": String(seconds) })
}

function setupPhaseLabel(phase?: ServerSetupProgress['phase']): string {
  switch (phase) {
    case 'connect': return t("ui.Dialogs.setupPhaseLabel.connecting_d403c68")
    case 'download': return t("ui.Dialogs.setupPhaseLabel.downloading_agentsserver_209ea56")
    case 'runtime': return t("ui.Dialogs.setupPhaseLabel.checking_prerequisites_bed2352")
    case 'install': return t("ui.Dialogs.setupPhaseLabel.installing_agentsserver_e99819b")
    case 'service': return t("ui.Dialogs.setupPhaseLabel.starting_the_service_3a368ed")
    case 'health': return t("ui.Dialogs.setupPhaseLabel.checking_server_health_c74b02f")
    case 'diagnostics': return t("ui.Dialogs.setupPhaseLabel.collecting_diagnostics_d13658a")
    case 'complete': return t("ui.Dialogs.setupPhaseLabel.finishing_setup_af7a407")
    default: return t("ui.Dialogs.setupPhaseLabel.preparing_setup_805898a")
  }
}
