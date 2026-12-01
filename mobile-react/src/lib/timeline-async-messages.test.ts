import assert from 'node:assert/strict'
import type { Event } from '../types'
import { crossChatSemanticKey, isAsyncCrossChatMessage, projectTimeline, rowText } from './timeline'
import { sanitizeTimelineEvent, historicalTimelineEvents } from './timeline-memory'
import { reuseStableTimelineRows } from './timeline-row-reuse'
import { timelineTargetIsRepresented, timelineTargetRowIndex } from './timeline-history-navigation'

const message = (seq: number, status: string, patch: Partial<Event> = {}): Event => ({
  id: `message-event-${seq}`, session_id: 'recipient', seq, ts: `2026-09-10T10:00:${String(seq).padStart(2, '0')}Z`,
  type: `chat_conversation_message_${status}`, conversation_mode: 'async_route_v1',
  conversation_id: 'pair-a', message_id: 'message-a', handoff_id: 'message-a', cross_chat_envelope_id: 'message-a',
  source_session_id: 'sender', target_session_id: 'recipient', source_title: 'Research agent', target_title: 'Mobile agent',
  handoff_status: status, handoff_action: 'instruction', handoff_preview: 'Review the keyboard behavior.',
  ...patch,
})
const pending = [message(1, 'received'), message(2, 'queued', { queued_id: 'queued-a' })]
assert.deepEqual(projectTimeline(pending, []), [])
assert.deepEqual(projectTimeline([...pending, message(3, 'cancelled')], []), [], 'cancelled pending messages must remain exclusively in queue history')
assert.deepEqual(projectTimeline([...pending, message(3, 'failed')], []), [], 'unstarted incoming failures must not duplicate pending content')

const active = [
  ...pending,
  message(3, 'started', { queued_id: 'queued-a', handoff_status: 'running' }),
  message(4, 'started', { type: 'turn_started', purpose: 'cross_chat_handoff_delivery', run_id: 'delivery-run', prompt: '[Internal delivery wrapper]', queued_id: 'queued-a' }),
  message(5, 'delivered', { type: 'turn_finished', purpose: 'cross_chat_handoff_delivery', run_id: 'delivery-run', result_text: 'The review is complete.' }),
  message(6, 'delivered'),
]
const rows = projectTimeline(active, [])
assert.equal(rows.length, 2)
assert.equal(rows[0].kind, 'system')
if (rows[0].kind !== 'system') throw new Error('Missing async message')
assert.equal(rows[0].key, 'cross-chat:handoff:message-a')
assert.equal(rows[0].crossChatMessage, true)
assert.equal(rows[0].seq, 3)
assert.equal(rows[0].anchorTs, active[2].ts)
assert.equal(rows[0].event.handoff_status, 'delivered')
assert.deepEqual(rows[0].representedEventIds, ['message-event-1', 'message-event-2', 'message-event-3', 'message-event-6'])
assert.equal(rowText(rows[1]), 'The review is complete.')
assert.equal(rows.some(row => row.kind === 'message' && row.role === 'user'), false)
assert.equal(timelineTargetIsRepresented(rows, { eventId: 'message-event-2', seq: 2 }), true)
assert.equal(timelineTargetRowIndex(rows, { eventId: 'message-event-6', seq: 6 }), 0)
assert.equal(reuseStableTimelineRows(rows, projectTimeline(active, [])), rows, 'unchanged lifecycle projections preserve recycled rows')

const independent = projectTimeline([
  message(1, 'registered', { session_id: 'sender' }),
  message(2, 'started', { session_id: 'sender', source_session_id: 'recipient', target_session_id: 'sender', message_id: 'message-b', handoff_id: 'message-b', cross_chat_envelope_id: 'message-b' }),
  message(3, 'delivered', { session_id: 'sender' }),
], [])
assert.deepEqual(independent.map(row => row.key), ['cross-chat:handoff:message-a', 'cross-chat:handoff:message-b'])
assert.deepEqual(independent.map(row => row.seq), [1, 2], 'replies sharing a conversation remain separately anchored messages')

