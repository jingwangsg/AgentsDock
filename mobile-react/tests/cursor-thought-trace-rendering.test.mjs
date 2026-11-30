import assert from 'node:assert/strict'
import { mkdir, unlink } from 'node:fs/promises'
import path from 'node:path'
import { after, test } from 'node:test'
import { pathToFileURL } from 'node:url'
import React from 'react'
import TestRenderer, { act } from 'react-test-renderer'
import { build } from 'esbuild'

globalThis.IS_REACT_ACT_ENVIRONMENT = true
const fixture = { page: [], state: {
  activeProfileId: 'profile', profileGeneration: 1, pins: [], snapshots: {}, selectedSessionId: 'chat',
  sessions: [{ id: 'chat', title: 'Cursor', backend: 'cursor' }],
  loadRunTrace: async () => ({ events: fixture.page, has_more: false, next_after: null }),
} }
globalThis.__cursorThoughtFixture = fixture
const mocks = {
  'react-native': `import { createElement } from 'react';
    export const View = 'View', ActivityIndicator = 'ActivityIndicator';
    export const Pressable = props => createElement('Pressable', props, typeof props.children === 'function' ? props.children({ pressed: false }) : props.children);
    export const StyleSheet = { create: value => value, absoluteFill: {}, hairlineWidth: 0.5, flatten: value => Array.isArray(value) ? Object.assign({}, ...value.flat(Infinity)) : value };
    export const useColorScheme = () => 'dark';
    export const AccessibilityInfo = { announceForAccessibility() {} };
    export const Alert = { alert() {} };`,
  '@shopify/flash-list': `import { useEffect, useState } from 'react'; export function useRecyclingState(initial, deps) { const [value, setValue] = useState(initial); useEffect(() => setValue(initial), deps); return [value, setValue]; }`,
  'lucide-react-native': `export const AlertTriangle='AlertTriangle', Bot='Bot', Check='Check', ChevronDown='ChevronDown', ChevronRight='ChevronRight', Clock3='Clock3', Code2='Code2', Copy='Copy', FileText='FileText', History='History', Pencil='Pencil', Pin='Pin', RotateCcw='RotateCcw', Siren='Siren', Sparkles='Sparkles', Square='Square', Wrench='Wrench', MessageSquareShare='MessageSquareShare', X='X';`,
  'react-native-svg': `export default 'Svg'; export const Defs='Defs', LinearGradient='LinearGradient', Rect='Rect', Stop='Stop';`,
  'expo-clipboard': `export async function setStringAsync() {}`,
  'expo-haptics': `export const NotificationFeedbackType = { Success: 'success', Error: 'error' }; export async function notificationAsync() {}`,
  '../store/useAppStore': `const fixture = globalThis.__cursorThoughtFixture; export const client = {}; export const useAppStore = selector => selector(fixture.state); useAppStore.getState = () => fixture.state;`,
  './AppText': `export const Text = 'Text';`,
  './MarkdownContent': `import { createElement } from 'react'; export const MarkdownContent = props => createElement('MarkdownContent', props);`,
  './MediaGrid': `import { createElement } from 'react'; export const MediaGrid = props => createElement('MediaGrid', props);`,
}
const outfile = path.resolve('build/tmp', `cursor-thought-tests-${process.pid}.mjs`)
await mkdir(path.dirname(outfile), { recursive: true })
await build({
  stdin: { contents: `export { TimelineRowView } from './src/components/TimelineRows'; export { projectTimeline } from './src/lib/timeline';`, resolveDir: process.cwd(), loader: 'ts' },
  outfile, bundle: true, format: 'esm', platform: 'node', packages: 'external', jsx: 'automatic', logLevel: 'silent',
  plugins: [{ name: 'cursor-thought-native-hosts', setup(context) {
    context.onResolve({ filter: /.*/ }, args => args.path === 'react' ? { path: args.path, external: true }
      : mocks[args.path] ? { path: args.path, namespace: 'thought-mock' } : undefined)
    context.onLoad({ filter: /.*/, namespace: 'thought-mock' }, args => ({ contents: mocks[args.path], loader: 'js' }))
  } }],
})
after(async () => { await unlink(outfile); delete globalThis.__cursorThoughtFixture })
const { TimelineRowView, projectTimeline } = await import(pathToFileURL(outfile).href)

const event = (seq, type, patch = {}) => ({ id: `event-${seq}`, seq, ts: `2026-11-29T09:00:0${seq}Z`, session_id: 'chat', type, run_id: 'run-live', ...patch })
// A server from before 2026-11-28 stored each Cursor thought as commentary without a backend.
const thought = (seq, text) => event(seq, 'reasoning_summary', { phase: 'commentary', text })
const tool = { id: 'tool-1', name: 'shell', input: { command: 'ls' } }
const running = [
  event(1, 'turn_started', { backend: 'cursor', prompt: 'Do the task' }),
  thought(2, '**Planning the work**\n\nInvented first thought.'),
  event(3, 'tool_started', { tool }),
  event(4, 'tool_finished', { tool, tool_id: tool.id, output: 'ok' }),
  thought(5, '**Checking the result**\n\nInvented second thought.'),
]
const hosts = (renderer, predicate) => renderer.root.findAll(node => typeof node.type === 'string' && predicate(node))
const texts = renderer => hosts(renderer, node => node.type === 'Text')
  .map(node => node.children.filter(child => typeof child === 'string').join('')).filter(Boolean)
