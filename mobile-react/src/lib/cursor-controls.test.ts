import assert from 'node:assert/strict'
import {
  cursorControlsCapability,
  cursorGoalContinuationLabel,
  cursorGoalElapsedMs,
  cursorGoalStatusLabel,
  isCursorControlEvent,
  latestCursorControlEventSeq,
} from './cursor-controls'
import type { CursorGoal, Event, Health } from '../types'

const healthWith = (cursor_controls: unknown): Health => ({
  ok: true,
  capabilities: { cursor_controls: cursor_controls as never },
})

// Capability gating matches desktop CursorRuntimeContext.
assert.equal(cursorControlsCapability(null), null)
assert.equal(cursorControlsCapability({ ok: true, capabilities: {} }), null)
assert.equal(cursorControlsCapability(healthWith({ available: false, features: { goals: true } })), null)
assert.equal(cursorControlsCapability(healthWith({ available: true, features: { goals: false } })), null)
assert.equal(cursorControlsCapability(healthWith({ available: true, version: 1, features: { goals: true } }))?.available, true)
assert.equal(cursorControlsCapability(healthWith({ available: true }))?.available, true)

// Event matching and latest sequence selection.
for (const type of ['cursor_goal_changed', 'turn_started', 'turn_finished', 'turn_stopped', 'turn_unqueued', 'turn_queue_paused', 'error', 'history_rewound']) {
  assert.equal(isCursorControlEvent(type), true, `${type} must trigger Cursor runtime refresh`)
}
assert.equal(isCursorControlEvent('assistant_text'), false)
assert.equal(isCursorControlEvent('tool_started'), false)

const events: Event[] = [
  { seq: 1, id: 'e1', session_id: 's', type: 'turn_started', ts: '' },
  { seq: 4, id: 'e4', session_id: 's', type: 'cursor_goal_changed', ts: '' },
  { seq: 7, id: 'e7', session_id: 's', type: 'assistant_text', ts: '' },
]
assert.equal(latestCursorControlEventSeq(events), 4)
assert.equal(latestCursorControlEventSeq([]), 0)

// Elapsed accrual ticks only while Cursor is actively running.
const activeGoal: CursorGoal = {
  goal_id: 'g1',
  objective: 'Keep tests passing',
  status: 'active',
  active_duration_ms: 40_000,
  last_accrued_at_ms: 100_000,
  continuation_count: 2,
}
assert.equal(cursorGoalElapsedMs(activeGoal, true, 125_000), 65_000)
assert.equal(cursorGoalElapsedMs(activeGoal, false, 125_000), 40_000, 'stopped goal must freeze elapsed duration')
assert.equal(cursorGoalElapsedMs(activeGoal, true, 90_000), 40_000, 'clock skew must never subtract elapsed time')
assert.equal(cursorGoalElapsedMs({ objective: 'Fresh', status: 'active', last_accrued_at_ms: 100_000 }, true, 105_000), 5_000)
assert.equal(Number.isNaN(cursorGoalElapsedMs({ objective: 'Fresh', status: 'active', last_accrued_at_ms: 100_000 }, false, 105_000)), true)
assert.equal(Number.isNaN(cursorGoalElapsedMs(null, true, 105_000)), true)

// Status and continuation formatting.
assert.equal(cursorGoalStatusLabel(activeGoal, true), 'Active')
assert.equal(cursorGoalStatusLabel(activeGoal, false), 'Stopped')
assert.equal(cursorGoalStatusLabel({ ...activeGoal, status: 'paused' }, false), 'Paused')
assert.equal(cursorGoalStatusLabel({ ...activeGoal, status: 'complete' }, false), 'Completed')
assert.equal(cursorGoalStatusLabel({ ...activeGoal, status: 'cleared' }, false), 'Cleared')
assert.equal(cursorGoalContinuationLabel(undefined), null)
assert.equal(cursorGoalContinuationLabel(0), null)
assert.equal(cursorGoalContinuationLabel(1), '1 continuation')
assert.equal(cursorGoalContinuationLabel(3), '3 continuations')

console.log('cursor-controls tests passed')
