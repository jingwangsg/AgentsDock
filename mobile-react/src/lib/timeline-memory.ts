import type { AgentFile, CodexPendingInteraction, Event, JsonValue, Snapshot } from '../types'
import { stripInjectedProviderAuthority } from './format'
import { eventEndSeq, eventsEndSeq } from './history'
import { boundImportedCrossChatDeliveryPrompt } from './imported-cross-chat-delivery'
import { isNativeSteerEvent } from './timeline'
import { rollupDroppedTraceCounts } from './trace-detail'

export const LIVE_TIMELINE_EVENT_LIMIT = 720
export const HISTORY_WINDOW_EVENT_LIMIT = 2_400
export const TIMELINE_CHARACTER_BUDGET = 8_000_000
export const HISTORY_TIMELINE_CHARACTER_BUDGET = 16_000_000
export const IN_MEMORY_SNAPSHOT_LIMIT = 4

const MESSAGE_FIELD_LIMIT = 48_000
const TRACE_FIELD_LIMIT = 8_000
const FILE_TEXT_LIMIT = 12_000
const TIMELINE_LABEL_LIMIT = 1_000
const TRUNCATION_SUFFIX = '\n\n[Content truncated on mobile.]'
// Timeline events are immutable after sanitizing. Their size is consulted for
// every live append, so retain the result instead of repeatedly serializing the
// same tool and interaction payloads while a long chat is active.
const eventCharacterCosts = new WeakMap<Event, number>()

const historicalTraceTypes = new Set([
  'raw_event',
  'interaction_query',
  'task_notification',
  'reasoning_summary',
  'reasoning_text',
  'tool_started',
  'tool_finished',
  'process_started',
  'provider_session',
  'cwd_fallback',
  'history_imported',
  'backend_changed',
  'artifact_error',
  'session_created',
  'idle_warning',
  'code_diff',
  'codex_thread_status',
])
const historicalTraceAnchorTypes = new Set([
  'reasoning_summary',
  'tool_started',
  'tool_finished',
  'code_diff',
])

/**
 * Older-message paging is conversation-first. Preserve only public commentary
 * that the timeline keeps as text after its turn: a run that a later native
 * steer explicitly links to as interrupted, and a part of a run that a
 * delivered message (`turn_steered`) ended before it answered.
 */
export function historicalTimelineEvents(events: Event[], contextEvents: readonly Event[] = []): Event[] {
  const successorSeqByRun = new Map<string, number>()
  const latestTraceAnchorByRun = new Map<string, Event>()
  const completedRunIds = new Set(
    [...contextEvents, ...events]
      .filter(event => ['turn_finished', 'turn_stopped', 'error'].includes(event.type))
      .map(event => event.run_id?.trim())
      .filter((value): value is string => Boolean(value)),
  )
  const collectSuccessors = (source: readonly Event[]) => {
    for (const event of source) {
      const runId = event.steer_interrupted_run_id?.trim()
      if (!runId || !Number.isFinite(event.seq)) continue
      successorSeqByRun.set(runId, Math.max(successorSeqByRun.get(runId) ?? -Infinity, event.seq))
    }
  }
  collectSuccessors(contextEvents)
  collectSuccessors(events)
  // Per run: where a delivered message ended a part, and where the run answered.
  const deliveredSeqsByRun = new Map<string, number[]>()
  const answerSeqsByRun = new Map<string, number[]>()
  for (const event of [...contextEvents, ...events]) {
    const runId = event.run_id?.trim()
    if (!runId || !Number.isFinite(event.seq)) continue
    const seqs = isNativeSteerEvent(event) ? deliveredSeqsByRun
      : (event.type === 'assistant_text' && event.phase !== 'commentary' && event.text?.trim())
        || (event.type === 'turn_finished' && event.result_text?.trim()) ? answerSeqsByRun : null
    if (seqs) seqs.set(runId, [...seqs.get(runId) ?? [], event.seq])
  }

  for (const event of events) {
    const runId = event.run_id?.trim()
    if (!runId || !completedRunIds.has(runId) || !historicalTraceAnchorTypes.has(event.type)) continue
    if (event.type === 'reasoning_summary' && !event.text?.trim()) continue
    const current = latestTraceAnchorByRun.get(runId)
    if (!current || event.seq > current.seq) latestTraceAnchorByRun.set(runId, event)
  }
  const traceAnchorIds = new Set([...latestTraceAnchorByRun.values()].map(event => event.id))

  return events.filter(event => {
    if (!historicalTraceTypes.has(event.type)) return true
    const runId = event.run_id?.trim()
    // Server semantic pages classify reviewable diffs as essential output.
    // Preserve them independently of the single lazy-trace anchor so a later
    // tool packet cannot remove the Review entry point on mobile.
    if (event.type === 'code_diff' && runId && completedRunIds.has(runId)) return true
    if (event.trace_counts && runId && completedRunIds.has(runId)) return true
    if (traceAnchorIds.has(event.id)) return true
    if (
      event.type !== 'reasoning_summary'
      || event.phase !== 'commentary'
      || !event.text?.trim()
      || !event.run_id?.trim()
    ) return false
    const successorSeq = successorSeqByRun.get(event.run_id)
    if (successorSeq != null && event.seq < successorSeq) return true
    const delivered = deliveredSeqsByRun.get(event.run_id) ?? []
    const partEnd = Math.min(...delivered.filter(seq => seq > event.seq))
    const partStart = Math.max(...delivered.filter(seq => seq < event.seq))
    return Number.isFinite(partEnd)
      && !(answerSeqsByRun.get(event.run_id) ?? []).some(seq => seq > partStart && seq < partEnd)
  })
}

