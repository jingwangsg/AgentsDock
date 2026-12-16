import type { AgentFile, Backend, Event } from '../types'
import { hasInjectedProviderAuthority, messageText } from './format'
import { eventEndSeq } from './history'
import { importedCrossChatDelivery, type ImportedCrossChatDelivery } from './imported-cross-chat-delivery'
import {
  hasProviderUserProvenance,
  isImportedClaudeControlCompanion,
  isImportedCodexRuntimeContext,
  isImportedProviderInterruption,
  isImportedSourceProvenAssistantReplay,
  isImportedSourceProvenNativeReplay,
  isImportedSourceProvenRepair,
} from './provider-origin'
import { normalizeTraceReasoningEvents } from './trace-detail'

export type TimelineRow = MessageRow | TraceRow | ProgressRow | MediaRow | SystemRow | JobRow
export interface MessageRow {
  kind: 'message'
  key: string
  seq: number
  role: 'user' | 'assistant'
  events: Event[]
  files: AgentFile[]
  /** `turn_started` run a rewind targets; absent for imported deliveries and steer slices. */
  runId?: string
  /** Checkpoint commit written with this turn's `code_diff`; only then can the workspace be restored. */
  checkpointCommit?: string
}
export interface TraceRow {
  kind: 'trace'
  key: string
  seq: number
  events: Event[]
  promotedCommentaryIds: string[]
  runId?: string | null
  /** Exclusive lower sequence bound for a steered display slice of a multi-slice run. */
  afterSeq?: number
  /** Inclusive upper sequence bound for a steered display slice of a multi-slice run. */
  throughSeq?: number
  active: boolean
  /** A genuine user Stop; the trace carries the stopped state instead of a separate row. */
  stoppedAt?: string
  /** The backend the turn's events were read by; a trace page loaded later is read by the same one. */
  backend?: Backend | null
}
export interface ProgressRow { kind: 'progress'; key: string; seq: number; events: Event[]; hiddenCount: number }
export interface MediaRow { kind: 'media'; key: string; seq: number; files: AgentFile[] }
export interface SystemRow {
  kind: 'system'
  key: string
  seq: number
  event: Event
  /** Folded provider audit or cross-chat conversation lifecycle. */
  events?: Event[]
  /** Durable lifecycle packets represented by a semantically folded card. */
  representedEventIds?: string[]
  representedEventSeqs?: number[]
  /** Read-only imported content; contains no recovered route authority. */
  importedDelivery?: ImportedCrossChatDelivery
  /** Independent async messages use delivery-time placement and ordinary replies. */
  crossChatMessage?: boolean
  anchorTs?: string
}
export interface JobRow { kind: 'job'; key: string; seq: number; title: string; events: Event[]; jobId?: string; timelineGroupId?: string | null }

interface Turn {
  key: string
  runId?: string | null
  seq: number
  user?: Event
  assistant: Event[]
  assistantNormalizedSet: Set<string>
  trace: Event[]
  promotedCommentaryIds: string[]
  files: AgentFile[]
  finishedAt?: string
  finishedSeq?: number
  afterSeq?: number
  throughSeq?: number
  failedAt?: string
  stoppedAt?: string
  /** Pre-turn workspace checkpoint, from this run's `code_diff` or hidden `turn_checkpoint`. */
  checkpointCommit?: string
}

// A terminal exchange summary must override stale "active" leg packets, but
// cloning every leg on every timeline projection defeats FlashList row reuse.
// Reuse the normalized event for a given immutable server packet and status;
// the WeakMap releases entries with the snapshot that owns the packet.
const terminalNormalizedCrossChatEvents = new WeakMap<
  Event,
  Map<NonNullable<Event['exchange_status']>, Event>
>()
const inboxNormalizedCrossChatEvents = new WeakMap<
  Event,
  Map<NonNullable<Event['inbox_state']>, Event>
>()
const importedDeliveryPresentationEvents = new WeakMap<Event, Event>()
// One thought event per server packet, for the same reason as above.
const cursorThoughtEvents = new WeakMap<Event, Event>()

const hidden = new Set([
  'turn_queued',
  'turn_unqueued',
  'turn_queue_run_now',
  'queue_snapshot',
  // Queue, subagent, and scheduled-job bookkeeping updates the surrounding
  // controls/store. Legacy history pages may still contain these packets, but
  // they are not transcript content and must never become generic system rows.
  'turn_queue_updated',
  'turn_queue_reordered',
  'turn_queue_paused',
  'turn_queue_delivery_fenced',
  'interaction_query',
  'task_notification',
  'subagent_state',
  'job_updated',
  'job_deleted',
  'emergency_alert_acknowledged',
  'claude_subagents_stopped',
  // App-server thread status is transient runtime state. The Codex status
  // control renders the current value; durable active/idle transitions would
  // otherwise become a misleading wall of historical transcript cards.
  'codex_thread_status',
  'codex_goal_updated',
  'codex_goal_cleared',
  'codex_token_usage',
  // Goal state belongs to the persistent Claude, Cursor, and Antigravity controls, not the transcript.
  'claude_goal_changed',
  'cursor_goal_changed',
  'gemini_goal_changed',
  // Durable acknowledgement of an internal SDK context hook, not chat content.
  'claude_background_task_reconciliation_consumed',
  // Restore target for its turn; the projector carries the commit, never a row.
  'turn_checkpoint',
  // Ephemeral reasoning stream completion marker; durable reasoning_summary carries the text.
  'reasoning_done',
])
const traces = new Set([
  'reasoning_summary', 'reasoning_text', 'reasoning_delta', 'tool_started', 'tool_finished', 'raw_event', 'process_started',
  'provider_session', 'cwd_fallback', 'history_imported', 'backend_changed', 'artifact_error',
  'session_created', 'idle_warning', 'code_diff',
])
const jobs = new Set(['job_created', 'job_ran', 'job_started', 'job_deferred', 'job_finished', 'job_error'])

// Semantic job summaries can carry the current execution through one of the
// status/latest aliases while leaving run_id empty. Provider activity for that
// execution often omits job_id and purpose, so every advertised run identity
// must be linked before projection. This mirrors the Mac projector and keeps
// scheduled reasoning, tools, and output inside the job card.
function jobLinkedRunIds(event: Event): string[] {
  return [...new Set([
    event.run_id,
    event.job_status_run_id,
    event.job_latest_status_run_id,
    event.job_latest_run_id,
  ].map(value => value?.trim() || '').filter(Boolean))]
}

interface JobProjectionAssignment {
  jobId: string
  groupKey: string
  /** The event settles the card's status but belongs to an ordinary turn (a run the user joined). */
  statusOnly?: boolean
}

/**
 * Mirror the Mac semantic projector: adjacent occurrences of one job share a
 * card, visible non-job content opens a new segment, and authoritative group
 * IDs/occurrence identities route late or recycled-run packets precisely.
 */
function jobProjectionAssignments(events: readonly Event[]): Map<Event, JobProjectionAssignment> {
  const ordered = [...events].sort((left, right) => left.seq - right.seq)
  // Runs a user message joined (native steer); these never fold back into the card.
  const joinedRuns = new Set(ordered.filter(isNativeSteerEvent).map(event => event.run_id!.trim()))
  const terminalRuns = new Set(ordered.filter(event => event.type === 'turn_finished' || event.type === 'turn_stopped').map(event => event.run_id?.trim() || ''))
  // Scheduled-job runs shown as ordinary turns: still running, or joined by a user
  // message. Their own events render as a turn from the run's start, the job_* events
  // stay on the card, and a joined run's end still settles the card's status.
  const unfoldedRuns = new Set(ordered
    .filter(event => event.type === 'turn_started' && (event.purpose === 'scheduled_job' || event.job_id?.trim() || event.job?.id?.trim()))
    .map(event => event.run_id?.trim() || '')
    .filter(runId => runId && (!terminalRuns.has(runId) || joinedRuns.has(runId))))
  const occurrenceByEvent = new Map<Event, Map<string, string>>()
  const currentOccurrenceByRun = new Map<string, { key: string; started: boolean }>()
  for (const event of ordered) {
    const primaryRunId = event.run_id?.trim() || ''
    const stableOccurrenceId = jobOccurrenceIdentity(event)
    if (primaryRunId) {
      let occurrence = currentOccurrenceByRun.get(primaryRunId)
      if (stableOccurrenceId) {
        const startsOccurrence = event.type === 'turn_started' || event.type === 'job_ran' || event.type === 'job_started'
        const stable = { key: `${primaryRunId}\0occurrence:${stableOccurrenceId}`, started: startsOccurrence }
        if (!occurrence || occurrence.key === stable.key || startsOccurrence) currentOccurrenceByRun.set(primaryRunId, stable)
      } else if (!occurrence) {
        occurrence = { key: primaryRunId, started: event.type === 'turn_started' }
      } else if (event.type === 'turn_started') {
        occurrence = occurrence.started
          ? { key: `${primaryRunId}\0start:${event.seq}`, started: true }
          : { ...occurrence, started: true }
      }
      if (!stableOccurrenceId && occurrence) currentOccurrenceByRun.set(primaryRunId, occurrence)
    }
    const eventOccurrences = new Map<string, string>()
    for (const runId of jobLinkedRunIds(event)) {
      if (stableOccurrenceId) eventOccurrences.set(runId, `${runId}\0occurrence:${stableOccurrenceId}`)
      else {
        let occurrence = currentOccurrenceByRun.get(runId)
        if (!occurrence) {
          occurrence = { key: runId, started: false }
          currentOccurrenceByRun.set(runId, occurrence)
        }
        eventOccurrences.set(runId, occurrence.key)
      }
    }
    occurrenceByEvent.set(event, eventOccurrences)
  }

  const jobByOccurrence = new Map<string, string>()
  const groupByOccurrence = new Map<string, string>()
  const jobByExplicitGroup = new Map<string, string>()
  for (const event of ordered) {
    const jobId = String(event.job_id || event.job?.id || '').trim()
    const groupId = event.job_timeline_group_id?.trim() || ''
    if (jobId && groupId) jobByExplicitGroup.set(groupId, jobId)
    for (const runId of jobLinkedRunIds(event)) {
      if (unfoldedRuns.has(runId)) continue
      const occurrence = occurrenceByEvent.get(event)?.get(runId) || runId
      if (jobId) jobByOccurrence.set(occurrence, jobId)
      if (groupId) groupByOccurrence.set(occurrence, groupId)
    }
  }

  const assignments = new Map<Event, JobProjectionAssignment>()
  const createdKeys = new Set<string>()
  const jobIdByGroup = new Map<string, string>()
  const latestGroupByJob = new Map<string, string>()
  const segmentCountByJob = new Map<string, number>()
  let latestCreatedKey: string | null = null
  for (const event of ordered) {
    if (hidden.has(event.type)) continue
    const runId = event.run_id?.trim() || ''
    const explicitJobId = String(event.job_id || event.job?.id || '').trim()
    const stableOccurrenceId = jobOccurrenceIdentity(event)
    const occurrence = occurrenceByEvent.get(event)?.get(runId) || (
      stableOccurrenceId && explicitJobId ? `${explicitJobId}\0occurrence:${stableOccurrenceId}` : runId
    )
    const topLevel = event.type === 'emergency_alert_raised'
      || Boolean(providerInteractionAuditKey(event))
      || Boolean(codexLifecycleSemanticKey(event))
      || isHandoffDigestEvent(event)
      || event.type.startsWith('cross_chat_')
      || isAsyncCrossChatMessage(event)
    const joinedContent = unfoldedRuns.has(runId) && !jobs.has(event.type)
    const statusOnly = joinedContent && Boolean(explicitJobId) && (event.type === 'turn_finished' || event.type === 'turn_stopped')
    const jobId = topLevel || (joinedContent && !statusOnly)
      ? ''
      : explicitJobId || jobByOccurrence.get(occurrence) || (event.purpose === 'scheduled_job' ? runId : '')
    if (!jobId) {
      const boundaryKey = providerInteractionAuditKey(event)
        || codexLifecycleSemanticKey(event)
        || crossChatSemanticKey(event)
        || (event.run_id ? `turn:${event.run_id}` : `event:${event.id}`)
      if (!createdKeys.has(boundaryKey)) {
        createdKeys.add(boundaryKey)
        latestCreatedKey = boundaryKey
      }
      continue
    }

    const occurrenceGroup = groupByOccurrence.get(occurrence) || ''
    let groupKey = event.job_timeline_group_id?.trim() || (
      !occurrenceGroup
      || !jobByExplicitGroup.get(occurrenceGroup)
      || jobByExplicitGroup.get(occurrenceGroup) === jobId
        ? occurrenceGroup
        : ''
    )
    if (!groupKey && event.type === 'job_summary') groupKey = latestGroupByJob.get(jobId) || ''
    if (!groupKey && latestCreatedKey && jobIdByGroup.get(latestCreatedKey) === jobId) groupKey = latestCreatedKey
    if (!groupKey) {
      const segmentCount = segmentCountByJob.get(jobId) ?? 0
      groupKey = segmentCount === 0 ? `job:${jobId}` : `job:${jobId}:segment:${event.seq}`
      segmentCountByJob.set(jobId, segmentCount + 1)
    }
    jobIdByGroup.set(groupKey, jobId)
    if (occurrence) groupByOccurrence.set(occurrence, groupKey)
    for (const linkedRunId of jobLinkedRunIds(event)) {
      groupByOccurrence.set(occurrenceByEvent.get(event)?.get(linkedRunId) || linkedRunId, groupKey)
    }
    assignments.set(event, statusOnly ? { jobId, groupKey, statusOnly } : { jobId, groupKey })
    if (!createdKeys.has(groupKey)) {
      createdKeys.add(groupKey)
      latestCreatedKey = groupKey
      latestGroupByJob.set(jobId, groupKey)
    }
  }
  return assignments
}

