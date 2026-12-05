import assert from 'node:assert/strict'
import test from 'node:test'
import {
  activeRunSubagents,
  EMPTY_SUBAGENTS,
  historicalRunSubagents,
  sameSubagentList,
  steeredInterruptedRunChain,
  subagentSnapshotMeta,
} from './run-subagents'
import { projectTimeline } from './timeline'
import { sameTimelineRow } from './timeline-row-reuse'
import type { Event } from '../types'

const ev = (seq: number, run_id: string, type: string, extra: Partial<Event> = {}): Event => ({
  id: `ev-${seq}`,
  seq,
  session_id: 'chat-1',
  run_id,
  type,
  ts: `2026-11-29T10:00:${String(seq).padStart(2, '0')}Z`,
  ...extra,
})

const taskStart = (seq: number, run_id: string, id: string, description: string, resume?: string): Event =>
  ev(seq, run_id, 'tool_started', {
    tool: { id, name: 'task', input: { description, ...(resume ? { resume } : {}) } },
  })

const taskStop = (seq: number, run_id: string, id: string, description: string, resume?: string): Event =>
  ev(seq, run_id, 'tool_finished', {
    tool_id: id,
    tool: { id, name: 'task', input: { description, ...(resume ? { resume } : {}) } },
    output: 'Cursor tool stopped before completion.',
    exit_code: 1,
  })

const taskDone = (seq: number, run_id: string, id: string, description: string, resume?: string): Event =>
  ev(seq, run_id, 'tool_finished', {
    tool_id: id,
    tool: { id, name: 'task', input: { description, ...(resume ? { resume } : {}) } },
    output: '{}',
    exit_code: 0,
  })

const state = (
  seq: number,
  run_id: string,
  id: string,
  name: string,
  status: string,
  providerRef?: string,
  extra: Partial<Event> = {},
): Event =>
  ev(seq, run_id, 'subagent_state', {
    id: `subagent:chat-1:${run_id}:${id}`,
    backend: 'cursor',
    subagent_id: id,
    subagent_tool_id: id,
    subagent_name: name,
    subagent_kind: 'generalPurpose',
    subagent_status: status,
    ...(providerRef ? { subagent_provider_ref: providerRef } : {}),
    subagent_started_at: `2026-11-29T10:00:${String(seq).padStart(2, '0')}Z`,
    ...extra,
  })

test('steeredInterruptedRunChain walks backwards through chained Send-now turns and stops on cycles', () => {
  const events: Event[] = [
    ev(1, 'run-1', 'turn_started', { backend: 'cursor' }),
    ev(2, 'run-2', 'turn_started', { backend: 'cursor', steer_interrupted_run_id: 'run-1' }),
    ev(3, 'run-3', 'turn_started', { backend: 'cursor', steer_interrupted_run_id: 'run-2' }),
  ]
  assert.deepEqual(steeredInterruptedRunChain(events, 'run-3'), ['run-3', 'run-2', 'run-1'])

  const cyclic: Event[] = [
    ev(1, 'run-a', 'turn_started', { backend: 'cursor', steer_interrupted_run_id: 'run-b' }),
    ev(2, 'run-b', 'turn_started', { backend: 'cursor', steer_interrupted_run_id: 'run-a' }),
  ]
  assert.deepEqual(steeredInterruptedRunChain(cyclic, 'run-b'), ['run-b', 'run-a'])
})

