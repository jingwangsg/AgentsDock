import type { AgentFile, Event } from '../types'
import { messageText } from './format'
import { timelineEventLabel } from './timeline-labels'
import { timelineTargetIsRepresented } from './timeline-history-navigation'
import {
  ACTIVE_TRACE_PROGRESS_VISIBLE_LIMIT,
  activeTraceProgress,
  activeTraceProgressEvents,
  activityEventSequence,
  codexLifecycleSemanticKey,
  crossChatSemanticKey,
  cursorThoughtEvent,
  isNativeSteerEvent,
  isTimelineError,
  omitTerminalClaudeFinalCommentary,
  jobDisplayEvents,
  jobDisplaySelection,
  jobResultPresentation,
  jobRunCount,
  jobRunIdentity,
  jobRunStatus,
  latestJobDisplayEvent,
  latestJobStatusEvent,
  mergeJobHistoryEvents,
  providerInteractionAuditSummary,
  projectPresentableHistory,
  projectTimeline,
  rowText,
  type TimelineRow,
} from './timeline'

function assert(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(message)
}

function event(seq: number, type: string, extra: Partial<Event> = {}): Event {
  return {
    id: `event-${seq}`,
    seq,
    session_id: 'chat-1',
    type,
    ts: `2026-07-16T00:00:0${seq}Z`,
    ...extra,
  }
}

const rows = projectTimeline([
  event(1, 'turn_started', { run_id: 'run-job-1', prompt: 'Check training status' }),
  event(2, 'job_ran', {
    run_id: 'run-job-1',
    job_id: 'job-1',
    job: { id: 'job-1', session_id: 'chat-1', title: 'Training status', prompt: 'Check training status', interval_seconds: 3600 },
  }),
  event(3, 'assistant_text', { run_id: 'run-job-1', text: 'Training is healthy.' }),
  event(4, 'turn_finished', { run_id: 'run-job-1', result_text: 'Training is healthy.' }),
], [])

assert(
  projectPresentableHistory([event(0, 'raw_event', { raw: '{"transport":"only"}' })], []) === null,
  'transport-only history must not be allowed to cover a displayable live timeline',
)
assert(
  projectPresentableHistory([event(0, 'assistant_text', { text: 'Older visible reply' })], [])?.length === 1,
  'displayable older messages must remain eligible for history browsing',
)
const serverBookkeepingTypes = [
  'turn_queue_updated',
  'turn_queue_reordered',
  'turn_queue_paused',
  'turn_queue_delivery_fenced',
  'subagent_state',
  'job_updated',
  'job_deleted',
  'claude_subagents_stopped',
]
assert(
  projectTimeline(serverBookkeepingTypes.map((type, index) => event(100 + index, type)), []).length === 0,
  'server queue, subagent, and job bookkeeping must not render as legacy timeline rows',
)

assert(
  crossChatSemanticKey(event(1, 'cross_chat_handoff_queued', { handoff_id: 'handoff-1' })) === 'cross-chat:handoff:handoff-1',
  'cross-chat handoffs should use their durable envelope identity',
)
assert(
  crossChatSemanticKey(event(2, 'cross_chat_watch_updated', { watch_id: 'watch-1' })) === 'cross-chat:watch:watch-1',
  'cross-chat watches should use their durable watch identity',
)
assert(
  crossChatSemanticKey(event(3, 'cross_chat_exchange_leg_queued', { cross_chat_exchange_id: 'exchange-1', cross_chat_exchange_leg_id: 'leg-1' })) === 'cross-chat-exchange:exchange-1',
  'every leg in one exchange should project to the same conversation identity',
)

const collapsedHandoff = projectTimeline([
  event(10, 'cross_chat_handoff_registered', { handoff_id: 'handoff-1', handoff_status: 'registered' }),
  event(11, 'cross_chat_handoff_queued', { handoff_id: 'handoff-1', handoff_status: 'queued' }),
  event(12, 'cross_chat_handoff_delivered', { handoff_id: 'handoff-1', handoff_status: 'delivered' }),
], [])
assert(collapsedHandoff.length === 1 && collapsedHandoff[0].kind === 'system', 'one handoff lifecycle should render as one card')
assert(collapsedHandoff[0].key === 'cross-chat:handoff:handoff-1', 'handoff card should retain its semantic key')
assert(collapsedHandoff[0].seq === 10, 'handoff card should retain its first stable list anchor')
assert(collapsedHandoff[0].event.handoff_status === 'delivered', 'handoff card should expose the newest lifecycle state')
assert(
  collapsedHandoff[0].representedEventIds?.join('|') === 'event-10|event-11|event-12',
  'semantic handoff cards should retain every represented lifecycle event identity',
)

const internalDelivery = projectTimeline([
  event(20, 'turn_started', {
    run_id: 'cross-chat-delivery',
    purpose: 'cross_chat_handoff_delivery',
    prompt: 'Internal authority-bearing relay that must not impersonate the user.',
  }),
  event(21, 'reasoning_summary', { run_id: 'cross-chat-delivery', phase: 'commentary', text: 'Working on the relayed request.' }),
  event(22, 'assistant_text', { run_id: 'cross-chat-delivery', text: 'Relayed work result.' }),
  event(23, 'turn_finished', { run_id: 'cross-chat-delivery', result_text: 'Relayed work result.' }),
], [])
assert(!internalDelivery.some(row => row.kind === 'message' && row.role === 'user'), 'synthetic cross-chat delivery prompts must never render as user messages')
assert(internalDelivery.some(row => row.kind === 'message' && row.role === 'assistant'), 'cross-chat delivery assistant output should remain visible')
assert(internalDelivery.some(row => row.kind === 'trace'), 'cross-chat delivery reasoning should remain visible')

const mailboxWakeFailure = projectTimeline([
  event(24, 'chat_conversation_message_received', {
    message: 'Agent mail stored in the chat inbox.',
    source_session_id: 'sender',
    target_session_id: 'chat-1',
  }),
  event(25, 'turn_started', {
    run_id: 'mailbox-wake',
    purpose: 'chat_mailbox_wake',
    prompt: 'Internal mailbox wake prompt that must not look user-authored.',
  }),
  event(26, 'turn_finished', {
    run_id: 'mailbox-wake',
    purpose: 'chat_mailbox_wake',
    exit_code: 143,
  }),
], [])
assert(
  mailboxWakeFailure.some(row => row.kind === 'system' && row.event.type === 'chat_conversation_message_received'),
  'mailbox receipt lifecycle should remain visible in the chat timeline',
)
assert(!mailboxWakeFailure.some(row => row.kind === 'message' && row.role === 'user'), 'synthetic mailbox wake prompts must never render as user messages')
const mailboxWakeFailureRow = mailboxWakeFailure.find(row => row.kind === 'system' && row.event.type === 'turn_finished')
assert(mailboxWakeFailureRow?.kind === 'system' && isTimelineError(mailboxWakeFailureRow.event), 'failed mailbox wake terminals should render as error rows')
assert(rowText(mailboxWakeFailureRow) === 'Agent turn failed with exit code 143.', 'failed mailbox wake terminals should explain the exit code')

const contiguousOccurrences = projectTimeline([
  event(27, 'job_ran', {
    run_id: 'scheduled-run-1',
    job_id: 'job-occurrences',
    job_title: 'Occurrence monitor',
    job_occurrence_id: 'occurrence-1',
  }),
  event(28, 'reasoning_summary', { run_id: 'scheduled-run-1', text: 'First occurrence reasoning.' }),
  event(29, 'job_finished', {
    run_id: 'scheduled-run-1',
    job_id: 'job-occurrences',
    job_occurrence_id: 'occurrence-1',
    result_text: 'First occurrence result.',
  }),
  event(30, 'job_ran', {
    run_id: 'scheduled-run-2',
    job_id: 'job-occurrences',
    job_title: 'Occurrence monitor',
    job_occurrence_id: 'occurrence-2',
  }),
  event(31, 'job_finished', {
    run_id: 'scheduled-run-2',
    job_id: 'job-occurrences',
    job_occurrence_id: 'occurrence-2',
    result_text: 'Second occurrence result.',
  }),
], [])
assert(
  contiguousOccurrences.length === 1 && contiguousOccurrences[0]?.kind === 'job' && contiguousOccurrences[0].seq === 27,
  'contiguous occurrences of one job must share one card anchored at the segment start',
)
assert(
  contiguousOccurrences[0]?.kind === 'job' && jobDisplayEvents(contiguousOccurrences[0].events).map(candidate => candidate.result_text).join('|') === 'First occurrence result.|Second occurrence result.',
  'a contiguous job card must retain the substantive result from every occurrence',
)
assert(
  contiguousOccurrences[0]?.kind === 'job' && contiguousOccurrences[0].events.some(candidate => candidate.type === 'reasoning_summary'),
  'scheduled provider reasoning must remain attached to its exact occurrence',
)

const splitOccurrences = projectTimeline([
  event(29, 'job_ran', { run_id: 'split-run-1', job_id: 'job-split', job_occurrence_id: 'split-1' }),
  event(30, 'job_finished', { run_id: 'split-run-1', job_id: 'job-split', job_occurrence_id: 'split-1', result_text: 'Before boundary.' }),
  event(31, 'error', { message: 'Visible boundary.' }),
  event(32, 'job_ran', { run_id: 'split-run-2', job_id: 'job-split', job_occurrence_id: 'split-2' }),
  event(33, 'job_finished', { run_id: 'split-run-2', job_id: 'job-split', job_occurrence_id: 'split-2', result_text: 'After boundary.' }),
], [])
assert(
  splitOccurrences.map(row => row.key).join('|') === 'job:job-split|event:event-31|job:job-split:segment:32',
  'a visible non-job event must split repeated scheduled occurrences into chronological cards',
)

for (const goalEventType of ['claude_goal_changed', 'cursor_goal_changed', 'gemini_goal_changed'] as const) {
  const goalInterleavedOccurrences = projectTimeline([
    event(301, 'job_ran', { run_id: `${goalEventType}-run-1`, job_id: `job-${goalEventType}`, job_occurrence_id: 'occ-1' }),
    event(302, 'job_finished', { run_id: `${goalEventType}-run-1`, job_id: `job-${goalEventType}`, job_occurrence_id: 'occ-1', result_text: 'First goal-adjacent result.' }),
    event(303, goalEventType, {}),
    event(304, 'job_ran', { run_id: `${goalEventType}-run-2`, job_id: `job-${goalEventType}`, job_occurrence_id: 'occ-2' }),
    event(305, 'job_finished', { run_id: `${goalEventType}-run-2`, job_id: `job-${goalEventType}`, job_occurrence_id: 'occ-2', result_text: 'Second goal-adjacent result.' }),
  ], [])
  assert(
    goalInterleavedOccurrences.length === 1 && goalInterleavedOccurrences[0]?.kind === 'job' && goalInterleavedOccurrences[0].seq === 301,
    `${goalEventType} must stay hidden and never split adjacent scheduled job cards`,
  )
  assert(
    goalInterleavedOccurrences[0]?.kind === 'job'
    && jobDisplayEvents(goalInterleavedOccurrences[0].events).map(candidate => candidate.result_text).join('|') === 'First goal-adjacent result.|Second goal-adjacent result.',
    `${goalEventType} between scheduled runs must keep both occurrence results on one job card`,
  )
}

const authoritativeJobGroups = projectTimeline([
  event(34, 'job_ran', { run_id: 'group-run-1', job_id: 'job-groups', job_timeline_group_id: 'group-a' }),
  event(35, 'job_finished', { run_id: 'group-run-1', job_id: 'job-groups', job_timeline_group_id: 'group-a', result_text: 'Group A.' }),
  event(36, 'job_ran', { run_id: 'group-run-2', job_id: 'job-groups', job_timeline_group_id: 'group-b' }),
  event(37, 'job_finished', { run_id: 'group-run-2', job_id: 'job-groups', job_timeline_group_id: 'group-b', result_text: 'Group B.' }),
], [])
assert(
  authoritativeJobGroups.map(row => row.key).join('|') === 'group-a|group-b',
  'distinct authoritative job timeline group IDs must always produce distinct cards',
)

const recycledRunOccurrences = projectTimeline([
  event(38, 'job_ran', { run_id: 'recycled-run', job_id: 'job-recycled', job_occurrence_id: 'recycled-1' }),
  event(39, 'reasoning_summary', { run_id: 'recycled-run', text: 'Reasoning for first recycled occurrence.' }),
  event(40, 'job_finished', { run_id: 'recycled-run', job_id: 'job-recycled', job_occurrence_id: 'recycled-1', result_text: 'First recycled result.' }),
  event(41, 'error', { message: 'Separate recycled occurrences.' }),
  event(42, 'job_ran', { run_id: 'recycled-run', job_id: 'job-recycled', job_occurrence_id: 'recycled-2' }),
  event(43, 'reasoning_summary', { run_id: 'recycled-run', text: 'Reasoning for second recycled occurrence.' }),
  event(44, 'job_finished', { run_id: 'recycled-run', job_id: 'job-recycled', job_occurrence_id: 'recycled-2', result_text: 'Second recycled result.' }),
], [])
const recycledJobRows = recycledRunOccurrences.filter(row => row.kind === 'job')
assert(recycledJobRows.length === 2, 'recycled run IDs with distinct occurrence IDs must route to distinct chronological segments')
assert(
  recycledJobRows[0]?.kind === 'job'
  && recycledJobRows[0].events.some(candidate => candidate.text === 'Reasoning for first recycled occurrence.')
  && !recycledJobRows[0].events.some(candidate => candidate.text === 'Reasoning for second recycled occurrence.')
  && recycledJobRows[1]?.kind === 'job'
  && recycledJobRows[1].events.some(candidate => candidate.text === 'Reasoning for second recycled occurrence.'),
  'run-scoped provider packets must attach to the correct recycled occurrence segment',
)

{
  const run = { run_id: 'cursor-run', backend: 'cursor' as const }
  const markers = [
    event(1, 'task_notification', run),
    event(2, 'interaction_query', { ...run, phase: 'request' }),
    event(3, 'interaction_query', { ...run, phase: 'response' }),
  ]
  const question = event(4, 'cursor_interaction_requested', { ...run, interaction_id: 'question' })
  const clipped = projectTimeline([...markers, question], [], 'cursor')
  assert(clipped.length === 1 && clipped[0].kind === 'system' && clipped[0].event === question,
    'only a real Cursor interaction is a system row in partial history')
  const start = event(0, 'turn_started', { ...run, prompt: 'Task Notification' })
  const work = event(5, 'reasoning_summary', { ...run, text: 'Interaction Query' })
  const live = projectTimeline([start, ...markers, work], [], 'cursor')
  assert(live.some(row => row.kind === 'message' && rowText(row) === 'Task Notification'),
    'the same words typed by a user must survive')
  assert(live.some(row => row.kind === 'trace' && row.events.length === 1 && row.events[0] === work),
    'Cursor headless queries and task receipts are not work, even when the live trace is open')
}

const providerInteractionAudit = projectTimeline([
  event(40, 'claude_interaction_requested', {
    run_id: 'permission-run',
    interaction_id: 'permission-a',
    request_method: 'item/commandExecution/requestApproval',
  }),
  event(41, 'claude_interaction_resolved', { run_id: 'permission-run', interaction_id: 'permission-a', message: 'Approved', resolution: 'answered' }),
  event(42, 'claude_interaction_requested', {
    run_id: 'permission-run',
    interaction: {
      id: 'permission-b',
      session_id: 'chat-1',
      method: 'item/fileChange/requestApproval',
      params: {},
      created_at: '2026-07-16T00:00:42Z',
      thread_id: 'thread-1',
    },
  }),
  event(43, 'claude_interaction_resolved', { run_id: 'permission-run', interaction_id: 'permission-b', message: 'Denied', resolution: 'denied' }),
], [])
assert(providerInteractionAudit.length === 1 && providerInteractionAudit[0]?.kind === 'system', 'provider permission history must fold into one audit row per run')
assert(providerInteractionAudit[0]?.key === 'provider-interaction-audit:claude:permission-run', 'provider audit identity must remain stable across request and resolution packets')
assert(providerInteractionAudit[0]?.kind === 'system' && providerInteractionAudit[0].events?.length === 4 && providerInteractionAudit[0].seq === 43, 'provider audit row must retain its lifecycle and track the latest transition')
if (providerInteractionAudit[0]?.kind !== 'system') throw new Error('expected provider audit system row')
const providerAuditDetail = providerInteractionAuditSummary(providerInteractionAudit[0].events ?? [providerInteractionAudit[0].event])
assert(providerAuditDetail.requestCount === 2 && providerAuditDetail.resolvedCount === 2, 'provider audit detail must count request and resolution lifecycles')
assert(providerAuditDetail.entries.map(entry => entry.id).join('|') === 'permission-b|permission-a', 'provider audit entries must group by interaction identity newest first')
assert(providerAuditDetail.entries[0]?.label === 'File change approval' && providerAuditDetail.entries[0]?.status === 'Resolved · Denied', 'provider audit entries must expose semantic labels and resolution detail')
assert(providerAuditDetail.entries[1]?.label === 'Command approval' && providerAuditDetail.entries[1]?.status === 'Resolved', 'answered provider requests must show a compact resolved state')