export function projectTimeline(events: Event[], knownFiles: AgentFile[], backend?: Backend | null): TimelineRow[] {
  const filesById = new Map(knownFiles.map(file => [file.id, file]))
  const items: Array<Turn | SystemRow | JobRow> = []
  const turns = new Map<string, Turn>()
  const jobRows = new Map<string, JobRow>()
  const jobAssignments = jobProjectionAssignments(events)
  const jobTitles = new Map<string, string>()
  const digestRows = new Map<string, SystemRow>()
  const codexLifecycleRows = new Map<string, SystemRow>()
  const crossChatRows = new Map<string, SystemRow>()
  const crossChatRowsByExchange = new Map<string, Set<SystemRow>>()
  const crossChatTerminalStatusByExchange = new Map<string, NonNullable<Event['exchange_status']>>()
  const providerInteractionRows = new Map<string, SystemRow>()
  const providerInterruptionRows = new Map<string, SystemRow>()
  const deferredRows = new Map<string, SystemRow>()
  const errorMessagesByRun = new Map<string, Set<string>>()
  const queuedInputFileIds = new Map<string, string[]>()
  const suppressedProviderEchoRuns = new Set<string>()
  let active: Turn | null = null

  const removeDeferredRow = (queuedId: string): void => {
    const row = deferredRows.get(queuedId)
    if (!row) return
    deferredRows.delete(queuedId)
    const index = items.indexOf(row)
    if (index >= 0) items.splice(index, 1)
  }

  // A chat can hold turns of an earlier backend, so a turn is read by its own: its start, process and end name
  // it. `backend`, the chat's current one, stands in for a run that has none of them in these events.
  const runBackends = new Map<string, Backend>()
  for (const event of events) {
    if (event.run_id && event.backend && !runBackends.has(event.run_id)
      && (event.type === 'turn_started' || event.type === 'process_started' || event.type === 'turn_finished')) runBackends.set(event.run_id, event.backend)
  }

  // Provider output from scheduled work does not always repeat job_title.
  for (const event of events) {
    const jobId = String(event.job_id || event.job?.id || '').trim()
    if (!jobId) continue
    const title = String(event.job_title || event.job?.title || '').trim()
    if (title) jobTitles.set(jobId, title)
  }

  const createTurn = (event: Event, key: string): Turn => {
    const turn: Turn = {
      key,
      runId: event.run_id,
      seq: event.seq,
      assistant: [],
      assistantNormalizedSet: new Set(),
      trace: [],
      promotedCommentaryIds: [],
      files: [],
    }
    items.push(turn)
    return turn
  }

  const turnFor = (event: Event): Turn => {
    const id = event.run_id || active?.runId || `seq-${event.seq}`
    const existing = turns.get(id)
    if (existing) return existing
    const turn = createTurn(event, `turn:${id}`)
    turns.set(id, turn)
    return turn
  }

  const startTurn = (event: Event): Turn => {
    if (!isImportedHistoryTurn(event)) return turnFor(event)
    // One provider-history import intentionally reuses a single run_id for the
    // whole transcript. Each imported user event is nevertheless a distinct
    // turn. Key it by the durable event id so prepending older history cannot
    // renumber rows that are already on screen.
    const turn = createTurn(event, `turn:${event.run_id}:start:${event.id}`)
    turns.set(event.run_id!, turn)
    return turn
  }

  const appendDigestEvent = (event: Event): void => {
    const digestId = String(event.digest_job_id || '').trim()
    if (!digestId) return
    const existing = digestRows.get(digestId)
    if (existing) {
      const nextPriority = digestDisplayPriority(event)
      const currentPriority = digestDisplayPriority(existing.event)
      if (nextPriority > currentPriority || nextPriority === currentPriority && event.seq >= existing.event.seq) {
        existing.event = event
      }
      return
    }
    const row: SystemRow = { kind: 'system', key: `digest:${digestId}`, seq: event.seq, event }
    digestRows.set(digestId, row)
    items.push(row)
  }

  const appendCodexLifecycleEvent = (event: Event): boolean => {
    const key = codexLifecycleSemanticKey(event)
    if (!key) return false
    const existing = codexLifecycleRows.get(key)
    if (existing) {
      const priority = codexLifecycleEventPriority(event)
      const existingPriority = codexLifecycleEventPriority(existing.event)
      if (priority > existingPriority || priority === existingPriority && event.seq >= existing.event.seq) existing.event = event
      // A compaction row stays where it started so a live "Compacting" marker
      // becomes "Compacted" without moving; other markers follow their latest packet.
      existing.seq = isCompactionLifecycleKey(key) ? Math.min(existing.seq, event.seq) : Math.max(existing.seq, event.seq)
      return true
    }
    const row: SystemRow = { kind: 'system', key, seq: event.seq, event }
    codexLifecycleRows.set(key, row)
    items.push(row)
    return true
  }

  const appendCrossChatEvent = (event: Event): boolean => {
    const key = crossChatSemanticKey(event)
    if (!key) return false

    const exchangeId = crossChatExchangeId(event)
    const eventTerminalStatus = crossChatTerminalStatus(event)
    if (exchangeId && eventTerminalStatus) {
      crossChatTerminalStatusByExchange.set(exchangeId, eventTerminalStatus)
      // A terminal exchange summary owns the state of every leg. Updating the
      // already-projected cards here prevents a stale late "active" packet
      // from resurrecting reply or cancel controls on an older page.
      for (const row of crossChatRowsByExchange.get(exchangeId) ?? []) {
        row.event = crossChatEventWithStatus(row.event, eventTerminalStatus)
        if (row.events) row.events = row.events.map(candidate => crossChatEventWithStatus(candidate, eventTerminalStatus))
      }
    }
    const terminalStatus = exchangeId
      ? crossChatTerminalStatusByExchange.get(exchangeId)
      : undefined
    const effectiveEvent = terminalStatus && event.exchange_status !== terminalStatus
      ? crossChatEventWithStatus(event, terminalStatus)
      : event
    const existing = crossChatRows.get(key)
    if (existing) {
      if (!existing.representedEventIds?.includes(effectiveEvent.id)) {
        existing.representedEventIds = [...existing.representedEventIds ?? [existing.event.id], effectiveEvent.id]
        existing.representedEventSeqs = [...existing.representedEventSeqs ?? [existing.event.seq], effectiveEvent.seq]
      }
      if (!existing.events?.some(candidate => candidate.id === effectiveEvent.id)) {
        existing.events = [...existing.events ?? [existing.event], effectiveEvent]
          .sort((left, right) => left.seq - right.seq || left.id.localeCompare(right.id))
      }
      if (effectiveEvent.seq >= existing.event.seq) existing.event = effectiveEvent
      return true
    }
    const row: SystemRow = {
      kind: 'system',
      key,
      seq: effectiveEvent.seq,
      event: effectiveEvent,
      events: [effectiveEvent],
      representedEventIds: [effectiveEvent.id],
      representedEventSeqs: [effectiveEvent.seq],
    }
    crossChatRows.set(key, row)
    if (exchangeId) {
      const exchangeRows = crossChatRowsByExchange.get(exchangeId) ?? new Set<SystemRow>()
      exchangeRows.add(row)
      crossChatRowsByExchange.set(exchangeId, exchangeRows)
    }
    items.push(row)
    return true
  }

  for (let event of events) {
    // Job routing was computed over the server packets; keep that identity
    // even when a packet is normalized below.
    const sourceEvent = event
    event = cursorThoughtEvent(event, runBackends.get(event.run_id ?? '') ?? backend)
    // Providers can deliver public updates through either text event shape.
    // Only an explicit phase makes an assistant text update activity.
    if (event.type === 'assistant_text' && isPublicCommentary(event)) {
      event = { ...event, type: 'reasoning_summary' }
    }
    // Checkpoint/finish companions of a proven control-only import batch are
    // not logical turns. In particular, they must not retire current work.
    if (isImportedClaudeControlCompanion(event) || isImportedSourceProvenAssistantReplay(event)
      || isImportedSourceProvenNativeReplay(event) && event.type !== 'turn_started') continue
    // Keep a silent input boundary in mixed imports so later output cannot
    // become the answer to a preceding genuine question in the same run.
    if (isImportedSourceProvenRepair(event) || isImportedSourceProvenNativeReplay(event)) {
      const prior = event.run_id ? turns.get(event.run_id) : undefined
      if (prior) prior.finishedAt ||= event.ts
      active = startTurn(event)
      continue
    }
    if (isImportedCodexRuntimeContext(event)) {
      // One import batch may first replay a suppressed native prompt/answer,
      // then contain a genuinely new runtime continuation. The metadata starts
      // a new input slice, even though it never becomes a user bubble.
      if (event.run_id) suppressedProviderEchoRuns.delete(event.run_id)
      continue
    }
    // A server-proven transcript control is historical metadata, never a
    // user turn or a stop signal for whichever run happens to be live now.
    // Provider identity also deduplicates overlapping history imports.
    if (isImportedProviderInterruption(event)) {
      const key = `provider-interruption:${event.session_id}:${event.provider_origin.event_id.toLowerCase()}`
      const presentation: Event = { ...event, ts: event.provider_origin.timestamp, prompt: null, text: null, result_text: null }
      const existing = providerInterruptionRows.get(key)
      if (existing) existing.event = presentation
      else {
        const row: SystemRow = { kind: 'system', key, seq: event.seq, event: presentation }
        providerInterruptionRows.set(key, row)
        items.push(row)
      }
      continue
    }
    const runId = event.run_id?.trim() || ''
    if (event.type === 'turn_started' && runId.startsWith('import_')) {
      if (!hasProviderUserProvenance(event) && hasInjectedProviderAuthority(event.prompt || '')
        // Unknown delivery formats remain visible rather than being mistaken
        // for an entire native prompt echo and losing their following answer.
        && !event.prompt?.trimStart().startsWith('[AgentsDock delivery ')) {
        suppressedProviderEchoRuns.add(runId)
      } else {
        // One import run may contain many user/assistant pairs. Suppression
        // belongs only to the echoed pair, not later deliveries or user turns.
        suppressedProviderEchoRuns.delete(runId)
      }
    }
    // Provider transcript catch-up can replay an AgentsDock-authored turn
    // after its native events. The injected authority suffix proves this is
    // our own provider echo, so suppress this imported turn slice instead of
    // showing the user's message and assistant response twice.
    if (runId && suppressedProviderEchoRuns.has(runId)) continue
    // Queued attachments belong to the message that eventually runs, not to
    // the queue packet that first announced them.
    const queuedId = String(event.queued_id || '').trim()
    if (queuedId && event.type === 'turn_queued') {
      queuedInputFileIds.set(queuedId, [...(event.file_ids ?? [])])
    } else if (queuedId && event.type === 'turn_queue_updated' && event.file_ids) {
      queuedInputFileIds.set(queuedId, [...event.file_ids])
    } else if (queuedId && event.type === 'turn_unqueued') {
      queuedInputFileIds.delete(queuedId)
      removeDeferredRow(queuedId)
    } else if (queuedId && (event.type === 'turn_started' || isNativeSteerEvent(event))) {
      const ownedFileIds = queuedInputFileIds.get(queuedId)
      if (ownedFileIds) event = { ...event, file_ids: [...ownedFileIds] }
      queuedInputFileIds.delete(queuedId)
      removeDeferredRow(queuedId)
    }
    // Context loss is user-visible even when a digest or scheduled turn owns
    // the run. Keep provenance filtering above, but never absorb this notice
    // into workflow plumbing or a folded activity card.
    if (event.type === 'provider_session_reset') {
      items.push({ kind: 'system', key: `event:${event.id}`, seq: event.seq, event })
      continue
    }
    const deliveredDigest = digestBody(event)
    if (deliveredDigest) {
      appendDigestEvent({
        ...event,
        type: 'handoff_digest_received',
        digest_job_id: `legacy-${event.run_id || event.id}`,
        digest: deliveredDigest,
        message: 'Context digest was delivered to this chat.',
      })
    }
    if (isHandoffDigestEvent(event)) {
      appendDigestEvent(event)
      continue
    }
    if (appendCrossChatEvent(event)) continue
    if (event.type.startsWith('chat_conversation_message_')) {
      // Unknown protocol versions remain ordinary audit content, never an
      // authenticated message card or a source of message-detail controls.
      items.push({ kind: 'system', key: `event:${event.id}`, seq: event.seq, event })
      continue
    }
    // Hidden, but it carries the restore target for its turn; a shell-written
    // change has no agent-attributed code_diff to carry the commit instead.
    if (event.type === 'turn_checkpoint') {
      const turn = event.run_id ? turns.get(event.run_id) : undefined
      const commit = event.checkpoint_commit?.trim()
      if (turn && commit) turn.checkpointCommit = commit
      continue
    }
    if (event.type === 'reasoning_done') {
      // Keep itemless delta runs separated without ever emitting a turn or row for reasoning_done.
      const turn = event.run_id ? turns.get(event.run_id) : active
      const last = turn?.trace.at(-1)
      if (turn && last?.type === 'reasoning_delta' && !last.item_id?.trim()) turn.trace.push(event)
      continue
    }
    if (hidden.has(event.type)) continue
    const interactionKey = providerInteractionAuditKey(event)
    if (interactionKey) {
      const existing = providerInteractionRows.get(interactionKey)
      const grouped = [...new Map([...(existing?.events ?? []), event].map(candidate => [candidate.id, candidate])).values()].sort((left, right) => left.seq - right.seq)
      if (existing) {
        existing.events = grouped
        existing.event = grouped[grouped.length - 1]
        existing.seq = existing.event.seq
      } else {
        const row: SystemRow = { kind: 'system', key: interactionKey, seq: event.seq, event, events: grouped }
        providerInteractionRows.set(interactionKey, row)
        items.push(row)
      }
      continue
    }
    if (appendCodexLifecycleEvent(event)) continue
    if (isNativeSteerSupersession(event) && !jobAssignments.has(sourceEvent)) {
      // Native turn/steer keeps one provider turn alive while creating a new
      // logical transcript turn. Retire only the superseded logical trace;
      // presenting this boundary as "Turn stopped" falsely implies failure.
      const superseded: Turn | null | undefined = event.run_id ? turns.get(event.run_id) : active
      if (superseded) {
        promoteNativeSteerCommentary(superseded)
        superseded.finishedAt ||= event.ts
        superseded.finishedSeq ||= event.seq
        if (active?.key === superseded.key) active = null
      }
      continue
    }
    // Emergency alerts are always chronological top-level transcript cards,
    // even when the server emits them from inside a scheduled job run.
    if (event.type === 'emergency_alert_raised') {
      items.push({ kind: 'system', key: `event:${event.id}`, seq: event.seq, event })
      continue
    }
    // A team send receipt is a durable user-visible action, even though the
    // server associates it with the run that performed the send. Classify it
    // before scheduled-job and generic run routing so it cannot disappear
    // into a job card or the active turn's folded trace.
    if (event.type === 'team_message_sent') {
      items.push({ kind: 'system', key: `event:${event.id || event.seq}`, seq: event.seq, event })
      continue
    }
    const jobAssignment = jobAssignments.get(sourceEvent)
    if (jobAssignment) {
      const { jobId, groupKey } = jobAssignment
      const existing = jobRows.get(groupKey)
      const title = event.job_title || event.job?.title || jobTitles.get(jobId) || 'Scheduled job'
      if (existing) {
        if (!existing.events.some(candidate => candidate.id === event.id)) existing.events.push(event)
        existing.seq = Math.min(existing.seq, event.seq)
        if (existing.title === 'Scheduled job' && title !== 'Scheduled job') existing.title = title
      }
      else {
        const row: JobRow = { kind: 'job', key: groupKey, seq: event.seq, title, events: [event], jobId, timelineGroupId: event.job_timeline_group_id ?? null }
        jobRows.set(groupKey, row)
        items.push(row)
      }
      if (!jobAssignment.statusOnly) continue
    }
    // Lifecycle notices without message text still need a visible row.
    if (
      event.type === 'history_rewound'
      || event.type === 'workspace_checkpoint_restored'
      || event.type === 'provider_background_task_update'
      || event.type.startsWith('agent_handoff_route_')
      || event.type === 'agent_handoff_chat_archived'
    ) {
      items.push({ kind: 'system', key: `event:${event.id}`, seq: event.seq, event })
      continue
    }
    // Repeated steer requests while a provider is still starting refer to
    // the same queued message. Keep one live status row for that queue item,
    // including when older servers already persisted duplicate notices.
    if (event.type === 'turn_deferred' && queuedId) {
      const existing = deferredRows.get(queuedId)
      if (existing) {
        existing.seq = event.seq
        existing.event = event
      } else {
        const row: SystemRow = { kind: 'system', key: `turn-deferred:${queuedId}`, seq: event.seq, event }
        deferredRows.set(queuedId, row)
        items.push(row)
      }
      continue
    }
    if (event.type === 'turn_stopped') {
      const terminalTurn: Turn | null | undefined = event.run_id ? turns.get(event.run_id) : active
      if (terminalTurn) {
        promoteInterruptedCommentary(terminalTurn)
        terminalTurn.stoppedAt ||= event.ts
        terminalTurn.finishedAt = event.ts
        terminalTurn.finishedSeq = event.seq
        if (active?.key === terminalTurn.key) active = null
      } else {
        // An owned stop is presented by that turn's stopped trace; only an
        // orphan stop needs its own row.
        items.push({ kind: 'system', key: `event:${event.id}`, seq: event.seq, event })
      }
      continue
    }
    const timelineError = isTimelineError(event)
    if (timelineError) {
      const normalizedError = normalizeAssistantOutput(eventErrorText(event))
      const terminalTurn: Turn | null = event.run_id ? turnFor(event) : active
      if (terminalTurn) {
        terminalTurn.finishedAt = event.ts
        terminalTurn.finishedSeq = event.seq
        terminalTurn.failedAt = event.ts
        if (active?.key === terminalTurn.key) active = null
      }
      if (event.type === 'turn_finished') {
        // A failed turn_finished that follows an explicit error for the same run
        // with no new detail (either empty or repeating the same message) must
        // not append a redundant "Turn Finished" red card.
        const priorErrors = runId ? errorMessagesByRun.get(runId) : undefined
        if (priorErrors && (!normalizedError || priorErrors.has(normalizedError))) continue
      } else if (runId) {
        const seen = errorMessagesByRun.get(runId) ?? new Set<string>()
        if (normalizedError) seen.add(normalizedError)
        errorMessagesByRun.set(runId, seen)
      }
      items.push({ kind: 'system', key: `event:${event.id}`, seq: event.seq, event })
      continue
    }
    if (isNativeSteerEvent(event)) {
      // Native steering keeps the same goal/run alive. End only the previous
      // display slice so its activity and trace cannot absorb the new input.
      const prior = turns.get(runId)
      if (prior) {
        // The message ends a slice that has not answered: its live progress
        // stays text, as after a stop and as on the Mac. A slice that
        // answered folds its commentary like a completed turn.
        if (!prior.assistant.length) promoteInterruptedCommentary(prior)
        prior.finishedAt ||= event.ts
        prior.finishedSeq ||= event.seq
        prior.throughSeq = event.seq - 1
      }
      const turn = createTurn(event, `turn:${runId}:start:${event.seq}`)
      turn.afterSeq = event.seq
      turns.set(runId, turn)
      turn.user = event
      for (const id of event.file_ids ?? []) {
        const file = filesById.get(id)
        if (file) turn.files.push(file)
      }
      active = turn
      continue
    }
    if (event.type === 'turn_started') {
      const interruptedRunId = event.steer_interrupted_run_id?.trim()
      const predecessor = interruptedRunId ? turns.get(interruptedRunId) : null
      if (predecessor) {
        // Semantic history intentionally omits the native transition stop.
        // The successor link reconstructs the same presentation on reload.
        promoteNativeSteerCommentary(predecessor)
        predecessor.finishedAt ||= event.ts
        predecessor.finishedSeq ||= event.seq
        if (active?.key === predecessor.key) active = null
      }
      active = startTurn(event)
      // Sanitized provider-only transcript records remain useful attempt
      // boundaries, but must not leave an empty user bubble behind. Keep
      // attachment-only human turns visible.
      const hasVisibleUserContent = Boolean(messageText(event).trim() || event.file_ids?.length)
      if (!isInternalDeliveryTurn(event) && hasVisibleUserContent) active.user = event
      // Imported history can retain the original internal delivery purpose.
      // Recover only a verified historical envelope; live/unknown internal
      // prompts must remain hidden and cannot acquire conversation controls.
      else if (event.purpose === 'cross_chat_handoff_delivery' && importedCrossChatDelivery(event)) active.user = event
      for (const id of event.file_ids ?? []) {
        const file = filesById.get(id)
        if (file && !active.files.some(value => value.id === id)) active.files.push(file)
      }
      continue
    }
    if (event.type === 'assistant_text' || event.type === 'turn_finished') {
      const turn = turnFor(event)
      const text = event.type === 'turn_finished' ? event.result_text : event.text
      if (event.type === 'assistant_text' && event.delta === true && event.item_id && text) {
        const previous = turn.assistant.at(-1)
        if (previous?.delta === true && previous.item_id === event.item_id) {
          const evEnd = eventEndSeq(event)
          if (previous.merged_through_seq == null) {
            turn.assistant[turn.assistant.length - 1] = {
              ...previous,
              text: (previous.text ?? '') + text,
              ...(event.merged_through_seq != null ? { merged_through_seq: evEnd } : {}),
            }
          } else {
            const prevEnd = eventEndSeq(previous)
            if (event.seq > prevEnd) {
              turn.assistant[turn.assistant.length - 1] = {
                ...previous,
                text: (previous.text ?? '') + text,
                merged_through_seq: Math.max(prevEnd, evEnd),
              }
            } else if (evEnd > prevEnd) {
              // Partial overlap between coalesced delta spans (e.g. a cached partial page followed by
              // an overlapping catchup): replace on matching start seq, else splice past the shared overlap.
              const prevText = previous.text ?? ''
              const nextText = event.seq === previous.seq
                ? text
                : prevText + text.slice(suffixPrefixOverlap(prevText, text))
              turn.assistant[turn.assistant.length - 1] = {
                ...previous,
                text: nextText,
                merged_through_seq: evEnd,
              }
            }
          }
        } else if (text.trim()) turn.assistant.push(event)
      } else if (event.type === 'turn_finished' && text && turn.assistant.some(part => part.delta === true)) {
        // A truncated replay can start halfway through a native item. The terminal snapshot restores its full answer.
        // Whitespace is not compared: an item never starts with a chunk of only whitespace.
        if (turn.assistant.map(part => part.text).join('').replace(/\s+/g, '') !== text.replace(/\s+/g, '')) turn.assistant.splice(0, turn.assistant.length, event)
      } else if (text?.trim()) appendAssistant(turn, event, text, event.type === 'turn_finished')
      if (event.type === 'turn_finished') {
        if (event.stopped) {
          promoteInterruptedCommentary(turn)
          turn.stoppedAt ||= event.ts
        }
        turn.finishedAt = event.ts
        turn.finishedSeq = event.seq
        if (active?.key === turn.key) active = null
      }
      continue
    }
    if (traces.has(event.type)) {
      const turn = turnFor(event)
      turn.trace.push(event)
      if (event.type === 'code_diff' && event.checkpoint_commit?.trim()) turn.checkpointCommit = event.checkpoint_commit.trim()
      // The final commentary item can race slightly behind the stop packet.
      // Preserve it as visible assistant output just as the Mac projector does.
      if (turn.stoppedAt) promoteInterruptedCommentary(turn)
      continue
    }
    if (event.type === 'file_uploaded') {
      // Upload receipts populate the session file catalog, but they are still
      // composer drafts until a turn explicitly references their file IDs.
      // Associating an unscoped upload with whichever run is active makes the
      // draft appear as generated media before send and duplicates it on the
      // eventual user message.
      const file = event.artifact || event.file
      if (file) {
        if (!filesById.has(file.id)) filesById.set(file.id, file)
        // A history page can contain the owning turn before its upload receipt
        // while omitting the separate file catalog. Resolve that edge only by
        // the turn's explicit file_ids; never fall back to the active run.
        for (const item of items) {
          if (
            'kind' in item
            || !item.user?.file_ids?.includes(file.id)
            || item.files.some(value => value.id === file.id)
          ) continue
          item.files.push(file)
        }
      }
      continue
    }
    if (event.type === 'artifact_created') {
      const file = event.artifact || event.file
      if (!file) continue
      // A publication receipt can arrive after a newer turn has already
      // started. Explicit run ownership must beat whichever turn is active.
      const turn = event.run_id ? turnFor(event) : active ?? turnFor(event)
      if (!turn.files.some(value => value.id === file.id)) turn.files.push(file)
      continue
    }
    if (event.run_id && active) { active.trace.push(event); continue }
    if (messageText(event).trim() || event.type === 'turn_stopped') {
      items.push({ kind: 'system', key: `event:${event.id}`, seq: event.seq, event })
    }
  }

  let currentTurn: Turn | null = null
  for (const item of items) {
    if ('kind' in item) continue
    if (!currentTurn || item.seq >= currentTurn.seq) currentTurn = item
  }

  const rows: TimelineRow[] = []
  let liveProgress: ProgressRow | null = null
  const completedAssistantRows: Array<{
    row: MessageRow
    mediaRow: MediaRow | null
    displaySeq: number
  }> = []
  // Pending legacy incoming messages belong exclusively to the ordinary queue
  // until execution starts. Mailbox messages arrive directly in the inbox and
  // anchor on receipt (or migration), folding later read/cancel/delete updates.
  const displayItems = items.flatMap(item => {
    if (!('kind' in item) || item.kind !== 'system' || !isAsyncCrossChatMessage(item.event)) return [item]
    const lifecycle = (item.events ?? [item.event]).filter(isAsyncCrossChatMessage)
    let latest = lifecycle.at(-1)
    if (!latest) return []
    const incoming = latest.target_session_id === latest.session_id && latest.source_session_id !== latest.session_id
    const mailbox = lifecycle.some(isChatMailboxEvent)
    if (mailbox) {
      const priority = { unread: 1, read: 2, cancelled: 3, deleted: 4 }
      const terminal = lifecycle.reduce<Event | undefined>((current, event) => event.inbox_state
        && priority[event.inbox_state] > (current?.inbox_state ? priority[current.inbox_state] : 0) ? event : current, undefined)
      if (terminal?.inbox_state && latest.inbox_state !== terminal.inbox_state) {
        latest = crossChatEventWithInboxState(latest, terminal.inbox_state)
      }
    }
    if (mailbox && incoming && latest.inbox_state === 'deleted') return []
    const arrived = incoming ? lifecycle.find(event => (
      mailbox && (event.type === 'chat_conversation_message_received' || event.type === 'chat_conversation_message_mailbox_migrated')
      || event.type === 'chat_conversation_message_started' || event.type === 'chat_conversation_message_delivered'
    )) : lifecycle[0]
    return arrived ? [{
      ...item,
      seq: arrived.seq,
      anchorTs: mailbox ? latest.received_at || arrived.ts : arrived.ts,
      event: latest,
      events: lifecycle,
      crossChatMessage: true,
    }] : []
  })
  for (const item of displayItems.sort((a, b) => a.seq - b.seq)) {
    if ('kind' in item) { rows.push(item); continue }
    const turnBackend = runBackends.get(item.runId ?? '') ?? backend
    const inputFileIds = new Set(item.user?.file_ids ?? [])
    const inputFiles = item.files.filter(file => inputFileIds.has(file.id))
    // The agent's publish rule promises "the outputs list keeps the newest per path"
    // (server/agent_server.py, publish bullet); the turn's file row shows the same copy as
    // the Outputs panel. item.files is in event order, so reversed is newest first, which
    // keeps the current copy inside the first tiles shown before "Show more".
    const seenPaths = new Set<string>()
    const outputFiles = item.files.filter(file => !inputFileIds.has(file.id)).reverse().filter(file => {
      if (!file.source_path || seenPaths.has(file.source_path)) return !file.source_path
      seenPaths.add(file.source_path)
      return true
    })
    const mediaRow: MediaRow | null = outputFiles.length ? {
      kind: 'media',
      key: `${item.key}:media`,
      seq: outputFiles[0].seq ?? item.seq,
      files: outputFiles,
    } : null
    if (item.user) {
      const importedDelivery = importedCrossChatDelivery(item.user)
      if (importedDelivery) {
        let presentationEvent = importedDeliveryPresentationEvents.get(item.user)
        if (!presentationEvent) {
          presentationEvent = {
            ...item.user,
            type: 'cross_chat_imported_delivery',
            prompt: null,
            display_prompt: null,
            text: importedDelivery.body,
            source_title: importedDelivery.sender,
          }
          importedDeliveryPresentationEvents.set(item.user, presentationEvent)
        }
        rows.push({
          kind: 'system', key: `imported-cross-chat-delivery:${item.user.id}`, seq: item.user.seq,
          event: presentationEvent, importedDelivery,
        })
        if (inputFiles.length) rows.push({
          kind: 'media', key: `${item.key}:delivery-files`, seq: item.user.seq, files: inputFiles,
        })
      } else {
        const runId = item.user.type === 'turn_started' ? item.user.run_id?.trim() || undefined : undefined
        rows.push({
          kind: 'message', key: `${item.key}:user`, seq: item.user.seq, role: 'user', events: [item.user], files: inputFiles,
          ...(runId ? { runId } : {}),
          ...(runId && item.checkpointCommit ? { checkpointCommit: item.checkpointCommit } : {}),
        })
      }
    }
    const normalizedTrace = normalizeTraceReasoningEvents(item.trace)
    const assistantEvents = turnBackend === 'gemini'
      ? stripRecoveredGeminiTransientBanners(
        item.assistant,
        normalizedTrace,
        Boolean((item.finishedAt && !item.stoppedAt) || item.failedAt),
      )
      : item.assistant
    if (assistantEvents.some(event => event.delta === true)) {
      // Each native text item is a message, with the activity before it as its trace. As on the Mac, a message ends
      // its trace only when activity follows it: what comes after the answer alone, such as the turn's code diff,
      // joins the trace before the answer.
      const segments: Array<{ trace: Event[]; messages: Event[]; after?: Event }> = [{ trace: [], messages: [] }]
      let after: Event[] = []
      for (const event of [...assistantEvents, ...normalizedTrace].sort((a, b) => activityEventSequence(a) - activityEventSequence(b) || a.seq - b.seq)) {
        const segment = segments.at(-1)!
        if (event.type === 'assistant_text') {
          segment.trace.push(...after)
          after = []
          segment.messages.push(event)
        } else if (!segment.messages.length) segment.trace.push(event)
        else if (event.type === 'tool_started' || event.type === 'tool_finished' || isPublicCommentary(event)
          || ((event.type === 'reasoning_summary' || event.type === 'reasoning_text') && messageText(event).trim())) {
          segments.push({ trace: [...after, event], messages: [], after: segment.messages.at(-1) })
          after = []
        } else after.push(event)
      }
      segments.at(-1)!.trace.push(...after)
      for (const [index, segment] of segments.entries()) {
        const open = index === segments.length - 1 && !segment.messages.length
        const segmentAfterSeq = segment.after?.seq ?? item.afterSeq
        const segmentThroughSeq = segments[index + 1]?.after?.seq ?? item.throughSeq
        if ((open && (!item.finishedAt || item.stoppedAt)) || traceHasContent(segment.trace)) {
          rows.push({
            kind: 'trace', key: `${item.key}:trace:${segment.trace[0]?.id ?? index}`, seq: segment.trace[0]?.seq ?? item.seq,
            runId: item.runId, events: segment.trace, promotedCommentaryIds: [], active: open && !item.finishedAt,
            ...(segmentAfterSeq != null ? { afterSeq: segmentAfterSeq } : {}),
            ...(segmentThroughSeq != null ? { throughSeq: segmentThroughSeq } : {}),
            ...(open && item.stoppedAt ? { stoppedAt: item.stoppedAt } : {}),
            backend: turnBackend,
          })
        }
        if (segment.messages.length) {
          rows.push({
            kind: 'message',
            key: `${item.key}:assistant:${segment.messages[0].id}`,
            seq: segment.messages[0].seq,
            role: 'assistant',
            events: segment.messages,
            files: [],
          })
        }
      }
      if (item.stoppedAt && segments.at(-1)!.messages.length) {
        rows.push({ kind: 'trace', key: `${item.key}:stop`, seq: item.finishedSeq ?? item.seq, runId: item.runId, events: [], promotedCommentaryIds: [], active: false, stoppedAt: item.stoppedAt, backend: turnBackend })
      }
      if (mediaRow) rows.push(mediaRow)
      continue
    }
    const traceActive = !item.finishedAt && assistantEvents.length === 0
    // Commentary is public assistant progress while a turn is active. Private
    // reasoning stays in the trace, and commentary returns to the settled
    // trace after completion unless it was promoted into durable output.
    // A durable summary sits where its first streamed section appeared.
    const traceEvents = [...omitTerminalClaudeFinalCommentary(
      traceActive ? normalizedTrace.filter(event => event.phase !== 'commentary') : normalizedTrace,
      assistantEvents,
    )].sort((left, right) => activityEventSequence(left) - activityEventSequence(right) || left.seq - right.seq)
    const assistantRow: MessageRow | null = assistantEvents.length ? {
      kind: 'message',
      key: `${item.key}:assistant`,
      // Keep the row's identity anchor stable while streamed/final packets
      // arrive. Its live-edge placement uses displaySeq separately below.
      seq: assistantEvents[0].seq,
      role: 'assistant',
      events: assistantEvents,
      files: [],
    } : null
    // Commentary promoted by a stop was the live progress below the turn's
    // trace. It stays there, so the stop moves no row that was on screen.
    const belowTrace = Boolean(item.stoppedAt) && traceHasContent(traceEvents)
      && assistantEvents.every(event => event.type === 'reasoning_summary')
    if (assistantRow && !belowTrace) {
      rows.push(assistantRow)
      if (
        item.finishedAt
        && !item.stoppedAt
        && !item.failedAt
      ) {
        completedAssistantRows.push({
          row: assistantRow,
          mediaRow,
          displaySeq: Math.max(assistantEvents.at(-1)!.seq, item.finishedSeq ?? 0),
        })
      }
    }
    // A genuine stop is presented on the turn's trace, not as a separate row.
    if (item.stoppedAt || traceHasContent(traceEvents)) {
      rows.push({
        kind: 'trace',
        key: `${item.key}:trace`,
        seq: traceEvents[0]?.seq ?? item.finishedSeq ?? item.seq,
        events: traceEvents,
        promotedCommentaryIds: item.promotedCommentaryIds,
        runId: item.runId,
        ...(item.afterSeq != null ? { afterSeq: item.afterSeq } : {}),
        ...(item.throughSeq != null ? { throughSeq: item.throughSeq } : {}),
        active: traceActive,
        ...(item.stoppedAt ? { stoppedAt: item.stoppedAt } : {}),
        backend: turnBackend,
      })
    }
    if (assistantRow && belowTrace) rows.push(assistantRow)
    if (traceActive && currentTurn?.key === item.key) {
      const progress = activeTraceProgressEvents({ active: true, events: normalizedTrace })
      if (progress.length) {
        const visibleProgress = progress.slice(-ACTIVE_TRACE_PROGRESS_VISIBLE_LIMIT)
        liveProgress = {
          kind: 'progress',
          // Reuse the eventual assistant identity so FlashList updates this
          // live surface in place when the final response arrives.
          key: `${item.key}:assistant`,
          seq: progress.at(-1)!.seq,
          events: visibleProgress,
          hiddenCount: progress.length - visibleProgress.length,
        }
      }
    }
    if (mediaRow) rows.push(mediaRow)
  }
  // A successful answer is displayed where its terminal packet occurred,
  // while its row sequence remains anchored to the first streamed text for
  // recycling. Keep output media in the same presentation group so an
  // artifact emitted before turn_finished cannot float above its answer.
  // Keys and anchor sequences stay unchanged for stable FlashList recycling.
  const orderedRows = placeCompletedAssistantRows(rows, completedAssistantRows)

  // Live commentary belongs at the physical edge of the active turn. Keeping
  // it after lifecycle markers and already-positioned completed answers mirrors
  // Mac without allowing a successor's progress to reshuffle older rows.
  return liveProgress ? [...orderedRows, liveProgress] : orderedRows
}

