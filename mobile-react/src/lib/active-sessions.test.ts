import assert from 'node:assert/strict'
import type { Health } from '../types'
import { classifyPushedSessionSummary, healthActiveSessions, reconcileHealthActiveSessions } from './active-sessions'

const health = { ok: true, active: ['chat-server'], active_sessions: ['chat-legacy'] } satisfies Health
const parsed = healthActiveSessions(health)
assert.ok(parsed.has('chat-server') && parsed.has('chat-legacy'), 'health should accept both active ID fields')

const current = new Set(['chat-live'])
assert.ok(
  reconcileHealthActiveSessions(health, current, 4, 5) === current,
  'a live event newer than the health request must win',
)

const refreshed = reconcileHealthActiveSessions(health, current, 5, 5)
assert.ok(refreshed.has('chat-server') && !refreshed.has('chat-live'), 'a current health response should be authoritative')

// Rust server mid-turn metadata push (e.g. markRead while running tools before any assistant_text):
// latest_agent_event_type still holds the previous turn's turn_finished.
assert.deepEqual(
  classifyPushedSessionSummary(
    { running: true, latest_event_seq: 41646, latest_event_type: 'tool_started', latest_agent_event_type: 'turn_finished' },
    { latest_event_seq: 41646 },
  ),
  { active: true, terminal: false },
  'explicit running=true summary must stay active even when latest_agent_event_type is the previous turn_finished',
)

// Legacy Python server (no `running` field) mid-turn metadata push during tool/reasoning/queue activity:
for (const midTurnType of ['process_started', 'reasoning_summary', 'tool_started', 'tool_finished', 'turn_queued', 'turn_unqueued']) {
  assert.deepEqual(
    classifyPushedSessionSummary(
      { latest_event_seq: 12, latest_event_type: midTurnType, latest_agent_event_type: 'turn_finished' },
      { latest_event_seq: 11 },
    ),
    { active: null, terminal: false },
    `legacy server mid-turn ${midTurnType} summary must neither clear active state nor look terminal`,
  )
}

// Legacy Python server turn start and turn end:
assert.deepEqual(
  classifyPushedSessionSummary(
    { latest_event_seq: 11, latest_event_type: 'turn_started', latest_agent_event_type: 'turn_finished' },
    { latest_event_seq: 10 },
  ),
  { active: true, terminal: false },
)
for (const endType of ['turn_finished', 'turn_stopped']) {
  assert.deepEqual(
    classifyPushedSessionSummary(
      { latest_event_seq: 15, latest_event_type: endType, latest_agent_event_type: endType },
      { latest_event_seq: 12 },
    ),
    { active: false, terminal: true },
  )
}

// Rust server explicit running=false after Codex trailer event following turn_finished:
assert.deepEqual(
  classifyPushedSessionSummary(
    { running: false, latest_event_seq: 16, latest_event_type: 'codex_token_usage', latest_agent_event_type: 'turn_finished' },
    { latest_event_seq: 14 },
  ),
  { active: false, terminal: true },
)

// Rust server superseded turn_finished while next queued turn is already running:
assert.deepEqual(
  classifyPushedSessionSummary(
    { running: true, latest_event_seq: 15, latest_event_type: 'turn_finished', latest_agent_event_type: 'turn_finished' },
    { latest_event_seq: 14 },
  ),
  { active: true, terminal: false },
)

// Delayed summary older than already-observed event seq must neither clear a new turn nor resurrect a stopped turn:
assert.deepEqual(
  classifyPushedSessionSummary(
    { running: false, latest_event_seq: 10, latest_event_type: 'turn_finished', latest_agent_event_type: 'turn_finished' },
    { latest_event_seq: 11 },
  ),
  { active: null, terminal: false },
)
assert.deepEqual(
  classifyPushedSessionSummary(
    { running: true, latest_event_seq: 12, latest_event_type: 'tool_started', latest_agent_event_type: 'turn_finished' },
    { latest_event_seq: 15 },
  ),
  { active: null, terminal: false },
)

console.log('active session reconciliation regressions passed')