const emergencyRows = projectTimeline([
  event(44, 'emergency_alert_raised', { emergency_alert_id: 'alert-1', message: 'Immediate user attention required.' }),
  event(45, 'emergency_alert_acknowledged', { emergency_alert_id: 'alert-1' }),
], [])
assert(emergencyRows.length === 1 && emergencyRows[0]?.kind === 'system' && emergencyRows[0].event.type === 'emergency_alert_raised', 'emergency acknowledgement bookkeeping must not duplicate the visible alert card')

const scheduledEmergencyRows = projectTimeline([
  event(46, 'job_ran', { run_id: 'alert-job-run', job_id: 'alert-job' }),
  event(47, 'emergency_alert_raised', { run_id: 'alert-job-run', job_id: 'alert-job', emergency_alert_id: 'scheduled-alert', message: 'Scheduled work needs attention.' }),
  event(48, 'job_finished', { run_id: 'alert-job-run', job_id: 'alert-job', result_text: 'Scheduled work stopped.' }),
], [])
assert(
  scheduledEmergencyRows.some(row => row.kind === 'system' && row.event.type === 'emergency_alert_raised' && row.seq === 47),
  'an emergency raised inside a scheduled run must remain a top-level chronological card',
)
assert(
  scheduledEmergencyRows.every(row => row.kind !== 'job' || !row.events.some(candidate => candidate.type === 'emergency_alert_raised')),
  'scheduled job folding must never swallow emergency alerts',
)

const scheduledNativeStop = projectTimeline([
  event(49, 'job_ran', { run_id: 'scheduled-steer-run', job_id: 'scheduled-steer-job' }),
  event(50, 'turn_stopped', {
    run_id: 'scheduled-steer-run',
    native_steer: true,
    superseded_by_run_id: 'scheduled-steer-successor',
    message: 'Scheduled turn stopped.',
  }),
], [])
assert(
  scheduledNativeStop.length === 1
  && scheduledNativeStop[0]?.kind === 'job'
  && scheduledNativeStop[0].events.some(candidate => candidate.type === 'turn_stopped'),
  'a native-steer stop inside scheduled work is durable job status, not an invisible ordinary transition',
)

const terminalExchange = projectTimeline([
  event(30, 'cross_chat_exchange_leg_queued', {
    exchange_id: 'exchange-terminal',
    exchange_leg_id: 'leg-request',
    exchange_status: 'active',
    exchange_leg_status: 'queued',
  }),
  event(31, 'cross_chat_exchange_cancelled', {
    exchange_id: 'exchange-terminal',
    exchange_status: 'cancelled',
  }),
  event(32, 'cross_chat_exchange_leg_delivered', {
    exchange_id: 'exchange-terminal',
    exchange_leg_id: 'leg-request',
    exchange_status: 'active',
    exchange_leg_status: 'delivered',
  }),
], [])
const terminalExchangeRows = terminalExchange.filter(row => row.kind === 'system' && row.key.startsWith('cross-chat-exchange:'))
assert(terminalExchangeRows.length === 1, 'one exchange lifecycle should render as one conversation card')
assert(
  terminalExchangeRows.every(row => row.kind === 'system' && row.event.exchange_status === 'cancelled'),
  'a terminal exchange state must dominate every stale late conversation packet',
)
assert(
  terminalExchangeRows[0]?.kind === 'system' && terminalExchangeRows[0].events?.length === 3,
  'the conversation card should retain all lifecycle packets for its messages and controls',
)

const failedLegDoesNotPoisonExchange = projectTimeline([
  event(33, 'cross_chat_exchange_leg_failed', {
    exchange_id: 'exchange-with-retry',
    exchange_leg_id: 'leg-failed',
    exchange_status: 'active',
    exchange_leg_status: 'failed',
  }),
  event(34, 'cross_chat_exchange_leg_queued', {
    exchange_id: 'exchange-with-retry',
    exchange_leg_id: 'leg-retry',
    exchange_status: 'active',
    exchange_leg_status: 'queued',
  }),
], [])
assert(
  failedLegDoesNotPoisonExchange.every(row => row.kind !== 'system' || row.event.exchange_status === 'active'),
  'a leg-level failure must not infer a terminal state for the entire exchange',
)

assert(rows.length === 1, `expected one folded job row, received ${rows.length}`)
assert(rows[0].kind === 'job', `expected job row, received ${rows[0].kind}`)
assert(rows[0].title === 'Training status', `expected job title, received ${rows[0].title}`)
assert(rows[0].seq === 1, `expected job row at its first occurrence anchor, received seq ${rows[0].seq}`)
const updates = jobDisplayEvents(rows[0].events)
assert(updates.length === 1, `expected one display update, received ${updates.length}`)
assert(updates[0].type === 'turn_finished', `expected final result, received ${updates[0].type}`)
assert(rowText(rows[0]) === 'Training is healthy.', `expected final result text, received ${rowText(rows[0])}`)

const repeated = projectTimeline([
  event(1, 'job_ran', { run_id: 'run-1', job_id: 'job-1', job_title: 'Status check' }),
  event(2, 'turn_finished', { run_id: 'run-1', result_text: 'First result' }),
  event(3, 'job_ran', { run_id: 'run-2', job_id: 'job-1', job_title: 'Status check' }),
  event(4, 'assistant_text', { run_id: 'run-2', text: 'Second result' }),
], [])
assert(repeated.length === 1 && repeated[0]?.kind === 'job', 'contiguous scheduled runs for one job must fold into one chronological card')
assert(
  repeated[0]?.kind === 'job' && jobDisplayEvents(repeated[0].events).map(value => value.text || value.result_text).join('|') === 'First result|Second result',
  'the folded job card must retain every scheduled run result',
)

const semanticJobEvents = [
  event(5, 'turn_finished', { run_id: 'run-old', result_text: 'Completed result' }),
  event(6, 'job_summary', {
    job_id: 'job-semantic',
    job_run_count: 32,
    result_text: '{"queue_status":"completed","collector":"canola","collector_status":"advanced","error":null}',
  }),
]
assert(latestJobDisplayEvent(semanticJobEvents)?.type === 'job_summary', 'newest semantic job summary should represent the job')
assert(jobRunCount(semanticJobEvents) === 32, 'semantic job run totals should survive bounded event history')
assert(
  jobRunCount([...semanticJobEvents, event(7, 'job_started', { run_id: 'run-after-summary' })]) === 33,
  'live runs after a semantic summary should increment its reported total',
)
const structuredJob = jobResultPresentation(semanticJobEvents[1])
assert(structuredJob.structured, 'JSON job output should be recognized as structured data')
assert(
  structuredJob.preview === 'Queue: Completed · Collector: Canola · Collector status: Advanced',
  `structured job preview should expose useful state, received ${structuredJob.preview}`,
)
assert(structuredJob.detail.includes('\n  "queue_status": "completed"'), 'expanded structured output should be readable')
assert(jobResultPresentation(event(7, 'job_finished', { message: 'x'.repeat(500) })).preview.length <= 240, 'plain job previews should be character bounded')

const quietRun = { run_id: 'run-quiet', purpose: 'scheduled_job', job_id: 'job-quiet', job_title: 'Quiet check' }
const quietStart = event(1, 'turn_started', { ...quietRun, prompt: 'Report only if something changed' })
const quietMarker = event(2, 'job_ran', { ...quietRun, message: 'Scheduled job ran: Quiet check' })
const quietEnd = event(3, 'turn_finished', quietRun)
for (const { label, events } of [
  { label: 'with its job marker', events: [quietStart, quietMarker, quietEnd] },
  { label: 'without a job marker', events: [quietStart, quietEnd] },
]) {
  const quietRows = projectTimeline(events, [])
  const quietLatest = quietRows.length === 1 && quietRows[0].kind === 'job' ? jobDisplaySelection(quietRows[0].events).latest : null
  assert(
    quietLatest && jobResultPresentation(quietLatest).detail === 'Scheduled job finished without output.',
    `a scheduled run that ended without output (${label}) should show as finished on its card`,
  )
}

const duplicateResults = [
  event(10, 'turn_finished', { id: 'run-one-result', run_id: 'run-one', job_id: 'job-duplicates', result_text: 'Same useful result' }),
  event(20, 'turn_finished', { id: 'run-two-result', run_id: 'run-two', job_id: 'job-duplicates', result_text: 'Same useful result' }),
  event(30, 'job_summary', {
    id: 'job-duplicates-summary',
    job_id: 'job-duplicates',
    result_text: 'Same useful result',
    job_run_count: 2,
  }),
]
const duplicateSelection = jobDisplaySelection(duplicateResults)
assert(duplicateSelection.latest?.id === 'job-duplicates-summary', 'semantic summary should remain the latest job display')
assert(duplicateSelection.latestSource?.id === 'run-two-result', 'summary should retain the newest matching run as its source')
assert(
  duplicateSelection.previous.map(value => value.id).join('|') === 'run-one-result',
  'summary dedupe must remove only its own representative, not a different run with identical output',
)

const mergedHistory = mergeJobHistoryEvents(
  [
    event(10, 'turn_finished', { id: 'run-one-old', run_id: 'run-one', result_text: 'Old result' }),
    event(11, 'turn_finished', { id: 'run-two', run_id: 'run-two', result_text: 'Second result' }),
  ],
  [event(12, 'turn_finished', {
    id: 'job_run:run:run-one',
    run_id: 'run-one',
    job_status_seq: 10,
    result_text: 'New result',
  })],
)
assert(
  mergedHistory.map(value => `${value.run_id}:${value.seq}`).join('|') === 'run-one:12|run-two:11',
  'lazy and bundled representatives of the same attempt must dedupe newest-first',
)
assert(
  mergeJobHistoryEvents([
    event(20, 'turn_finished', { id: 'reused-first', run_id: 'reused-run', result_text: 'First result' }),
    event(30, 'turn_finished', { id: 'reused-second', run_id: 'reused-run', result_text: 'Second result' }),
  ]).length === 2,
  'distinct attempts must survive when a backend reuses its run ID',
)
const rawRunlessFailure = event(15, 'job_error', {
  id: 'raw-runless-failure',
  job_id: 'job-runless',
  error: 'Scheduler failed',
})
const lazyRunlessFailure = event(15, 'job_error', {
  id: 'job_run:status:job-runless:15',
  job_id: 'job-runless',
  job_status: 'failed',
  job_status_seq: 15,
  error: 'Scheduler failed',
})
assert(
  jobRunIdentity(rawRunlessFailure) === jobRunIdentity(lazyRunlessFailure)
  && mergeJobHistoryEvents([rawRunlessFailure], [lazyRunlessFailure]).length === 1,
  'raw and synthesized runless attempts must share one stable history identity',
)
assert(
  jobRunStatus(event(31, 'job_summary', {
    job_status: 'running',
    result_text: '{"status":"completed"}',
  })).label === 'Running',
  'authoritative current job status must override older structured output state',
)
const fastFinished = event(41, 'turn_finished', {
  id: 'fast-finished',
  run_id: 'fast-run',
  job_id: 'job-fast',
  result_text: 'Fast result',
})
const lateJobRan = event(42, 'job_ran', {
  id: 'late-job-ran',
  run_id: 'fast-run',
  job_id: 'job-fast',
  message: 'Scheduled job ran',
})
assert(
  latestJobStatusEvent([
    event(40, 'turn_started', { run_id: 'fast-run', job_id: 'job-fast' }),
    fastFinished,
    lateJobRan,
  ])?.id === fastFinished.id,
  'a late job_ran marker must not regress a completed attempt to running',
)
const reusedRunStarted = event(43, 'turn_started', {
  id: 'reused-run-started',
  run_id: 'fast-run',
  job_id: 'job-fast',
})
assert(
  latestJobStatusEvent([fastFinished, lateJobRan, reusedRunStarted])?.id === reusedRunStarted.id,
  'a later turn_started remains an explicit new attempt when a backend reuses a run ID',
)
assert(
  jobDisplayEvents([
    event(32, 'job_created', { job_id: 'job-runless' }),
    event(33, 'job_deferred', { job_id: 'job-runless', message: 'Deferred tick' }),
    event(34, 'job_error', { job_id: 'job-runless', error: 'Failed tick' }),
  ]).map(value => value.type).join('|') === 'job_deferred|job_error',
  'runless deferred and failed attempts must survive while job creation stays out of run history',
)

const appServerStatus = projectTimeline([
  event(1, 'turn_started', { run_id: 'run-status', prompt: 'Use app server' }),
  event(2, 'codex_thread_status', { message: 'Codex is working.' }),
  event(3, 'codex_thread_status', { message: 'Codex is idle.' }),
  event(4, 'turn_finished', { run_id: 'run-status', result_text: 'Done.' }),
  event(5, 'error', { message: 'A real server error.' }),
], [])
assert(
  !appServerStatus.some(row => row.kind === 'system' && row.event.type === 'codex_thread_status'),
  'transient app-server status changes must not become transcript cards',
)
assert(
  appServerStatus.some(row => row.kind === 'system' && row.event.type === 'error'),
  'real server errors must remain visible after status suppression',
)

const claudeCompaction = projectTimeline([
  event(1, 'claude_compaction_started', { run_id: 'run-1', compaction_id: 'run-1', message: "Claude started compacting this chat's context." }),
  event(2, 'claude_compaction_completed', { run_id: 'run-1', compaction_id: 'run-1', status: 'completed', message: 'Claude compacted this chat\'s context from 27,295 to 4,717 tokens.' }),
], [])
const claudeCompactionRows = claudeCompaction.filter(row => row.kind === 'system' && row.key.startsWith('claude:compaction:'))
assert(claudeCompactionRows.length === 1, `Claude compaction start and completion must share one row, received ${claudeCompactionRows.length}`)
assert(claudeCompactionRows[0].key === 'claude:compaction:run-1', `unexpected Claude compaction key ${claudeCompactionRows[0].key}`)
assert(
  claudeCompactionRows[0].kind === 'system' && claudeCompactionRows[0].event.type === 'claude_compaction_completed' && claudeCompactionRows[0].seq === 1,
  'the Claude compaction row must show the completion while staying anchored at its start',
)

const compactedLifecycle = projectTimeline([
  event(1, 'codex_goal_updated', { message: 'Goal is active.' }),
  event(2, 'codex_compaction_started', {
    operation_id: 'explicit-compact',
    message: 'Context compaction started.',
  }),
  event(3, 'codex_compaction_completed', {
    operation_id: 'explicit-compact',
    message: 'Context compaction completed.',
  }),
  event(4, 'codex_compaction_completed', {
    turn_id: 'provider-turn-a',
    item_id: 'compaction-item-a',
    message: 'Codex completed automatic context compaction.',
  }),
  event(5, 'codex_compaction_completed', {
    turn_id: 'provider-turn-a',
    item_id: 'compaction-item-b',
    message: 'Codex completed automatic context compaction.',
  }),
  event(6, 'codex_compaction_completed', {
    turn_id: 'provider-turn-b',
    item_id: 'compaction-item-c',
    message: 'Codex completed automatic context compaction.',
  }),
  event(7, 'codex_token_usage', {
    context_tokens: 92_000,
    context_window: 100_000,
    context_percent: 92,
  }),
], [])
const compactionRows = compactedLifecycle.filter(row =>
  row.kind === 'system' && row.event.type === 'codex_compaction_completed'
)
assert(compactionRows.length === 3, `expected explicit plus two logical automatic compaction rows, received ${compactionRows.length}`)
assert(
  compactionRows.map(row => row.key).join('|')
    === 'codex:compaction:explicit-compact|codex:compaction:provider-turn-a|codex:compaction:provider-turn-b',
  'compaction rows must use the same semantic identity as Mac and the server',
)
assert(
  compactionRows[1].kind === 'system' && compactionRows[1].seq === 4 && compactionRows[1].event.item_id === 'compaction-item-b',
  'same-turn automatic compactions must retain only the newest completion, anchored where the first packet appeared',
)
assert(
  !compactedLifecycle.some(row => row.kind === 'system' && ['codex_goal_updated', 'codex_token_usage', 'codex_compaction_started'].includes(row.event.type)),
  'routine Codex goal, usage, and in-progress compaction state must stay out of the transcript',
)
assert(
  codexLifecycleSemanticKey(event(7, 'codex_goal_budget_limited')) === 'codex:goal-budget',
  'goal budget warnings must retain their durable semantic identity',
)