const GEMINI_EXECUTOR_ERROR_LINE = /^\s*⚠\ufe0f?\s*agent executor error:\s*(.+)$/i
const GEMINI_TRANSIENT_BANNER_LINE = /^\s*⚠\ufe0f?\s*(there was a network issue connecting to the server,?\s*please try again\.?|our servers are experiencing high traffic right now,?\s*please try again(?: in a minute)?\.?|limit of concurrent requests reached(?:\s*\(\d+\))?,?\s*try again later\.?|temporary network error[^.\n]*\.?\s*please try again\.?|(?:model|service)(?:\s+is)?\s+(?:currently\s+|temporarily\s+)?(?:unavailable|overloaded)(?:[^.\n]{0,80}\.?)?|error\s*(?:429|500|502|503|504)\b.+|generating and executing:\s*.+)\s*$/i
const GEMINI_PERMANENT_ERROR = /\b(?:error\s*(?:400|401|403|404|422)|budget_exceeded|budget\b.*exhausted|authentication required|invalid_argument|permission_denied|unauthenticated|expected (?:pending )?tool step|not found in map|request would have ended on a model turn|exceeds the output limit|invalid conversation id|invalid antigravity|rejected the gemini request|requires a valid hub credential|cannot access the requested inference hub model)\b/i
const GEMINI_TRANSIENT_ERROR = /\b(?:error\s*(?:429|500|502|503|504)|502 bad gateway|503 service unavailable|504 gateway timeout|429 too many requests|500 internal server error|nvidia inference hub is unavailable|rate limit|overloaded|service unavailable|bad gateway|gateway timeout|internal server error|temporarily unavailable|unavailable|deadline[_ ]exceeded|resource_exhausted|too many requests|timed out|timeout|network issue|temporary network error|high traffic|concurrent requests|closed its connection|connection reset|connection closed|broken pipe|stream closed|socket hang up|eof)\b/i

