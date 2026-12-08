import type { Event } from '../types'
import {
  TRACE_DETAIL_LOADED_EVENT_LIMIT,
  TRACE_DETAIL_RENDER_EVENT_LIMIT,
  TRACE_HEADLINE_LIMIT,
  TRACE_PREVIEW_LIMIT,
  TRACE_TEXT_LIMIT,
  boundLoadedTraceEvents,
  boundedTraceText,
  buildMobileTraceItems,
  formatOutputBlobPreview,
  mergeTraceEventsPreservingCounts,
  normalizeTraceReasoningEvents,
  reasoningTraceHeadline,
  reasoningTracePreview,
  selectTraceDetailRenderEvents,
  summarizeTraceCounts,
  toolTraceHeadline,
  traceToolHasDetails,
  traceToolInputText,
  traceToolName,
  traceToolOutputBlob,
  traceToolOutputText,
  traceToolStatus,
} from './trace-detail'
import { sanitizeTimelineEvent } from './timeline-memory'

function assert(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(message)
}

function event(seq: number, text: string, type = 'reasoning_summary'): Event {
  return {
    id: `trace-${seq}`,
    session_id: 'chat',
    run_id: 'run',
    seq,
    type,
    ts: '2026-07-30T00:00:00Z',
    text,
  }
}

const small = [event(1, 'First'), event(2, 'Second')]
const unchanged = boundLoadedTraceEvents(small)
assert(unchanged.events === small && !unchanged.limited, 'small loaded traces should preserve their array identity')

const numerous = Array.from({ length: 300 }, (_, index) => event(index + 1, `Thought ${index + 1}`))
const boundedLoaded = boundLoadedTraceEvents(numerous)
assert(boundedLoaded.limited, 'large loaded traces should report their bounded state')
assert(
  boundedLoaded.events.length === TRACE_DETAIL_LOADED_EVENT_LIMIT,
  'loaded trace state must obey its event ceiling',
)

const heavy = Array.from({ length: 30 }, (_, index) => event(index + 1, 'x'.repeat(60_000)))
const boundedHeavy = boundLoadedTraceEvents(heavy)
assert(
  boundedHeavy.limited && boundedHeavy.events.length < heavy.length,
  'loaded trace state must obey its character ceiling too',
)
const oversized = boundLoadedTraceEvents([event(399, 'x'.repeat(1_100_000))])
assert(
  oversized.limited && oversized.events.length === 0,
  'one oversized trace event must not bypass the loaded-state memory ceiling',
)

const renderWindow = selectTraceDetailRenderEvents(numerous)
assert(renderWindow.limited, 'large trace views should report hidden events')
assert(renderWindow.events.length === TRACE_DETAIL_RENDER_EVENT_LIMIT, 'trace rendering must obey its event ceiling')
assert(renderWindow.events[0].id === 'trace-1', 'bounded rendering should retain the chronological head')
assert(renderWindow.events.at(-1)?.id === 'trace-300', 'bounded rendering should retain the newest tail')

const formula = `before ${'a'.repeat(3_980)} $${'x'.repeat(100)}$ after`
const formulaText = boundedTraceText(event(400, formula))
assert(!formulaText.includes('$'), 'reasoning truncation must not expose a partial math delimiter')
assert(formulaText.includes('characters hidden'), 'reasoning truncation should report omitted content')

const fenced = `before\n${'b'.repeat(3_970)}\n\`\`\`ts\n${'const x = 1\\n'.repeat(30)}\`\`\`\nafter`
const fencedText = boundedTraceText(event(401, fenced))
assert(!fencedText.includes('```'), 'reasoning truncation must not expose a partial fenced-code block')

const plainTool = boundedTraceText(event(402, 'z'.repeat(5_000), 'tool_finished'))
assert(plainTool.startsWith('z'.repeat(TRACE_TEXT_LIMIT)), 'plain tool text should retain a direct prefix')

const startedTool = boundedTraceText({
  ...event(403, '', 'tool_started'),
  tool: { id: 'tool-started', name: 'exec', input: { command: 'pwd', timeout_ms: 10_000 } },
})
assert(
  startedTool === '$ pwd\ntimeout_ms: 10000',
  'tool-start traces should show the command like Mac, not the JSON object',
)