for (const field of ['cross_chat_envelope_id', 'handoff_id', 'message_id'] as const) {
  const value = message(1, 'registered', { cross_chat_envelope_id: undefined, handoff_id: undefined, message_id: undefined, [field]: 'only-id' })
  assert.equal(crossChatSemanticKey(value), 'cross-chat:handoff:only-id')
}
for (const event of [
  message(1, 'received', { type: 'cross_chat_handoff_received', conversation_mode: undefined }),
  message(1, 'received', { conversation_mode: undefined }),
  message(1, 'future'),
]) {
  assert.equal(isAsyncCrossChatMessage(event), false)
  const projected = projectTimeline([event], [])
  assert.equal(projected.length, 1)
  assert.equal(projected[0].kind === 'system' && projected[0].crossChatMessage, undefined)
}

const busyEvents: Event[] = []
for (const next of [
  message(1, 'started', { type: 'turn_started', run_id: 'busy-run', prompt: 'Finish existing work' }),
  message(2, 'received'), message(3, 'queued'),
  message(4, 'delivered', { type: 'assistant_text', run_id: 'busy-run', text: 'Existing result' }),
  message(5, 'delivered', { type: 'turn_finished', run_id: 'busy-run', result_text: 'Existing result' }),
  message(6, 'started'),
  message(7, 'started', { type: 'turn_started', purpose: 'cross_chat_handoff_delivery', run_id: 'delivery-run', prompt: '[Internal delivery wrapper]' }),
  message(8, 'delivered', { type: 'turn_finished', purpose: 'cross_chat_handoff_delivery', run_id: 'delivery-run', result_text: 'Message handled' }),
  message(9, 'delivered'),
]) {
  busyEvents.push(next)
  const hydrated = JSON.parse(JSON.stringify(busyEvents.map(sanitizeTimelineEvent))) as Event[]
  assert.deepEqual(projectTimeline(busyEvents.map(sanitizeTimelineEvent), []), projectTimeline(historicalTimelineEvents(hydrated.map(sanitizeTimelineEvent)), []), 'live events and hydrated history must agree at every delivery transition')
}
const busyRows = projectTimeline(busyEvents, [])
assert.equal(busyRows.findIndex(row => row.kind === 'system' && row.crossChatMessage), 2)
assert.equal(busyRows[2].seq, 6)
assert.deepEqual(busyRows.filter(row => row.kind === 'message').map(rowText), ['Finish existing work', 'Existing result', 'Message handled'])

const prepended = projectTimeline([message(0, 'received'), ...active], [])
assert.equal(prepended[0].key, rows[0].key)
assert.equal(prepended[0].seq, rows[0].seq, 'older pending packets must not move an admitted message')
const sparse = projectTimeline([message(10, 'delivered')], [])
assert.equal(sparse[0].seq, 10, 'compact history may use delivered as its earliest retained admission')
const cancelledAfterStart = projectTimeline([message(1, 'started'), message(2, 'cancelled')], [])
assert.equal(cancelledAfterStart.length, 1)
assert.equal(cancelledAfterStart[0].seq, 1)
assert.equal(cancelledAfterStart[0].kind === 'system' && cancelledAfterStart[0].event.handoff_status, 'cancelled')

const replacement = active.map(value => value.seq === 1 ? { ...value, handoff_preview: 'Updated retained preview' } : value)
assert.notEqual(reuseStableTimelineRows(rows, projectTimeline(replacement, []))[0], rows[0], 'an earlier lifecycle replacement must refresh the current card')

