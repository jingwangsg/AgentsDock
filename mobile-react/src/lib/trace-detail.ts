import type { Event } from '../types'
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

  if (event.type === 'reasoning_summary') {
    const fold = foldMarkdownSource(text, TRACE_TEXT_LIMIT)
    const visible = fold.visible.trimEnd()
    return `${visible}\n\n… ${Math.max(0, reportedLength - fold.cutIndex)} characters hidden`
  }
  const visible = text.slice(0, TRACE_TEXT_LIMIT).trimEnd()
  return `${visible}\n… ${Math.max(0, reportedLength - visible.length)} characters hidden`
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
  const fields = input && typeof input === 'object' && !Array.isArray(input)
    ? input as Record<string, unknown>
    : null
  const command = fields
    ? String(fields.command ?? fields.cmd ?? fields.CommandLine ?? fields.toolSummary ?? '').trim()
    : ''
  return boundedHeadline(command || event.tool?.title?.trim() || event.tool?.name || '')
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

export function traceToolHasOutput(entry: MobileTraceToolEntry): boolean {
  const event = entry.finished
  if (!event) return false
  if (firstNonEmptyText(event.output, event.message, event.result_text, event.text) != null) return true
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
  if (event.type === 'tool_started' && event.tool?.input != null) {
    return readableToolInput(event.tool.name, event.tool.input)
  }
  if (event.type === 'tool_finished') {
    const text = firstNonEmptyText(event.output, event.message, event.result_text, event.text)
    return text != null ? readableJsonText(text) : event.error ?? ''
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