const nativeSteer = projectTimeline([
  event(1, 'turn_started', { run_id: 'run-before-steer', prompt: 'Original request' }),
  event(2, 'reasoning_summary', { run_id: 'run-before-steer', text: 'Working on the original request.' }),
  event(3, 'reasoning_summary', {
    run_id: 'run-before-steer',
    phase: 'commentary', item_id: 'commentary-before-steer-a',
    text: 'Completed commentary before steering.',
  }),
  event(4, 'reasoning_summary', {
    run_id: 'run-before-steer',
    phase: 'commentary', item_id: 'commentary-before-steer-b',
    text: 'Completed commentary before steering.',
  }),
  event(5, 'turn_stopped', {
    run_id: 'run-before-steer',
    native_steer: true,
    superseded_by_run_id: 'run-after-steer',
  }),
  event(6, 'turn_started', {
    run_id: 'run-after-steer',
    steer_interrupted_run_id: 'run-before-steer',
    prompt: 'Steering instruction',
  }),
], [])
const supersededTrace = nativeSteer.find(row => row.kind === 'trace' && row.runId === 'run-before-steer')
assert(supersededTrace?.kind === 'trace' && !supersededTrace.active, 'native steer should retire the superseded logical trace')
assert(
  supersededTrace.events.map(value => value.text).join('|') === 'Working on the original request.',
  'native steer should keep private reasoning in the folded predecessor trace',
)
assert(
  supersededTrace.promotedCommentaryIds.join('|') === 'event-3|event-4',
  'native steer should remember commentary IDs removed from the trace',
)
const promotedSteerMessage = nativeSteer.find(row =>
  row.kind === 'message'
  && row.role === 'assistant'
  && row.key === 'turn:run-before-steer:assistant'
)
assert(
  promotedSteerMessage?.kind === 'message'
  && promotedSteerMessage.events.length === 2
  && promotedSteerMessage.events.every(value => value.text === 'Completed commentary before steering.'),
  'completed pre-steer commentary should become one assistant message and retain distinct event IDs even when text matches',
)
assert(
  !nativeSteer.some(row => row.kind === 'system' && row.event.type === 'turn_stopped'),
  'native steer must not present its logical boundary as a stopped turn',
)
assert(
  nativeSteer.some(row => row.kind === 'message' && row.role === 'user' && rowText(row) === 'Steering instruction'),
  'native steer should expose the new logical user turn',
)

const reloadedNativeSteers = projectTimeline([
  event(10, 'turn_started', { run_id: 'run-a', prompt: 'Original request' }),
  event(11, 'reasoning_summary', {
    run_id: 'run-a',
    phase: 'commentary',
    item_id: 'commentary-a',
    text: 'Progress from A.',
  }),
  // Semantic history omits native transition stops. The successor link is
  // therefore the only durable reconstruction signal on reload.
  event(12, 'turn_started', {
    run_id: 'run-b',
    native_steer: true,
    steer_interrupted_run_id: 'run-a',
    prompt: 'First steer',
  }),
  event(13, 'reasoning_summary', {
    run_id: 'run-b',
    phase: 'commentary',
    item_id: 'commentary-b',
    text: 'Progress from B.',
  }),
  event(14, 'turn_started', {
    run_id: 'run-c',
    native_steer: true,
    steer_interrupted_run_id: 'run-b',
    prompt: 'Second steer',
  }),
], [])
const reloadedPromotedMessages = reloadedNativeSteers.filter(row =>
  row.kind === 'message' && row.role === 'assistant'
)
assert(
  reloadedPromotedMessages.map(row => rowText(row)).join('|') === 'Progress from A.|Progress from B.',
  'successor metadata should reconstruct every promoted commentary segment across repeated steering',
)
assert(
  reloadedNativeSteers
    .filter(row => row.kind === 'message')
    .map(row => `${row.role}:${rowText(row)}`)
    .join('|')
    === 'user:Original request|assistant:Progress from A.|user:First steer|assistant:Progress from B.|user:Second steer',
  'reloaded native steering must keep each promoted predecessor update before its successor prompt',
)
assert(
  !reloadedNativeSteers.some(row => row.kind === 'trace'),
  'commentary-only retired traces should disappear after reload promotion',
)

const inputFile: AgentFile = { id: 'input-file', filename: 'question.png', seq: 1 }
const outputFile: AgentFile = { id: 'output-file', filename: 'answer.mp4', seq: 3 }
const draftFile: AgentFile = { id: 'draft-file', filename: 'draft.png', seq: 3 }
const draftUploadEvents = [
  event(1, 'turn_started', { run_id: 'run-active', prompt: 'Keep working' }),
  event(2, 'assistant_text', { run_id: 'run-active', text: 'Still working.' }),
  event(3, 'file_uploaded', { file: draftFile }),
]
const beforeDraftSend = projectTimeline(draftUploadEvents, [])
assert(
  !beforeDraftSend.some(row => row.kind === 'media'),
  'a composer upload must not appear as standalone media before its message is sent',
)
assert(
  beforeDraftSend.find(row => row.kind === 'message' && row.role === 'user')?.kind === 'message'
  && beforeDraftSend.find(row => row.kind === 'message' && row.role === 'user')?.files.length === 0,
  'a composer upload must not attach itself to an unrelated active turn',
)
const afterDraftSend = projectTimeline([
  ...draftUploadEvents,
  event(4, 'turn_finished', { run_id: 'run-active', result_text: 'Done.' }),
  event(5, 'turn_started', { run_id: 'run-draft', prompt: 'Review this', file_ids: [draftFile.id] }),
], [])
const draftUserRows = afterDraftSend.filter(row => row.kind === 'message' && row.role === 'user')
assert(
  !afterDraftSend.some(row => row.kind === 'media')
  && draftUserRows.length === 2
  && draftUserRows[0].files.length === 0
  && draftUserRows[1].files.map(file => file.id).join(',') === draftFile.id,
  'a composer upload must appear exactly once on the user turn that references it',
)
const delayedUploadRows = projectTimeline([
  event(1, 'turn_started', { run_id: 'run-delayed-upload', prompt: 'Review this', file_ids: [draftFile.id] }),
  event(2, 'file_uploaded', { file: draftFile }),
], [])
assert(
  delayedUploadRows.length === 1
  && delayedUploadRows[0].kind === 'message'
  && delayedUploadRows[0].role === 'user'
  && delayedUploadRows[0].files.map(file => file.id).join(',') === draftFile.id,
  'a late upload receipt must resolve only the user turn that explicitly owns its file ID',
)
const attachments = projectTimeline([
  event(1, 'turn_started', { run_id: 'run-files', prompt: 'Review this image', file_ids: [inputFile.id] }),
  event(2, 'file_uploaded', { run_id: 'run-files', file: inputFile }),
  event(3, 'artifact_created', { run_id: 'run-files', artifact: outputFile }),
  event(4, 'turn_finished', { run_id: 'run-files', result_text: 'Rendered the result.' }),
], [inputFile, outputFile])
const userAttachment = attachments.find(row => row.kind === 'message' && row.role === 'user')
const attachmentAssistantIndex = attachments.findIndex(row => row.kind === 'message' && row.role === 'assistant')
const attachmentMediaIndex = attachments.findIndex(row => row.kind === 'media')
const outputMedia = attachments.find(row => row.kind === 'media')
assert(userAttachment?.kind === 'message', 'expected a user message row')
assert(userAttachment.files.map(file => file.id).join(',') === inputFile.id, 'expected the input attachment exactly once on the user message')
assert(outputMedia?.kind === 'media', 'expected a generated-media row')
assert(outputMedia.files.map(file => file.id).join(',') === outputFile.id, 'expected only generated output in the standalone media row')
assert(
  attachmentAssistantIndex >= 0 && attachmentMediaIndex === attachmentAssistantIndex + 1,
  'generated media emitted before turn completion must render immediately after its assistant answer',
)
assert(
  attachments[attachmentAssistantIndex]?.key === 'turn:run-files:assistant'
  && attachments[attachmentMediaIndex]?.key === 'turn:run-files:media',
  'assistant and media rows must retain stable run-scoped keys',
)

const republishedTranscript = (id: string, seq: number, size: number): AgentFile => ({ id, filename: 'transcript.txt', source_path: '/work/transcript.txt', size, seq })
const republishedUpload: AgentFile = { id: 'republished-upload', filename: 'transcript.txt', source_path: '/work/transcript.txt', seq: 2 }
const republishedRows = projectTimeline([
  event(1, 'turn_started', { run_id: 'run-republish', prompt: 'Transcribe it', file_ids: [republishedUpload.id] }),
  event(2, 'file_uploaded', { run_id: 'run-republish', file: republishedUpload }),
  event(3, 'artifact_created', { run_id: 'run-republish', artifact: republishedTranscript('t1', 3, 24) }),
  event(4, 'artifact_created', { run_id: 'run-republish', artifact: { id: 'n1', filename: 'note.txt', seq: 4 } }),
  event(5, 'artifact_created', { run_id: 'run-republish', artifact: { id: 'report', filename: 'report.pdf', source_path: '/work/report.pdf', seq: 5 } }),
  event(6, 'artifact_created', { run_id: 'run-republish', artifact: republishedTranscript('t2', 6, 97) }),
  event(7, 'artifact_created', { run_id: 'run-republish', artifact: { id: 'n2', filename: 'note.txt', seq: 7 } }),
  event(8, 'artifact_created', { run_id: 'run-republish', artifact: republishedTranscript('t3', 8, 215) }),
  event(9, 'turn_finished', { run_id: 'run-republish', result_text: 'Done.' }),
], [republishedUpload])
const republishedMedia = republishedRows.find(row => row.kind === 'media')
assert(republishedMedia?.kind === 'media', 'expected a media row for the republished outputs')
assert(
  republishedMedia.files.map(file => file.id).join(',') === 't3,n2,report,n1',
  'output files must show one entry per republished source path, the newest first, and never collapse pathless files',
)
assert(republishedMedia.files[0].size === 215, 'the kept entry must be the newest copy')
const republishedUser = republishedRows.find(row => row.kind === 'message' && row.role === 'user')
assert(
  republishedUser?.kind === 'message' && republishedUser.files.map(file => file.id).join(',') === republishedUpload.id,
  'a user upload from the same path must stay on the user message',
)

const lateOutputFile: AgentFile = { id: 'late-output-file', filename: 'late-answer.mp4', seq: 5 }
const lateArtifactRows = projectTimeline([
  event(1, 'turn_started', { run_id: 'run-artifact-owner', prompt: 'Render the first result' }),
  event(2, 'turn_finished', { run_id: 'run-artifact-owner', result_text: 'The first result is ready.' }),
  event(3, 'turn_started', { run_id: 'run-new-active', prompt: 'Start the next task' }),
  event(4, 'reasoning_summary', { run_id: 'run-new-active', phase: 'commentary', text: 'Working on the next task.' }),
  event(5, 'artifact_created', { run_id: 'run-artifact-owner', artifact: lateOutputFile }),
], [lateOutputFile])
const lateOwnerAssistantIndex = lateArtifactRows.findIndex(row => row.key === 'turn:run-artifact-owner:assistant')
const lateOwnerMediaIndex = lateArtifactRows.findIndex(row => row.key === 'turn:run-artifact-owner:media')
const lateSuccessorIndex = lateArtifactRows.findIndex(row => row.key === 'turn:run-new-active:user')
assert(
  lateOwnerAssistantIndex >= 0
  && lateOwnerMediaIndex === lateOwnerAssistantIndex + 1
  && lateSuccessorIndex > lateOwnerMediaIndex,
  'a late run-scoped artifact must stay after its owning answer and before the successor turn',
)
assert(
  !lateArtifactRows.some(row => row.key === 'turn:run-new-active:media'),
  'a late artifact must never attach to the newer active turn',
)

const pairedFirstFile: AgentFile = { id: 'paired-first-file', filename: 'first.mp4', seq: 11 }
const pairedSecondFile: AgentFile = { id: 'paired-second-file', filename: 'second.mp4', seq: 16 }
const pairedCompletedRows = projectTimeline([
  event(10, 'turn_started', { run_id: 'run-paired-first', prompt: 'Render the first video' }),
  event(11, 'artifact_created', { run_id: 'run-paired-first', artifact: pairedFirstFile }),
  event(13, 'turn_finished', { run_id: 'run-paired-first', result_text: 'First video ready.' }),
  event(14, 'codex_compaction_completed', { operation_id: 'between-media-turns', message: 'Context compaction completed.' }),
  event(15, 'turn_started', { run_id: 'run-paired-second', prompt: 'Render the second video' }),
  event(16, 'artifact_created', { run_id: 'run-paired-second', artifact: pairedSecondFile }),
  event(18, 'turn_finished', { run_id: 'run-paired-second', result_text: 'Second video ready.' }),
], [pairedFirstFile, pairedSecondFile])
assert(
  pairedCompletedRows.map(row => row.key).join('|')
    === [
      'turn:run-paired-first:user',
      'turn:run-paired-first:assistant',
      'turn:run-paired-first:media',
      'codex:compaction:between-media-turns',
      'turn:run-paired-second:user',
      'turn:run-paired-second:assistant',
      'turn:run-paired-second:media',
    ].join('|'),
  'multiple completed turns must keep each media row paired with its answer across intervening lifecycle rows',
)

const importedEvents = [
  event(1, 'history_imported', { run_id: 'import_shared', message: 'Imported provider history.' }),
  event(2, 'turn_started', { run_id: 'import_shared', prompt: 'Injected context' }),
  event(3, 'turn_started', { run_id: 'import_shared', prompt: 'First user message' }),
  event(4, 'assistant_text', { run_id: 'import_shared', text: 'First answer' }),
  event(5, 'turn_started', { run_id: 'import_shared', prompt: 'Second user message' }),
  event(6, 'assistant_text', { run_id: 'import_shared', text: 'Second answer' }),
]
const imported = projectTimeline(importedEvents, [])
const importedMessages = imported.filter(row => row.kind === 'message')
assert(importedMessages.length === 5, `expected five distinct imported messages, received ${importedMessages.length}`)
assert(
  importedMessages.map(row => `${row.role}:${rowText(row)}`).join('|') === 'user:Injected context|user:First user message|assistant:First answer|user:Second user message|assistant:Second answer',
  'expected reused import run id to preserve user-turn boundaries and attach each answer to the latest user turn',
)
assert(new Set(importedMessages.map(row => row.key)).size === importedMessages.length, 'expected a unique stable key for every imported message row')
const importedWithoutPreamble = projectTimeline(importedEvents.slice(1), []).filter(row => row.kind === 'message')
assert(
  importedWithoutPreamble.map(row => row.key).join('|') === importedMessages.map(row => row.key).join('|'),
  'expected imported message keys to remain stable when an older preamble is prepended',
)

const compactProviderAuthorityPrompt = [
  'Send the status to the other chat.',
  '',
  '[AgentsDock provider authority]',
  'authority-file=/Users/example/.agentsdock/cross_chat_authority/run_a39d8f33ad864075-732f636e8745bb38.json chat-id=sess_4f43bf0478084d9c (bound to this server, chat, and live run)',
  'actions=cross_chat_instruction,team_send',
  'usage: see AgentsDock instructions',
  '[End AgentsDock provider authority]',
].join('\n')
assert(
  messageText(event(8, 'turn_started', { prompt: compactProviderAuthorityPrompt })) === 'Send the status to the other chat.',
  'generated provider authority must never render inside a mobile user message',
)
const authorityOnlyPrompt = compactProviderAuthorityPrompt.slice(compactProviderAuthorityPrompt.indexOf('[AgentsDock provider authority]'))
assert(
  messageText(event(81, 'turn_started', { prompt: authorityOnlyPrompt })) === '',
  'an authority-only provider echo must not leave an internal-only user bubble',
)
const memoryCitedAnswer = [
  '**可以，而且 Jim 很适合说明你在 NVIDIA 的个人贡献。**他是你的直属经理。 <oai-mem-citation>',
  'source: memory/2026-09-01.md',
  'quote: Jim is the direct manager',
  '</oai-mem-citation>',
  '',
  '下一步：先和他对齐。',
].join('\n')
assert(
  messageText(event(82, 'assistant_text', { text: memoryCitedAnswer })) === '**可以，而且 Jim 很适合说明你在 NVIDIA 的个人贡献。**他是你的直属经理。\n\n下一步：先和他对齐。',
  'Codex memory citations are provider-internal markup and must not reach rendered or copied text',
)
const windowsProviderAuthorityPrompt = compactProviderAuthorityPrompt.replace(
  '/Users/example/.agentsdock/cross_chat_authority/run_a39d8f33ad864075-732f636e8745bb38.json',
  'C:\\Users\\example\\.agentsdock\\cross_chat_authority\\run_a39d8f33ad864075-732f636e8745bb38.json',
)
assert(
  messageText(event(811, 'turn_started', { prompt: windowsProviderAuthorityPrompt })) === 'Send the status to the other chat.',
  'a provider authority echo migrated from Windows must never render on mobile',
)
const verboseProviderAuthorityPrompt = [
  'Continue the work.',
  '',
  '[AgentsDock provider authority]',
  'This authority file is bound to this server, chat, and live run.',
  'Do not read, print, quote, or expose the authority file. [End AgentsDock provider authority]',
].join('\n')
assert(
  messageText(event(82, 'turn_started', { prompt: verboseProviderAuthorityPrompt })) === 'Continue the work.',
  'a legacy verbose authority block with an inline end marker must never render',
)

