import type { Event, EventOutputBlob, TraceCounts } from '../types'
import { foldMarkdownSource } from './math'
import { readableToolInput, readableValue } from './tool-input'

export const TRACE_TEXT_LIMIT = 4_000
export const TRACE_DETAIL_LOADED_EVENT_LIMIT = 240
export const TRACE_DETAIL_LOADED_CHARACTER_LIMIT = 1_000_000
export const TRACE_DETAIL_RENDER_EVENT_LIMIT = 240
export const TRACE_DETAIL_RENDER_CHARACTER_LIMIT = 320_000
export const TRACE_DETAIL_RENDER_TAIL_LIMIT = 40
export const TRACE_HEADLINE_LIMIT = 180
export const TRACE_PREVIEW_LIMIT = 480

export interface BoundedTraceEvents {
  events: Event[]
  limited: boolean
}

export interface MobileTraceToolEntry {
  kind: 'tool'
  key: string
  seq: number
  started?: Event
  finished?: Event
}

export interface MobileTraceEventEntry {
  kind: 'event'
  key: string
  seq: number
  event: Event
}

export type MobileTraceItem = MobileTraceToolEntry | MobileTraceEventEntry

export interface MobileTraceToolStatus {
  label: string
  tone: 'running' | 'stopped' | 'error' | 'success'
}

/**
 * Keep lazy trace state bounded even when a server returns very large
 * reasoning/tool fields. Pages are chronological, so retain the earliest
 * loaded detail and stop paging when the phone reaches its safe window.
 */
export function boundLoadedTraceEvents(events: Event[]): BoundedTraceEvents {
  let characters = 0
  const bounded: Event[] = []
  for (const event of events) {
    const cost = traceEventCharacterCost(event)
    if (!bounded.length && cost > TRACE_DETAIL_LOADED_CHARACTER_LIMIT) {
      return { events: [], limited: true }
    }
    if (
      bounded.length >= TRACE_DETAIL_LOADED_EVENT_LIMIT
      || (bounded.length > 0 && characters + cost > TRACE_DETAIL_LOADED_CHARACTER_LIMIT)
    ) {
      return { events: bounded, limited: true }
    }
    bounded.push(event)
    characters += cost
  }
  return { events, limited: false }
}

/**
 * One FlashList row cannot safely mount an unbounded nested trace. Preserve a
 * useful chronological head plus the newest sampled tail within a fixed view
 * and Markdown-character budget.
 */
export function selectTraceDetailRenderEvents(events: Event[]): BoundedTraceEvents {
  let totalCharacters = 0
  for (const event of events) totalCharacters += boundedTraceText(event).length
  if (
    events.length <= TRACE_DETAIL_RENDER_EVENT_LIMIT
    && totalCharacters <= TRACE_DETAIL_RENDER_CHARACTER_LIMIT
  ) return { events, limited: false }

  const tailBudget = Math.floor(TRACE_DETAIL_RENDER_CHARACTER_LIMIT / 3)
  const tail: Event[] = []
  let tailCharacters = 0
  for (let index = events.length - 1; index >= 0 && tail.length < TRACE_DETAIL_RENDER_TAIL_LIMIT; index -= 1) {
    const event = events[index]
    const cost = boundedTraceText(event).length
    if (tail.length > 0 && tailCharacters + cost > tailBudget) break
    tail.unshift(event)
    tailCharacters += cost
  }

  const tailIds = new Set(tail.map(event => event.id))
  const head: Event[] = []
  let characters = tailCharacters
  for (const event of events) {
    if (tailIds.has(event.id)) break
    const cost = boundedTraceText(event).length
    if (
      head.length + tail.length >= TRACE_DETAIL_RENDER_EVENT_LIMIT
      || (head.length > 0 && characters + cost > TRACE_DETAIL_RENDER_CHARACTER_LIMIT)
    ) break
    head.push(event)
    characters += cost
  }
  const selected = [...head, ...tail]
  return { events: selected, limited: selected.length < events.length }
}

