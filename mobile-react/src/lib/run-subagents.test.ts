import assert from 'node:assert/strict'
import test from 'node:test'
import { activeRunSubagents, historicalRunSubagents, steeredInterruptedRunChain } from './run-subagents'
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

const state = (seq: number, run_id: string, id: string, name: string, status: string, providerRef: string): Event =>
  ev(seq, run_id, 'subagent_state', {
    id: `subagent:chat-1:${run_id}:${id}`,
    backend: 'cursor',
    subagent_id: id,
    subagent_tool_id: id,
    subagent_name: name,
    subagent_kind: 'generalPurpose',
    subagent_status: status,
    subagent_provider_ref: providerRef,
    subagent_started_at: `2026-11-29T10:00:${String(seq).padStart(2, '0')}Z`,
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

test('activeRunSubagents does NOT carry over stopped subagents after an explicit Stop + unrelated follow-up', () => {
  const events: Event[] = [
    ev(1, 'run-1', 'turn_started', { backend: 'cursor' }),
    taskStart(2, 'run-1', 'call-a', 'Worker Alpha'),
    taskStop(3, 'run-1', 'call-a', 'Worker Alpha'),
    ev(4, 'run-1', 'turn_finished', { backend: 'cursor', stopped: true, exit_code: 143 }),
    // No steer_interrupted_run_id: ordinary next message after explicit Stop.
    ev(5, 'run-2', 'turn_started', { backend: 'cursor' }),
  ]
  assert.deepEqual(activeRunSubagents(events, {}, 'cursor', true), [])
})

test('historicalRunSubagents preserves earlier turns in the timeline without duplicating the latest turn or :stop rows', () => {
  const events: Event[] = [
    ev(1, 'run-1', 'turn_started', { backend: 'cursor' }),
    taskStart(2, 'run-1', 'call-a', 'Worker Alpha'),
    taskStart(3, 'run-1', 'call-b', 'Worker Beta'),
    taskStop(4, 'run-1', 'call-a', 'Worker Alpha'),
    taskStop(5, 'run-1', 'call-b', 'Worker Beta'),
    ev(6, 'run-1', 'turn_finished', { backend: 'cursor', stopped: true, exit_code: 143 }),
    ev(7, 'run-2', 'turn_started', { backend: 'cursor', steer_interrupted_run_id: 'run-1' }),
    taskStart(8, 'run-2', 'call-a2', 'Worker Alpha', 'agent-a'),
  ]
  const states: Record<string, Event> = {
    'call-a': state(4, 'run-1', 'call-a', 'Worker Alpha', 'stopped', 'agent-a'),
    'call-b': state(5, 'run-1', 'call-b', 'Worker Beta', 'stopped', 'agent-b'),
  }

  // Turn 1 is historical once run-2 starts -> keeps both stopped subagents in its timeline trace row.
  const turn1 = historicalRunSubagents(events, states, 'cursor', 'run-1', 'turn:run-1:trace', events.slice(1, 5))
  assert.deepEqual(
    turn1.map(agent => [agent.id, agent.status]),
    [['call-a', 'stopped'], ['call-b', 'stopped']],
  )

  // Latest turn (run-2) returns empty so RunActivityBar owns it without duplication.
  assert.deepEqual(historicalRunSubagents(events, states, 'cursor', 'run-2', 'turn:run-2:trace', events.slice(7)), [])

  // Synthetic :stop rows return empty.
  assert.deepEqual(historicalRunSubagents(events, states, 'cursor', 'run-1', 'turn:run-1:stop', []), [])
})