const providerAuthorityLookalike = 'Document this example:\n\n[AgentsDock provider authority]\nnot a generated block\n[End AgentsDock provider authority]'
assert(
  messageText(event(9, 'turn_started', { prompt: providerAuthorityLookalike })) === providerAuthorityLookalike,
  'ordinary user-authored provider-authority lookalike text must remain visible',
)

const generatedAuthorityWithFollowingUserContent = `${compactProviderAuthorityPrompt}\n\nKeep this user-authored follow-up.`
assert(
  messageText(event(10, 'turn_started', { prompt: generatedAuthorityWithFollowingUserContent })) === generatedAuthorityWithFollowingUserContent,
  'a provider-authority-shaped block followed by content must not truncate that content',
)

assert(
  messageText(event(11, 'turn_started', {
    prompt: compactProviderAuthorityPrompt,
    display_prompt: 'Use the immutable display prompt.',
  })) === 'Use the immutable display prompt.',
  'mobile user messages must prefer an authoritative display prompt over a provider prompt',
)

const importedTaskNotification = [
  '<task-notification>',
  '<summary>',
  'A provider subtask completed.',
  '</summary>',
  '</task-notification>',
].join('\n')
const importedTaskRows = projectTimeline([
  event(12, 'turn_started', {
    run_id: 'import_task_notice',
    backend: 'claude',
    imported: true,
    prompt: importedTaskNotification,
  }),
  event(13, 'assistant_text', {
    run_id: 'import_task_notice',
    backend: 'claude',
    imported: true,
    text: 'The useful provider response remains visible.',
  }),
], [])
assert(
  importedTaskRows.length === 1
  && importedTaskRows[0].kind === 'message'
  && importedTaskRows[0].role === 'assistant'
  && rowText(importedTaskRows[0]) === 'The useful provider response remains visible.',
  'an imported Claude task notification must be hidden without swallowing its following assistant response',
)
assert(
  messageText(event(14, 'turn_started', {
    run_id: 'run-live-task-tag',
    backend: 'claude',
    prompt: importedTaskNotification,
  })) === importedTaskNotification,
  'a live user message containing a full task-notification example must remain visible',
)
assert(
  messageText(event(141, 'turn_started', {
    run_id: 'import_sanitized_task_tag',
    backend: 'claude',
    imported: true,
    provider_history_sanitized: true,
    prompt: importedTaskNotification,
  })) === importedTaskNotification,
  'an imported prompt already classified by the server must preserve a legitimate exact wrapper',
)
assert(
  messageText(event(15, 'turn_started', {
    run_id: 'import_codex_task_tag',
    backend: 'codex',
    imported: true,
    prompt: importedTaskNotification,
  })) === importedTaskNotification,
  'a non-Claude imported task-notification lookalike must remain visible',
)
const prefixedTaskNotification = `Please analyze this example:\n${importedTaskNotification}`
assert(
  messageText(event(16, 'turn_started', {
    run_id: 'import_prefixed_task_tag',
    backend: 'claude',
    imported: true,
    prompt: prefixedTaskNotification,
  })) === prefixedTaskNotification,
  'an imported user message containing task-notification markup plus human text must remain visible',
)

const streamed = projectTimeline([
  event(20, 'turn_started', { run_id: 'run-stream', prompt: 'Stream this' }),
  event(21, 'assistant_text', { run_id: 'run-stream', text: 'First chunk' }),
  event(22, 'assistant_text', { run_id: 'run-stream', text: 'Second   chunk' }),
  event(23, 'assistant_text', { run_id: 'run-stream', text: 'Second chunk' }),
  event(24, 'turn_finished', { run_id: 'run-stream', result_text: 'First chunk\nSecond chunk' }),
], [])
assert(streamed.length === 2, `expected one normal user/assistant turn, received ${streamed.length} rows`)
assert(streamed[0].key === 'turn:run-stream:user', `expected the normal streamed user key to remain stable, received ${streamed[0].key}`)
assert(streamed[1].key === 'turn:run-stream:assistant', `expected the normal streamed assistant key to remain stable, received ${streamed[1].key}`)
assert(streamed[1].kind === 'message' && streamed[1].events.length === 1 && streamed[1].events[0].type === 'turn_finished', 'expected normalized duplicate chunks to collapse into the final aggregate')

const activeCommentaryEvents = [
  event(30, 'turn_started', { run_id: 'run-progress', prompt: 'Keep me posted' }),
  event(31, 'reasoning_summary', { run_id: 'run-progress', phase: 'analysis', text: 'Internal analysis' }),
  event(32, 'reasoning_summary', { run_id: 'run-progress', phase: 'commentary', text: 'Checking the release build.' }),
  event(33, 'reasoning_summary', { run_id: 'run-progress', phase: 'commentary', text: 'Waiting for validation.' }),
  event(34, 'reasoning_summary', { run_id: 'run-progress', phase: 'commentary', text: 'Uploading the validated build.' }),
  event(35, 'reasoning_summary', { run_id: 'run-progress', phase: 'commentary', text: 'Waiting for TestFlight.' }),
  event(36, 'reasoning_summary', { run_id: 'run-progress', phase: 'commentary', text: 'Build is ready for testing.' }),
  event(37, 'reasoning_summary', { run_id: 'run-progress', phase: 'commentary', text: '   ' }),
]
const activeCommentaryRows = projectTimeline(activeCommentaryEvents, [])
const activeCommentary = activeCommentaryRows.find(row => row.kind === 'trace')
const activeProgress = activeCommentaryRows.find(row => row.kind === 'progress')
assert(activeCommentary?.kind === 'trace', 'expected active reasoning to produce a trace row')
assert(activeCommentary.active, 'trace should remain active before assistant output or turn completion')
assert(
  activeCommentary.events.map(value => value.text).join('|') === 'Internal analysis',
  'active trace should retain private reasoning without duplicating commentary',
)
assert(
  activeProgress?.kind === 'progress'
  && activeProgress.events.map(value => value.text).join('|')
    === 'Checking the release build.|Waiting for validation.|Uploading the validated build.|Waiting for TestFlight.|Build is ready for testing.',
  'live progress should expose every substantive commentary update like Mac',
)
assert(
  activeProgress?.kind === 'progress'
  && activeProgress.key === 'turn:run-progress:assistant'
  && activeProgress.hiddenCount === 0
  && activeCommentaryRows.at(-1) === activeProgress,
  'live progress must reuse the eventual assistant key at the physical timeline edge',
)

const commentaryOnlyRows = projectTimeline([
  event(38, 'turn_started', { run_id: 'run-commentary-only', prompt: 'Report status' }),
  event(39, 'reasoning_summary', {
    run_id: 'run-commentary-only',
    phase: 'commentary',
    text: 'Public progress only.',
  }),
], [])
assert(
  !commentaryOnlyRows.some(row => row.kind === 'trace')
  && commentaryOnlyRows.some(row => row.kind === 'progress' && rowText(row) === 'Public progress only.'),
  'commentary-only live turns should render progress once without an empty duplicate trace',
)
const commentaryBeforeAnswerEvents = [
  event(38, 'turn_started', { run_id: 'run-commentary-to-answer', prompt: 'Report status' }),
  event(39, 'reasoning_summary', {
    run_id: 'run-commentary-to-answer',
    phase: 'commentary',
    text: 'Still working.',
  }),
]
const commentaryBeforeAnswerRows = projectTimeline(commentaryBeforeAnswerEvents, [])
const commentaryThenAnswerRows = projectTimeline([
  ...commentaryBeforeAnswerEvents,
  event(40, 'assistant_text', { run_id: 'run-commentary-to-answer', text: 'Done.' }),
], [])
assert(
  commentaryBeforeAnswerRows.find(row => row.kind === 'progress')?.key
    === commentaryThenAnswerRows.find(row => row.kind === 'message' && row.role === 'assistant')?.key,
  'live commentary and its final assistant response should use the same row-key shape',
)

const manyProgressRows = projectTimeline([
  event(120, 'turn_started', { run_id: 'run-many-progress', prompt: 'Keep reporting' }),
  ...Array.from({ length: ACTIVE_TRACE_PROGRESS_VISIBLE_LIMIT + 7 }, (_, index) =>
    event(121 + index, 'reasoning_summary', {
      run_id: 'run-many-progress',
      phase: 'commentary',
      text: `Progress ${index + 1}`,
    })
  ),
], [])
const boundedLiveProgress = manyProgressRows.find(row => row.kind === 'progress')
assert(
  boundedLiveProgress?.kind === 'progress'
  && boundedLiveProgress.events.length === ACTIVE_TRACE_PROGRESS_VISIBLE_LIMIT
  && boundedLiveProgress.hiddenCount === 7
  && boundedLiveProgress.events[0].text === 'Progress 8',
  'mobile live progress should show twenty recent updates and keep older updates in the trace',
)

const postCompactionRows = projectTimeline([
  event(50, 'turn_started', { run_id: 'run-after-compaction', prompt: 'Keep working' }),
  event(51, 'tool_started', { run_id: 'run-after-compaction', tool: { id: 'tool-a', name: 'exec', input: {} } }),
  event(52, 'codex_compaction_completed', {
    operation_id: 'compact-live',
    message: 'Context compaction completed.',
  }),
  event(53, 'reasoning_summary', {
    run_id: 'run-after-compaction',
    phase: 'commentary',
    text: 'The release is still publishing.',
  }),
  event(54, 'reasoning_summary', {
    run_id: 'run-after-compaction',
    text: 'Checking the signed package.',
  }),
  event(55, 'reasoning_summary', {
    run_id: 'run-after-compaction',
    text: 'Verifying the release feed.',
  }),
], [])
const compactionMarkerIndex = postCompactionRows.findIndex(row =>
  row.kind === 'system' && row.event.type === 'codex_compaction_completed'
)
const postCompactionProgressIndex = postCompactionRows.findIndex(row => row.kind === 'progress')
assert(compactionMarkerIndex >= 0, 'expected a completed compaction marker')
assert(
  postCompactionProgressIndex > compactionMarkerIndex,
  'post-compaction reasoning must remain at the physical edge below the lifecycle marker',
)
const postCompactionProgress = postCompactionRows[postCompactionProgressIndex]
assert(
  postCompactionProgress.kind === 'progress'
  && postCompactionProgress.events.map(value => value.text).join('|')
    === 'The release is still publishing.',
  'private activity must not leak into commentary progress',
)
const postCompactionTrace = postCompactionRows.find(row => row.kind === 'trace')
assert(
  postCompactionTrace?.kind === 'trace'
  && postCompactionTrace.events
    .filter(value => value.type === 'reasoning_summary')
    .map(value => value.text).join('|') === 'Checking the signed package.|Verifying the release feed.',
  'private activity should remain available in the active trace',
)

const commentaryAfterActivity = projectTimeline([
  event(60, 'turn_started', { run_id: 'run-activity-first', prompt: 'Continue' }),
  event(61, 'reasoning_summary', { run_id: 'run-activity-first', text: 'Inspecting the implementation.' }),
  event(62, 'reasoning_summary', {
    run_id: 'run-activity-first',
    phase: 'commentary',
    text: 'I found the relevant code path.',
  }),
], []).find(row => row.kind === 'progress')
assert(
  commentaryAfterActivity?.kind === 'progress'
  && commentaryAfterActivity.events.map(value => value.text).join('|') === 'I found the relevant code path.',
  'internal activity older than the latest commentary must not be resurrected',
)

const newerCommentary = projectTimeline([
  event(70, 'turn_started', { run_id: 'run-new-commentary', prompt: 'Continue' }),
  event(71, 'reasoning_summary', {
    run_id: 'run-new-commentary',
    phase: 'commentary',
    text: 'I am checking the renderer.',
  }),
  event(72, 'reasoning_summary', { run_id: 'run-new-commentary', text: 'Inspecting the projection cache.' }),
  event(73, 'reasoning_summary', {
    run_id: 'run-new-commentary',
    phase: 'commentary',
    text: 'The renderer now follows the native event hierarchy.',
  }),
], []).find(row => row.kind === 'progress')
assert(
  newerCommentary?.kind === 'progress'
  && newerCommentary.events.map(value => value.text).join('|')
    === 'I am checking the renderer.|The renderer now follows the native event hierarchy.',
  'newer commentary must retire an older transient activity line',
)

const activityOnlyRows = projectTimeline([
  event(80, 'turn_started', { run_id: 'run-activity-only', prompt: 'Continue' }),
  event(81, 'reasoning_summary', { run_id: 'run-activity-only', text: 'Planning the next step.' }),
  event(82, 'reasoning_summary', { run_id: 'run-activity-only', text: 'Checking the current implementation.' }),
  event(83, 'codex_compaction_completed', {
    operation_id: 'compact-activity-only',
    message: 'Context compaction completed.',
  }),
], [])
const activityOnlyProgress = activityOnlyRows.find(row => row.kind === 'progress')
assert(
  activityOnlyProgress == null,
  'providers without explicit commentary must not expose private activity as assistant progress',
)
const activityOnlyTrace = activityOnlyRows.find(row => row.kind === 'trace')
assert(
  activityOnlyTrace?.kind === 'trace'
  && activityOnlyTrace.events.map(value => value.text).join('|')
    === 'Planning the next step.|Checking the current implementation.',
  'private-only activity must remain in the trace',
)

const restoredPartialRunRows = projectTimeline([
  event(84, 'codex_compaction_completed', {
    operation_id: 'compact-restored-tail',
    message: 'Context compaction completed.',
  }),
  event(85, 'reasoning_summary', {
    run_id: 'run-restored-tail',
    phase: 'commentary',
    text: 'Continuing after the app returned to foreground.',
  }),
], [])
const restoredPartialProgress = restoredPartialRunRows.find(row => row.kind === 'progress')
assert(
  restoredPartialProgress?.kind === 'progress'
  && rowText(restoredPartialProgress) === 'Continuing after the app returned to foreground.'
  && restoredPartialRunRows.at(-1) === restoredPartialProgress,
  'a bounded tail without turn_started must still restore the newest active progress at the live edge',
)

const answeredCommentary = projectTimeline([
  ...activeCommentaryEvents,
  event(43, 'assistant_text', { run_id: 'run-progress', text: 'Validation passed.' }),
], [])
const answeredTrace = answeredCommentary.find(row => row.kind === 'trace')
assert(answeredTrace?.kind === 'trace' && !answeredTrace.active, 'assistant output should retire the active commentary progress')
assert(activeTraceProgress(answeredTrace) === null, 'inactive traces must not expose stale commentary progress')
assert(activeTraceProgressEvents(answeredTrace).length === 0, 'answered traces must not expose a stale commentary window')
assert(!answeredCommentary.some(row => row.kind === 'progress'), 'assistant output must remove the live-edge progress row')

const answeredAfterCompactionRows = projectTimeline([
  event(50, 'turn_started', { run_id: 'run-final-after-compaction', prompt: 'Finish this' }),
  event(51, 'reasoning_summary', {
    run_id: 'run-final-after-compaction',
    text: 'Working before compaction.',
  }),
  event(52, 'codex_compaction_completed', {
    operation_id: 'compact-before-final',
    message: 'Context compaction completed.',
  }),
  event(53, 'reasoning_summary', {
    run_id: 'run-final-after-compaction',
    phase: 'commentary',
    text: 'Continuing after compaction.',
  }),
  event(54, 'turn_finished', {
    run_id: 'run-final-after-compaction',
    result_text: 'The final answer is ready.',
  }),
], [])
const finalAfterCompaction = answeredAfterCompactionRows.at(-1)
const answeredCompactionIndex = answeredAfterCompactionRows.findIndex(row =>
  row.kind === 'system' && row.event.type === 'codex_compaction_completed'
)
const answeredMessageIndex = answeredAfterCompactionRows.findIndex(row =>
  row.kind === 'message' && row.role === 'assistant'
)
assert(
  finalAfterCompaction?.kind === 'message'
  && finalAfterCompaction.role === 'assistant'
  && rowText(finalAfterCompaction) === 'The final answer is ready.',
  'terminal output after compaction must become the physical timeline bottom',
)
assert(
  answeredMessageIndex > answeredCompactionIndex,
  'the completed compaction marker must stay above later terminal output',
)
assert(
  !answeredAfterCompactionRows.some(row => row.kind === 'progress'),
  'terminal output after compaction must replace the live progress row',
)