function isTransientGeminiWarningBannerLine(line: string): boolean {
  const trimmed = line.trim()
  if (!trimmed.startsWith('⚠')) return false
  const match = GEMINI_EXECUTOR_ERROR_LINE.exec(trimmed) ?? GEMINI_TRANSIENT_BANNER_LINE.exec(trimmed)
  if (!match) return false
  const detail = match[1].trim()
  return Boolean(detail) && !GEMINI_PERMANENT_ERROR.test(detail) && GEMINI_TRANSIENT_ERROR.test(detail)
}

function stripRecoveredGeminiTransientBanners(
  assistant: Event[],
  trace: Event[],
  turnSettledOrFailed: boolean,
): Event[] {
  if (!assistant.some(event => event.type === 'assistant_text' && Boolean(event.text?.includes('⚠')))) {
    return assistant
  }
  let latestActivitySeq = -1
  for (const event of trace) {
    if (
      event.type === 'reasoning_summary'
      || event.type === 'reasoning_text'
      || event.type === 'reasoning_delta'
      || event.type === 'tool_started'
      || event.type === 'tool_finished'
    ) {
      latestActivitySeq = Math.max(latestActivitySeq, eventEndSeq(event))
    }
  }
  for (const event of assistant) {
    if (event.type !== 'assistant_text') {
      latestActivitySeq = Math.max(latestActivitySeq, eventEndSeq(event))
      continue
    }
    const text = event.text ?? ''
    if (!text.includes('⚠') || text.split('\n').some(line => line.trim() && !isTransientGeminiWarningBannerLine(line))) {
      latestActivitySeq = Math.max(latestActivitySeq, eventEndSeq(event))
    }
  }
  const filtered: Event[] = []
  for (const event of assistant) {
    if (event.type !== 'assistant_text' || !event.text?.includes('⚠')) {
      filtered.push(event)
      continue
    }
    if (!turnSettledOrFailed && latestActivitySeq <= eventEndSeq(event)) {
      filtered.push(event)
      continue
    }
    const lines = event.text.split('\n')
    const kept = lines.filter(line => !isTransientGeminiWarningBannerLine(line))
    if (kept.length === lines.length) {
      filtered.push(event)
      continue
    }
    const remaining = kept.join('\n').trim()
    if (remaining) filtered.push({ ...event, text: remaining })
  }
  return filtered
}