// Mailbox delivery anchors incoming messages on receipt (or migration), folds read/cancelled updates, and hides deleted incoming mail.
const mailboxReceived = message(11, 'received', {
  message_id: 'mailbox-1', handoff_id: 'mailbox-1', cross_chat_envelope_id: 'mailbox-1',
  delivery_mode: 'mailbox', inbox_state: 'unread', handoff_status: 'stored',
  received_at: '2026-09-10T10:00:11Z', handoff_preview: 'Please hand over the source code.',
})
const unreadMailboxRows = projectTimeline([mailboxReceived], [])
assert.equal(unreadMailboxRows.length, 1)
assert.equal(unreadMailboxRows[0].kind, 'system')
if (unreadMailboxRows[0].kind !== 'system') throw new Error('Missing incoming mailbox row')
assert.equal(unreadMailboxRows[0].crossChatMessage, true)
assert.equal(unreadMailboxRows[0].seq, 11)
assert.equal(unreadMailboxRows[0].anchorTs, '2026-09-10T10:00:11Z')
assert.equal(unreadMailboxRows[0].event.inbox_state, 'unread')

const mailboxRead = message(14, 'read', {
  message_id: 'mailbox-1', handoff_id: 'mailbox-1', cross_chat_envelope_id: 'mailbox-1',
  delivery_mode: 'mailbox', inbox_state: 'read', handoff_status: 'read',
  received_at: '2026-09-10T10:00:11Z', read_at: '2026-09-10T10:00:14Z',
  handoff_preview: 'Please hand over the source code.',
})
const readMailboxRows = projectTimeline([mailboxReceived, mailboxRead], [])
assert.equal(readMailboxRows.length, 1, 'read receipt must fold into the incoming mailbox card rather than emit an extra system row')
if (readMailboxRows[0].kind !== 'system') throw new Error('Missing read mailbox row')
assert.equal(readMailboxRows[0].seq, 11, 'read receipt must preserve receipt anchor sequence')
assert.equal(readMailboxRows[0].event.inbox_state, 'read')
assert.deepEqual(readMailboxRows[0].representedEventIds, ['message-event-11', 'message-event-14'])
assert.equal(reuseStableTimelineRows(readMailboxRows, projectTimeline([mailboxReceived, mailboxRead], [])), readMailboxRows, 'unchanged mailbox lifecycle preserves recycled rows')

// Out-of-order replay with an earlier unread event after read must keep the higher-priority inbox_state without breaking row reuse.
const outOfOrderMailbox = [mailboxRead, { ...mailboxReceived, seq: 15, id: 'message-event-15' }]
const normalizedMailboxRows = projectTimeline(outOfOrderMailbox, [])
assert.equal(normalizedMailboxRows.length, 1)
assert.equal(normalizedMailboxRows[0].kind === 'system' && normalizedMailboxRows[0].event.inbox_state, 'read')
assert.equal(reuseStableTimelineRows(normalizedMailboxRows, projectTimeline(outOfOrderMailbox, [])), normalizedMailboxRows)

const mailboxDeleted = message(16, 'deleted', {
  message_id: 'mailbox-1', handoff_id: 'mailbox-1', cross_chat_envelope_id: 'mailbox-1',
  delivery_mode: 'mailbox', inbox_state: 'deleted', handoff_status: 'deleted',
})
assert.deepEqual(projectTimeline([mailboxReceived, mailboxDeleted], []), [], 'deleted incoming mailbox messages must be hidden')

const mailboxMigrated = message(20, 'mailbox_migrated', {
  message_id: 'mailbox-2', handoff_id: 'mailbox-2', cross_chat_envelope_id: 'mailbox-2',
  delivery_mode: 'mailbox', inbox_state: 'unread', handoff_status: 'stored',
})
const migratedRows = projectTimeline([mailboxMigrated], [])
assert.equal(migratedRows.length, 1)
assert.equal(migratedRows[0].kind === 'system' && migratedRows[0].crossChatMessage, true)
assert.equal(migratedRows[0].seq, 20)

// Non-mailbox read/deleted events remain unrecognized protocol events.
assert.equal(isAsyncCrossChatMessage(message(30, 'read', { delivery_mode: undefined })), false)
console.log('async cross-chat timeline regressions passed')