test('activeRunSubagents carries stopped subagents across Send now, deduplicates resumed ones, and handles chained steers', () => {
  const events: Event[] = [
    ev(1, 'run-1', 'turn_started', { backend: 'cursor' }),
    taskStart(2, 'run-1', 'call-a', 'Worker Alpha'),
    taskStart(3, 'run-1', 'call-b', 'Worker Beta'),
    taskStart(4, 'run-1', 'call-c', 'Worker Gamma'),
    taskStop(5, 'run-1', 'call-a', 'Worker Alpha'),
    taskStop(6, 'run-1', 'call-b', 'Worker Beta'),
    taskStop(7, 'run-1', 'call-c', 'Worker Gamma'),
    ev(8, 'run-1', 'turn_finished', { backend: 'cursor', stopped: true, exit_code: 143 }),
    ev(9, 'run-2', 'turn_started', { backend: 'cursor', steer_interrupted_run_id: 'run-1' }),
    taskStart(10, 'run-2', 'call-a2', 'Worker Alpha', 'agent-a'),
    taskStop(11, 'run-2', 'call-a2', 'Worker Alpha', 'agent-a'),
    ev(12, 'run-2', 'turn_finished', { backend: 'cursor', stopped: true, exit_code: 143 }),
    ev(13, 'run-3', 'turn_started', { backend: 'cursor', steer_interrupted_run_id: 'run-2' }),
    taskStart(14, 'run-3', 'call-b3', 'Worker Beta', 'agent-b'),
  ]
  const states: Record<string, Event> = {
    'call-a': state(5, 'run-1', 'call-a', 'Worker Alpha', 'stopped', 'agent-a'),
    'call-b': state(6, 'run-1', 'call-b', 'Worker Beta', 'stopped', 'agent-b'),
    'call-c': state(7, 'run-1', 'call-c', 'Worker Gamma', 'stopped', 'agent-c'),
  }

  // While run-3 is active:
  // - Alpha comes from run-2 (stopped, supersedes run-1's call-a)
  // - Beta comes from run-3 (starting, supersedes run-1's call-b)
  // - Gamma comes from run-1 (stopped, not yet resumed)
  const live = activeRunSubagents(events, states, 'cursor', true)
  assert.deepEqual(
    live.map(agent => [agent.runId, agent.id, agent.status]),
    [
      ['run-1', 'call-c', 'stopped'],
      ['run-2', 'call-a2', 'stopped'],
      ['run-3', 'call-b3', 'starting'],
    ],
  )

  // Once run-3 finishes without resuming Alpha or Gamma, RunActivityBar only owns run-3's own subagent.
  const finished = activeRunSubagents(
    [...events, ev(15, 'run-3', 'turn_finished', { backend: 'cursor', stopped: false, exit_code: 0 })],
    states,
    'cursor',
    false,
  )
  assert.deepEqual(
    finished.map(agent => [agent.runId, agent.id, agent.status]),
    [['run-3', 'call-b3', 'completed']],
  )
})

test('R2: after a chained Send now, a subagent resumed and completed in run B never reappears as stopped during run C', () => {
  const events: Event[] = [
    ev(1, 'run-1', 'turn_started', { backend: 'cursor' }),
    taskStart(2, 'run-1', 'call-a', 'Worker Alpha'),
    taskStart(3, 'run-1', 'call-b', 'Worker Beta'),
    taskStop(4, 'run-1', 'call-a', 'Worker Alpha'),
    taskStop(5, 'run-1', 'call-b', 'Worker Beta'),
    ev(6, 'run-1', 'turn_finished', { backend: 'cursor', stopped: true, exit_code: 143 }),
    ev(7, 'run-2', 'turn_started', { backend: 'cursor', steer_interrupted_run_id: 'run-1' }),
    taskStart(8, 'run-2', 'call-a2', 'Worker Alpha', 'agent-a'),
    taskStart(9, 'run-2', 'call-b2', 'Worker Beta', 'agent-b'),
    taskDone(10, 'run-2', 'call-a2', 'Worker Alpha', 'agent-a'),
    taskStop(11, 'run-2', 'call-b2', 'Worker Beta', 'agent-b'),
    ev(12, 'run-2', 'turn_finished', { backend: 'cursor', stopped: true, exit_code: 143 }),
    ev(13, 'run-3', 'turn_started', { backend: 'cursor', steer_interrupted_run_id: 'run-2' }),
  ]
  const states: Record<string, Event> = {
    'call-a': state(4, 'run-1', 'call-a', 'Worker Alpha', 'stopped', 'agent-a'),
    'call-b': state(5, 'run-1', 'call-b', 'Worker Beta', 'stopped', 'agent-b'),
    'call-a2': state(10, 'run-2', 'call-a2', 'Worker Alpha', 'completed', 'agent-a'),
    'call-b2': state(11, 'run-2', 'call-b2', 'Worker Beta', 'stopped', 'agent-b'),
  }

  const live = activeRunSubagents(events, states, 'cursor', true)
  assert.deepEqual(
    live.map(agent => [agent.runId, agent.id, agent.status]),
    [['run-2', 'call-b2', 'stopped']],
    'completed Alpha from run-2 supersedes run-1 Alpha so only stopped Beta from run-2 is carried forward',
  )
})