function jobOccurrenceIdentity(event: Event): string {
  const explicit = event.job_occurrence_id?.trim()
  if (explicit) return `id:${explicit.slice(0, 160)}`
  const scheduledAt = event.job_scheduled_run_at ?? event.job?.scheduled_run_at
  if (scheduledAt != null && Number.isFinite(Number(scheduledAt))) return `scheduled:${Number(scheduledAt).toFixed(6)}`
  const iso = event.job_scheduled_run_at_iso?.trim() || event.job?.scheduled_run_at_iso?.trim()
  return iso ? `scheduled-iso:${iso.slice(0, 160)}` : ''
}

/**
 * Relocate completed answers without repeatedly scanning and splicing the full
 * transcript. Each answer belongs immediately before the first remaining row
 * whose presentation sequence reaches its terminal packet; answers that share
 * an edge retain the legacy last-processed-first behavior. Media moves as one
 * adjacent group with its answer while the row identities and anchor sequences
 * remain unchanged for FlashList.
 */
function placeCompletedAssistantRows(
  rows: TimelineRow[],
  completed: Array<{ row: MessageRow; mediaRow: MediaRow | null; displaySeq: number }>,
): TimelineRow[] {
  if (!completed.length) return rows
  const rowKeys = new Set(rows.map(row => row.key))
  const placements = completed
    .map((value, order) => ({ ...value, order }))
    .filter(value => rowKeys.has(value.row.key))
    .sort((left, right) => left.displaySeq - right.displaySeq || right.order - left.order)
  if (!placements.length) return rows

  const relocatedKeys = new Set<string>()
  for (const placement of placements) {
    relocatedKeys.add(placement.row.key)
    if (placement.mediaRow) relocatedKeys.add(placement.mediaRow.key)
  }

  const ordered: TimelineRow[] = []
  let placementIndex = 0
  const appendPlacement = () => {
    const placement = placements[placementIndex++]!
    ordered.push(placement.row)
    if (placement.mediaRow) ordered.push(placement.mediaRow)
  }
  for (const row of rows) {
    if (relocatedKeys.has(row.key)) continue
    while (
      placementIndex < placements.length
      && placements[placementIndex]!.displaySeq <= row.seq
    ) appendPlacement()
    ordered.push(row)
  }
  while (placementIndex < placements.length) appendPlacement()
  return ordered
}