const finishedTool = boundedTraceText({
  ...event(404, 'fallback text', 'tool_finished'),
  message: 'Process finished.',
  output: 'actual stdout',
})
assert(
  finishedTool === 'actual stdout',
  'tool-finish traces should prefer actual output over their status message',
)

const jsonTool = boundedTraceText({ ...event(405, '', 'tool_finished'), output: '{"type":"search","queries":["a","b"]}' })
assert(
  jsonTool === 'type: search\nqueries:\n  - a\n  - b',
  'tool-finish JSON results should read as key: value lines like Mac',
)
const bracketedTool = boundedTraceText({ ...event(406, '', 'tool_finished'), output: '[Earlier tool output truncated by AgentsServer]' })
assert(bracketedTool === '[Earlier tool output truncated by AgentsServer]', 'bracketed plain text must stay as written')

const longReasoningHeadline = reasoningTraceHeadline(`**${'r'.repeat(48_000)}**`)
assert(
  longReasoningHeadline.length <= TRACE_HEADLINE_LIMIT && longReasoningHeadline.endsWith('…'),
  'reasoning headlines and accessibility labels must bound long single-line text',
)
const reasoningPreview = reasoningTracePreview('## **Inspecting the renderer**\n\nThe `second` line remains readable.')
assert(
  reasoningPreview === 'Inspecting the renderer\n\nThe second line remains readable.',
  'collapsed reasoning previews should remove presentation markers without dropping later lines',
)
assert(
  reasoningTracePreview('p'.repeat(48_000)).length <= TRACE_PREVIEW_LIMIT,
  'collapsed reasoning previews must remain bounded',
)
const longToolHeadline = toolTraceHeadline({
  tool: { id: 'long-command', name: 'exec', input: { command: 'x'.repeat(8_000) } },
})
assert(
  longToolHeadline.length <= TRACE_HEADLINE_LIMIT && longToolHeadline.endsWith('…'),
  'tool headlines and accessibility labels must bound long commands',
)

const pairedTraceItems = buildMobileTraceItems([
  event(500, 'Thinking first'),
  {
    ...event(501, '', 'tool_started'),
    tool: { id: 'call-1', name: 'read_file', input: { path: 'README.md' } },
  },
  {
    ...event(502, '', 'tool_finished'),
    tool_id: 'call-1',
    tool: { id: 'call-1', name: 'read_file', input: { path: 'README.md' } },
    output: 'readme body',
    exit_code: 0,
  },
  {
    ...event(503, '', 'tool_started'),
    tool: { name: 'legacy_shell', input: { command: 'ls' } },
  },
  {
    ...event(504, '', 'tool_finished'),
    tool: { name: 'legacy_shell' },
    output: 'file.txt',
    exit_code: 1,
  },
  {
    ...event(505, '', 'tool_started'),
    tool: { id: 'call-running', name: 'search' },
  },
  {
    ...event(506, '', 'tool_finished'),
    tool_id: 'call-finish-only',
    tool: { id: 'call-finish-only', name: 'exec', input: { command: 'pwd' } },
    output: '/workspace',
    exit_code: 0,
  },
  event(507, 'Thinking last'),
])
assert(pairedTraceItems.length === 6, `expected 6 paired trace items, got ${pairedTraceItems.length}`)
assert(pairedTraceItems[0].kind === 'event' && pairedTraceItems[0].seq === 500, 'leading thought stays in place')
assert(pairedTraceItems[1].kind === 'tool' && pairedTraceItems[1].key === 'tool:call-1', 'tool_started/tool_finished pair by tool_id')
assert(
  pairedTraceItems[1].kind === 'tool'
  && traceToolName(pairedTraceItems[1]) === 'read_file'
  && traceToolStatus(pairedTraceItems[1]).label === 'Success'
  && traceToolHasDetails(pairedTraceItems[1])
  && traceToolInputText(pairedTraceItems[1]) === 'path: README.md'
  && traceToolOutputText(pairedTraceItems[1]) === 'readme body',
  'paired tool exposes type, status, input, and result cleanly',
)
assert(
  pairedTraceItems[2].kind === 'tool'
  && traceToolName(pairedTraceItems[2]) === 'legacy_shell'
  && traceToolStatus(pairedTraceItems[2]).label === 'Exit 1'
  && traceToolInputText(pairedTraceItems[2]) === 'command: ls'
  && traceToolOutputText(pairedTraceItems[2]) === 'file.txt',
  'legacy ID-less tools pair by tool name and run_id',
)
assert(
  pairedTraceItems[3].kind === 'tool'
  && traceToolName(pairedTraceItems[3]) === 'search'
  && traceToolStatus(pairedTraceItems[3]).label === 'Running'
  && !traceToolHasDetails(pairedTraceItems[3]),
  'running tool with no input/output reports Running and no expandable details',
)
assert(
  pairedTraceItems[4].kind === 'tool'
  && traceToolName(pairedTraceItems[4]) === 'exec'
  && traceToolInputText(pairedTraceItems[4]) === '$ pwd'
  && traceToolOutputText(pairedTraceItems[4]) === '/workspace',
  'finish-only tool retains input and output when expanded',
)
assert(pairedTraceItems[5].kind === 'event' && pairedTraceItems[5].seq === 507, 'trailing thought stays in place')