const duplicateFinalAfterCompactionRows = projectTimeline([
  event(55, 'turn_started', { run_id: 'run-stream-before-compaction', prompt: 'Finish this too' }),
  event(56, 'assistant_text', {
    run_id: 'run-stream-before-compaction',
    text: 'Already streamed answer.',
  }),
  event(57, 'codex_compaction_completed', {
    operation_id: 'compact-after-stream',
    message: 'Context compaction completed.',
  }),
  event(58, 'turn_finished', {
    run_id: 'run-stream-before-compaction',
    result_text: 'Already streamed answer.',
  }),
], [])
assert(
  duplicateFinalAfterCompactionRows.at(-1)?.kind === 'message'
  && rowText(duplicateFinalAfterCompactionRows.at(-1)!) === 'Already streamed answer.',
  'a duplicate terminal aggregate must still keep its already-streamed answer below a later compaction marker',
)

const answeredAfterCompactionWithSuccessor = projectTimeline([
  event(50, 'turn_started', { run_id: 'run-final-after-compaction', prompt: 'Finish this' }),
  event(51, 'reasoning_summary', {
    run_id: 'run-final-after-compaction',
    text: 'Working before compaction.',
  }),
  event(52, 'codex_compaction_completed', {
    operation_id: 'compact-before-final',
    message: 'Context compaction completed.',
  }),
  event(53, 'reasoning_summary', {
    run_id: 'run-final-after-compaction',
    phase: 'commentary',
    text: 'Continuing after compaction.',
  }),
  event(54, 'turn_finished', {
    run_id: 'run-final-after-compaction',
    result_text: 'The final answer is ready.',
  }),
  event(55, 'turn_started', { run_id: 'run-successor', prompt: 'Next request' }),
  event(56, 'reasoning_summary', {
    run_id: 'run-successor',
    phase: 'commentary',
    text: 'Working on the next request.',
  }),
], [])
const completedTraceIndex = answeredAfterCompactionWithSuccessor.findIndex(row =>
  row.kind === 'trace' && row.runId === 'run-final-after-compaction'
)
const completedCompactionIndex = answeredAfterCompactionWithSuccessor.findIndex(row =>
  row.kind === 'system' && row.event.type === 'codex_compaction_completed'
)
const completedAnswerIndex = answeredAfterCompactionWithSuccessor.findIndex(row =>
  row.kind === 'message' && row.role === 'assistant' && rowText(row) === 'The final answer is ready.'
)
const nextRequestIndex = answeredAfterCompactionWithSuccessor.findIndex(row =>
  row.kind === 'message' && row.role === 'user' && rowText(row) === 'Next request'
)
assert(
  completedTraceIndex >= 0
  && completedTraceIndex < completedCompactionIndex
  && completedCompactionIndex < completedAnswerIndex
  && completedAnswerIndex < nextRequestIndex,
  'appending a successor with live progress must not reshuffle a completed answer above its trace or compaction marker',
)
assert(
  answeredAfterCompactionWithSuccessor.at(-1)?.kind === 'progress'
  && rowText(answeredAfterCompactionWithSuccessor.at(-1)!) === 'Working on the next request.',
  'the successor progress must remain the physical live edge after preserving older completed ordering',
)

const finishedCommentaryRows = projectTimeline([
  ...activeCommentaryEvents,
  event(43, 'turn_finished', { run_id: 'run-progress' }),
], [])
const finishedCommentary = finishedCommentaryRows.find(row => row.kind === 'trace')
assert(finishedCommentary?.kind === 'trace' && !finishedCommentary.active, 'turn completion without assistant text should still retire commentary progress')
assert(activeTraceProgressEvents(finishedCommentary).length === 0, 'finished traces must not expose a stale commentary window')
assert(!finishedCommentaryRows.some(row => row.kind === 'progress'), 'turn completion must remove live progress')

const stoppedCommentaryRows = projectTimeline([
  ...activeCommentaryEvents,
  event(43, 'turn_stopped', { run_id: 'run-progress', message: 'Stopped by user.' }),
], [])
const stoppedCommentary = stoppedCommentaryRows.find(row => row.kind === 'trace')
assert(stoppedCommentary?.kind === 'trace' && !stoppedCommentary.active, 'turn stop should retire commentary progress')
assert(activeTraceProgress(stoppedCommentary) === null, 'stopped traces must not expose stale commentary progress')
assert(activeTraceProgressEvents(stoppedCommentary).length === 0, 'stopped traces must not expose a stale commentary window')
assert(
  stoppedCommentary.events.map(value => value.text?.trim()).filter(Boolean).join('|') === 'Internal analysis',
  'stopped turns should keep private reasoning folded in the trace',
)
const stoppedAssistant = stoppedCommentaryRows.find(row => row.kind === 'message' && row.role === 'assistant')
assert(
  stoppedAssistant?.kind === 'message'
  && stoppedAssistant.events.map(value => value.text?.trim()).filter(Boolean).join('|')
    === 'Checking the release build.|Waiting for validation.|Uploading the validated build.|Waiting for TestFlight.|Build is ready for testing.',
  'completed commentary should become durable assistant output when a turn genuinely stops',
)
assert(!stoppedCommentaryRows.some(row => row.kind === 'progress'), 'stopped turns must remove live progress')
assert(
  !stoppedCommentaryRows.some(row => row.kind === 'system' && row.event.type === 'turn_stopped')
  && stoppedCommentary.stoppedAt === stoppedCommentaryRows.find(row => row.kind === 'trace')?.stoppedAt
  && stoppedCommentary.stoppedAt === '2026-07-16T00:00:043Z',
  'a stop owned by a turn is carried on that turn\'s trace instead of a separate lifecycle row',
)

const duplicateStoppedRows = projectTimeline([
  event(44, 'turn_started', { run_id: 'run-duplicate-stop', prompt: 'Stop once' }),
  event(45, 'turn_stopped', { run_id: 'run-duplicate-stop', message: 'Stopping.' }),
  event(46, 'turn_stopped', { run_id: 'run-duplicate-stop', message: 'Stopped.' }),
], [])
assert(
  !duplicateStoppedRows.some(row => row.kind === 'system' && row.event.type === 'turn_stopped')
  && duplicateStoppedRows.filter(row => row.kind === 'trace').length === 1
  && duplicateStoppedRows.find(row => row.kind === 'trace')?.stoppedAt === '2026-07-16T00:00:045Z',
  'repeated stop packets mark the owning turn stopped once and never add stop rows',
)
const orphanStoppedRows = projectTimeline([
  event(47, 'turn_stopped', { run_id: 'run-unknown-stop', message: 'Stopped by user.' }),
], [])
assert(
  orphanStoppedRows.length === 1 && orphanStoppedRows[0].kind === 'system' && orphanStoppedRows[0].event.type === 'turn_stopped',
  'a stop that no turn owns still needs its own row',
)

const stoppedFinishedRows = projectTimeline([
  ...activeCommentaryEvents,
  event(43, 'turn_finished', { run_id: 'run-progress', stopped: true }),
], [])
assert(
  stoppedFinishedRows.some(row => row.kind === 'message' && row.role === 'assistant'
    && row.events.filter(value => value.phase === 'commentary').length === 5),
  'a stopped turn_finished packet should preserve completed commentary too',
)
assert(!stoppedFinishedRows.some(row => row.kind === 'progress'), 'stopped turn completion must remove live progress')

const lateStoppedCommentaryRows = projectTimeline([
  event(90, 'turn_started', { run_id: 'run-late-stop', prompt: 'Stop soon' }),
  event(91, 'turn_stopped', { run_id: 'run-late-stop', message: 'Stopped by user.' }),
  event(92, 'reasoning_summary', {
    run_id: 'run-late-stop',
    phase: 'commentary',
    text: 'Last completed update.',
  }),
], [])
assert(
  lateStoppedCommentaryRows.some(row =>
    row.kind === 'message' && row.role === 'assistant' && rowText(row) === 'Last completed update.'
  ),
  'commentary delivered just after a stop packet must still become durable output',
)
assert(!lateStoppedCommentaryRows.some(row => row.kind === 'progress'), 'late stopped commentary must never revive progress')

const lateStoppedCommentaryWithSuccessor = projectTimeline([
  event(93, 'turn_started', { run_id: 'run-stopped-a', prompt: 'First request' }),
  event(94, 'turn_stopped', { run_id: 'run-stopped-a', message: 'Stopped by user.' }),
  event(95, 'turn_started', { run_id: 'run-current-b', prompt: 'Second request' }),
  event(96, 'reasoning_summary', {
    run_id: 'run-stopped-a',
    phase: 'commentary',
    text: 'Late completed update from the first request.',
  }),
], [])
const lateStoppedAssistantIndex = lateStoppedCommentaryWithSuccessor.findIndex(row =>
  row.kind === 'message' && row.role === 'assistant'
)
const lateStoppedStopIndex = lateStoppedCommentaryWithSuccessor.findIndex(row =>
  row.kind === 'trace' && row.runId === 'run-stopped-a' && Boolean(row.stoppedAt)
)
const successorUserIndex = lateStoppedCommentaryWithSuccessor.findIndex(row =>
  row.kind === 'message' && row.role === 'user' && rowText(row) === 'Second request'
)
assert(
  lateStoppedAssistantIndex >= 0
  && lateStoppedAssistantIndex < lateStoppedStopIndex
  && lateStoppedStopIndex < successorUserIndex,
  'late commentary from a stopped predecessor must remain grouped before its stop and successor',
)

const failedCommentary = projectTimeline([
  ...activeCommentaryEvents,
  event(43, 'error', { run_id: 'run-progress', message: 'Provider failed.' }),
], []).find(row => row.kind === 'trace')
assert(failedCommentary?.kind === 'trace' && !failedCommentary.active, 'terminal turn errors should retire commentary progress')
assert(activeTraceProgress(failedCommentary) === null, 'failed traces must not expose stale commentary progress')
assert(activeTraceProgressEvents(failedCommentary).length === 0, 'failed traces must not expose a stale commentary window')

const staleUnfinishedRows = projectTimeline([
  event(100, 'turn_started', { run_id: 'stale-run', prompt: 'Old request' }),
  event(101, 'reasoning_summary', {
    run_id: 'stale-run',
    phase: 'commentary',
    text: 'Old progress from a truncated run.',
  }),
  event(102, 'turn_started', { run_id: 'current-run', prompt: 'Current request' }),
], [])
assert(
  !staleUnfinishedRows.some(row => row.kind === 'progress'),
  'an older unfinished turn must never reappear as the live edge',
)

const currentProgressRows = projectTimeline([
  event(110, 'turn_started', { run_id: 'stale-run', prompt: 'Old request' }),
  event(111, 'reasoning_summary', {
    run_id: 'stale-run',
    phase: 'commentary',
    text: 'Old progress from a truncated run.',
  }),
  event(112, 'turn_started', { run_id: 'current-run', prompt: 'Current request' }),
  event(113, 'reasoning_summary', {
    run_id: 'current-run',
    phase: 'commentary',
    text: 'Current progress.',
  }),
], [])
const onlyCurrentProgress = currentProgressRows.filter(row => row.kind === 'progress')
assert(
  onlyCurrentProgress.length === 1
  && onlyCurrentProgress[0].kind === 'progress'
  && rowText(onlyCurrentProgress[0]) === 'Current progress.',
  'only the newest logical turn may own the live-edge progress row',
)

const operationalTrace = projectTimeline([
  event(40, 'turn_started', { run_id: 'run-operational', prompt: 'Run a long task' }),
  event(41, 'idle_warning', { run_id: 'run-operational', idle_seconds: 90 }),
  event(42, 'artifact_error', { run_id: 'run-operational', error: 'Manifest file was missing.' }),
], [])
const operationalTraceRow = operationalTrace.find(row => row.kind === 'trace')
assert(operationalTraceRow?.kind === 'trace', 'idle and artifact diagnostics should stay in the run trace')
assert(
  operationalTraceRow.events.map(value => value.type).join('|') === 'idle_warning|artifact_error',
  'expected both operational trace types to remain ordered in the active run',
)
assert(
  !operationalTrace.some(row => row.kind === 'system'),
  'artifact diagnostics attached to a run should not escape into a separate system row',
)

const stressEvents: Event[] = [event(100, 'turn_started', { run_id: 'run-stress', prompt: 'Stress test' })]
for (let index = 0; index < 5_000; index += 1) {
  stressEvents.push(event(101 + index, 'assistant_text', { run_id: 'run-stress', text: `Unique assistant update ${index}` }))
}
const stressStartedAt = performance.now()
const stressRows = projectTimeline(stressEvents, [])
const stressElapsed = performance.now() - stressStartedAt
const stressAssistant = stressRows.find(row => row.kind === 'message' && row.role === 'assistant')
assert(stressAssistant?.kind === 'message' && stressAssistant.events.length === 5_000, 'expected the stress turn to preserve every unique assistant update')
assert(stressElapsed < 1_500, `expected near-linear assistant projection, took ${Math.round(stressElapsed)}ms`)

const completedTurnStressEvents: Event[] = []
for (let index = 0; index < 600; index += 1) {
  const base = 10_000 + index * 4
  const runId = `completed-run-${index}`
  completedTurnStressEvents.push(
    event(base, 'turn_started', { run_id: runId, prompt: `Prompt ${index}` }),
    event(base + 1, 'assistant_text', { run_id: runId, text: `Answer ${index}` }),
    event(base + 2, 'codex_compaction_completed', { operation_id: `compaction-${index}`, message: `Compacted ${index}` }),
    event(base + 3, 'turn_finished', { run_id: runId, result_text: `Answer ${index}` }),
  )
}
const completedTurnStressStartedAt = performance.now()
const completedTurnStressRows = projectTimeline(completedTurnStressEvents, [])
const completedTurnStressElapsed = performance.now() - completedTurnStressStartedAt
assert(completedTurnStressRows.length === 1_800, `expected three rows for each completed stress turn, received ${completedTurnStressRows.length}`)
for (let index = 0; index < 600; index += 1) {
  const assistantIndex = completedTurnStressRows.findIndex(row => row.key === `turn:completed-run-${index}:assistant`)
  const compactionIndex = completedTurnStressRows.findIndex(row => row.key === `codex:compaction:compaction-${index}`)
  assert(compactionIndex >= 0 && assistantIndex === compactionIndex + 1, `completed answer ${index} must remain immediately after its compaction marker`)
}
assert(completedTurnStressElapsed < 1_500, `expected near-linear completed-turn placement, took ${Math.round(completedTurnStressElapsed)}ms`)


// --- Desktop-parity event family ---------------------------------------------