/** Bound Markdown reasoning without slicing through math or code delimiters. */
export function boundedTraceText(event: Event): string {
  const raw = traceTextSource(event)
  const text = typeof raw === 'string'
    ? raw
    : raw == null
      ? ''
      : typeof raw === 'object'
        ? Array.isArray(raw)
          ? `[Structured trace array with ${raw.length} entries omitted]`
          : '[Structured trace object omitted]'
        : String(raw)
  const reportedLength = event.output_truncated && typeof event.output_chars === 'number'
    ? Math.max(text.length, event.output_chars)
    : text.length
  if (text.length <= TRACE_TEXT_LIMIT && reportedLength === text.length) return text

  if (event.type === 'reasoning_summary' || event.type === 'reasoning_text' || event.type === 'reasoning_delta') {
    const fold = foldMarkdownSource(text, TRACE_TEXT_LIMIT)
    const visible = fold.visible.trimEnd()
    return `${visible}\n\n… ${Math.max(0, reportedLength - fold.cutIndex)} characters hidden`
  }
  const visible = text.slice(0, TRACE_TEXT_LIMIT).trimEnd()
  return `${visible}\n… ${Math.max(0, reportedLength - visible.length)} characters hidden`
}

function reasoningDeltaText(event: Event): string {
  if (typeof event.text === 'string') return event.text
  const rawDelta = (event as { delta?: unknown }).delta
  if (typeof rawDelta === 'string') return rawDelta
  if (typeof event.message === 'string') return event.message
  return ''
}

/**
 * Drop ephemeral `reasoning_done` markers, suppress `reasoning_delta` packets
 * that already have a durable `reasoning_summary`/`reasoning_text` for the same
 * `(run_id, item_id)`, and coalesce orphan `reasoning_delta` chunks into a
 * `reasoning_summary` (`phase: 'summary'`) for Markdown rendering.
 */
export function normalizeTraceReasoningEvents(events: readonly Event[]): Event[] {
  if (!events.some(event => event.type === 'reasoning_delta' || event.type === 'reasoning_done')) {
    return events as Event[]
  }
  const durableKeys = new Set<string>()
  for (const event of events) {
    if (
      (event.type === 'reasoning_summary' || event.type === 'reasoning_text')
      && event.phase !== 'commentary'
      && Boolean(event.text?.trim())
    ) {
      const itemId = event.item_id?.trim()
      if (itemId) durableKeys.add(`${event.run_id?.trim() || ''}\0${itemId}`)
    }
  }

  const out: Event[] = []
  const byItemKey = new Map<string, number>()
  const syntheticIndices = new Set<number>()
  let openItemless: { runId: string; index: number } | null = null

  for (const event of events) {
    if (event.type === 'reasoning_done') {
      openItemless = null
      continue
    }
    if (event.type === 'reasoning_delta') {
      const runId = event.run_id?.trim() || ''
      const itemId = event.item_id?.trim() || ''
      const key = itemId ? `${runId}\0${itemId}` : ''
      if (key && durableKeys.has(key)) continue
      const chunk = reasoningDeltaText(event)
      if (!chunk) continue
      if (key) {
        openItemless = null
        const existingIndex = byItemKey.get(key)
        if (existingIndex != null) {
          const existing = out[existingIndex]
          out[existingIndex] = {
            ...existing,
            text: (existing.text ?? '') + chunk,
            ...(existing.reasoning_after_seq == null && event.reasoning_after_seq != null
              ? { reasoning_after_seq: event.reasoning_after_seq }
              : {}),
            ...(!existing.trace_counts && event.trace_counts ? { trace_counts: event.trace_counts } : {}),
          }
        } else {
          const index = out.length
          out.push({
            ...event,
            type: 'reasoning_summary',
            phase: 'summary',
            text: chunk,
          })
          byItemKey.set(key, index)
          syntheticIndices.add(index)
        }
      } else if (openItemless && openItemless.runId === runId) {
        const existing = out[openItemless.index]
        out[openItemless.index] = {
          ...existing,
          text: (existing.text ?? '') + chunk,
          ...(existing.reasoning_after_seq == null && event.reasoning_after_seq != null
            ? { reasoning_after_seq: event.reasoning_after_seq }
            : {}),
          ...(!existing.trace_counts && event.trace_counts ? { trace_counts: event.trace_counts } : {}),
        }
      } else {
        const index = out.length
        out.push({
          ...event,
          type: 'reasoning_summary',
          phase: 'summary',
          text: chunk,
        })
        openItemless = { runId, index }
        syntheticIndices.add(index)
      }
      continue
    }
    openItemless = null
    out.push(event)
  }

  if (!syntheticIndices.size) return out
  return out.filter((event, index) => !syntheticIndices.has(index) || Boolean(event.text?.trim()))
}