test('R6: activeRunSubagents carry-forward is Cursor-only; Claude and Codex bars stay unchanged on steered turns', () => {
  // Codex: a collaborator the model closed in a superseded run must NOT appear as stopped in the steered run.
  const codexEvents: Event[] = [
    ev(1, 'run-1', 'turn_started', { backend: 'codex' }),
    ev(2, 'run-1', 'tool_started', { backend: 'codex', tool: { id: 'spawn-1', name: 'spawn_agent', input: { task_name: 'Audit API' } } }),
    ev(3, 'run-1', 'turn_stopped', { backend: 'codex' }),
    ev(4, 'run-2', 'turn_started', { backend: 'codex', steer_interrupted_run_id: 'run-1' }),
  ]
  const codexStates: Record<string, Event> = {
    'thread-1': state(3, 'run-1', 'thread-1', 'Audit API', 'closed', undefined, {
      backend: 'codex',
      subagent_tool_id: 'spawn-1',
      subagent_kind: 'collaborator',
    }),
  }
  assert.deepEqual(activeRunSubagents(codexEvents, codexStates, 'codex', true), EMPTY_SUBAGENTS)

  // Claude: an agent marked stopped by a native-steer turn_stopped must NOT be carried forward as stopped.
  const claudeEvents: Event[] = [
    ev(1, 'run-1', 'turn_started', { backend: 'claude' }),
    ev(2, 'run-1', 'tool_started', { backend: 'claude', tool: { id: 'agent-1', name: 'Agent', input: { description: 'Review server' } } }),
    ev(3, 'run-1', 'turn_stopped', { backend: 'claude' }),
    ev(4, 'run-2', 'turn_started', { backend: 'claude', steer_interrupted_run_id: 'run-1' }),
  ]
  assert.deepEqual(activeRunSubagents(claudeEvents, {}, 'claude', true), EMPTY_SUBAGENTS)
})

test('activeRunSubagents does NOT carry over stopped subagents after an explicit Stop + unrelated follow-up', () => {
  const events: Event[] = [
    ev(1, 'run-1', 'turn_started', { backend: 'cursor' }),
    taskStart(2, 'run-1', 'call-a', 'Worker Alpha'),
    taskStop(3, 'run-1', 'call-a', 'Worker Alpha'),
    ev(4, 'run-1', 'turn_finished', { backend: 'cursor', stopped: true, exit_code: 143 }),
    // No steer_interrupted_run_id: ordinary next message after explicit Stop.
    ev(5, 'run-2', 'turn_started', { backend: 'cursor' }),
  ]
  assert.deepEqual(activeRunSubagents(events, {}, 'cursor', true), EMPTY_SUBAGENTS)
})