// Authoritative trace_counts baseline + live delta without double-counting open tools or loaded pages.
const sampledCarrier: Event = {
  id: 'sampled-805',
  session_id: 'chat',
  run_id: 'run-2',
  seq: 805,
  type: 'tool_started',
  ts: '2026-07-08T00:00:05Z',
  tool_id: 'call-open',
  tool: { id: 'call-open', name: 'run_command', input: { CommandLine: 'pytest -q' } },
  trace_counts: {
    from_seq: 238,
    through_seq: 805,
    tool_count: 247,
    summary_count: 76,
    reasoning_count: 0,
    commentary_count: 0,
    open_tool_ids: ['call-open'],
  },
}
const liveDelta: Event[] = [
  { id: 'live-806', session_id: 'chat', run_id: 'run-2', seq: 806, type: 'reasoning_summary', ts: '2026-07-08T00:00:06Z', phase: 'summary', text: 'Next thought' },
  { id: 'live-807', session_id: 'chat', run_id: 'run-2', seq: 807, type: 'tool_started', ts: '2026-07-08T00:00:07Z', tool_id: 'call-new', tool: { id: 'call-new', name: 'read_file', input: { Path: '/repo/a.ts' } } },
  { id: 'live-808', session_id: 'chat', run_id: 'run-2', seq: 808, type: 'tool_finished', ts: '2026-07-08T00:00:08Z', tool_id: 'call-new', tool: { id: 'call-new', name: 'read_file' } },
  // Finishing a tool that was already open at through_seq must NOT double-count it.
  { id: 'live-810', session_id: 'chat', run_id: 'run-2', seq: 810, type: 'tool_finished', ts: '2026-07-08T00:00:10Z', tool_id: 'call-open', tool: { id: 'call-open', name: 'run_command' } },
]
const afterDelta = summarizeTraceCounts([sampledCarrier, ...liveDelta], [sampledCarrier, ...liveDelta], { includeCommentary: false })
assert(afterDelta.toolCount === 248, `expected 248 tools after delta + open tool finish, got ${afterDelta.toolCount}`)
assert(afterDelta.thoughtCount === 77, `expected 77 thoughts after delta, got ${afterDelta.thoughtCount}`)

// Merging lazy-loaded trace pages preserves trace_counts on the carrier and does not double-count events inside [from_seq, through_seq].
const loadedPage: Event[] = [
  { id: 'old-300', session_id: 'chat', run_id: 'run-2', seq: 300, type: 'tool_started', ts: '2026-07-08T00:00:00Z', tool_id: 'call-old', tool: { id: 'call-old', name: 'read_file' } },
  { id: 'sampled-805', session_id: 'chat', run_id: 'run-2', seq: 805, type: 'tool_started', ts: '2026-07-08T00:00:05Z', tool_id: 'call-open', tool: { id: 'call-open', name: 'run_command' } },
]
const merged = mergeTraceEventsPreservingCounts([sampledCarrier, ...liveDelta], loadedPage)
const afterLoad = summarizeTraceCounts(merged, merged, { includeCommentary: false })
assert(afterLoad.toolCount === 248 && afterLoad.thoughtCount === 77, `expected stable 248/77 after loading page, got ${afterLoad.toolCount}/${afterLoad.thoughtCount}`)