const steerFile: AgentFile = { id: 'file-steer', filename: 'steer.png', seq: 203 }
const goalSteer = event(203, 'turn_steered', {
  run_id: 'goal-run', prompt: 'Also handle X', backend: 'codex', purpose: 'codex_goal_resume',
  native_steer: true, native_goal_steer: true, provider_user_authored: true, file_ids: ['file-steer'],
})
assert(isNativeSteerEvent(goalSteer), 'an exact codex goal steer is a native steer')
assert(isNativeSteerEvent({ ...goalSteer, backend: 'claude', purpose: undefined, native_goal_steer: undefined }), 'a follow-up injected into a working Claude turn is a native steer')
assert(!isNativeSteerEvent({ ...goalSteer, backend: 'claude', purpose: undefined, native_goal_steer: undefined, provider_user_authored: false }), 'native steers need provider user authorship')
const goalSteerRows = projectTimeline([
  event(200, 'turn_started', { run_id: 'goal-run', prompt: 'Start the goal', backend: 'codex' }),
  event(201, 'reasoning_summary', { run_id: 'goal-run', text: 'Planning' }),
  event(202, 'assistant_text', { run_id: 'goal-run', text: 'First result' }),
  goalSteer,
  event(204, 'reasoning_summary', { run_id: 'goal-run', text: 'Continuing' }),
  event(205, 'assistant_text', { run_id: 'goal-run', text: 'Handled X' }),
], [steerFile])
const goalUserRows = goalSteerRows.filter(row => row.kind === 'message' && row.role === 'user')
assert(
  goalUserRows.map(rowText).join('|') === 'Start the goal|Also handle X',
  `a mid-goal Send now must become a second user row, received ${goalUserRows.map(rowText).join('|')}`,
)
assert(goalUserRows[1]?.key === 'turn:goal-run:start:203:user', 'the steer slice is keyed by its run and start seq')
assert(goalUserRows[1]?.kind === 'message' && goalUserRows[1].files.map(file => file.id).join() === 'file-steer', 'the steer slice owns its attachments')
assert(goalUserRows[1]?.kind === 'message' && goalUserRows[1].runId === undefined, 'a steer slice is not a rewind target')
assert(
  goalSteerRows.filter(row => row.kind === 'message' && row.role === 'assistant').map(rowText).join('|') === 'First result|Handled X',
  'output after the steer belongs to the new slice, not the retired one',
)
const goalTraceRuns = goalSteerRows.filter(row => row.kind === 'trace').map(row => row.kind === 'trace' ? row.events.map(value => value.text).join() : '')
assert(goalTraceRuns.join('|') === 'Planning|Continuing', `each slice keeps its own trace, received ${goalTraceRuns.join('|')}`)
const plainSteerRows = projectTimeline([
  event(206, 'turn_started', { run_id: 'plain-run', prompt: 'Start' }),
  event(207, 'turn_steered', { run_id: 'plain-run', prompt: 'Nudge', native_steer: true }),
], [])
assert(plainSteerRows.filter(row => row.kind === 'message' && row.role === 'user').length === 1, 'a non-goal steer does not open a user slice')
// A user message steered into a scheduled-job run makes that run an ordinary turn; only job_* events stay on the card.
const joinedJobRows = projectTimeline([
  event(220, 'turn_started', { run_id: 'job-run', backend: 'claude', purpose: 'scheduled_job', job_id: 'job-1', job_title: 'Progress check', prompt: '10-minute progress check' }),
  event(221, 'job_ran', { run_id: 'job-run', job_id: 'job-1', job_title: 'Progress check', message: 'Scheduled job ran: Progress check' }),
  event(222, 'reasoning_summary', { run_id: 'job-run', text: 'Checking replays' }),
  event(223, 'turn_steered', { run_id: 'job-run', backend: 'claude', prompt: 'Also add the prevention rule', native_steer: true, provider_user_authored: true }),
  event(224, 'assistant_text', { run_id: 'job-run', text: 'Noted, adding the rule.' }),
  event(225, 'turn_finished', { run_id: 'job-run', backend: 'claude', purpose: 'scheduled_job', job_id: 'job-1', result_text: 'Noted, adding the rule.' }),
], [])
assert(
  joinedJobRows.filter(row => row.kind === 'message' && row.role === 'user').map(rowText).join('|') === '10-minute progress check|Also add the prevention rule',
  `a job run the user joined shows its start and the message as user rows, received ${joinedJobRows.filter(row => row.kind === 'message' && row.role === 'user').map(rowText).join('|')}`,
)
assert(
  joinedJobRows.filter(row => row.kind === 'message' && row.role === 'assistant').map(rowText).join('|') === 'Noted, adding the rule.',
  'the output after the message is an ordinary assistant row',
)
const joinedJobCards = joinedJobRows.filter(row => row.kind === 'job')
assert(
  joinedJobCards.length === 1 && joinedJobCards[0].kind === 'job' && joinedJobCards[0].events.map(value => value.type).join() === 'job_ran,turn_finished',
  `the card keeps the job_* events and the run's end for its status, received ${joinedJobCards.map(row => row.kind === 'job' ? row.events.map(value => value.type).join() : '').join('|')}`,
)
const liveJob = [
  event(230, 'turn_started', { run_id: 'live-job', backend: 'claude', purpose: 'scheduled_job', job_id: 'job-2', job_title: 'Progress check', prompt: '10-minute progress check' }),
  event(231, 'job_ran', { run_id: 'live-job', job_id: 'job-2', job_title: 'Progress check', message: 'Scheduled job ran: Progress check' }),
  event(232, 'reasoning_summary', { run_id: 'live-job', text: 'Checking replays' }),
]
const liveJobRows = projectTimeline(liveJob, [])
assert(
  liveJobRows.filter(row => row.kind === 'message' && row.role === 'user').map(rowText).join('|') === '10-minute progress check',
  `a running scheduled run shows as an ordinary turn, received ${liveJobRows.map(row => row.kind).join()}`,
)
const foldedJobRows = projectTimeline([...liveJob, event(233, 'turn_finished', { run_id: 'live-job', backend: 'claude', purpose: 'scheduled_job', job_id: 'job-2', result_text: 'All replays passed.' })], [])
assert(
  foldedJobRows.filter(row => row.kind === 'message').length === 0 && foldedJobRows.filter(row => row.kind === 'job').length === 1,
  `an ended, unjoined scheduled run folds into the card, received ${foldedJobRows.map(row => row.kind).join()}`,
)

const checkpointRows = projectTimeline([
  event(210, 'turn_started', { run_id: 'cp-run', prompt: 'Edit files' }),
  event(211, 'turn_checkpoint', { run_id: 'cp-run', checkpoint_commit: 'abc123', changed_files: ['a.ts'] }),
  event(212, 'turn_finished', { run_id: 'cp-run', result_text: 'Done' }),
  event(213, 'turn_started', { run_id: 'cp-run-2', prompt: 'Edit more' }),
  event(214, 'code_diff', { run_id: 'cp-run-2', checkpoint_commit: 'def456', files_changed: 1, diff_files: [{ path: 'src/a.ts', additions: 2, deletions: 1 }], additions: 2, deletions: 1 }),
  event(215, 'turn_started', { run_id: 'cp-run-3', prompt: 'No checkpoint' }),
], [])
const checkpointUsers = checkpointRows.filter(row => row.kind === 'message' && row.role === 'user') as Array<Extract<TimelineRow, { kind: 'message' }>>
assert(checkpointUsers[0]?.runId === 'cp-run' && checkpointUsers[0].checkpointCommit === 'abc123', 'a hidden turn_checkpoint carries its commit onto the user row')
assert(checkpointUsers[1]?.runId === 'cp-run-2' && checkpointUsers[1].checkpointCommit === 'def456', 'a code_diff checkpoint commit reaches the user row')
assert(checkpointUsers[2]?.runId === 'cp-run-3' && checkpointUsers[2].checkpointCommit === undefined, 'turns without a checkpoint expose only the run')
assert(
  !checkpointRows.some(row => (row.kind === 'system' && row.event.type === 'turn_checkpoint')
    || (row.kind === 'trace' && row.events.some(value => value.type === 'turn_checkpoint'))),
  'turn_checkpoint never renders and never leaks into a trace',
)

const reasoningTextRows = projectTimeline([
  event(220, 'turn_started', { run_id: 'rt-run', prompt: 'Think' }),
  event(221, 'tool_started', { run_id: 'rt-run', tool: { name: 'shell' } }),
  event(222, 'tool_finished', { run_id: 'rt-run', tool: { name: 'shell' }, output: 'ok' }),
  event(223, 'reasoning_text', { run_id: 'rt-run', text: 'Deep thought', reasoning_after_seq: 220 }),
  event(224, 'turn_finished', { run_id: 'rt-run', result_text: 'Answer' }),
], [])
const reasoningTextTrace = reasoningTextRows.find(row => row.kind === 'trace')
assert(
  reasoningTextTrace?.kind === 'trace' && reasoningTextTrace.events.map(value => value.id).join(',') === 'event-223,event-221,event-222',
  `reasoning_text is trace content placed after reasoning_after_seq, received ${reasoningTextTrace?.kind === 'trace' ? reasoningTextTrace.events.map(value => value.id).join(',') : 'none'}`,
)
assert(activityEventSequence(event(223, 'reasoning_text', { reasoning_after_seq: 220 })) === 220.5, 'a durable summary sits half a step after its anchor')
assert(activityEventSequence(event(223, 'reasoning_text', { reasoning_after_seq: 230 })) === 223, 'a forward anchor is ignored')
assert(
  projectTimeline([event(225, 'turn_started', { run_id: 'rt-only', prompt: 'Think' }), event(226, 'reasoning_text', { run_id: 'rt-only', text: 'Only thought' })], [])
    .some(row => row.kind === 'trace'),
  'reasoning_text alone is enough trace content for a row',
)

const commentaryEvents = [
  event(230, 'turn_started', { run_id: 'cm-run', prompt: 'Report', backend: 'codex' }),
  event(231, 'assistant_text', { run_id: 'cm-run', phase: 'commentary', text: 'Working on it' }),
]
const liveCommentary = projectTimeline(commentaryEvents, [])
assert(!liveCommentary.some(row => row.kind === 'message' && row.role === 'assistant'), 'commentary-phased assistant text is activity, not the answer')
assert(liveCommentary.some(row => row.kind === 'progress' && rowText(row) === 'Working on it'), 'rewritten commentary drives the live progress surface')
const settledCommentary = projectTimeline([...commentaryEvents, event(232, 'turn_finished', { run_id: 'cm-run', result_text: 'Final' })], [])
const finishedAnswer = settledCommentary.find(row => row.kind === 'message' && row.role === 'assistant')
assert(finishedAnswer && rowText(finishedAnswer) === 'Final', 'commentary is not duplicated into the final output')
assert(
  settledCommentary.some(row => row.kind === 'trace' && row.events.some(value => value.type === 'reasoning_summary' && value.text === 'Working on it')),
  'settled commentary returns to the trace as reasoning_summary',
)

const claudeFinal = event(242, 'turn_finished', { run_id: 'claude-run', backend: 'claude', result_text: 'Final answer.' })
const claudeTrace = [
  event(240, 'tool_finished', { run_id: 'claude-run', backend: 'claude', tool: { name: 'shell' } }),
  event(241, 'reasoning_summary', { run_id: 'claude-run', backend: 'claude', phase: 'commentary', text: 'Final answer.' }),
]
assert(omitTerminalClaudeFinalCommentary(claudeTrace, [claudeFinal]).map(value => value.id).join() === 'event-240', 'the terminal Claude TextBlock echo is removed from the trace')
assert(omitTerminalClaudeFinalCommentary(claudeTrace, [{ ...claudeFinal, backend: 'codex' }]).length === 2, 'Codex commentary is left untouched')
assert(omitTerminalClaudeFinalCommentary(claudeTrace, [{ ...claudeFinal, result_text: 'Different' }]).length === 2, 'non-matching commentary stays')
const claudeRows = projectTimeline([
  event(239, 'turn_started', { run_id: 'claude-run', prompt: 'Ask', backend: 'claude' }),
  ...claudeTrace,
  claudeFinal,
], [])
assert(
  claudeRows.filter(row => row.kind === 'trace').every(row => row.kind === 'trace' && !row.events.some(value => value.id === 'event-241')),
  'the projected trace omits the duplicated final commentary',
)

const queuedFile: AgentFile = { id: 'file-q', filename: 'attach.pdf', seq: 240 }
const runNowRows = projectTimeline([
  event(250, 'turn_queued', { queued_id: 'q-1', prompt: 'Queued with file', file_ids: ['file-q'] }),
  event(251, 'turn_deferred', { queued_id: 'q-1', message: 'Provider still starting.' }),
  event(252, 'turn_deferred', { queued_id: 'q-1', message: 'Still starting; try again.' }),
  event(253, 'turn_started', { run_id: 'q-run', queued_id: 'q-1', prompt: 'Queued with file' }),
], [queuedFile])
const runNowUser = runNowRows.find(row => row.kind === 'message' && row.role === 'user')
assert(runNowUser?.kind === 'message' && runNowUser.files.map(file => file.id).join() === 'file-q', 'queued attachments carry over to the eventual turn_started')
assert(!runNowRows.some(row => row.kind === 'system' && row.event.type === 'turn_deferred'), 'a deferred notice disappears once its message runs')
const deferredRows = projectTimeline([
  event(251, 'turn_deferred', { queued_id: 'q-2', message: 'Provider still starting.' }),
  event(252, 'turn_deferred', { queued_id: 'q-2', message: 'Still starting; try again.' }),
], []).filter(row => row.kind === 'system' && row.event.type === 'turn_deferred')
assert(
  deferredRows.length === 1 && deferredRows[0].kind === 'system' && deferredRows[0].key === 'turn-deferred:q-2' && deferredRows[0].event.message === 'Still starting; try again.',
  'repeated deferred notices replace one live status row',
)
assert(
  !projectTimeline([event(251, 'turn_deferred', { queued_id: 'q-3', message: 'Deferred' }), event(252, 'turn_unqueued', { queued_id: 'q-3' })], [])
    .some(row => row.kind === 'system'),
  'removing the queued message removes its deferred notice',
)

const lifecycleRows = projectTimeline([
  event(260, 'turn_started', { run_id: 'lc-run', prompt: 'Work' }),
  event(261, 'provider_session_reset', { run_id: 'lc-run', message: 'Context was reset.' }),
  event(262, 'team_message_sent', { run_id: 'lc-run', team_id: 'team', kind: 'message', title: 'Status', recipients: [{ kind: 'server', display_name: 'Ops' }] }),
  event(263, 'agent_handoff_route_created', { message: 'Created approved agent handoff route @ops.', target_session_id: 'chat-9' }),
  event(264, 'history_rewound', { from_seq: 100, through_seq: 120, to_run_id: 'older' }),
  event(265, 'workspace_checkpoint_restored', { run_id: 'lc-run', checkpoint_commit: 'abc' }),
  event(266, 'claude_goal_changed', { run_id: 'lc-run', message: 'goal' }),
  event(267, 'claude_background_task_reconciliation_consumed', { run_id: 'lc-run', message: 'consumed' }),
], [])
const lifecycleSystemTypes = lifecycleRows.filter(row => row.kind === 'system').map(row => row.kind === 'system' ? row.event.type : '')
assert(
  lifecycleSystemTypes.join(',') === 'provider_session_reset,team_message_sent,agent_handoff_route_created,history_rewound,workspace_checkpoint_restored',
  `lifecycle notices must render as system rows even inside an active run, received ${lifecycleSystemTypes.join(',')}`,
)
assert(
  !lifecycleRows.some(row => row.kind === 'trace' && row.events.some(value => value.type.startsWith('claude_'))),
  'hidden Claude bookkeeping never leaks into the trace',
)

const compactionId = 'cmp-1'
const compactionStartedOnly = projectTimeline([
  event(270, 'turn_started', { run_id: 'cx-run', prompt: 'Long chat', backend: 'codex' }),
  event(271, 'codex_compaction_started', { run_id: 'cx-run', compaction_id: compactionId }),
], [])
const startedRow = compactionStartedOnly.find(row => row.kind === 'system' && row.key === `codex:compaction:${compactionId}`)
assert(startedRow?.kind === 'system' && startedRow.event.type === 'codex_compaction_started', 'a live compaction start renders as its own marker')
const compactionCompleted = projectTimeline([
  event(270, 'turn_started', { run_id: 'cx-run', prompt: 'Long chat', backend: 'codex' }),
  event(271, 'codex_compaction_started', { run_id: 'cx-run', compaction_id: compactionId }),
  event(272, 'codex_compaction_completed', { run_id: 'cx-run', compaction_id: compactionId, operation_id: 'other', message: 'Compacted.' }),
], []).filter(row => row.kind === 'system' && row.key.startsWith('codex:compaction:'))
assert(
  compactionCompleted.length === 1 && compactionCompleted[0].kind === 'system' && compactionCompleted[0].seq === 271
  && compactionCompleted[0].event.type === 'codex_compaction_completed',
  'start and completion share the compaction_id identity, anchored at the start',
)
assert(codexLifecycleSemanticKey(event(1, 'codex_compaction_completed', { compaction_id: ' c ', operation_id: 'op' })) === 'codex:compaction:c', 'compaction_id wins over operation_id')