test('M1: multi-slice steered runs scope historicalRunSubagents strictly by slice seq range (afterSeq / throughSeq)', () => {
  const events: Event[] = [
    ev(1, 'run-1', 'turn_started', { backend: 'claude', prompt: 'Check the server' }),
    ev(2, 'run-1', 'tool_started', { backend: 'claude', tool: { id: 'agent-srv', name: 'Agent', input: { description: 'Review server' } } }),
    ev(3, 'run-1', 'tool_finished', { backend: 'claude', tool_id: 'agent-srv', output: 'done', exit_code: 0 }),
    ev(4, 'run-1', 'assistant_text', { backend: 'claude', text: 'Server checked.' }),
    ev(5, 'run-1', 'turn_steered', { backend: 'claude', prompt: 'Now check the phone too', native_steer: true, provider_user_authored: true }),
    ev(6, 'run-1', 'tool_started', { backend: 'claude', tool: { id: 'agent-phone', name: 'Agent', input: { description: 'Review phone' } } }),
    ev(7, 'run-1', 'tool_finished', { backend: 'claude', tool_id: 'agent-phone', output: 'done', exit_code: 0 }),
    ev(8, 'run-1', 'assistant_text', { backend: 'claude', text: 'Phone checked.' }),
    ev(9, 'run-1', 'turn_finished', { backend: 'claude', exit_code: 0 }),
    ev(10, 'run-2', 'turn_started', { backend: 'claude', prompt: 'Next question' }),
  ]
  const states: Record<string, Event> = {
    'task-srv': state(3, 'run-1', 'task-srv', 'Review server', 'completed', undefined, {
      backend: 'claude',
      subagent_tool_id: 'agent-srv',
      subagent_started_at: '2026-11-29T10:00:02Z',
    }),
    'task-phone': state(7, 'run-1', 'task-phone', 'Review phone', 'completed', undefined, {
      backend: 'claude',
      subagent_tool_id: 'agent-phone',
      subagent_started_at: '2026-11-29T10:00:06Z',
    }),
  }

  const rows = projectTimeline(events, [], 'claude')
  const slices = rows.filter(row => row.kind === 'trace' && row.runId === 'run-1')
  assert.equal(slices.length, 2)
  assert.equal(slices[0].afterSeq, undefined)
  assert.equal(slices[0].throughSeq, 4)
  assert.equal(slices[1].afterSeq, 5)
  assert.equal(slices[1].throughSeq, undefined)

  // sameTimelineRow detects slice bound changes when a turn_steered closes a slice.
  assert.equal(sameTimelineRow(slices[0], { ...slices[0], throughSeq: undefined }), false)

  const slice1Agents = historicalRunSubagents(events, states, 'claude', 'run-1', {
    afterSeq: slices[0].afterSeq,
    throughSeq: slices[0].throughSeq,
  })
  const slice2Agents = historicalRunSubagents(events, states, 'claude', 'run-1', {
    afterSeq: slices[1].afterSeq,
    throughSeq: slices[1].throughSeq,
  })
  assert.deepEqual(slice1Agents.map(agent => agent.name), ['Review server'])
  assert.deepEqual(slice2Agents.map(agent => agent.name), ['Review phone'])
})

test('R7: an earlier-turn still-running child appears ONLY in activeRunSubagents, never duplicated in historicalRunSubagents', () => {
  const events: Event[] = [
    ev(1, 'run-1', 'turn_started', { backend: 'claude' }),
    ev(2, 'run-1', 'tool_started', { backend: 'claude', tool: { id: 'bg-1', name: 'Agent', input: { description: 'Watch build', run_in_background: true } } }),
    ev(3, 'run-1', 'tool_finished', { backend: 'claude', tool_id: 'bg-1', output: 'Async agent launched' }),
    ev(4, 'run-1', 'turn_finished', { backend: 'claude', exit_code: 0 }),
    ev(5, 'run-2', 'turn_started', { backend: 'claude' }),
  ]
  const runningStates: Record<string, Event> = {
    'task-bg': state(3, 'run-1', 'task-bg', 'Watch build', 'running', undefined, {
      backend: 'claude',
      subagent_tool_id: 'bg-1',
    }),
  }

  assert.deepEqual(activeRunSubagents(events, runningStates, 'claude', true).map(a => [a.id, a.status]), [['task-bg', 'running']])
  assert.equal(historicalRunSubagents(events, runningStates, 'claude', 'run-1'), EMPTY_SUBAGENTS)

  // Once the background agent completes, ownership transfers cleanly from RunActivityBar to Turn 1's historical trace.
  const doneStates: Record<string, Event> = {
    'task-bg': state(6, 'run-1', 'task-bg', 'Watch build', 'completed', undefined, {
      backend: 'claude',
      subagent_tool_id: 'bg-1',
    }),
  }
  assert.equal(activeRunSubagents(events, doneStates, 'claude', false), EMPTY_SUBAGENTS)
  assert.deepEqual(historicalRunSubagents(events, doneStates, 'claude', 'run-1').map(a => [a.id, a.status]), [['task-bg', 'completed']])
})