function promoteNativeSteerCommentary(turn: Turn): void {
  promoteInterruptedCommentary(turn)
}

function promoteInterruptedCommentary(turn: Turn): void {
  const commentary = turn.trace.filter(event => (
    event.type === 'reasoning_summary'
    && event.phase === 'commentary'
    && Boolean(event.text?.trim())
  ))
  if (!commentary.length) return

  const promotedIds = new Set(commentary.map(event => event.id))
  turn.trace = turn.trace.filter(event => !promotedIds.has(event.id))
  turn.promotedCommentaryIds = [...new Set([
    ...turn.promotedCommentaryIds,
    ...promotedIds,
  ])]
  const assistantIds = new Set(turn.assistant.map(event => event.id))
  for (const event of commentary) {
    if (assistantIds.has(event.id)) continue
    turn.assistant.push(event)
    assistantIds.add(event.id)
  }
  turn.assistant.sort((left, right) => left.seq - right.seq)
}

/** Empty transport-only history must never replace a displayable live tail. */
export function projectPresentableHistory(events: Event[], knownFiles: AgentFile[], backend?: Backend | null): TimelineRow[] | null {
  const rows = projectTimeline(events, knownFiles, backend)
  return rows.length ? rows : null
}

export const ACTIVE_TRACE_PROGRESS_VISIBLE_LIMIT = 20

/**
 * Match the Mac live edge: only explicit commentary is assistant-facing live
 * progress. Private reasoning remains available in the trace disclosure.
 */
export function activeTraceProgressEvents(
  row: Pick<TraceRow, 'active' | 'events'>,
): Event[] {
  if (!row.active) return []
  return row.events.filter(event => (
    event.type === 'reasoning_summary'
    && event.phase === 'commentary'
    && Boolean(event.text?.trim())
  ))
}

export function activeTraceProgress(row: TraceRow): Event | null {
  return activeTraceProgressEvents(row).at(-1) ?? null
}

export function isHandoffDigestEvent(event: Event): boolean {
  return Boolean(event.digest_job_id)
    && (event.purpose === 'handoff_digest' || event.type.startsWith('handoff_digest_'))
}

export function rowText(row: TimelineRow): string {
  if (row.kind === 'message' && row.role === 'assistant' && row.events.every(event => event.delta === true)) return row.events.map(messageText).join('')
  if (row.kind === 'message') return row.events.map(messageText).map(value => value.trim()).filter(Boolean).join('\n\n')
  if (row.kind === 'trace') return row.events.map(messageText).filter(Boolean).join('\n')
  if (row.kind === 'progress') return row.events.map(messageText).map(value => value.trim()).filter(Boolean).join('\n\n')
  if (row.kind === 'system') return messageText(row.event)
  if (row.kind === 'job') {
    const latest = latestJobDisplayEvent(row.events)
    return latest ? messageText(latest) || row.title : row.title
  }
  return row.files.map(file => file.title || file.filename).join(', ')
}

export interface JobResultPresentation {
  detail: string
  preview: string
  structured: boolean
}

const JOB_PREVIEW_CHARACTER_LIMIT = 240

/** Keep machine output useful on a phone without discarding its full detail. */
export function jobResultPresentation(event: Event): JobResultPresentation {
  const finished = event.type === 'turn_finished' && event.stopped !== true && !event.exit_code
  const detail = messageText(event).trim() || (finished
    ? 'Scheduled job finished without output.'
    : 'Scheduled job started. Waiting for agent output.')
  const structured = parseStructuredResult(detail)
  if (structured != null) {
    return {
      detail: JSON.stringify(structured, null, 2),
      preview: structuredJobPreview(structured),
      structured: true,
    }
  }
  return {
    detail,
    preview: truncateJobPreview(detail.replace(/\s+/g, ' ').trim()),
    structured: false,
  }
}

export interface JobDisplaySelection {
  latest: Event | null
  latestSource: Event | null
  previous: Event[]
  updates: Event[]
}

/**
 * Prefer the semantic summary without rendering the same run output again in
 * history. Run identity, rather than result text, still owns normal dedupe.
 */
export function jobDisplaySelection(events: Event[]): JobDisplaySelection {
  const updates = jobDisplayEvents(events)
  const newestUpdate = updates.at(-1)
  const summary = [...events].reverse().find(event =>
    event.type === 'job_summary' && Boolean(messageText(event).trim())
  )
  if (!summary || (newestUpdate && summary.seq < newestUpdate.seq)) {
    const latest = newestUpdate ?? events.at(-1) ?? null
    return {
      latest,
      latestSource: latest,
      previous: newestUpdate ? updates.slice(0, -1) : [],
      updates,
    }
  }

  const summaryText = normalizeAssistantOutput(messageText(summary))
  let duplicateIndex = -1
  for (let index = updates.length - 1; index >= 0; index -= 1) {
    if (normalizeAssistantOutput(messageText(updates[index])) === summaryText) {
      duplicateIndex = index
      break
    }
  }
  return {
    latest: summary,
    latestSource: duplicateIndex >= 0 ? updates[duplicateIndex] : summary,
    previous: updates.filter((_event, index) => index !== duplicateIndex),
    updates,
  }
}

/** Prefer the server's semantic summary when it covers the newest job state. */
export function latestJobDisplayEvent(events: Event[]): Event | null {
  return jobDisplaySelection(events).latest
}

export function jobRunCount(events: Event[]): number {
  const runFirstSeq = new Map<string, number>()
  let reported = 0
  let reportedAtSeq = 0
  for (const event of events) {
    const runId = String(event.run_id || '').trim()
    if (runId) {
      const current = runFirstSeq.get(runId)
      if (current == null || event.seq < current) runFirstSeq.set(runId, event.seq)
    }
    for (const candidate of [event.job_run_count, event.job?.run_count]) {
      if (
        typeof candidate === 'number'
        && Number.isFinite(candidate)
        && candidate >= 0
        && event.seq >= reportedAtSeq
      ) {
        reported = Math.floor(candidate)
        reportedAtSeq = event.seq
      }
    }
  }
  const runsAfterSummary = reportedAtSeq
    ? [...runFirstSeq.values()].filter(seq => seq > reportedAtSeq).length
    : 0
  return Math.max(runFirstSeq.size, reported + runsAfterSummary)
}

export function jobDisplayEvents(events: Event[]): Event[] {
  const standalone: Event[] = []
  const byRun = new Map<string, Event>()
  for (const event of events) {
    const runId = String(event.run_id || '').trim()
    if (!runId) {
      if (jobDisplayPriority(event)) standalone.push(event)
      continue
    }
    const priority = jobDisplayPriority(event)
    if (!priority) continue
    const current = byRun.get(runId)
    const currentPriority = current ? jobDisplayPriority(current) : 0
    if (!current || priority > currentPriority || priority === currentPriority && event.seq >= current.seq) {
      byRun.set(runId, event)
    }
  }
  return [...standalone, ...byRun.values()].sort((left, right) => left.seq - right.seq)
}

/** Merge lazy and bundled run history newest-first without duplicate attempts. */
export function mergeJobHistoryEvents(...groups: Event[][]): Event[] {
  const byRun = new Map<string, Event>()
  for (const event of groups.flat()) {
    const key = jobRunIdentity(event) ?? `event:${event.id}`
    const current = byRun.get(key)
    if (!current || event.seq > current.seq) byRun.set(key, event)
  }
  return [...byRun.values()].sort((left, right) => right.seq - left.seq)
}

/**
 * Stable identity shared by bundled timeline events and the server's
 * synthesized lazy-history representatives. Runless scheduler attempts use
 * their authoritative lifecycle sequence because their transport IDs differ.
 */
export function jobRunIdentity(event: Event): string | null {
  const runId = String(
    event.job_status_run_id
    || event.job_latest_status_run_id
    || event.job_latest_run_id
    || event.run_id
    || ''
  ).trim()
  if (runId) return `run:${runId}:status:${jobStatusSequence(event)}`
  if (!jobStatusEvent(event) && jobDisplayPriority(event) <= 0) return null
  const jobId = String(event.job_id || '').trim()
  if (!jobId) return `event:${event.id}`
  return `status:${jobId}:${jobStatusSequence(event)}`
}

export type JobRunStatusTone = 'completed' | 'running' | 'queued' | 'stopped' | 'error' | 'updated'
export interface JobRunStatus { label: string; tone: JobRunStatusTone }

export function latestJobStatusEvent(events: Event[]): Event | null {
  interface Candidate {
    event: Event
    statusSeq: number
    terminal: boolean
    authoritative: boolean
  }
  const byRun = new Map<string, Candidate>()
  const standalone: Candidate[] = []
  for (const event of [...events].sort((left, right) => left.seq - right.seq)) {
    if (!jobStatusEvent(event)) continue
    const runId = String(
      event.job_status_run_id
      || event.job_latest_status_run_id
      || event.job_latest_run_id
      || event.run_id
      || ''
    ).trim()
    const statusSeq = jobStatusSequence(event)
    const tone = jobRunStatus(event).tone
    const candidate: Candidate = {
      event,
      statusSeq,
      terminal: tone === 'completed' || tone === 'error' || tone === 'stopped',
      authoritative: event.type === 'job_summary',
    }
    if (!runId) {
      standalone.push(candidate)
      continue
    }
    const current = byRun.get(runId)
    if (candidate.authoritative) {
      if (
        !current
        || statusSeq > current.statusSeq
        || (statusSeq === current.statusSeq && !current.authoritative)
      ) byRun.set(runId, candidate)
      continue
    }
    // A new turn_started is an explicit attempt boundary, even when a backend
    // reuses its run ID. By contrast job_ran/job_started can arrive after a
    // fast terminal event and must not regress that attempt to "Running."
    if (event.type === 'turn_started') {
      byRun.set(runId, candidate)
    } else if (
      !current
      || (candidate.terminal && statusSeq >= current.statusSeq)
      || (!current.terminal && statusSeq >= current.statusSeq)
    ) {
      byRun.set(runId, candidate)
    }
  }
  return [...byRun.values(), ...standalone].reduce<Candidate | null>((latest, candidate) => {
    if (!latest || candidate.statusSeq > latest.statusSeq) return candidate
    if (candidate.statusSeq === latest.statusSeq && candidate.authoritative && !latest.authoritative) return candidate
    return latest
  }, null)?.event ?? null
}