export function reasoningTraceHeadline(value?: string | null): string {
  if (!value) return ''
  const firstLine = value.split('\n', 1)[0]?.trim() || ''
  const startsBold = firstLine.startsWith('**')
  const endsBold = firstLine.endsWith('**')
  const plain = !startsBold && !endsBold
    ? firstLine
    : firstLine.slice(startsBold ? 2 : 0, endsBold ? -2 : undefined).trim()
  return boundedHeadline(plain)
}

/** Plain, bounded summary for the collapsed disclosure; full Markdown stays in details. */
export function reasoningTracePreview(value?: string | null): string {
  const plain = (value || '')
    .trim()
    .replace(/^#{1,6}\s+/gm, '')
    .replace(/\*\*([^*]+)\*\*/g, '$1')
    .replace(/__([^_]+)__/g, '$1')
    .replace(/`([^`]+)`/g, '$1')
    .replace(/\n{3,}/g, '\n\n')
  return boundedPlainText(plain, TRACE_PREVIEW_LIMIT)
}

export function toolTraceHeadline(event?: Pick<Event, 'tool'>): string {
  if (!event) return ''
  const input = event.tool?.input
  if (input && typeof input === 'object' && !Array.isArray(input)) {
    const fields = input as Record<string, unknown>
    for (const key of ['command', 'cmd', 'CommandLine', 'toolSummary', 'file_path', 'Path'] as const) {
      const candidate = fields[key]
      if (typeof candidate === 'string' && candidate.trim()) return boundedHeadline(candidate.trim())
    }
  }
  return boundedHeadline(event.tool?.title?.trim() || event.tool?.name || '')
}

export interface MobileTraceCountsSummary {
  toolCount: number
  thoughtCount: number
  summaryCount: number
  reasoningCount: number
  commentaryCount: number
  openToolIds: string[]
}

const TRACE_COUNT_EVENT_TYPES = new Set([
  'tool_started',
  'tool_finished',
  'reasoning_summary',
  'reasoning_text',
  'reasoning_delta',
  'code_diff',
])

function validTraceCounts(value: TraceCounts | null | undefined): TraceCounts | null {
  if (!value || !Number.isFinite(value.from_seq) || !Number.isFinite(value.through_seq)) return null
  if (value.from_seq <= 0 || value.through_seq < value.from_seq) return null
  if (!Number.isFinite(value.tool_count) || value.tool_count < 0) return null
  if (!Number.isFinite(value.summary_count) || value.summary_count < 0) return null
  return value
}

function selectDisjointTraceCounts(events: readonly Event[]): TraceCounts[] {
  const candidates: TraceCounts[] = []
  for (const event of events) {
    const counts = validTraceCounts(event.trace_counts)
    if (counts) candidates.push(counts)
  }
  if (!candidates.length) return []
  candidates.sort((left, right) => (
    left.from_seq - right.from_seq
    || (right.through_seq - right.from_seq) - (left.through_seq - left.from_seq)
    || right.tool_count - left.tool_count
  ))
  const selected: TraceCounts[] = []
  for (const candidate of candidates) {
    const previous = selected.at(-1)
    if (previous && candidate.from_seq <= previous.through_seq) continue
    selected.push(candidate)
  }
  return selected
}

/**
 * Compute authoritative trace counts by combining disjoint server/eviction
 * `trace_counts` baselines with any uncovered events outside those intervals.
 */
export function summarizeTraceCounts(
  allEvents: readonly Event[],
  displayEvents: readonly Event[],
  options: { includeReasoning?: boolean; includeCommentary?: boolean } = {},
): MobileTraceCountsSummary {
  const includeReasoning = options.includeReasoning ?? true
  const includeCommentary = options.includeCommentary ?? true
  const baselines = selectDisjointTraceCounts(allEvents)
  let toolCount = 0
  let summaryCount = 0
  let reasoningCount = 0
  let commentaryCount = 0
  const seenToolIds = new Set<string>()
  const openToolIds: string[] = []
  const openToolSet = new Set<string>()
  for (const baseline of baselines) {
    toolCount += baseline.tool_count
    summaryCount += baseline.summary_count
    reasoningCount += baseline.reasoning_count ?? 0
    commentaryCount += baseline.commentary_count ?? 0
    for (const id of baseline.open_tool_ids ?? []) {
      const clean = id.trim()
      if (!clean || seenToolIds.has(clean)) continue
      seenToolIds.add(clean)
      openToolIds.push(clean)
      openToolSet.add(clean)
    }
  }
  const covered = (seq: number) => baselines.some(interval => seq >= interval.from_seq && seq <= interval.through_seq)
  let pendingLegacy: { runId: string; name: string } | null = null
  const seenReasoningItems = new Set<string>()
  const ordered = normalizeTraceReasoningEvents([...displayEvents].sort((left, right) => left.seq - right.seq))
  for (const event of ordered) {
    if (covered(event.seq)) continue
    if (event.type === 'tool_started') {
      const id = toolCallId(event)
      if (id) {
        if (!seenToolIds.has(id)) {
          seenToolIds.add(id)
          toolCount += 1
          openToolIds.push(id)
          openToolSet.add(id)
        }
      } else {
        toolCount += 1
        pendingLegacy = { runId: event.run_id?.trim() || '', name: event.tool?.name?.trim() || '' }
      }
    } else if (event.type === 'tool_finished') {
      const id = toolCallId(event)
      if (id) {
        if (openToolSet.has(id)) {
          openToolSet.delete(id)
          const index = openToolIds.indexOf(id)
          if (index >= 0) openToolIds.splice(index, 1)
        } else if (!seenToolIds.has(id)) {
          seenToolIds.add(id)
          toolCount += 1
        }
      } else {
        const runId = event.run_id?.trim() || ''
        const name = event.tool?.name?.trim() || ''
        if (pendingLegacy && pendingLegacy.name && pendingLegacy.name === name && pendingLegacy.runId === runId) {
          pendingLegacy = null
        } else {
          toolCount += 1
          pendingLegacy = null
        }
      }
    } else if (event.type === 'reasoning_summary' || event.type === 'reasoning_text') {
      if (!event.text?.trim()) continue
      if (event.phase === 'commentary') {
        commentaryCount += 1
        continue
      }
      const itemId = event.item_id?.trim()
      if (itemId) {
        const key = `${event.run_id?.trim() || ''}:${itemId}`
        if (seenReasoningItems.has(key)) continue
        seenReasoningItems.add(key)
      }
      if (event.phase === 'reasoning') reasoningCount += 1
      else summaryCount += 1
    }
  }
  const thoughtCount = summaryCount
    + (includeReasoning ? reasoningCount : 0)
    + (includeCommentary ? commentaryCount : 0)
  return { toolCount, thoughtCount, summaryCount, reasoningCount, commentaryCount, openToolIds }
}

export function mergeTraceEventsPreservingCounts(first: readonly Event[], second: readonly Event[]): Event[] {
  const byId = new Map<string, Event>()
  for (const event of first) byId.set(event.id, event)
  for (const event of second) {
    const existing = byId.get(event.id)
    byId.set(
      event.id,
      existing?.trace_counts && !event.trace_counts
        ? { ...event, trace_counts: existing.trace_counts }
        : event,
    )
  }
  return [...byId.values()].sort((left, right) => left.seq - right.seq)
}

/**
 * When a live event budget trims older events from the front of a snapshot,
 * fold any evicted trace events of still-visible runs into `trace_counts` on
 * the earliest surviving trace event of each affected run so counts never drop.
 */
export function rollupDroppedTraceCounts(dropped: readonly Event[], kept: readonly Event[]): Event[] {
  if (!dropped.length || !kept.length) return kept as Event[]
  const droppedByRun = new Map<string, Event[]>()
  for (const event of dropped) {
    const runId = event.run_id?.trim()
    if (!runId) continue
    if (event.type === 'assistant_text' && event.phase !== 'commentary' && event.text?.trim()) {
      droppedByRun.delete(runId)
      continue
    }
    if (!TRACE_COUNT_EVENT_TYPES.has(event.type) && !validTraceCounts(event.trace_counts)) continue
    const list = droppedByRun.get(runId)
    if (list) list.push(event)
    else droppedByRun.set(runId, [event])
  }
  if (!droppedByRun.size) return kept as Event[]

  const carrierIndexByRun = new Map<string, number>()
  const endedRuns = new Set<string>()
  for (let index = 0; index < kept.length; index += 1) {
    const event = kept[index]
    const runId = event.run_id?.trim()
    if (!runId || !droppedByRun.has(runId) || endedRuns.has(runId) || carrierIndexByRun.has(runId)) continue
    if (event.type === 'assistant_text' && event.phase !== 'commentary' && event.text?.trim()) {
      endedRuns.add(runId)
      continue
    }
    if (TRACE_COUNT_EVENT_TYPES.has(event.type)) carrierIndexByRun.set(runId, index)
  }
  if (!carrierIndexByRun.size) return kept as Event[]

  const next = [...kept]
  for (const [runId, carrierIndex] of carrierIndexByRun) {
    const droppedEvents = droppedByRun.get(runId)!
    const carrier = next[carrierIndex]
    const carrierBaseline = validTraceCounts(carrier.trace_counts)
    const combinedSource = carrierBaseline ? [...droppedEvents, carrier] : droppedEvents
    const combinedDisplay = droppedEvents
    const totals = summarizeTraceCounts(combinedSource, combinedDisplay, { includeReasoning: true, includeCommentary: true })
    let fromSeq = Infinity
    let throughSeq = -Infinity
    for (const event of droppedEvents) {
      if (Number.isFinite(event.seq)) {
        fromSeq = Math.min(fromSeq, event.seq)
        throughSeq = Math.max(throughSeq, event.seq)
      }
      const existing = validTraceCounts(event.trace_counts)
      if (existing) {
        fromSeq = Math.min(fromSeq, existing.from_seq)
        throughSeq = Math.max(throughSeq, existing.through_seq)
      }
    }
    if (carrierBaseline) {
      fromSeq = Math.min(fromSeq, carrierBaseline.from_seq)
      throughSeq = Math.max(throughSeq, carrierBaseline.through_seq)
    }
    if (!Number.isFinite(fromSeq) || !Number.isFinite(throughSeq)) continue
    const rolled: TraceCounts = {
      from_seq: fromSeq,
      through_seq: throughSeq,
      tool_count: totals.toolCount,
      summary_count: totals.summaryCount,
      reasoning_count: totals.reasoningCount,
      commentary_count: totals.commentaryCount,
      ...(totals.openToolIds.length ? { open_tool_ids: totals.openToolIds.slice(-64) } : {}),
    }
    next[carrierIndex] = { ...carrier, trace_counts: rolled }
  }
  return next
}

/**
 * Pair tool_started and tool_finished into one collapsible row while keeping
 * non-tool trace events in their exact chronological order.
 */
export function buildMobileTraceItems(events: readonly Event[]): MobileTraceItem[] {
  const items: MobileTraceItem[] = []
  const byToolId = new Map<string, MobileTraceToolEntry>()
  const pendingLegacy: MobileTraceToolEntry[] = []

  for (const event of events) {
    if (event.type === 'tool_started') {
      const id = toolCallId(event)
      const existing = id ? byToolId.get(id) : undefined
      if (existing) {
        existing.started ??= event
        existing.seq = Math.min(existing.seq, event.seq)
        continue
      }
      const entry: MobileTraceToolEntry = {
        kind: 'tool',
        key: id ? `tool:${id}` : `tool:${event.id}`,
        seq: event.seq,
        started: event,
      }
      items.push(entry)
      if (id) byToolId.set(id, entry)
      else pendingLegacy.push(entry)
      continue
    }
    if (event.type === 'tool_finished') {
      const id = toolCallId(event)
      if (id) {
        const existing = byToolId.get(id)
        if (existing) {
          existing.finished = event
          continue
        }
        const entry: MobileTraceToolEntry = {
          kind: 'tool',
          key: `tool:${id}`,
          seq: event.seq,
          finished: event,
        }
        items.push(entry)
        byToolId.set(id, entry)
        continue
      }
      const name = event.tool?.name?.trim() || ''
      const legacyIndex = pendingLegacy.findIndex(candidate => (
        !candidate.finished
        && (candidate.started?.tool?.name?.trim() || '') === name
        && (candidate.started?.run_id || '') === (event.run_id || '')
      ))
      if (legacyIndex >= 0) {
        pendingLegacy[legacyIndex].finished = event
        pendingLegacy.splice(legacyIndex, 1)
        continue
      }
      items.push({
        kind: 'tool',
        key: `tool:${event.id}`,
        seq: event.seq,
        finished: event,
      })
      continue
    }
    items.push({
      kind: 'event',
      key: event.id,
      seq: event.seq,
      event,
    })
  }
  return items
}

export function traceToolName(entry: MobileTraceToolEntry): string {
  return entry.started?.tool?.name?.trim() || entry.finished?.tool?.name?.trim() || 'Tool'
}

export function traceToolHasInput(entry: MobileTraceToolEntry): boolean {
  const input = entry.started?.tool?.input ?? entry.finished?.tool?.input
  if (input == null) return false
  if (typeof input === 'string') return input.trim().length > 0
  return typeof input !== 'object' || Array.isArray(input) || Object.keys(input).length > 0
}

export function traceToolOutputBlob(entry: MobileTraceToolEntry): EventOutputBlob | null {
  const event = entry.finished
  if (!event || !event.output_blob) return null
  if (firstNonEmptyText(event.output, event.message, event.result_text, event.text) != null) return null
  const sha = event.output_blob.sha256?.trim().toLowerCase() ?? ''
  if (!/^[0-9a-f]{64}$/u.test(sha)) return null
  return event.output_blob
}

export function formatBlobByteSize(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B'
  if (bytes < 1024) return `${Math.round(bytes)} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(bytes >= 10 * 1024 ? 0 : 1)} KB`
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`
}