test('R8: historicalRunSubagents enforces completeness against 64-item snapshot truncation, compact pages, and paged-out runs', () => {
  const events: Event[] = [
    ev(10, 'run-straddle', 'turn_started', { backend: 'cursor' }),
    taskStart(11, 'run-straddle', 'call-s1', 'Straddle 1'),
    taskDone(12, 'run-straddle', 'call-s1', 'Straddle 1'),
    ev(15, 'run-straddle', 'turn_finished', { backend: 'cursor', exit_code: 0 }),
    ev(20, 'run-complete', 'turn_started', { backend: 'cursor' }),
    taskStart(21, 'run-complete', 'call-c1', 'Complete 1'),
    taskDone(22, 'run-complete', 'call-c1', 'Complete 1'),
    ev(25, 'run-complete', 'turn_finished', { backend: 'cursor', exit_code: 0 }),
    ev(30, 'run-latest', 'turn_started', { backend: 'cursor' }),
  ]
  const states: Record<string, Event> = {
    'call-old': state(5, 'run-paged-out', 'call-old', 'Paged out', 'completed', 'agent-old'),
    'call-s1': state(12, 'run-straddle', 'call-s1', 'Straddle 1', 'completed', 'agent-s1'),
    'call-c1': state(22, 'run-complete', 'call-c1', 'Complete 1', 'completed', 'agent-c1'),
  }

  // 1. Server returned ALL subagents (count === subagents.length): every historical turn (even paged-out) is complete.
  const uncappedMeta = subagentSnapshotMeta({ count: 3, subagents: Object.values(states) })
  assert.deepEqual(uncappedMeta, { complete: true, truncatedFloorSeq: null })
  assert.equal(historicalRunSubagents(events, states, 'cursor', 'run-paged-out', { snapshotMeta: uncappedMeta }).length, 1)
  assert.equal(historicalRunSubagents(events, states, 'cursor', 'run-straddle', { snapshotMeta: uncappedMeta }).length, 1)
  assert.equal(historicalRunSubagents(events, states, 'cursor', 'run-complete', { snapshotMeta: uncappedMeta }).length, 1)

  // 2. Server truncated at 64 (count > subagents.length) with lowest returned terminal seq = 12 (call-s1):
  //    - run-paged-out (not in live events) -> hidden
  //    - run-straddle (turn_started seq 10 <= floor 12) -> hidden (could have evicted siblings!)
  //    - run-complete (turn_started seq 20 > floor 12) -> shown (guaranteed complete!)
  const cappedMeta = subagentSnapshotMeta({
    count: 80,
    subagents: [states['call-s1'], states['call-c1']],
  })
  assert.deepEqual(cappedMeta, { complete: false, truncatedFloorSeq: 12 })
  assert.equal(historicalRunSubagents(events, states, 'cursor', 'run-paged-out', { snapshotMeta: cappedMeta }), EMPTY_SUBAGENTS)
  assert.equal(historicalRunSubagents(events, states, 'cursor', 'run-straddle', { snapshotMeta: cappedMeta }), EMPTY_SUBAGENTS)
  assert.equal(historicalRunSubagents(events, states, 'cursor', 'run-complete', { snapshotMeta: cappedMeta }).length, 1)

  // 3. Before /subagents resolves on a compact semantic page (semanticPaging: true, no snapshotMeta):
  //    never render a 1-anchor partial count.
  assert.equal(historicalRunSubagents(events, {}, 'cursor', 'run-complete', { semanticPaging: true }), EMPTY_SUBAGENTS)

  // 4. Without snapshotMeta, a paged-out run (whose turn_started is absent from live events) stays hidden.
  assert.equal(historicalRunSubagents(events, states, 'cursor', 'run-paged-out'), EMPTY_SUBAGENTS)
})