export function jobRunStatus(event: Event, presentation = jobResultPresentation(event)): JobRunStatus {
  if (isTimelineError(event) || event.type === 'job_error') return { label: 'Failed', tone: 'error' }
  if (event.type === 'turn_stopped') return { label: 'Stopped', tone: 'stopped' }
  const genericStatus = typeof event.status === 'string' ? event.status.trim() : ''
  const status = (
    event.job_status
    || event.job_latest_status
    || event.job_run_status
    || genericStatus
  ).toLowerCase()
  if (['failed', 'error'].includes(status)) return { label: 'Failed', tone: 'error' }
  if (['stopped', 'cancelled', 'canceled'].includes(status)) return { label: 'Stopped', tone: 'stopped' }
  if (status === 'deferred' || event.type === 'job_deferred') return { label: 'Deferred', tone: 'queued' }
  if (
    ['running', 'active', 'started'].includes(status)
    || event.type === 'turn_started'
    || event.type === 'job_started'
    || event.type === 'job_ran'
  ) return { label: 'Running', tone: 'running' }
  if (['queued', 'pending'].includes(status)) return { label: 'Queued', tone: 'queued' }
  if (
    ['completed', 'complete', 'succeeded', 'success', 'done'].includes(status)
    || event.type === 'turn_finished'
    || event.type === 'job_finished'
  ) return { label: 'Completed', tone: 'completed' }
  if (presentation.structured) {
    try {
      const parsed = JSON.parse(presentation.detail) as Record<string, unknown>
      const structuredStatus = String(parsed.status || parsed.queue_status || '').trim().toLowerCase()
      if (['failed', 'error'].includes(structuredStatus)) return { label: 'Failed', tone: 'error' }
      if (['stopped', 'cancelled', 'canceled'].includes(structuredStatus)) return { label: 'Stopped', tone: 'stopped' }
      if (structuredStatus === 'deferred') return { label: 'Deferred', tone: 'queued' }
      if (['running', 'active', 'started'].includes(structuredStatus)) return { label: 'Running', tone: 'running' }
      if (['queued', 'pending'].includes(structuredStatus)) return { label: 'Queued', tone: 'queued' }
      if (['completed', 'complete', 'succeeded', 'success', 'done'].includes(structuredStatus)) {
        return { label: 'Completed', tone: 'completed' }
      }
    } catch { /* Structured presentation is best-effort UI data. */ }
  }
  return { label: 'Updated', tone: 'updated' }
}

function jobDisplayPriority(event: Event): number {
  if (isTimelineError(event) || event.type === 'turn_stopped' || event.type === 'job_error') return 5
  if (event.type === 'turn_finished' && messageText(event).trim()) return 4
  if (event.type === 'assistant_text' && messageText(event).trim()) return 3
  if (event.type === 'job_finished') return 3
  if (event.type === 'job_deferred') return 2
  if (event.type === 'job_ran' || event.type === 'job_started') return 2
  // A completed run that ended without output is shown by its end: it ties with the job marker
  // (the later event wins) and stays below 3, so a run's output still outranks it.
  if (event.type === 'turn_finished' && event.stopped !== true && !event.exit_code) return 2
  if (event.type === 'turn_started') return 1
  return 0
}

function jobStatusEvent(event: Event): boolean {
  if (
    event.job_status?.trim()
    || event.job_latest_status?.trim()
    || event.job_run_status?.trim()
  ) return true
  if (isTimelineError(event)) return true
  return [
    'job_ran', 'job_started', 'job_deferred', 'job_finished', 'job_error',
    'turn_started', 'turn_finished', 'turn_stopped',
  ].includes(event.type)
}

function jobStatusSequence(event: Event): number {
  for (const value of [
    event.job_run_status_seq,
    event.job_status_seq,
    event.job_latest_status_seq,
    event.seq,
  ]) {
    if (typeof value === 'number' && Number.isFinite(value)) return value
  }
  return event.seq
}

function normalizeAssistantOutput(value: string): string {
  return value.replace(/\s+/g, ' ').trim()
}

function parseStructuredResult(value: string): Record<string, unknown> | unknown[] | null {
  const first = value[0]
  if (first !== '{' && first !== '[') return null
  try {
    const parsed: unknown = JSON.parse(value)
    return parsed != null && typeof parsed === 'object'
      ? parsed as Record<string, unknown> | unknown[]
      : null
  } catch {
    return null
  }
}

function structuredJobPreview(value: Record<string, unknown> | unknown[]): string {
  if (Array.isArray(value)) return `Structured result · ${value.length} ${value.length === 1 ? 'item' : 'items'}`
  const fields: Array<[string, string]> = [
    ['error', 'Error'],
    ['status', 'Status'],
    ['queue_status', 'Queue'],
    ['collector', 'Collector'],
    ['collector_status', 'Collector status'],
    ['mode', 'Mode'],
    ['next_collector', 'Next collector'],
    ['message', 'Message'],
  ]
  const parts: string[] = []
  for (const [key, label] of fields) {
    const scalar = jobScalar(value[key])
    if (!scalar) continue
    parts.push(`${label}: ${scalar}`)
    if (parts.length === 3) break
  }
  if (parts.length) return truncateJobPreview(parts.join(' · '))
  const count = Object.keys(value).length
  return `Structured result · ${count} ${count === 1 ? 'field' : 'fields'}`
}

function jobScalar(value: unknown): string {
  if (typeof value !== 'string' && typeof value !== 'number' && typeof value !== 'boolean') return ''
  const compact = String(value).replace(/[_\s]+/g, ' ').trim()
  if (!compact) return ''
  const readable = compact.length > 1 ? `${compact[0].toUpperCase()}${compact.slice(1)}` : compact.toUpperCase()
  return truncateJobPreview(readable, 72)
}

function truncateJobPreview(value: string, limit = JOB_PREVIEW_CHARACTER_LIMIT): string {
  if (value.length <= limit) return value
  return `${value.slice(0, Math.max(0, limit - 1)).trimEnd()}…`
}

export function eventErrorText(event: Event): string {
  for (const value of [event.error, event.message, event.output, event.text]) {
    if (typeof value === 'string') {
      if (value.length > 0) return value
      continue
    }
    if (value != null) {
      try { return JSON.stringify(value) } catch { return String(value) }
    }
  }
  return ''
}

export function isTimelineError(event: Event): boolean {
  if (traces.has(event.type)) return false
  if (event.type === 'turn_finished' && event.stopped !== true && typeof event.exit_code === 'number' && event.exit_code !== 0) return true
  const hasErrorPayload = typeof event.error === 'string' ? event.error.trim().length > 0 : event.error != null
  return event.type === 'error' || event.type.endsWith('_error') || event.is_error === true || hasErrorPayload
}

export function providerInteractionAuditKey(event: Event): string | null {
  const match = /^(claude|codex|cursor|gemini|opencode)_interaction_(?:requested|resolved)$/.exec(event.type)
  if (!match) return null
  const runKey = event.run_id?.trim() || event.turn_id?.trim() || 'session'
  return `provider-interaction-audit:${match[1]}:${runKey}`
}

export interface ProviderInteractionAuditEntry {
  id: string
  latest: Event
  requested?: Event
  resolved?: Event
  label: string
  status: string
}

export interface ProviderInteractionAuditSummary {
  requestCount: number
  resolvedCount: number
  entries: ProviderInteractionAuditEntry[]
}

/**
 * Fold transport retries and request/resolution packets by the provider's
 * durable interaction identity. Newest entries appear first, matching Mac,
 * while the active approval shelf remains the only actionable surface.
 */
export function providerInteractionAuditSummary(events: readonly Event[]): ProviderInteractionAuditSummary {
  const grouped = new Map<string, Omit<ProviderInteractionAuditEntry, 'label' | 'status'>>()
  for (const event of [...events].sort((left, right) => left.seq - right.seq)) {
    const id = event.interaction_id?.trim() || event.interaction?.id?.trim() || event.id
    const existing = grouped.get(id)
    const entry = existing
      ? { ...existing, latest: event.seq >= existing.latest.seq ? event : existing.latest }
      : { id, latest: event }
    if (event.type.endsWith('_interaction_requested')) entry.requested = event
    if (event.type.endsWith('_interaction_resolved')) entry.resolved = event
    grouped.set(id, entry)
  }
  const entries = [...grouped.values()]
    .sort((left, right) => right.latest.seq - left.latest.seq)
    .map(entry => ({
      ...entry,
      label: providerInteractionAuditLabel(entry),
      status: providerInteractionAuditStatus(entry),
    }))
  return {
    requestCount: entries.filter(entry => entry.requested).length,
    resolvedCount: entries.filter(entry => entry.resolved).length,
    entries,
  }
}

function providerInteractionAuditLabel(entry: Pick<ProviderInteractionAuditEntry, 'latest' | 'requested' | 'resolved'>): string {
  const event = entry.requested ?? entry.resolved ?? entry.latest
  const method = event.interaction?.method || event.request_method || ''
  const normalized = method.toLowerCase()
  if (normalized.includes('commandexecution') || normalized.includes('command_execution')) return 'Command approval'
  if (normalized.includes('filechange') || normalized.includes('applypatch') || normalized.includes('file_change')) return 'File change approval'
  if (normalized.includes('requestuserinput') || normalized.includes('user_input')) return 'User input request'
  if (normalized.includes('elicitation') || normalized.includes('mcp')) return 'MCP input request'
  if (normalized.includes('permission')) return 'Permission approval'
  if (normalized.includes('tool')) return 'Tool approval'
  if (normalized.includes('approval') || normalized.includes('requestapproval')) return 'Approval request'
  return 'Interaction request'
}

function providerInteractionAuditStatus(entry: Pick<ProviderInteractionAuditEntry, 'resolved'>): string {
  if (!entry.resolved) return 'Requested'
  const resolution = entry.resolved.resolution?.trim()
  if (!resolution || resolution.toLowerCase() === 'answered') return 'Resolved'
  const readable = resolution.replaceAll('_', ' ').replace(/\b\w/g, match => match.toUpperCase())
  return `Resolved · ${readable}`
}

export function isNativeSteerSupersession(event: Pick<Event, 'type' | 'native_steer' | 'superseded_by_run_id'>): boolean {
  return event.type === 'turn_stopped'
    && (event.native_steer === true || Boolean(event.superseded_by_run_id))
}

export function isCompactionStartedEvent(type: string): boolean {
  return type === 'codex_compaction_started' || type === 'claude_compaction_started'
}

export function isCompactionCompletedEvent(type: string): boolean {
  return type === 'codex_compaction_completed' || type === 'claude_compaction_completed'
}

export function isCompactionLifecycleKey(key: string): boolean {
  return key.startsWith('codex:compaction:') || key.startsWith('claude:compaction:')
}

/**
 * Match the server/Mac semantic identity for durable provider lifecycle markers.
 * Automatic compaction can happen more than once inside one provider turn;
 * the transcript needs one latest marker for that logical turn, not one card
 * for every underlying compaction item. Claude and Codex use distinct prefixes.
 */
export function codexLifecycleSemanticKey(
  event: Pick<Event, 'type' | 'compaction_id' | 'operation_id' | 'turn_id' | 'item_id' | 'id' | 'seq'>,
): string | null {
  if (event.type === 'codex_goal_budget_limited') return 'codex:goal-budget'
  if (!isCompactionStartedEvent(event.type) && !isCompactionCompletedEvent(event.type)) return null
  const provider = event.type.startsWith('claude_') ? 'claude' : 'codex'
  const compactionId = event.compaction_id?.trim()
  if (compactionId) return `${provider}:compaction:${compactionId}`
  const operationId = event.operation_id?.trim()
  if (operationId) return `${provider}:compaction:${operationId}`
  const nativeId = event.turn_id?.trim()
    || event.item_id?.trim()
    || event.id?.trim()
    || String(event.seq)
  return `${provider}:compaction:${nativeId}`
}