export function formatOutputBlobPreview(blob: EventOutputBlob): string {
  const head = blob.head_preview ?? ''
  const tail = blob.tail_preview ?? ''
  const totalBytes = Number.isFinite(blob.byte_size) && blob.byte_size > 0 ? Math.floor(blob.byte_size) : 0
  if (!head && !tail) {
    return totalBytes > 0 ? `(${formatBlobByteSize(totalBytes)} output stored on server)` : ''
  }
  const omittedBytes = Math.max(0, totalBytes - head.length - tail.length)
  if (!tail || head === tail) {
    return omittedBytes > 0 ? `${head.trimEnd()}\n… (${formatBlobByteSize(omittedBytes)} omitted)` : head
  }
  if (!head) {
    return omittedBytes > 0 ? `… (${formatBlobByteSize(omittedBytes)} omitted)\n${tail.trimStart()}` : tail
  }
  const marker = omittedBytes > 0
    ? `\n… (${formatBlobByteSize(omittedBytes)} omitted) …\n`
    : '\n…\n'
  return `${head.trimEnd()}${marker}${tail.trimStart()}`
}

export function traceToolHasOutput(entry: MobileTraceToolEntry): boolean {
  const event = entry.finished
  if (!event) return false
  if (firstNonEmptyText(event.output, event.message, event.result_text, event.text) != null) return true
  if (event.output_blob && (event.output_blob.byte_size > 0 || Boolean(event.output_blob.head_preview) || Boolean(event.output_blob.tail_preview))) return true
  return event.error != null && String(event.error).trim().length > 0
}

