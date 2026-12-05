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
  reasoningTraceHeadline,
  reasoningTracePreview,
  selectTraceDetailRenderEvents,
  toolTraceHeadline,
  traceToolHasDetails,
  traceToolInputText,
  traceToolName,
  traceToolOutputText,
  traceToolStatus,
} from './trace-detail'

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

assert(
  toolTraceHeadline({ tool: { name: 'run_command', input: { CommandLine: 'pytest -q', toolSummary: 'Run tests' } } }) === 'pytest -q',
  'toolTraceHeadline prefers Antigravity CommandLine',
)
assert(
  toolTraceHeadline({ tool: { name: 'run_command', input: { toolSummary: 'Check cluster' } } }) === 'Check cluster',
  'toolTraceHeadline falls back to Antigravity toolSummary',
)
assert(
  toolTraceHeadline({ tool: { name: 'edit_file', title: 'File server/agent_server.py', input: { Path: 'server/agent_server.py' } } }) === 'File server/agent_server.py',
  'toolTraceHeadline falls back to tool.title before tool.name',
)

console.log('trace detail bounds passed')
