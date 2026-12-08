import type { Event } from './types'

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

export function timelineCacheHasGap(cachedVisible: number, incomingVisible: number, authoritativeTotal?: number | null, oldestCachedSeq?: number | null): boolean {
  if (authoritativeTotal == null || authoritativeTotal < 0) return false
  if (authoritativeTotal <= cachedVisible + incomingVisible) return false
  // A partial tail beginning after sequence one remains pageable. Sequence one
  // plus a much newer tail cannot be paged because `before=1` skips the gap.
  return oldestCachedSeq == null || oldestCachedSeq <= 1
}