export function traceToolHasDetails(entry: MobileTraceToolEntry): boolean {
  return traceToolHasInput(entry) || traceToolHasOutput(entry)
}

export function traceToolInputText(entry: MobileTraceToolEntry): string {
  const source = entry.started?.tool?.input != null
    ? entry.started
    : entry.finished?.tool?.input != null
      ? entry.finished
      : null
  if (!source || !traceToolHasInput(entry)) return ''
  return boundToolText(readableToolInput(source.tool?.name, source.tool?.input))
}

export function traceToolOutputText(entry: MobileTraceToolEntry): string {
  if (!entry.finished) return ''
  return boundedTraceText(entry.finished).trim()
}

export function traceToolStatus(entry: MobileTraceToolEntry): MobileTraceToolStatus {
  if (!entry.finished) return { label: 'Running', tone: 'running' }
  if (entry.finished.stopped) return { label: 'Stopped', tone: 'stopped' }
  if (entry.finished.is_error || (entry.finished.exit_code != null && entry.finished.exit_code !== 0)) {
    return {
      label: entry.finished.exit_code != null ? `Exit ${entry.finished.exit_code}` : 'Failed',
      tone: 'error',
    }
  }
  return { label: 'Success', tone: 'success' }
}

function toolCallId(event: Event): string {
  return event.tool_id?.trim() || event.tool?.id?.trim() || ''
}

