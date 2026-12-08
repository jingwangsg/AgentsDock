import assert from 'node:assert/strict'
import test from 'node:test'
import { isReasoningSummaryStream, mergeReasoningStreamEvents, shouldAcceptReasoningStream } from './reasoning-stream'
import { projectTimeline } from './timeline'
import type { Event, ReasoningSummaryStreamSnapshot } from '../types'

function event(seq: number, type: string, extra: Partial<Event> = {}): Event {
  return {
    id: `evt_${seq}`,
    session_id: 'sess-1',
    seq,
    type,
    ts: `2026-12-08T09:09:${String(seq).padStart(2, '0')}Z`,
    ...extra,
  }
}

test('isReasoningSummaryStream validates canonical server snapshots and rejects malformed packets', () => {
  const valid: ReasoningSummaryStreamSnapshot = {
    type: 'reasoning_summary_stream',
    session_id: 'sess-1',
    instance_id: 'srv-1',
    revision: 3,
    items: [{
      run_id: 'run-1',
      item_id: 'gemini-thought-1',
      backend: 'gemini',
      phase: 'summary',
      text: '**Writing jobs_daemon.rs**\n\nPreparing schedule math.',
      after_seq: 407,
      ts: '2026-12-08T09:09:30Z',
    }],
  }
  assert.equal(isReasoningSummaryStream(valid), true)
  assert.equal(isReasoningSummaryStream({ ...valid, items: [] }), true)
  assert.equal(isReasoningSummaryStream({ type: 'reasoning_summary_stream', seq: 500 }), false)
  assert.equal(isReasoningSummaryStream({ ...valid, revision: -1 }), false)
  assert.equal(isReasoningSummaryStream({ ...valid, items: [{ ...valid.items[0], backend: 'claude' }] }), false)
})

test('mergeReasoningStreamEvents overlays live thinking into active turn trace without advancing durable seq', () => {
  const durable = [
    event(406, 'turn_started', { run_id: 'run-1', backend: 'gemini', prompt: 'go on' }),
    event(407, 'process_started', { run_id: 'run-1', backend: 'gemini' }),
  ]
  const stream: ReasoningSummaryStreamSnapshot = {
    type: 'reasoning_summary_stream',
    session_id: 'sess-1',
    instance_id: 'srv-1',
    revision: 1,
    items: [{
      run_id: 'run-1',
      item_id: 'gemini-thought-1',
      backend: 'gemini',
      phase: 'summary',
      text: '**Writing jobs_daemon.rs**\n\nDrafting RRULE evaluation.',
      after_seq: 407,
      ts: '2026-12-08T09:10:00Z',
    }],
  }
  const merged = mergeReasoningStreamEvents(durable, stream, 'sess-1')
  assert.equal(durable.length, 2, 'must not mutate durable event ledger')
  const rows = projectTimeline(merged, [], 'gemini')
  const trace = rows.find(row => row.kind === 'trace')
  assert.ok(trace && trace.kind === 'trace', 'live reasoning stream must render an active Reasoning trace row')
  assert.equal(trace.active, true)
  assert.equal(trace.events.some(ev => ev.type === 'reasoning_summary' && ev.text?.includes('Writing jobs_daemon.rs')), true)

  // Durable summary for the same (run_id, item_id) wins and suppresses duplicate overlay.
  const settled = [
    ...durable,
    event(408, 'reasoning_summary', {
      run_id: 'run-1',
      item_id: 'gemini-thought-1',
      backend: 'gemini',
      phase: 'summary',
      text: '**Writing jobs_daemon.rs**\n\nFinal persisted thought.',
      reasoning_after_seq: 407,
    }),
  ]
  const afterDurable = mergeReasoningStreamEvents(settled, stream, 'sess-1')
  assert.equal(afterDurable, settled)

  // Terminal turn_finished suppresses stale stream snapshots.
  const finished = [
    ...durable,
    event(409, 'turn_finished', { run_id: 'run-1', backend: 'gemini', result_text: 'Done.' }),
  ]
  const afterFinish = mergeReasoningStreamEvents(finished, stream, 'sess-1')
  assert.equal(afterFinish, finished)
})

test('shouldAcceptReasoningStream ignores stale revisions on same instance and resets on server restart', () => {
  const snap1: ReasoningSummaryStreamSnapshot = {
    type: 'reasoning_summary_stream',
    session_id: 'sess-1',
    instance_id: 'srv-a',
    revision: 5,
    items: [],
  }
  assert.equal(shouldAcceptReasoningStream(snap1, { ...snap1, revision: 4 }), false)
  assert.equal(shouldAcceptReasoningStream(snap1, { ...snap1, revision: 5 }), true)
  assert.equal(shouldAcceptReasoningStream(snap1, { ...snap1, revision: 6 }), true)
  assert.equal(shouldAcceptReasoningStream(snap1, { ...snap1, instance_id: 'srv-b', revision: 1 }), true)
})