/** Bound untrusted server text before it enters long-lived state or native views. */
export function sanitizeTimelineEvent(event: Event): Event {
  const next: Event = {
    ...event,
    // Remove launch-only provider authority while the complete suffix and its
    // end marker are still available. Truncating first could retain a partial
    // internal block that the display-level defense can no longer verify.
    prompt: boundImportedCrossChatDeliveryPrompt(event, MESSAGE_FIELD_LIMIT, TRUNCATION_SUFFIX) ?? sanitizePromptText(event.prompt),
    request_prompt: sanitizePromptText(event.request_prompt),
    display_prompt: sanitizePromptText(event.display_prompt),
    text: truncateText(event.text, MESSAGE_FIELD_LIMIT),
    result_text: truncateText(event.result_text, MESSAGE_FIELD_LIMIT),
    message: truncateText(event.message, MESSAGE_FIELD_LIMIT),
    digest: truncateText(event.digest, MESSAGE_FIELD_LIMIT),
    handoff_preview: truncateText(event.handoff_preview, MESSAGE_FIELD_LIMIT),
    source_title: truncateText(event.source_title, TIMELINE_LABEL_LIMIT),
    target_title: truncateText(event.target_title, TIMELINE_LABEL_LIMIT),
    requester_title: truncateText(event.requester_title, TIMELINE_LABEL_LIMIT),
    responder_title: truncateText(event.responder_title, TIMELINE_LABEL_LIMIT),
    output: truncateText(event.output, TRACE_FIELD_LIMIT),
    output_blob: sanitizeOutputBlob(event.output_blob),
    // Raw provider packets are transport data, not timeline presentation.
    raw: undefined,
    error: truncateJSON(event.error, TRACE_FIELD_LIMIT),
    argv: event.argv?.slice(0, 64).map(value => truncateRequiredText(value, 1_000)),
    tool: event.tool ? {
      ...event.tool,
      input: truncateJSON(event.tool.input, TRACE_FIELD_LIMIT),
    } : event.tool,
    interaction: sanitizeTimelineInteraction(event.interaction),
    file: sanitizeTimelineFile(event.file),
    artifact: sanitizeTimelineFile(event.artifact),
    // Compact timeline job payloads intentionally omit the private prompt.
    // Normalize that valid server shape before any string-length work.
    job: event.job ? {
      ...event.job,
      prompt: truncateRequiredText(typeof event.job.prompt === 'string' ? event.job.prompt : '', FILE_TEXT_LIMIT),
    } : event.job,
  }
  return next
}

/**
 * Every `history_rewound` tombstone in a list removes the closed range it
 * names from the rows before it. The live stream applies a tombstone as it
 * arrives, but a page fetched after a disconnect, a reconnect replay or a
 * cached snapshot can hold both the tombstone and the rows it removed.
 */