function boundToolText(text: string): string {
  if (text.length <= TRACE_TEXT_LIMIT) return text
  const visible = text.slice(0, TRACE_TEXT_LIMIT).trimEnd()
  return `${visible}\n… ${Math.max(0, text.length - visible.length)} characters hidden`
}

function traceTextSource(event: Event): unknown {
  if (event.type === 'reasoning_delta') {
    return reasoningDeltaText(event)
  }
  if (event.type === 'tool_started' && event.tool?.input != null) {
    return readableToolInput(event.tool.name, event.tool.input)
  }
  if (event.type === 'tool_finished') {
    const text = firstNonEmptyText(event.output, event.message, event.result_text, event.text)
    if (text != null) return readableJsonText(text)
    if (event.output_blob) return formatOutputBlobPreview(event.output_blob)
    return event.error ?? ''
  }
  return event.result_text ?? event.text ?? event.prompt ?? event.message ?? event.error ?? event.output ?? ''
}

/** A result that is one JSON object or array reads as key: value lines, like Mac; anything else stays as the tool wrote it. */
function readableJsonText(text: string): string {
  const trimmed = text.trim()
  const first = trimmed[0]
  const last = trimmed[trimmed.length - 1]
  if (!((first === '{' && last === '}') || (first === '[' && last === ']'))) return text
  try {
    return readableValue(JSON.parse(trimmed))
  } catch {
    return text
  }
}