assert(
  toolTraceHeadline({ tool: { name: 'run_command', input: { CommandLine: 'pytest -q', toolSummary: 'Run tests' } } }) === 'pytest -q',
  'toolTraceHeadline prefers Antigravity CommandLine',
)
assert(
  toolTraceHeadline({ tool: { name: 'run_command', input: { toolSummary: 'Check cluster' } } }) === 'Check cluster',
  'toolTraceHeadline falls back to Antigravity toolSummary',
)
assert(toolTraceHeadline({ tool: { name: 'shell', input: { cmd: 'ls -la' } } }) === 'ls -la', 'toolTraceHeadline supports cmd')
assert(toolTraceHeadline(sampledCarrier) === 'pytest -q', 'AGY CommandLine surfaces as toolTraceHeadline')
assert(toolTraceHeadline(liveDelta[1]) === '/repo/a.ts', 'AGY Path surfaces as toolTraceHeadline')
assert(
  toolTraceHeadline({ tool: { name: 'write_file', title: 'File server/hub.py', input: { Content: 'pass' } } }) === 'File server/hub.py',
  'AGY tool.title surfaces when Path is omitted from input',
)

// boundedTraceText applies Markdown-safe folding to reasoning_text and reasoning_delta as well as reasoning_summary.
for (const reasoningType of ['reasoning_text', 'reasoning_delta'] as const) {
  const mathText = boundedTraceText(event(600, formula, reasoningType))
  assert(!mathText.includes('$'), `${reasoningType} truncation must not slice a math delimiter`)
  assert(mathText.includes('characters hidden'), `${reasoningType} truncation should report hidden characters`)
  const codeText = boundedTraceText(event(601, fenced, reasoningType))
  assert(!codeText.includes('```'), `${reasoningType} truncation must not slice a fenced code block`)
}

// normalizeTraceReasoningEvents: fast path, reasoning_done removal, redundant delta suppression, and orphan delta coalescing.
assert(
  normalizeTraceReasoningEvents(small) === small,
  'normalizeTraceReasoningEvents should return the same array reference when no delta/done events exist',
)

const withDurableSummary: Event[] = [
  { ...event(700, '**Plan**\n', 'reasoning_delta'), run_id: 'run-a', item_id: 'th-1', reasoning_after_seq: 699 },
  { ...event(701, 'Check `file.ts`.', 'reasoning_delta'), run_id: 'run-a', item_id: 'th-1', reasoning_after_seq: 699 },
  { ...event(702, '**Plan**\nCheck `file.ts`.', 'reasoning_summary'), run_id: 'run-a', item_id: 'th-1', phase: 'summary', reasoning_after_seq: 699 },
  { ...event(703, '', 'reasoning_done'), run_id: 'run-a', item_id: 'th-1', reasoning_after_seq: 699 },
]
const normalizedDurable = normalizeTraceReasoningEvents(withDurableSummary)
assert(
  normalizedDurable.length === 1 && normalizedDurable[0].id === 'trace-702' && normalizedDurable[0].type === 'reasoning_summary',
  `expected durable reasoning_summary to suppress deltas and drop reasoning_done, got ${JSON.stringify(normalizedDurable.map(e => [e.id, e.type]))}`,
)

