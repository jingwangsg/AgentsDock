import type { Event, Snapshot } from '../types'

// Version 5 drops caches created before provider-only prompt suffixes were
// removed ahead of mobile truncation. A fresh server page can sanitize the
// complete record; a legacy cache may contain only an unverifiable fragment.
export const SNAPSHOT_CACHE_VERSION = 5

export function eventEndSeq(event: Pick<Event, 'seq' | 'merged_through_seq'>): number {
  return typeof event.merged_through_seq === 'number' && Number.isFinite(event.merged_through_seq)
    ? Math.max(event.seq, event.merged_through_seq)
    : event.seq
}

export function eventsEndSeq(events: readonly Pick<Event, 'seq' | 'merged_through_seq'>[]): number {
  let latest = 0
  for (const event of events) latest = Math.max(latest, eventEndSeq(event))
  return latest
}

/** Raw server-row span represented by a page after delta coalescing. */
export function rawEventSpan(events: readonly Pick<Event, 'seq' | 'merged_through_seq'>[]): number {
  let total = 0
  for (const event of events) total += Math.max(1, eventEndSeq(event) - event.seq + 1)
  return total
}

export function snapshotLatestSeq(snapshot?: Snapshot): number {
  let latest = snapshot?.latestSeq ?? 0
  for (const event of snapshot?.events ?? []) latest = Math.max(latest, eventEndSeq(event))
  return latest
}

/**
 * A full-tail response is the server's authoritative newest visible window.
 * Preserve locally loaded older pages only when they overlap that window.
 */
export function shouldReplaceCachedTimeline(
  current: Snapshot | undefined,
  incoming: Event[],
  latestSeq: number | null | undefined,
  hasMore: boolean,
  fullTail: boolean,
): boolean {
  if (!current?.events.length || !fullTail) return false

  // Snapshots written before session-scoped reconciliation can contain a
  // disconnected history window. One overlapping live event is not enough to
  // prove that legacy history belongs to the authoritative server tail.
  if (current.cacheVersion !== SNAPSHOT_CACHE_VERSION) return true

  const currentLatest = snapshotLatestSeq(current)
  if (latestSeq != null && latestSeq < currentLatest) return true

  if (!incoming.length) return !hasMore

  const currentSeqs = new Set(current.events.map(event => event.seq))
  const currentCoalesced = current.events.filter(event => eventEndSeq(event) > event.seq)
  return !incoming.some(event => {
    if (currentSeqs.has(event.seq)) return true
    const inEnd = eventEndSeq(event)
    return currentCoalesced.some(existing => existing.seq <= inEnd && eventEndSeq(existing) >= event.seq)
  })
}
