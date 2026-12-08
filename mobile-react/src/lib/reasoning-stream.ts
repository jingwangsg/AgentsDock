import type { Event, ReasoningSummaryStreamItem, ReasoningSummaryStreamSnapshot } from '../types'

function validIdentity(value: unknown): value is string {
  return typeof value === 'string' && value.length > 0 && value.length <= 256
    && !/[\u0000-\u001f\u007f]/.test(value)
}

/** Validate the transient reasoning stream lane separately so seq=0 packets never touch durable cursors. */
export function isReasoningSummaryStream(value: unknown): value is ReasoningSummaryStreamSnapshot {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false
  const packet = value as Record<string, unknown>
  if (packet.type !== 'reasoning_summary_stream'
    || !validIdentity(packet.session_id) || !validIdentity(packet.instance_id)
    || !Number.isSafeInteger(packet.revision) || Number(packet.revision) < 0
    || !Array.isArray(packet.items) || packet.items.length > 256) return false
  const identities = new Set<string>()
  let textSize = 0
  for (const entry of packet.items) {
    if (!entry || typeof entry !== 'object' || Array.isArray(entry)) return false
    const item = entry as Record<string, unknown>
    if (!validIdentity(item.run_id) || !validIdentity(item.item_id)
      || (item.backend !== 'codex' && item.backend !== 'gemini')
      || (item.phase !== 'summary' && item.phase !== 'reasoning')
      || typeof item.text !== 'string'
      || !Number.isSafeInteger(item.after_seq) || Number(item.after_seq) < 0
      || typeof item.ts !== 'string' || item.ts.length > 80 || !Number.isFinite(Date.parse(item.ts))) return false
    const key = JSON.stringify([item.run_id, item.item_id, item.phase])
    if (identities.has(key)) return false
    identities.add(key)
    textSize += item.text.length
    if (textSize > 8 * 1024 * 1024) return false
  }
  return true
}

/**
 * Overlay a live ephemeral reasoning snapshot onto durable events before timeline projection.
 * Durable history and terminal events always take precedence over stale stream items.
 */
export function mergeReasoningStreamEvents(
  events: Event[],
  stream: ReasoningSummaryStreamSnapshot | undefined,
  sessionId: string,
): Event[] {
  const items = stream?.items
  if (!items?.length) return events
  const terminalRuns = new Set<string>()
  const durableKeys = new Set<string>()
  for (const ev of events) {
    const rid = ev.run_id?.trim()
    if (!rid) continue
    if (ev.type === 'turn_finished' || ev.type === 'turn_stopped' || ev.type === 'turn_failed') {
      terminalRuns.add(rid)
    }
    if ((ev.type === 'reasoning_summary' || ev.type === 'reasoning_text') && ev.item_id?.trim()) {
      durableKeys.add(JSON.stringify([rid, ev.item_id.trim(), ev.phase === 'reasoning' ? 'reasoning' : 'summary']))
    }
  }
  let merged: Event[] | null = null
  for (const item of items) {
    if (!item.text.trim()) continue
    if (terminalRuns.has(item.run_id)) continue
    const key = JSON.stringify([item.run_id, item.item_id, item.phase === 'reasoning' ? 'reasoning' : 'summary'])
    if (durableKeys.has(key)) continue
    const synthetic: Event = {
      id: `stream:${key}`,
      session_id: sessionId,
      seq: item.after_seq + 0.5,
      type: item.phase === 'reasoning' ? 'reasoning_text' : 'reasoning_summary',
      ts: item.ts,
      run_id: item.run_id,
      item_id: item.item_id,
      backend: item.backend,
      phase: item.phase,
      text: item.text,
      reasoning_after_seq: item.after_seq,
    }
    if (!merged) merged = [...events]
    merged.push(synthetic)
  }
  return merged ?? events
}

export function shouldAcceptReasoningStream(
  previous: ReasoningSummaryStreamSnapshot | undefined,
  incoming: ReasoningSummaryStreamSnapshot,
): boolean {
  if (!previous) return true
  if (previous.instance_id !== incoming.instance_id) return true
  return incoming.revision >= previous.revision
}

export type { ReasoningSummaryStreamItem }