const markdown = renderer => renderer.root.findAllByType('MarkdownContent').map(node => node.props.value)

test('a running Cursor turn on an older server shows its thoughts in the trace card, also after a loaded page', async () => {
  const rows = projectTimeline(running, [], 'cursor')
  assert.deepEqual(rows.map(row => row.kind), ['message', 'trace'], 'no thought is live progress text')
  const trace = rows[1]
  let renderer
  await act(async () => {
    renderer = TestRenderer.create(React.createElement(TimelineRowView, { row: trace, sessionId: 'chat', onReview() {}, fontScale: 1, layoutWidth: 320 }))
  })
  try {
    assert.deepEqual(markdown(renderer), [], 'the collapsed card lays out no thought')
    assert.ok(texts(renderer).includes('1 tool · 2 thinking summaries'), texts(renderer).join(' | '))
    assert.ok(texts(renderer).some(text => text.startsWith('Checking the result')), 'the card previews the latest thought')

    const [header] = hosts(renderer, node => node.type === 'Pressable' && String(node.props.accessibilityLabel).startsWith('Reasoning trace.'))
    await act(async () => header.props.onPress())
    assert.deepEqual(markdown(renderer), running.filter(value => value.type === 'reasoning_summary').map(value => value.text))

    // Tool calls inside the expanded trace are paired and collapsed by default,
    // showing only the tool type and status until explicitly tapped.
    const collapsedTexts = texts(renderer)
    assert.ok(collapsedTexts.includes('shell'), 'collapsed tool row shows tool type')
    assert.ok(collapsedTexts.includes('Success'), 'collapsed tool row shows compact status')
    assert.ok(!collapsedTexts.includes('$ ls'), 'collapsed tool row must hide tool input parameters')
    assert.ok(!collapsedTexts.includes('ok'), 'collapsed tool row must hide tool result content')
    const [toolToggle] = hosts(renderer, node => node.props.testID === 'trace-tool-tool:tool-1')
    assert.equal(toolToggle.props.accessibilityState?.expanded, false)
    await act(async () => toolToggle.props.onPress())
    const expandedToolTexts = texts(renderer)
    assert.ok(expandedToolTexts.includes('Input') && expandedToolTexts.includes('$ ls'), 'expanding tool row reveals input parameters')
    assert.ok(expandedToolTexts.includes('Result') && expandedToolTexts.includes('ok'), 'expanding tool row reveals tool result')
    await act(async () => toolToggle.props.onPress())
    assert.ok(!texts(renderer).includes('$ ls'), 'collapsing tool row hides parameters again')

    // The server's trace page holds the same events as it stored them, and one the timeline window did not have.
    fixture.page = [thought(0, '**Reading the request**\n\nInvented earlier thought.'), ...running.slice(1)]
    const [more] = hosts(renderer, node => node.props.testID === `trace-show-more-${trace.key}`)
    await act(async () => more.props.onPress())
    assert.deepEqual(markdown(renderer), [0, 2, 5].map(seq => fixture.page.find(value => value.seq === seq).text))
    assert.equal(texts(renderer).filter(text => text === 'Thinking summary').length, 3)
    assert.ok(!texts(renderer).includes('Agent update'))
  } finally { await act(async () => renderer.unmount()) }
})

test('a page loaded before the backend is known is read as thoughts once it is known', async () => {
  // A window cut before the turn's start, in a chat whose backend the app has not loaded yet.
  fixture.state.sessions = []
  fixture.page = running.slice(1)
  const trace = projectTimeline(running.slice(1), [], undefined).find(row => row.kind === 'trace')
  const element = () => React.createElement(TimelineRowView, { row: trace, sessionId: 'chat', onReview() {}, fontScale: 1, layoutWidth: 320 })
  let renderer
  await act(async () => { renderer = TestRenderer.create(element()) })
  try {
    const [header] = hosts(renderer, node => node.type === 'Pressable' && String(node.props.accessibilityLabel).startsWith('Reasoning trace.'))
    await act(async () => header.props.onPress())
    const [more] = hosts(renderer, node => node.props.testID === `trace-show-more-${trace.key}`)
    await act(async () => more.props.onPress())
    assert.deepEqual(markdown(renderer), [], 'read as commentary, the page is live text of the running turn and not in the card')

    fixture.state.sessions = [{ id: 'chat', title: 'Cursor', backend: 'cursor' }]
    await act(async () => renderer.update(element()))
    assert.deepEqual(markdown(renderer), [2, 5].map(seq => running.find(value => value.seq === seq).text))
    assert.equal(texts(renderer).filter(text => text === 'Thinking summary').length, 2)
  } finally {
    await act(async () => renderer.unmount())
    fixture.state.sessions = [{ id: 'chat', title: 'Cursor', backend: 'cursor' }]
  }
})