const orphanDeltas: Event[] = [
  { ...event(710, '**Step 1**\n', 'reasoning_delta'), run_id: 'run-b', item_id: 'th-2', reasoning_after_seq: 709 },
  { ...event(711, '- Inspect `timeline.ts`', 'reasoning_delta'), run_id: 'run-b', item_id: 'th-2', reasoning_after_seq: 709 },
  { ...event(712, '', 'reasoning_done'), run_id: 'run-b', item_id: 'th-2' },
  { ...event(713, '   ', 'reasoning_delta'), run_id: 'run-b', item_id: 'th-empty' },
  { ...event(714, '', 'tool_started'), run_id: 'run-b', tool: { id: 't1', name: 'read_file' } },
  { ...event(715, 'No-id ', 'reasoning_delta'), run_id: 'run-b' },
  { ...event(716, 'thought A', 'reasoning_delta'), run_id: 'run-b' },
  { ...event(717, '', 'reasoning_done'), run_id: 'run-b' },
  { ...event(718, 'Thought B', 'reasoning_delta'), run_id: 'run-b' },
]
const normalizedOrphans = normalizeTraceReasoningEvents(orphanDeltas)
assert(normalizedOrphans.length === 4, `expected 4 normalized events (3 thoughts + 1 tool), got ${normalizedOrphans.length}`)
assert(
  normalizedOrphans[0].type === 'reasoning_summary'
  && normalizedOrphans[0].phase === 'summary'
  && normalizedOrphans[0].text === '**Step 1**\n- Inspect `timeline.ts`'
  && normalizedOrphans[0].reasoning_after_seq === 709,
  'orphan itemized deltas should coalesce into one reasoning_summary preserving Markdown and reasoning_after_seq',
)
assert(normalizedOrphans[1].type === 'tool_started', 'intervening tool stays in chronological place')
assert(
  normalizedOrphans[2].type === 'reasoning_summary' && normalizedOrphans[2].text === 'No-id thought A',
  'adjacent itemless deltas should coalesce',
)
assert(
  normalizedOrphans[3].type === 'reasoning_summary' && normalizedOrphans[3].text === 'Thought B',
  'reasoning_done should separate subsequent itemless deltas',
)
const orphanCounts = summarizeTraceCounts(orphanDeltas, orphanDeltas)
assert(
  orphanCounts.thoughtCount === 3 && orphanCounts.toolCount === 1,
  `expected 3 thoughts and 1 tool for orphan deltas, got ${orphanCounts.thoughtCount}/${orphanCounts.toolCount}`,
)

// Skeleton output_blob previews remain expandable and survive timeline-memory sanitization cleanly.
const blobSha = 'b'.repeat(64)
const blobItems = buildMobileTraceItems([
  { ...event(800, '', 'tool_started'), run_id: 'run-blob', tool_id: 'tb1', tool: { id: 'tb1', name: 'bash', input: { command: 'cat big.log' } } },
  {
    ...event(801, '', 'tool_finished'),
    run_id: 'run-blob',
    tool_id: 'tb1',
    tool: { id: 'tb1', name: 'bash' },
    exit_code: 0,
    output_blob: {
      sha256: blobSha,
      byte_size: 16_384,
      head_preview: 'first line',
      tail_preview: 'last line',
      mime_type: 'text/plain',
    },
  },
])
assert(blobItems.length === 1 && blobItems[0].kind === 'tool', 'blob tool events pair into one tool item')
assert(traceToolHasDetails(blobItems[0]), 'skeleton output_blob marks tool as having expandable details')
assert(traceToolOutputBlob(blobItems[0])?.sha256 === blobSha, 'traceToolOutputBlob returns valid blob ref')
const blobPreview = traceToolOutputText(blobItems[0])
assert(
  blobPreview.includes('first line') && blobPreview.includes('last line') && blobPreview.includes('omitted'),
  `expected head/omitted/tail preview, got ${JSON.stringify(blobPreview)}`,
)
assert(formatOutputBlobPreview({ sha256: blobSha, byte_size: 2048, head_preview: '', tail_preview: '' }).includes('2.0 KB'), 'empty preview falls back to byte size label')

const sanitizedBlobEv = sanitizeTimelineEvent({
  ...event(802, '', 'tool_finished'),
  output_blob: {
    sha256: blobSha.toUpperCase(),
    byte_size: 99_999,
    head_preview: 'H'.repeat(10_000),
    tail_preview: 'T'.repeat(10_000),
  },
})
assert(
  sanitizedBlobEv.output_blob?.sha256 === blobSha
  && sanitizedBlobEv.output_blob.head_preview.length <= 4_000
  && sanitizedBlobEv.output_blob.tail_preview.length <= 4_000,
  'sanitizeTimelineEvent normalizes sha256 and bounds preview sizes',
)
const badShaEv = sanitizeTimelineEvent({
  ...event(803, '', 'tool_finished'),
  output_blob: { sha256: 'not-hex', byte_size: 100, head_preview: 'a', tail_preview: 'b' },
})
assert(badShaEv.output_blob === undefined, 'sanitizeTimelineEvent drops invalid output_blob digest')

console.log('trace detail bounds passed')