function firstNonEmptyText(...values: Array<string | null | undefined>): string | null {
  for (const value of values) {
    if (value?.trim()) return value
  }
  return null
}

function boundedHeadline(value: string): string {
  return boundedPlainText(value, TRACE_HEADLINE_LIMIT)
}

function boundedPlainText(value: string, limit: number): string {
  if (value.length <= limit) return value
  let visible = value.slice(0, limit - 1).trimEnd()
  const finalCodeUnit = visible.charCodeAt(visible.length - 1)
  if (finalCodeUnit >= 0xD800 && finalCodeUnit <= 0xDBFF) visible = visible.slice(0, -1)
  return `${visible}…`
}

function traceEventCharacterCost(event: Event): number {
  let total = 256
  for (const value of [
    event.prompt,
    event.text,
    event.result_text,
    event.message,
    event.digest,
    event.output,
  ]) {
    if (typeof value === 'string') total += value.length
  }
  total += jsonLength(event.error)
  total += jsonLength(event.tool?.input)
  total += jsonLength(event.interaction)
  return total
}

function jsonLength(value: unknown): number {
  if (value == null) return 0
  if (typeof value === 'string') return value.length
  try {
    return JSON.stringify(value)?.length ?? 0
  } catch {
    return TRACE_TEXT_LIMIT
  }
}