const authoritySuffix = '\n\n[AgentsDock provider authority]\nThis authority file is bound to this server, chat, and live run.\nDo not read, print, quote, or expose the authority file.\n[End AgentsDock provider authority]'
const provenanceRows = projectTimeline([
  event(280, 'turn_started', { run_id: 'live-run', prompt: 'Live question' }),
  event(281, 'assistant_text', { run_id: 'live-run', text: 'Live answer' }),
  event(282, 'turn_finished', { run_id: 'live-run', result_text: 'Live answer' }),
  event(283, 'turn_started', { run_id: 'import_echo', imported: true, backend: 'codex', prompt: `Live question${authoritySuffix}` }),
  event(284, 'assistant_text', { run_id: 'import_echo', imported: true, backend: 'codex', text: 'Live answer' }),
  event(285, 'turn_started', { run_id: 'import_echo', imported: true, backend: 'codex', prompt: 'A later genuine import' }),
  event(286, 'assistant_text', { run_id: 'import_echo', imported: true, backend: 'codex', text: 'Later imported answer' }),
], [])
assert(
  provenanceRows.filter(row => row.kind === 'message').map(rowText).join('|') === 'Live question|Live answer|A later genuine import|Later imported answer',
  `a provider echo of our own turn is suppressed while later imports stay, received ${provenanceRows.filter(row => row.kind === 'message').map(rowText).join('|')}`,
)
const companionRows = projectTimeline([
  event(290, 'turn_started', { run_id: 'active-run', prompt: 'Still working', backend: 'claude' }),
  event(291, 'reasoning_summary', { run_id: 'active-run', text: 'Thinking' }),
  event(292, 'turn_finished', { run_id: 'import_batch', imported: true, metadata_only: true, backend: 'claude' }),
  event(293, 'assistant_text', {
    run_id: 'import_batch', imported: true, backend: 'claude', text: '', metadata_only: true, provider_history_repair: 'source_proven_assistant_replay',
    provider_origin: { provider: 'claude', event_id: 'e', session_id: 's', timestamp: '2026-09-28T00:00:00Z' },
  }),
  event(294, 'turn_started', { run_id: 'import_goal', imported: true, backend: 'codex', provider_runtime_context: 'goal', metadata_only: true, prompt: '' }),
], [])
assert(companionRows.some(row => row.kind === 'trace' && row.active), 'control companions never retire the live turn')
assert(companionRows.filter(row => row.kind === 'message').length === 1, 'proven replays and runtime context produce no message rows')
const interruptionOrigin = { provider: 'claude', kind: 'interruption', event_id: '11111111-1111-4111-8111-111111111111', session_id: '22222222-2222-4222-8222-222222222222', timestamp: '2026-09-27T09:00:00Z', cause: 'steer' } as const
const interruptionRows = projectTimeline([
  event(300, 'provider_interruption', { imported: true, backend: 'claude', provider_origin: interruptionOrigin, prompt: '[Request interrupted by user]' }),
  event(301, 'provider_interruption', { imported: true, backend: 'claude', provider_origin: interruptionOrigin, prompt: '[Request interrupted by user]' }),
], [])
assert(
  interruptionRows.length === 1 && interruptionRows[0].kind === 'system'
  && interruptionRows[0].key === `provider-interruption:chat-1:${interruptionOrigin.event_id}`
  && interruptionRows[0].event.ts === interruptionOrigin.timestamp && interruptionRows[0].event.prompt === null,
  'a proven provider interruption is one dated control row, deduplicated by its origin',
)

assert(timelineEventLabel('provider_session_reset') === 'Provider context reset', 'known event types use their label')
assert(timelineEventLabel('turn_deferred') === 'Turn Deferred', 'unknown event types are title-cased instead of raw snake_case')

console.log('timeline projection regressions passed')

{
  const native = { backend: 'gemini' as const, run_id: 'gemini-run' }
  const chunk = (seq: number, text: string, item_id: string) => event(seq, 'assistant_text', { ...native, delta: true, text, item_id })
  const stream = [event(1, 'turn_started', { ...native, prompt: 'Test chunks' }),
    chunk(2, '  ha', 'one'), chunk(3, 'ha', 'one'), chunk(4, 'ha', 'one'), chunk(5, '\n', 'one'),
    event(6, 'tool_started', { ...native, tool_id: 't', text: 'read_file' }),
    event(7, 'tool_finished', { ...native, tool_id: 't', text: 'read_file' }), chunk(8, 'done ', 'two')]
  for (const terminal of [null, { stopped: true }, { result_text: '  hahaha\ndone ' }]) {
    const rows = projectTimeline(terminal ? [...stream, event(9, 'turn_finished', { ...native, ...terminal })] : stream, [])
    const text = rows.filter(row => row.kind === 'message' && row.role === 'assistant').map(rowText)
    assert(JSON.stringify(text) === JSON.stringify(['  hahaha\n', 'done ']), 'Gemini stream retains exact text and native item boundaries')
    const positions = rows.filter(row => row.kind === 'message' || row.kind === 'trace').map(row => row.seq)
    assert(positions.indexOf(2) < positions.indexOf(6) && positions.indexOf(6) < positions.indexOf(8), 'Gemini tool activity stays between native text items')
  }
}

{
  const native = { backend: 'gemini' as const, run_id: 'gemini-segments' }
  const chunk = (seq: number, text: string, item_id: string) => event(seq, 'assistant_text', { ...native, delta: true, text, item_id })
  const kinds = (rows: ReturnType<typeof projectTimeline>) => rows.map(row => row.kind === 'message' ? `${row.role}:${rowText(row)}` : row.kind)
  const plain = projectTimeline([event(1, 'turn_started', { ...native, prompt: 'Hi' }), event(2, 'process_started', native),
    chunk(3, 'Hello', 'one'), chunk(4, ' there', 'one'), event(5, 'turn_finished', { ...native, result_text: 'Hello there' })], [])
  assert(JSON.stringify(kinds(plain)) === JSON.stringify(['user:Hi', 'assistant:Hello there']), `A Gemini answer without activity has no empty trace: ${kinds(plain)}`)
  const rows = projectTimeline([event(1, 'turn_started', { ...native, prompt: 'Edit' }), event(2, 'process_started', native),
    event(3, 'tool_started', { ...native, tool_id: 't', text: 'write_file' }), event(4, 'tool_finished', { ...native, tool_id: 't', text: 'write_file' }),
    chunk(5, '\n\n', 'two'), chunk(6, 'Done', 'three'),
    event(7, 'reasoning_summary', { ...native, phase: 'summary', text: 'Thought first', reasoning_after_seq: 2 }),
    event(8, 'code_diff', { ...native, diff: 'diff --git a/x b/x' }), event(9, 'turn_finished', { ...native, result_text: '\n\nDone' })], [])
  assert(JSON.stringify(kinds(rows)) === JSON.stringify(['user:Edit', 'trace', 'assistant:Done']),
    `A whitespace chunk starts no message, and a diff after the answer joins the trace before it: ${kinds(rows)}`)
  const trace = rows.find(row => row.kind === 'trace')
  assert(trace?.kind === 'trace' && trace.events.map(item => item.seq).join() === '2,7,3,4,8', 'A summary sits where its first live text appeared')
}

{
  // A thought is trace content from its first event to the settled turn, the assistant's text is a message, and
  // an interruption changes no row. One turn per chat, in the events that chat's server writes.
  const chats = [
    { name: 'Cursor', backend: 'cursor' as const, thought: {}, native: {} },
    // A server from before 2026-11-28: every Cursor thought is commentary without a backend.
    { name: 'Cursor on an older server', backend: 'cursor' as const, thought: { phase: 'commentary' }, native: {} },
    { name: 'Antigravity', backend: 'gemini' as const, thought: { phase: 'summary' }, native: { backend: 'gemini' as const } },
    { name: 'Claude', backend: 'claude' as const, thought: {}, native: {} },
  ]
  // What each row lays out: a trace card hides promoted commentary, and commentary while its turn is active.
  const shown = (rows: TimelineRow[]) => rows.map(row => {
    const events = row.kind === 'trace'
      ? row.events.filter(value => !row.promotedCommentaryIds.includes(value.id) && !(row.active && value.phase === 'commentary'))
      : row.kind === 'message' || row.kind === 'progress' ? row.events : []
    return `${row.kind === 'trace' ? 'trace' : row.kind === 'message' && row.role === 'user' ? 'user' : 'text'}:${events.map(value => value.seq).join()}`
  })
  const seqs = (layout: string[], kind: string) => layout.filter(value => value.startsWith(`${kind}:`)).flatMap(value => value.slice(kind.length + 1).split(',')).filter(Boolean).map(Number)
  for (const { name, backend, thought, native } of chats) {
    const live = { ...native, run_id: 'run-live' }
    const item = (seq: number) => backend === 'gemini' ? { item_id: `thought-${seq}`, reasoning_after_seq: seq - 1 } : {}
    const tool = { id: 'tool-1', name: 'shell' }
    const running = [
      event(1, 'turn_started', { ...live, backend, prompt: 'Do the task' }),
      event(2, 'reasoning_summary', { ...live, ...thought, ...item(2), text: '**Planning**\n\nFirst thought.' }),
      event(3, 'tool_started', { ...live, tool }),
      event(4, 'tool_finished', { ...live, tool, tool_id: tool.id, output: 'ok' }),
      // Claude's own text between tool calls. It is not a thought: the live edge shows it below the trace card.
      ...(backend === 'claude' ? [event(5, 'reasoning_summary', { ...live, backend, phase: 'commentary', text: 'The first check passed.' })] : []),
      event(6, 'reasoning_summary', { ...live, ...thought, ...item(6), text: '**Checking**\n\nSecond thought.' }),
    ]
    const stopped = event(9, 'turn_finished', { ...live, backend, stopped: true, result_text: '' })
    const interrupted = [
      ...running,
      event(7, 'turn_queued', { backend, queued_id: 'queued-1', prompt: 'Change direction' }),
      event(8, 'reasoning_summary', { ...live, ...thought, ...item(8), ...(backend === 'gemini' ? { partial: true } : {}), text: '**Late**\n\nThought flushed by the interruption.' }),
    ]
    const next = { ...native, run_id: 'run-next' }
    const answer = backend === 'claude'
      ? event(7, 'reasoning_summary', { ...live, backend, phase: 'commentary', text: 'The answer.' })
      : event(7, 'assistant_text', { ...live, text: 'The answer.', ...(backend === 'gemini' ? { delta: true, item_id: 'text-7' } : {}) })
    const cuts = {
      running,
      'stopped by Stop': [...running, stopped],
      'interrupted by Send now': [
        ...interrupted, stopped,
        event(10, 'turn_queue_run_now', { backend, queued_id: 'queued-1', interrupted_run_id: 'run-live' }),
        event(11, 'turn_started', { ...next, backend, queued_id: 'queued-1', steer_interrupted_run_id: 'run-live', prompt: 'Change direction' }),
        event(12, 'reasoning_summary', { ...next, ...thought, ...item(12), text: '**Starting again**\n\nThought of the next turn.' }),
      ],
      settled: [...running, answer, event(8, 'turn_finished', { ...live, backend, result_text: 'The answer.' })],
    }
    for (const [cut, events] of Object.entries(cuts)) {
      const layout = shown(projectTimeline(events, [], backend))
      const thoughts = events.filter(value => value.type === 'reasoning_summary' && value.backend !== 'claude').map(value => value.seq)
      assert(thoughts.every(seq => seqs(layout, 'trace').includes(seq) && !seqs(layout, 'text').includes(seq)),
        `${name}, ${cut}: every thought is in a trace card and none is laid out as text: ${layout.join(' | ')}`)
    }
    const settled = shown(projectTimeline(cuts.settled, [], backend))
    assert(seqs(settled, 'text').includes(backend === 'claude' ? 8 : 7) && !seqs(settled, 'trace').some(seq => seq === (backend === 'claude' ? 8 : 7)),
      `${name}: the answer is a message, not trace content: ${settled.join(' | ')}`)
    assert(JSON.stringify(shown(projectTimeline(cuts['stopped by Stop'], [], backend))) === JSON.stringify(shown(projectTimeline(running, [], backend))),
      `${name}: Stop changes no row: ${shown(projectTimeline(running, [], backend)).join(' | ')} -> ${shown(projectTimeline(cuts['stopped by Stop'], [], backend)).join(' | ')}`)
    const before = shown(projectTimeline(interrupted, [], backend))
    const after = shown(projectTimeline(cuts['interrupted by Send now'], [], backend))
    assert(JSON.stringify(after.slice(0, before.length)) === JSON.stringify(before) && after.length === before.length + 2,
      `${name}: Send now changes no row above the next message: ${before.join(' | ')} -> ${after.join(' | ')}`)
    if (backend !== 'claude') continue
    // Send now into a working Claude turn stops nothing: the message starts a new slice of the same run.
    const liveRows = shown(projectTimeline(running, [], backend))
    const delivered = shown(projectTimeline([
      ...running,
      event(7, 'turn_steered', { ...live, backend, native_steer: true, provider_user_authored: true, prompt: 'Change direction' }),
      event(8, 'reasoning_summary', { ...live, text: 'Thinking about the new direction.' }),
    ], [], backend))
    assert(JSON.stringify(delivered.slice(0, liveRows.length)) === JSON.stringify(liveRows) && delivered.length === liveRows.length + 2,
      `${name}: a message delivered into the working turn changes no row above it: ${liveRows.join(' | ')} -> ${delivered.join(' | ')}`)
  }

  // A slice that answered before the delivered message keeps its commentary folded, as a completed turn does.
  const goal = { run_id: 'run-goal' }
  const answered = shown(projectTimeline([
    event(1, 'turn_started', { ...goal, backend: 'codex', prompt: 'Start the goal' }),
    event(2, 'reasoning_summary', { ...goal, phase: 'commentary', text: 'Checking the build.' }),
    event(3, 'assistant_text', { ...goal, text: 'First result.' }),
    event(4, 'turn_steered', { ...goal, backend: 'codex', native_steer: true, provider_user_authored: true, prompt: 'Also handle X' }),
  ], [], 'codex'))
  assert(answered.join(' | ') === 'user:1 | trace:2 | text:3 | user:4', `an answered slice keeps its commentary in the trace: ${answered.join(' | ')}`)

  // The server's own notice in a Cursor turn carries its backend and stays public; so does commentary in a chat
  // of another backend, which no rule about Cursor may fold.
  const notice = event(2, 'reasoning_summary', { run_id: 'run-notice', backend: 'cursor', phase: 'commentary', text: 'The turn is retried in 30 seconds.' })
  const bare = event(2, 'reasoning_summary', { run_id: 'run-notice', phase: 'commentary', text: 'Checking the build.' })
  const start = event(1, 'turn_started', { run_id: 'run-notice', prompt: 'Go' })
  assert(cursorThoughtEvent(notice, 'cursor') === notice && cursorThoughtEvent(bare, 'codex') === bare && cursorThoughtEvent(bare, undefined) === bare,
    'only commentary without a backend, in a Cursor chat, is read as a thought')
  assert(cursorThoughtEvent(bare, 'cursor') === cursorThoughtEvent(bare, 'cursor') && cursorThoughtEvent(bare, 'cursor').phase == null,
    'a stored Cursor thought maps to one event without the phase, so row reuse keeps comparing references')
  assert(projectTimeline([start, notice], [], 'cursor').some(row => row.kind === 'progress' && row.events[0] === notice),
    "the server's Cursor notice stays live progress")
  assert(projectTimeline([start, bare], [], 'codex').some(row => row.kind === 'progress' && row.events[0] === bare),
    'commentary in a Codex chat stays live progress')

  // The turn's own backend decides, not the chat's current one: a chat can hold turns of an earlier backend.
  const update = (seq: number, run: string) => event(seq, 'reasoning_summary', { run_id: run, phase: 'commentary', text: `Update ${seq}.` })
  const codexTurn = [event(1, 'turn_started', { run_id: 'run-codex', backend: 'codex', prompt: 'Go' }), update(2, 'run-codex')]
  const switchedToCursor = projectTimeline(codexTurn, [], 'cursor')
  assert(shown(switchedToCursor).join(' | ') === 'user:1 | text:2',
    `a Codex turn keeps its commentary public in a chat that is a Cursor chat now: ${shown(switchedToCursor).join(' | ')}`)
  const cursorTurn = [event(1, 'turn_started', { run_id: 'run-cursor', backend: 'cursor', prompt: 'Go' }), update(2, 'run-cursor')]
  const switchedToClaude = projectTimeline(cursorTurn, [], 'claude')
  assert(shown(switchedToClaude).join(' | ') === 'user:1 | trace:2',
    `an older server's Cursor thought is trace content in a chat that is a Claude chat now: ${shown(switchedToClaude).join(' | ')}`)
  assert(switchedToClaude.some(row => row.kind === 'trace' && row.backend === 'cursor') && switchedToCursor.every(row => row.kind !== 'trace'),
    'the trace row carries its turn\'s backend for the pages it loads later')
  // A window cut before the turn's start still learns the backend from the turn's end.
  const cutWindow = projectTimeline([update(2, 'run-cursor'), event(3, 'turn_finished', { run_id: 'run-cursor', backend: 'cursor', result_text: 'Done.' })], [], 'claude')
  assert(shown(cutWindow).join(' | ') === 'trace:2 | text:3', `the turn's end names its backend too: ${shown(cutWindow).join(' | ')}`)
  // A run with neither in the window is read by the chat's backend.
  assert(shown(projectTimeline([update(2, 'run-unknown')], [], 'cursor')).join(' | ') === 'trace:2'
    && shown(projectTimeline([update(2, 'run-unknown')], [], 'codex')).join(' | ') === 'text:2',
    'a run whose start and end are outside the window is read by the chat\'s backend')

  // A search jump projects its own window: a hit on an early thought of a running older-server turn must be found
  // in it. Read as commentary, only the last 20 would be in a row.
  const longTurn = [event(1, 'turn_started', { run_id: 'run-long', backend: 'cursor', prompt: 'Go' }), ...Array.from({ length: 25 }, (_, index) => update(index + 2, 'run-long'))]
  const jumpWindow = projectPresentableHistory(longTurn.slice(1), [], 'cursor')
  assert(jumpWindow !== null && timelineTargetIsRepresented(jumpWindow, { eventId: 'event-3', seq: 3 }),
    'a search hit on an early thought of a running older-server Cursor turn is in the projected window')
}