export function dropRewoundEvents(events: Event[]): Event[] {
  const tombstones = events.filter(event => event.type === 'history_rewound'
    && Number.isSafeInteger(event.from_seq) && Number.isSafeInteger(event.through_seq))
  if (!tombstones.length) return events
  const kept = events.filter(event => !tombstones.some(tombstone =>
    event.seq < tombstone.seq && event.seq >= (tombstone.from_seq as number) && event.seq <= (tombstone.through_seq as number)))
  return kept.length === events.length ? events : kept
}

// Prefer the turn's messages and thinking summaries over old tool detail.
// Each stretch keeps its own count carrier: rolling across a reply would
// misattribute activity to the next message. Details still load on demand.
function compactToolReplay(events: Event[], limit: number): Event[] {
  const cutoff = events.length - limit
  if (cutoff <= 0) return events
  const run = events[cutoff]?.run_id
  if (!run) return events
  let start = cutoff
  while (start > 0 && events[start]!.type !== 'turn_started' && events[start - 1]!.run_id === run) start--
  if (!events.slice(start, cutoff + 1).some(event => event.type === 'assistant_text' && !event.delta && event.text?.trim())) return events

  const isTool = (event?: Event) => event?.run_id === run && (event.type === 'tool_started' || event.type === 'tool_finished')
  const compacted = events.slice(0, start)
  let remaining = cutoff - start
  let i = start
  while (remaining > 0 && events[i]?.run_id === run) {
    const first = i
    // Keep gaps outside count intervals so expanding a trace can fill them.
    while (remaining > 0 && isTool(events[i]) && isTool(events[i + 1])
      && events[i + 1]!.seq === eventEndSeq(events[i]!) + 1) {
      remaining--
      i++
    }
    if (first === i) compacted.push(events[i]!)
    else compacted.push(...rollupDroppedTraceCounts(events.slice(first, i), [events[i]!]))
    i++
  }
  return compacted.concat(events.slice(i))
}

export function boundLiveTimelineEvents(events: Event[], limit = LIVE_TIMELINE_EVENT_LIMIT): Event[] {
  const source = compactToolReplay(retainLatestThreadStatus(dropRewoundEvents(events)), limit)
  const selected = takeWithinBudget(
    source,
    'newest',
    limit,
    TIMELINE_CHARACTER_BUDGET,
  )
  if (selected.length >= source.length) return selected
  const dropped = source.slice(0, source.length - selected.length)
  return rollupDroppedTraceCounts(dropped, selected)
}

/** Distinguish real tail eviction from intentional transient-status coalescing. */
export function liveTimelineEventsWereTrimmed(source: Event[], bounded: Event[]): boolean {
  let threadStatusCount = 0
  for (const event of source) if (event.type === 'codex_thread_status') threadStatusCount += 1
  const compactedLength = source.length - Math.max(0, threadStatusCount - 1)
  return bounded.length < compactedLength
}

export function boundHistoricalTimelineEvents(events: Event[]): Event[] {
  const source = dropRewoundEvents(events)
  const selected = takeWithinBudget(
    source,
    'newest',
    HISTORY_WINDOW_EVENT_LIMIT,
    HISTORY_TIMELINE_CHARACTER_BUDGET,
  )
  if (selected.length >= source.length) return selected
  const dropped = source.slice(0, source.length - selected.length)
  return rollupDroppedTraceCounts(dropped, selected)
}

/**
 * History paging owns the older-page cursor, while the live snapshot owns the
 * current tail. Combine them for presentation so scrolling to the bottom never
 * lands on a stale history-only copy of the chat.
 */
// Store merge semantics for a chat's retained window: by id, ordered by seq,
// and the current array keeps its identity when nothing changed.
export function mergeEvents(current: Event[], incoming: Event[]): Event[] {
  if (!incoming.length) return current
  if (!current.length) return incoming.length === 1 ? incoming : [...incoming].sort((a, b) => a.seq - b.seq)
  if (incoming.length === 1 && incoming[0].seq > current[current.length - 1].seq) return [...current, incoming[0]]
  const byId = new Map(current.map(event => [event.id, event]))
  for (const event of incoming) {
    const existing = byId.get(event.id)
    if (existing && eventEndSeq(existing) > eventEndSeq(event)) continue
    byId.set(
      event.id,
      existing?.trace_counts && !event.trace_counts
        ? { ...event, trace_counts: existing.trace_counts }
        : event,
    )
  }
  const merged = [...byId.values()].sort((a, b) => a.seq - b.seq)
  return merged.length === current.length && merged.every((event, index) => event === current[index])
    ? current
    : merged
}