test('R3: sameSubagentList keeps earlier-turn references stable across live events and notices badge transitions', () => {
  const baseEvents: Event[] = [
    ev(1, 'run-1', 'turn_started', { backend: 'cursor' }),
    taskStart(2, 'run-1', 'call-a', 'Worker Alpha'),
    taskStop(3, 'run-1', 'call-a', 'Worker Alpha'),
    ev(4, 'run-1', 'turn_finished', { backend: 'cursor', stopped: true, exit_code: 143 }),
    ev(5, 'run-2', 'turn_started', { backend: 'cursor', steer_interrupted_run_id: 'run-1' }),
  ]
  const states: Record<string, Event> = {
    'call-a': state(3, 'run-1', 'call-a', 'Worker Alpha', 'stopped', 'agent-a'),
  }
  const before = historicalRunSubagents(baseEvents, states, 'cursor', 'run-1')
  // Appending an unrelated live text event to run-2 produces a structurally identical run-1 list.
  const afterNoise = historicalRunSubagents(
    [...baseEvents, ev(6, 'run-2', 'assistant_text', { backend: 'cursor', text: 'Checking README...' })],
    states,
    'cursor',
    'run-1',
  )
  assert.equal(sameSubagentList(before, afterNoise), true)

  // Resuming agent-a in run-2 updates run-1's call-a with resumedByKey/resumedByStatus -> detected as changed.
  const afterResume = historicalRunSubagents(
    [...baseEvents, taskStart(6, 'run-2', 'call-a2', 'Worker Alpha', 'agent-a')],
    states,
    'cursor',
    'run-1',
  )
  assert.equal(sameSubagentList(before, afterResume), false)
  assert.equal(afterResume[0]?.resumedByStatus, 'starting')

  // Latest turn always returns the shared EMPTY_SUBAGENTS reference.
  assert.equal(historicalRunSubagents(baseEvents, states, 'cursor', 'run-2'), EMPTY_SUBAGENTS)
})

test('activeRunSubagents and historicalRunSubagents include Antigravity subagents', () => {
  const events: Event[] = [
    { id: 'e1', seq: 1, session_id: 's', type: 'turn_started', ts: '2026-12-04T10:00:00Z', run_id: 'run-1', backend: 'gemini', prompt: 'Scan' },
    {
      id: 'e2', seq: 2, session_id: 's', type: 'tool_started', ts: '2026-12-04T10:00:01Z', run_id: 'run-1', backend: 'gemini', tool_id: 'sub-1',
      tool: { id: 'sub-1', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Skill Auditor' } },
    },
    {
      id: 'e3', seq: 3, session_id: 's', type: 'tool_finished', ts: '2026-12-04T10:00:05Z', run_id: 'run-1', backend: 'gemini', tool_id: 'sub-1',
      tool: { id: 'sub-1', name: 'invoke_subagent' }, exit_code: 0, output: 'Verified',
    },
    { id: 'e4', seq: 4, session_id: 's', type: 'turn_finished', ts: '2026-12-04T10:00:06Z', run_id: 'run-1', backend: 'gemini', result_text: 'Done' },
    { id: 'e5', seq: 5, session_id: 's', type: 'turn_started', ts: '2026-12-04T10:01:00Z', run_id: 'run-2', backend: 'gemini', prompt: 'Follow-up' },
    {
      id: 'e6', seq: 6, session_id: 's', type: 'tool_started', ts: '2026-12-04T10:01:01Z', run_id: 'run-2', backend: 'gemini', tool_id: 'sub-2',
      tool: { id: 'sub-2', name: 'invoke_agent', input: { agent_name: 'verifier' } },
    },
  ]
  const live = activeRunSubagents(events, {}, 'gemini', true)
  assert.equal(live.length, 1)
  assert.equal(live[0]?.name, 'verifier')
  assert.equal(live[0]?.status, 'starting')

  const historical = historicalRunSubagents(events, {}, 'gemini', 'run-1')
  assert.equal(historical.length, 1)
  assert.equal(historical[0]?.name, 'Skill Auditor')
  assert.equal(historical[0]?.status, 'completed')
})
