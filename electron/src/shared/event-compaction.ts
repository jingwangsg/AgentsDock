import type { Event, EventOutputBlob } from './types'
import { hasTimelineChangeSignal } from './timeline-change-signal'

export const TOOL_OUTPUT_PREVIEW_CHARS = 12_000

const TOOL_OUTPUT_OMISSION_PREFIX = '\n\n[AgentsDock omitted '
const TOOL_OUTPUT_OMISSION_SUFFIX = ' characters from this tool output]'
const TOOL_OUTPUT_OMISSION_PATTERN = /^\n\n\[AgentsDock omitted \d+ characters from this tool output\]$/

export function validOutputBlob(blob?: EventOutputBlob | null): EventOutputBlob | null {
  if (!blob) return null
  const sha = typeof blob.sha256 === 'string' ? blob.sha256.trim().toLowerCase() : ''
  if (!/^[0-9a-f]{64}$/u.test(sha)) return null
  if (!(blob.byte_size > 0 || Boolean(blob.head_preview) || Boolean(blob.tail_preview))) return null
  return { ...blob, sha256: sha }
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

export function compactTimelineEvent(event: Event): Event {
  if (event.type !== 'tool_finished' || typeof event.output !== 'string') return event
  if (hasTimelineChangeSignal(event.output)) return event

  const output = compactToolOutputPreview(event.output)
  return output === event.output ? event : { ...event, output }
}

export function compactTimelineEvents(events: Event[]): Event[] {
  let changed = false
  const compacted = events.map(event => {
    const next = compactTimelineEvent(event)
    if (next !== event) changed = true
    return next
  })
  return changed ? compacted : events
}

export function compactToolOutputPreview(output: string): string {
  if (output.length <= TOOL_OUTPUT_PREVIEW_CHARS || isCompactedToolOutput(output)) return output
  const omittedCharacters = output.length - TOOL_OUTPUT_PREVIEW_CHARS
  return output.slice(0, TOOL_OUTPUT_PREVIEW_CHARS)
    + TOOL_OUTPUT_OMISSION_PREFIX
    + omittedCharacters
    + TOOL_OUTPUT_OMISSION_SUFFIX
}

function isCompactedToolOutput(output: string): boolean {
  const marker = output.slice(TOOL_OUTPUT_PREVIEW_CHARS)
  return marker.startsWith(TOOL_OUTPUT_OMISSION_PREFIX)
    && marker.endsWith(TOOL_OUTPUT_OMISSION_SUFFIX)
    && TOOL_OUTPUT_OMISSION_PATTERN.test(marker)
}