export function mergeFiles(current: AgentFile[], incoming: AgentFile[]): AgentFile[] {
  if (!incoming.length) return current
  const byId = new Map(current.map(file => [file.id, file]))
  for (const file of incoming) {
    const existing = byId.get(file.id)
    byId.set(file.id, existing && sameFlatRecord(existing, file) ? existing : file)
  }
  const merged = [...byId.values()].sort((a, b) => (a.seq ?? 0) - (b.seq ?? 0))
  return merged.length === current.length && merged.every((file, index) => file === current[index])
    ? current
    : merged
}

function sameFlatRecord(left: object, right: object): boolean {
  const leftRecord = left as Record<string, unknown>
  const rightRecord = right as Record<string, unknown>
  const keys = new Set([...Object.keys(leftRecord), ...Object.keys(rightRecord)])
  for (const key of keys) {
    if (leftRecord[key] !== rightRecord[key]) return false
  }
  return true
}

export function mergeHistoryWithLiveSnapshot(
  history: Snapshot,
  live?: Snapshot | null,
): Snapshot {
  if (!live || live.session.id !== history.session.id) return history

  const events = mergeEvents(history.events, live.events)
  const files = mergeFiles(history.files, live.files)
  return {
    ...history,
    session: live.session,
    events,
    queuedTurns: live.queuedTurns,
    files,
    filesTotal: Math.max(history.filesTotal, live.filesTotal, files.length),
    latestSeq: Math.max(
      finiteNumber(history.latestSeq),
      finiteNumber(live.latestSeq),
      eventsEndSeq(events),
    ),
    cachedAt: Math.max(finiteNumber(history.cachedAt), finiteNumber(live.cachedAt)),
  }
}

export function snapshotMapWith(
  snapshots: Record<string, Snapshot>,
  sessionId: string,
  snapshot: Snapshot,
  pinnedSessionId?: string | null,
): Record<string, Snapshot> {
  const candidates = Object.entries({ ...snapshots, [sessionId]: snapshot })
    .sort(([leftId, left], [rightId, right]) => {
      if (pinnedSessionId && leftId !== rightId) {
        if (leftId === pinnedSessionId) return -1
        if (rightId === pinnedSessionId) return 1
      }
      if (leftId === sessionId) return -1
      if (rightId === sessionId) return 1
      return (right.cachedAt ?? 0) - (left.cachedAt ?? 0) || leftId.localeCompare(rightId)
    })
    .slice(0, IN_MEMORY_SNAPSHOT_LIMIT)
  return Object.fromEntries(candidates)
}

function takeWithinBudget(
  events: Event[],
  edge: 'oldest' | 'newest',
  limit: number,
  characterBudget: number,
): Event[] {
  const source = edge === 'newest' ? [...events].reverse() : events
  const selected: Event[] = []
  let characters = 0
  for (const event of source) {
    if (selected.length >= limit) break
    const cost = eventCharacterCost(event)
    if (selected.length && characters + cost > characterBudget) break
    selected.push(event)
    characters += cost
  }
  return edge === 'newest' ? selected.reverse() : selected
}

function finiteNumber(value?: number | null): number {
  return typeof value === 'number' && Number.isFinite(value) ? value : 0
}

/**
 * One newest thread-status event is enough to trigger Codex runtime refresh.
 * Superseded transitions are not conversation content and should not evict
 * user/assistant messages from the bounded live tail.
 */
function retainLatestThreadStatus(events: Event[]): Event[] {
  let retained = false
  const result: Event[] = []
  for (let index = events.length - 1; index >= 0; index -= 1) {
    const event = events[index]
    if (event.type === 'codex_thread_status') {
      if (retained) continue
      retained = true
    }
    result.push(event)
  }
  return result.reverse()
}