{
  // Antigravity parity with Desktop: merged_through_seq deduplication and single-row folding of consecutive text parts.
  const native = { backend: 'gemini' as const, run_id: 'gemini-parity' }
  const deduped = projectTimeline([
    event(1, 'turn_started', { ...native, prompt: 'Stream' }),
    event(2, 'assistant_text', { ...native, delta: true, item_id: 'g-1', text: 'Hello world', merged_through_seq: 4 }),
    event(3, 'assistant_text', { ...native, delta: true, item_id: 'g-1', text: 'lo ' }),
    event(4, 'assistant_text', { ...native, delta: true, item_id: 'g-1', text: 'world' }),
    event(5, 'assistant_text', { ...native, delta: true, item_id: 'g-1', text: '!' }),
  ], [], 'gemini')
  const dedupTexts = deduped.filter(row => row.kind === 'message' && row.role === 'assistant').map(rowText)
  assert(JSON.stringify(dedupTexts) === JSON.stringify(['Hello world!']), `expected deduped Gemini delta text, got ${JSON.stringify(dedupTexts)}`)

  // Partially overlapping coalesced delta spans (e.g. a legacy cache that stored [1151..1189]
  // followed by an overlapping catchup [1152..1217]) must heal into the complete text.
  const overlapping = projectTimeline([
    event(1150, 'turn_started', { ...native, prompt: 'Diagnose' }),
    event(1151, 'assistant_text', { ...native, delta: true, item_id: 'g-overlap', text: '不是逻辑报错：\n- `41819116`（完成）\n- `4fe7', merged_through_seq: 1189 }),
    event(1152, 'assistant_text', { ...native, delta: true, item_id: 'g-overlap', text: '逻辑报错：\n- `41819116`（完成）\n- `4fe7921b-697b`（完成）\n完整收尾。', merged_through_seq: 1217 }),
    event(1218, 'assistant_text', { ...native, delta: true, item_id: 'g-overlap', text: ' 后续。' }),
  ], [], 'gemini')
  const overlapTexts = overlapping.filter(row => row.kind === 'message' && row.role === 'assistant').map(rowText)
  assert(
    JSON.stringify(overlapTexts) === JSON.stringify(['不是逻辑报错：\n- `41819116`（完成）\n- `4fe7921b-697b`（完成）\n完整收尾。 后续。']),
    `expected healed overlapping Gemini delta text, got ${JSON.stringify(overlapTexts)}`,
  )

  const multiPart = projectTimeline([
    event(1, 'turn_started', { ...native, prompt: 'Write long' }),
    event(2, 'assistant_text', { ...native, delta: true, item_id: 'g-a', text: 'Part A\n' }),
    event(3, 'assistant_text', { ...native, delta: true, item_id: 'g-b', text: 'Part B' }),
    event(4, 'turn_finished', { ...native, result_text: 'Part A\nPart B' }),
  ], [], 'gemini')
  const assistantRows = multiPart.filter(row => row.kind === 'message' && row.role === 'assistant')
  assert(assistantRows.length === 1 && rowText(assistantRows[0]) === 'Part A\nPart B',
    `consecutive Gemini assistant parts in one segment must fold as one message row, got ${assistantRows.length} rows`)

  // Redundant failed turn_finished after an explicit error for the same run must not append a second "Turn Finished" red card.
  const timedOutTurn = projectTimeline([
    event(1, 'turn_started', { backend: 'gemini', run_id: 'run-timeout', prompt: 'Merge to main' }),
    event(2, 'assistant_text', { backend: 'gemini', run_id: 'run-timeout', delta: true, item_id: 'g-1', text: 'Rebasing...' }),
    event(3, 'error', { backend: 'gemini', run_id: 'run-timeout', message: 'Antigravity CLI timed out.' }),
    event(4, 'turn_checkpoint', { run_id: 'run-timeout', checkpoint_commit: 'abc123' }),
    event(5, 'turn_finished', { backend: 'gemini', run_id: 'run-timeout', exit_code: 0, is_error: true, stopped: false, result_text: '', message: 'Antigravity CLI timed out.' }),
  ], [], 'gemini')
  const timeoutErrors = timedOutTurn.filter(row => row.kind === 'system')
  assert(timeoutErrors.length === 1 && timeoutErrors[0].event.type === 'error',
    `duplicate turn_finished error must be suppressed after run error, got ${timeoutErrors.map(row => row.event.type).join(',')}`)

  const emptyTerminalAfterError = projectTimeline([
    event(1, 'turn_started', { backend: 'gemini', run_id: 'run-empty-term', prompt: 'Run' }),
    event(2, 'error', { backend: 'gemini', run_id: 'run-empty-term', message: 'Backend failed.' }),
    event(3, 'turn_finished', { backend: 'gemini', run_id: 'run-empty-term', is_error: true, result_text: '' }),
  ], [], 'gemini')
  assert(emptyTerminalAfterError.filter(row => row.kind === 'system').map(row => row.event.type).join(',') === 'error',
    'empty turn_finished error after an explicit error for the same run must be suppressed')

  const distinctTerminalAfterError = projectTimeline([
    event(1, 'turn_started', { backend: 'gemini', run_id: 'run-distinct-term', prompt: 'Run' }),
    event(2, 'error', { backend: 'gemini', run_id: 'run-distinct-term', message: 'First error.' }),
    event(3, 'turn_finished', { backend: 'gemini', run_id: 'run-distinct-term', is_error: true, result_text: '', message: 'Additional detail.' }),
  ], [], 'gemini')
  assert(distinctTerminalAfterError.filter(row => row.kind === 'system').map(row => row.event.type).join(',') === 'error,turn_finished',
    'a turn_finished error carrying new detail must still be shown')

  const standaloneTerminal = projectTimeline([
    event(1, 'turn_started', { backend: 'gemini', run_id: 'run-standalone', prompt: 'Run' }),
    event(2, 'turn_finished', { backend: 'gemini', run_id: 'run-standalone', is_error: true, result_text: '', message: 'Standalone failure.' }),
  ], [], 'gemini')
  const standaloneRows = standaloneTerminal.filter(row => row.kind === 'system')
  assert(standaloneRows.length === 1 && standaloneRows[0].event.type === 'turn_finished',
    'a standalone failed turn_finished without a prior error must still render')
}

{
  // Legacy persisted reasoning_delta and reasoning_done handling: hidden reasoning_done,
  // redundant deltas suppressed by durable reasoning_summary, orphan deltas coalesced into
  // reasoning_summary without ever leaking into standalone system rows.
  assert(
    projectTimeline([event(1, 'reasoning_done', { run_id: 'run-done', item_id: 'th-1' })], [], 'gemini').length === 0,
    'standalone reasoning_done must be hidden and never create rows',
  )

  const dedupedTurn = projectTimeline([
    event(1, 'turn_started', { backend: 'gemini', run_id: 'run-rd-1', prompt: 'Inspect' }),
    event(2, 'reasoning_delta', { backend: 'gemini', run_id: 'run-rd-1', item_id: 'th-1', text: '**Step 1**\n', reasoning_after_seq: 1 }),
    event(3, 'reasoning_delta', { backend: 'gemini', run_id: 'run-rd-1', item_id: 'th-1', text: 'Read `app.ts`.', reasoning_after_seq: 1 }),
    event(4, 'reasoning_summary', { backend: 'gemini', run_id: 'run-rd-1', item_id: 'th-1', phase: 'summary', text: '**Step 1**\nRead `app.ts`.', reasoning_after_seq: 1 }),
    event(5, 'reasoning_done', { backend: 'gemini', run_id: 'run-rd-1', item_id: 'th-1', reasoning_after_seq: 1 }),
    event(6, 'assistant_text', { backend: 'gemini', run_id: 'run-rd-1', delta: true, item_id: 'txt-1', text: 'All good.' }),
    event(7, 'turn_finished', { backend: 'gemini', run_id: 'run-rd-1', result_text: 'All good.' }),
  ], [], 'gemini')
  assert(!dedupedTurn.some(row => row.kind === 'system'), 'reasoning_delta/reasoning_done must never leak into system rows')
  const dedupedTraces = dedupedTurn.filter(row => row.kind === 'trace')
  assert(dedupedTraces.length === 1 && dedupedTraces[0].events.length === 1, 'trace should contain only the single durable reasoning_summary')
  assert(dedupedTraces[0].events[0].type === 'reasoning_summary' && dedupedTraces[0].events[0].id === 'event-4',
    'durable reasoning_summary should supersede matching reasoning_delta packets')

  const orphanTurn = projectTimeline([
    event(1, 'turn_started', { backend: 'gemini', run_id: 'run-rd-2', prompt: 'Analyze' }),
    event(2, 'tool_started', { backend: 'gemini', run_id: 'run-rd-2', tool: { id: 't1', name: 'read_file' } }),
    event(3, 'tool_finished', { backend: 'gemini', run_id: 'run-rd-2', tool_id: 't1', tool: { id: 't1', name: 'read_file' }, output: 'ok' }),
    event(4, 'reasoning_delta', { backend: 'gemini', run_id: 'run-rd-2', item_id: 'th-orphan', text: '**Checking**\n', reasoning_after_seq: 1 }),
    event(5, 'reasoning_delta', { backend: 'gemini', run_id: 'run-rd-2', item_id: 'th-orphan', text: 'Found `issue`.', reasoning_after_seq: 1 }),
    event(6, 'reasoning_done', { backend: 'gemini', run_id: 'run-rd-2', item_id: 'th-orphan' }),
    event(7, 'turn_finished', { backend: 'gemini', run_id: 'run-rd-2', result_text: 'Done.' }),
  ], [], 'gemini')
  assert(!orphanTurn.some(row => row.kind === 'system'), 'orphan reasoning_delta/done must never become system rows')
  const orphanTrace = orphanTurn.find(row => row.kind === 'trace')
  assert(Boolean(orphanTrace), 'orphan reasoning_delta turn should produce a trace row')
  const thoughtEvents = orphanTrace!.events.filter(e => e.type === 'reasoning_summary')
  assert(
    thoughtEvents.length === 1
    && thoughtEvents[0].phase === 'summary'
    && thoughtEvents[0].text === '**Checking**\nFound `issue`.'
    && orphanTrace!.events[0].id === thoughtEvents[0].id,
    'orphan reasoning_delta chunks should coalesce into reasoning_summary and honor reasoning_after_seq placement',
  )

  // Orphan reasoning_delta without turn_started (partial history window) stays in trace, never system.
  const partialWindow = projectTimeline([
    event(10, 'reasoning_delta', { backend: 'gemini', run_id: 'run-partial', item_id: 'th-p', text: 'Partial ' }),
    event(11, 'reasoning_delta', { backend: 'gemini', run_id: 'run-partial', item_id: 'th-p', text: 'thought' }),
    event(12, 'reasoning_done', { backend: 'gemini', run_id: 'run-partial', item_id: 'th-p' }),
  ], [], 'gemini')
  assert(partialWindow.length === 1 && partialWindow[0].kind === 'trace',
    `orphan reasoning_delta without turn_started must still project as a trace row, got ${partialWindow.map(r => r.kind).join(',')}`)
  assert(partialWindow[0].events.length === 1 && partialWindow[0].events[0].type === 'reasoning_summary' && partialWindow[0].events[0].text === 'Partial thought',
    'partial window deltas should coalesce into one reasoning_summary')
}

{
  // Codex delta assistant_text chunks sharing item_id (including whitespace-only tokens) must coalesce into one message.
  const codex = { backend: 'codex' as const, run_id: 'codex-delta-run' }
  const chunk = (seq: number, text: string, item_id = 'msg_1') => event(seq, 'assistant_text', { ...codex, delta: true, text, item_id })
  const stream = [
    event(1, 'turn_started', { ...codex, prompt: 'Save' }),
    chunk(2, '恢'),
    chunk(3, '复'),
    chunk(4, '后的'),
    chunk(5, ' '),
    chunk(6, '首次'),
    chunk(7, '\n'),
    chunk(8, '保存'),
  ]
  for (const terminal of [null, {}, { result_text: '恢复后的 首次\n保存' }]) {
    const rows = projectTimeline(terminal ? [...stream, event(9, 'turn_finished', { ...codex, ...terminal })] : stream, [], 'codex')
    const assistantRows = rows.filter(row => row.kind === 'message' && row.role === 'assistant')
    assert(
      assistantRows.length === 1 && assistantRows[0].events.length === 1 && rowText(assistantRows[0]) === '恢复后的 首次\n保存',
      `Codex delta chunks must coalesce into one assistant message, got ${assistantRows.length} rows: ${JSON.stringify(assistantRows.map(rowText))}`,
    )
  }

  // Truncated Codex delta replay reconciles against the terminal turn_finished snapshot.
  const truncatedRows = projectTimeline([
    chunk(6, '首次'),
    chunk(8, '保存'),
    event(9, 'turn_finished', { ...codex, result_text: '恢复后的 首次\n保存' }),
  ], [], 'codex').filter(row => row.kind === 'message' && row.role === 'assistant')
  assert(
    truncatedRows.length === 1 && rowText(truncatedRows[0]) === '恢复后的 首次\n保存',
    `truncated Codex delta replay must reconcile with turn_finished snapshot, got ${JSON.stringify(truncatedRows.map(rowText))}`,
  )
}

{
  // Recovered transient Antigravity 502 warning banners persisted in history must not split reasoning traces
  // into a fake Assistant message, while permanent Error 400 and ordinary `⚠` prose remain visible.
  const gemini = { backend: 'gemini' as const, run_id: 'gemini-502-live' }
  const liveRows = projectTimeline([
    event(1, 'turn_started', { ...gemini, prompt: 'Generate report' }),
    event(2, 'reasoning_summary', { ...gemini, phase: 'summary', text: '**Building Interactive HTML**' }),
    event(3, 'assistant_text', {
      ...gemini,
      delta: true,
      item_id: 'gemini-text-2',
      text: '\n⚠️ agent executor error: generating and executing: Error 502, Message: NVIDIA Inference Hub is unavailable., Status: , Details: []',
    }),
    event(4, 'reasoning_summary', { ...gemini, phase: 'summary', text: '**Generating Interactive Report**' }),
  ], [], 'gemini')
  const assistantRows = liveRows.filter(row => row.kind === 'message' && row.role === 'assistant')
  const traceRows = liveRows.filter(row => row.kind === 'trace')
  assert(assistantRows.length === 0, `recovered transient 502 banner must not render as an assistant bubble, got ${assistantRows.length}`)
  assert(traceRows.length === 1 && traceRows[0].active === true && traceRows[0].events.length === 2,
    `reasoning before and after recovered 502 must stay in one live trace, got ${traceRows.length} trace(s)`)

  const permanentRows = projectTimeline([
    event(1, 'turn_started', { ...gemini, run_id: 'gemini-400', prompt: 'Bad request' }),
    event(2, 'assistant_text', {
      ...gemini,
      run_id: 'gemini-400',
      delta: true,
      item_id: 'gemini-text-1',
      text: '⚠ agent executor error: generating and executing: Error 400, Message: NVIDIA Inference Hub rejected the Gemini request.',
    }),
    event(3, 'turn_finished', { ...gemini, run_id: 'gemini-400', result_text: '' }),
  ], [], 'gemini')
  const permanentAssistant = permanentRows.filter(row => row.kind === 'message' && row.role === 'assistant')
  assert(permanentAssistant.length === 1 && rowText(permanentAssistant[0]).includes('Error 400'),
    'permanent Error 400 banner must remain visible')
}
