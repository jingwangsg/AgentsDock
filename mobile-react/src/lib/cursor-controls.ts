import type { CursorGoal, Event, Health, JsonValue } from '../types'

export interface CursorControlsCapability {
  available: true
  version?: number
  features?: Record<string, JsonValue>
}

/** Matches desktop CursorRuntimeContext's capability gate: available and goals not explicitly disabled. */
export function cursorControlsCapability(health: Health | null | undefined): CursorControlsCapability | null {
  const capabilities = recordValue(health?.capabilities)
  const candidate = recordValue(capabilities.cursor_controls)
  if (candidate.available !== true) return null
  const features = recordValue(candidate.features)
  if (features.goals === false) return null
  const version = typeof candidate.version === 'number' && Number.isFinite(candidate.version)
    ? candidate.version
    : undefined
  return { available: true, version, features }
}

export function isCursorControlEvent(type: string): boolean {
  return type === 'cursor_goal_changed'
    || type === 'turn_started'
    || type === 'turn_finished'
    || type === 'turn_stopped'
    || type === 'turn_unqueued'
    || type === 'turn_queue_paused'
    || type === 'error'
    || type === 'history_rewound'
}

export function latestCursorControlEventSeq(events: readonly Event[]): number {
  for (let index = events.length - 1; index >= 0; index -= 1) {
    const event = events[index]
    if (isCursorControlEvent(event.type)) return event.seq
  }
  return 0
}

/**
 * Elapsed milliseconds for a Cursor goal. Cursor's headless interrupt leaves
 * GoalState.status == active while stopped, so live accrual runs only while
 * Cursor is actively executing.
 */
export function cursorGoalElapsedMs(goal: CursorGoal | null, liveRunning: boolean, now: number): number {
  if (!goal) return NaN
  const accruedMs = liveRunning && goal.last_accrued_at_ms != null
    ? Math.max(0, now - goal.last_accrued_at_ms)
    : 0
  if (goal.active_duration_ms != null) return goal.active_duration_ms + accruedMs
  return liveRunning && goal.last_accrued_at_ms != null ? accruedMs : NaN
}

export function cursorGoalStatusLabel(goal: CursorGoal, busy: boolean): string {
  if (goal.status === 'active' && !busy) return 'Stopped'
  switch (goal.status) {
    case 'active': return 'Active'
    case 'paused': return 'Paused'
    case 'complete': return 'Completed'
    case 'cleared': return 'Cleared'
  }
}

export function cursorGoalContinuationLabel(count: number | undefined): string | null {
  if (count == null || count <= 0) return null
  return count === 1 ? '1 continuation' : `${count} continuations`
}

function recordValue(value: unknown): Record<string, JsonValue> {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? value as Record<string, JsonValue>
    : {}
}