function codexLifecycleEventPriority(event: Event): number {
  if (isCompactionCompletedEvent(event.type)) return 20
  if (isCompactionStartedEvent(event.type)) return 10
  return 0
}

/**
 * A user follow-up delivered into a run that keeps going: a native Codex goal steer, or a
 * message injected into a working Claude turn. The run's owner, trace and tasks continue; the
 * timeline only starts a new display slice at the message.
 */
export function isNativeSteerEvent(event: Event): boolean {
  return event.type === 'turn_steered'
    && event.native_steer === true
    && event.provider_user_authored === true
    && Boolean(event.run_id?.trim())
}

export function isPublicCommentary(event: Event): boolean {
  return (event.type === 'reasoning_summary' || event.type === 'assistant_text')
    && event.phase === 'commentary'
    && Boolean(event.text?.trim())
}

/**
 * A server from before 2026-11-28 stored each Cursor thought as commentary,
 * and its chats keep those events. Since then a thought has no phase and the
 * server puts `backend` on its own Cursor commentary (the provider-retry
 * notice). So in a Cursor turn, commentary without `backend` is a thought:
 * this returns it without the phase, and it stays in the trace. `backend` is
 * the turn's; Codex and OpenCode write their public commentary without one.
 */
export function cursorThoughtEvent(event: Event, backend: Backend | null | undefined): Event {
  if (backend !== 'cursor' || event.type !== 'reasoning_summary' || event.phase !== 'commentary' || event.backend) return event
  let thought = cursorThoughtEvents.get(event)
  if (!thought) {
    thought = { ...event, phase: null }
    cursorThoughtEvents.set(event, thought)
  }
  return thought
}

/** A completed summary keeps the place where its first live text appeared. */
export function activityEventSequence(event: Event): number {
  if ((event.type === 'reasoning_summary' || event.type === 'reasoning_text' || event.type === 'reasoning_delta') && Number.isSafeInteger(event.reasoning_after_seq)
    && event.reasoning_after_seq! >= 0 && event.reasoning_after_seq! < event.seq) return event.reasoning_after_seq! + 0.5
  return event.seq
}

const claudeTerminalBookkeepingTypes = new Set([
  'raw_event', 'process_started', 'provider_session', 'cwd_fallback',
  'history_imported', 'backend_changed', 'artifact_error', 'session_created',
  'idle_warning', 'code_diff',
])

/**
 * Claude streams every TextBlock before its authoritative ResultMessage. The
 * terminal TextBlock(s) can therefore be present both as commentary and as
 * the final answer. Remove only the shortest contiguous Claude commentary
 * suffix after the last tool whose normalized text exactly equals that final
 * result. Terminal bookkeeping is retained in place and ignored for matching.
 * This deliberately leaves earlier repetitions, nonmatching updates,
 * interrupted output, and Codex commentary untouched.
 */
export function omitTerminalClaudeFinalCommentary(events: Event[], finalEvents: Event[]): Event[] {
  const final = [...finalEvents].reverse().find(event =>
    event.type === 'turn_finished'
    && event.backend === 'claude'
    && Boolean(event.result_text?.trim()),
  )
  const finalText = normalizeAssistantOutput(final?.result_text ?? '')
  if (!finalText || events.length === 0) return events

  let lastToolIndex = -1
  for (let index = 0; index < events.length; index += 1) {
    if (events[index].type === 'tool_started' || events[index].type === 'tool_finished') {
      lastToolIndex = index
    }
  }

  let suffix = ''
  const matchedIndexes: number[] = []
  for (let index = events.length - 1; index > lastToolIndex; index -= 1) {
    const event = events[index]
    if (event.id === final?.id) continue
    if (claudeTerminalBookkeepingTypes.has(event.type)) continue
    if (
      !isPublicCommentary(event)
      || event.backend !== 'claude'
    ) return events
    const text = normalizeAssistantOutput(event.text ?? '')
    if (!text) return events
    matchedIndexes.push(index)
    suffix = suffix ? `${text} ${suffix}` : text
    if (suffix === finalText) {
      const matched = new Set(matchedIndexes)
      return events.filter((_candidate, candidateIndex) => !matched.has(candidateIndex))
    }
    if (!finalText.endsWith(suffix)) return events
  }
  return events
}

function traceHasContent(events: Event[]): boolean {
  return events.some(event => [
    'reasoning_summary', 'reasoning_text', 'tool_started', 'tool_finished', 'idle_warning', 'artifact_error', 'code_diff',
  ].includes(event.type) || messageText(event).trim())
}

function appendAssistant(turn: Turn, event: Event, candidate: string, aggregate: boolean): void {
  const normalized = candidate.replace(/\s+/g, ' ').trim()
  if (!normalized || turn.assistantNormalizedSet.has(normalized)) return
  if (aggregate && normalizedAggregateCovers(turn.assistantNormalizedSet, normalized)) {
    turn.assistant.splice(0, turn.assistant.length, event)
    turn.assistantNormalizedSet.clear()
    turn.assistantNormalizedSet.add(normalized)
    return
  }
  turn.assistant.push(event)
  turn.assistantNormalizedSet.add(normalized)
}

function normalizedAggregateCovers(previous: Set<string>, aggregate: string): boolean {
  if (!previous.size) return false
  for (const part of previous) {
    if (!aggregate.includes(part)) return false
  }
  return true
}

function isImportedHistoryTurn(event: Event): boolean {
  return event.type === 'turn_started'
    && Boolean(event.run_id)
    && (event.run_id?.startsWith('import_') === true || event.imported === true)
}

const CONTEXT_DIGEST_HEADINGS = ['# AgentsDock Context Digest', '# ZenithDock Context Digest']

function digestBody(event: Event): string {
  if (event.type !== 'turn_started') return ''
  const prompt = event.prompt?.trim() || ''
  return CONTEXT_DIGEST_HEADINGS.some(heading => prompt.startsWith(heading)) ? prompt : ''
}

function isDigestDeliveryTurn(event: Event): boolean {
  return event.purpose === 'handoff_digest_delivery' || Boolean(digestBody(event))
}

function isInternalDeliveryTurn(event: Event): boolean {
  return isDigestDeliveryTurn(event)
    || event.purpose === 'cross_chat_handoff_delivery'
    || event.purpose === 'chat_mailbox_wake'
}

/** Match the server/Mac semantic identity for cross-chat lifecycle packets. */
export function crossChatSemanticKey(event: Event): string | null {
  if (isAsyncCrossChatMessage(event)) {
    const envelopeId = event.cross_chat_envelope_id?.trim() || event.handoff_id?.trim() || event.message_id?.trim()
    return envelopeId ? `cross-chat:handoff:${envelopeId}` : null
  }
  if (!event.type.startsWith('cross_chat_')) return null
  const exchangeId = crossChatExchangeId(event)
  if (exchangeId && event.type.startsWith('cross_chat_exchange_')) {
    return `cross-chat-exchange:${exchangeId}`
  }
  const watchId = event.watch_id?.trim()
  if (watchId && event.type.startsWith('cross_chat_watch_')) return `cross-chat:watch:${watchId}`
  const handoffId = event.handoff_id?.trim() || event.correlation_id?.trim()
  if (handoffId) return `cross-chat:handoff:${handoffId}`
  if (watchId) return `cross-chat:watch:${watchId}`
  return null
}

/** Only the exact negotiated one-way protocol uses independent message cards. */
export function isAsyncCrossChatMessage(event: Event): boolean {
  return event.conversation_mode === 'async_route_v1'
    && (/^chat_conversation_message_(registered|received|queued|started|delivered|cancelled|failed)$/u.test(event.type)
      || event.delivery_mode === 'mailbox' && /^chat_conversation_message_(mailbox_migrated|read|deleted)$/u.test(event.type))
}

export function isChatMailboxEvent(event: Event): boolean {
  return event.conversation_mode === 'async_route_v1' && event.delivery_mode === 'mailbox'
    && /^chat_conversation_message_(registered|received|mailbox_migrated|read|cancelled|deleted)$/u.test(event.type)
}

function crossChatExchangeId(event: Event): string {
  return event.exchange_id?.trim() || event.cross_chat_exchange_id?.trim() || ''
}

function crossChatTerminalStatus(event: Event): NonNullable<Event['exchange_status']> | null {
  const status = event.exchange_status
  if (status === 'completed' || status === 'failed' || status === 'cancelled' || status === 'expired') return status
  // Only exchange-summary packets can infer terminal exchange state. A
  // failed/cancelled/expired leg is terminal for that leg, but treating it as
  // terminal for the whole exchange can incorrectly disable later replies.
  if (event.type === 'cross_chat_exchange_completed') return 'completed'
  if (event.type === 'cross_chat_exchange_failed') return 'failed'
  if (event.type === 'cross_chat_exchange_cancelled') return 'cancelled'
  if (event.type === 'cross_chat_exchange_expired') return 'expired'
  return null
}

function crossChatEventWithStatus(
  event: Event,
  status: NonNullable<Event['exchange_status']>,
): Event {
  if (event.exchange_status === status) return event
  let byStatus = terminalNormalizedCrossChatEvents.get(event)
  if (!byStatus) {
    byStatus = new Map()
    terminalNormalizedCrossChatEvents.set(event, byStatus)
  }
  const cached = byStatus.get(status)
  if (cached) return cached
  const normalized = { ...event, exchange_status: status }
  byStatus.set(status, normalized)
  return normalized
}

function crossChatEventWithInboxState(
  event: Event,
  inboxState: NonNullable<Event['inbox_state']>,
): Event {
  if (event.inbox_state === inboxState) return event
  let byState = inboxNormalizedCrossChatEvents.get(event)
  if (!byState) {
    byState = new Map()
    inboxNormalizedCrossChatEvents.set(event, byState)
  }
  const cached = byState.get(inboxState)
  if (cached) return cached
  const normalized = { ...event, inbox_state: inboxState }
  byState.set(inboxState, normalized)
  return normalized
}

function digestDisplayPriority(event: Event): number {
  if (event.type === 'handoff_digest_error') return 50
  if (event.type === 'handoff_digest_sent' || event.type === 'handoff_digest_received') return 40
  if (event.type === 'handoff_digest_ready' || event.type === 'handoff_digest_submitted') return 30
  if (event.type === 'handoff_digest_started') return 20
  return event.purpose === 'handoff_digest' ? 10 : 0
}

/** Longest length `k` where `prev` ends with `next.slice(0, k)`, computed in O(|next|) via KMP. */
function suffixPrefixOverlap(prev: string, next: string): number {
  if (!prev.length || !next.length) return 0
  const pi = new Int32Array(next.length)
  for (let i = 1, j = 0; i < next.length; i += 1) {
    while (j > 0 && next.charCodeAt(i) !== next.charCodeAt(j)) j = pi[j - 1]!
    if (next.charCodeAt(i) === next.charCodeAt(j)) {
      j += 1
      pi[i] = j
    }
  }
  let matched = 0
  const start = Math.max(0, prev.length - next.length)
  for (let i = start; i < prev.length; i += 1) {
    const code = prev.charCodeAt(i)
    while (matched > 0 && code !== next.charCodeAt(matched)) matched = pi[matched - 1]!
    if (code === next.charCodeAt(matched)) matched += 1
    if (matched === next.length && i + 1 < prev.length) matched = pi[matched - 1]!
  }
  return matched
}