function eventCharacterCost(event: Event): number {
  const cached = eventCharacterCosts.get(event)
  if (cached != null) return cached
  let total = 256
  for (const value of [event.prompt, event.request_prompt, event.display_prompt, event.text, event.result_text, event.message, event.digest, event.handoff_preview, event.source_title, event.target_title, event.requester_title, event.responder_title, event.output]) {
    if (typeof value === 'string') total += value.length
  }
  total += jsonLength(event.error)
  total += jsonLength(event.tool?.input)
  total += jsonLength(event.interaction?.params)
  total += event.file?.text?.length ?? 0
  total += event.output_blob?.head_preview?.length ?? 0
  total += event.output_blob?.tail_preview?.length ?? 0
  total += event.artifact?.text?.length ?? 0
  total += event.job?.prompt?.length ?? 0
  eventCharacterCosts.set(event, total)
  return total
}

export function sanitizeTimelineFile(file?: AgentFile | null): AgentFile | null | undefined {
  return file ? { ...file, text: truncateText(file.text, FILE_TEXT_LIMIT) } : file
}

function sanitizeOutputBlob(blob?: Event['output_blob']): Event['output_blob'] {
  if (!blob) return blob
  const sha = typeof blob.sha256 === 'string' ? blob.sha256.trim().toLowerCase() : ''
  if (!/^[0-9a-f]{64}$/u.test(sha)) return undefined
  const previewLimit = Math.floor(TRACE_FIELD_LIMIT / 2)
  return {
    sha256: sha,
    byte_size: Number.isFinite(blob.byte_size) && blob.byte_size > 0 ? Math.floor(blob.byte_size) : 0,
    head_preview: typeof blob.head_preview === 'string' ? truncateRequiredText(blob.head_preview, previewLimit) : '',
    tail_preview: typeof blob.tail_preview === 'string' ? truncateRequiredText(blob.tail_preview, previewLimit) : '',
    ...(typeof blob.mime_type === 'string' && blob.mime_type ? { mime_type: blob.mime_type.slice(0, 128) } : {}),
  }
}

function sanitizeTimelineInteraction(
  interaction?: CodexPendingInteraction | null,
): CodexPendingInteraction | null | undefined {
  if (!interaction) return interaction
  return {
    ...interaction,
    params: truncateJSONObject(interaction.params, TRACE_FIELD_LIMIT),
  }
}

function truncateJSONObject(value: Record<string, JsonValue>, limit: number): Record<string, JsonValue> {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    return { _mobile_truncated: '[Invalid interaction parameters omitted on mobile.]' }
  }
  let serialized = ''
  try { serialized = JSON.stringify(value) }
  catch { return { _mobile_truncated: '[Unserializable interaction parameters omitted on mobile.]' } }
  if (serialized.length <= limit) return value

  const suffix = '\n[Interaction parameters truncated on mobile.]'
  const candidate = (prefixLength: number): Record<string, JsonValue> => ({
    _mobile_truncated: `${serialized.slice(0, prefixLength).trimEnd()}${suffix}`,
  })
  let lower = 0
  let upper = serialized.length
  while (lower < upper) {
    const middle = Math.ceil((lower + upper) / 2)
    if (JSON.stringify(candidate(middle)).length <= limit) lower = middle
    else upper = middle - 1
  }
  return candidate(lower)
}

function truncateJSON(value: JsonValue | undefined, limit: number): JsonValue | undefined {
  if (value === undefined) return undefined
  if (typeof value === 'string') return truncateRequiredText(value, limit)
  let serialized = ''
  try { serialized = JSON.stringify(value) }
  catch { return '[Unserializable content omitted on mobile.]' }
  return serialized.length <= limit ? value : truncateRequiredText(serialized, limit)
}

function truncateText(value: string | null | undefined, limit: number): string | null | undefined {
  return typeof value === 'string' ? truncateRequiredText(value, limit) : value
}

function sanitizePromptText(value: string | null | undefined): string | null | undefined {
  return typeof value === 'string'
    ? truncateRequiredText(stripInjectedProviderAuthority(value), MESSAGE_FIELD_LIMIT)
    : value
}

function truncateRequiredText(value: string, limit: number): string {
  if (value.length <= limit) return value
  const headLength = Math.max(0, limit - TRUNCATION_SUFFIX.length)
  return `${value.slice(0, headLength).trimEnd()}${TRUNCATION_SUFFIX}`
}

function jsonLength(value: JsonValue | undefined): number {
  if (value === undefined) return 0
  if (typeof value === 'string') return value.length
  try { return JSON.stringify(value).length }
  catch { return 0 }
}
