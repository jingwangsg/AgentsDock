import assert from 'node:assert/strict'
import { mkdir, unlink } from 'node:fs/promises'
import path from 'node:path'
import { after, test } from 'node:test'
import { pathToFileURL } from 'node:url'
import React from 'react'
import TestRenderer, { act } from 'react-test-renderer'
import { build } from 'esbuild'

globalThis.IS_REACT_ACT_ENVIRONMENT = true
const originalRaf = globalThis.requestAnimationFrame
const originalCancelRaf = globalThis.cancelAnimationFrame
globalThis.requestAnimationFrame = callback => setTimeout(() => callback(Date.now()), 0)
globalThis.cancelAnimationFrame = id => clearTimeout(id)

const listeners = new Set()
const fixture = {
  state: {
    activeProfileId: 'profile',
    profileGeneration: 1,
    pins: [],
    snapshots: {},
    reasoningStreams: {},
    historyWindow: null,
    loadingSessionId: null,
    loadingOlder: {},
    syncSessionId: 'chat',
    syncStatus: 'live',
    syncError: null,
    fontScale: 1,
    subagentsBySession: {},
    subagentSnapshotMetaBySession: {},
    selectedSessionId: 'chat',
    sessions: [{ id: 'chat', title: 'Cursor', backend: 'cursor' }],
    loadRunTrace: async () => ({ events: [], has_more: false, next_after: null }),
    loadOlder: async () => 0,
    exitHistory() {},
    retryConnection: async () => {},
  },
  setState(patch) {
    fixture.state = { ...fixture.state, ...patch }
    for (const listener of listeners) listener()
  },
  flashListProps: null,
  platform: 'ios',
  scrollToTopCalls: [],
  scrollToEndCalls: [],
  scrollToIndexCalls: [],
  resetScrollTracking() {
    fixture.scrollToTopCalls = []
    fixture.scrollToEndCalls = []
    fixture.scrollToIndexCalls = []
  },
}
globalThis.__traceExpandFixture = fixture
globalThis.__traceExpandListeners = listeners

const mocks = {
  'react-native': `import { createElement } from 'react';
    export const Platform = { get OS() { return globalThis.__traceExpandFixture.platform; } };
    export const View = 'View', ActivityIndicator = 'ActivityIndicator';
    export const Pressable = props => createElement('Pressable', props, typeof props.children === 'function' ? props.children({ pressed: false }) : props.children);
    export const StyleSheet = { create: value => value, absoluteFill: {}, hairlineWidth: 0.5, flatten: value => Array.isArray(value) ? Object.assign({}, ...value.flat(Infinity)) : value };
    export const useColorScheme = () => 'dark';
    export const AccessibilityInfo = { announceForAccessibility() {} };
    export const Alert = { alert() {} };`,
  '@shopify/flash-list': `import { createElement, forwardRef, useEffect, useImperativeHandle, useState } from 'react';
    export function useRecyclingState(initial, deps) { const [value, setValue] = useState(initial); useEffect(() => setValue(initial), deps); return [value, setValue]; }
    export const FlashList = forwardRef((props, ref) => {
      const fixture = globalThis.__traceExpandFixture;
      fixture.flashListProps = props;
      useImperativeHandle(ref, () => ({
        scrollToTop(opts) { fixture.scrollToTopCalls.push(opts); },
        scrollToEnd(opts) { fixture.scrollToEndCalls.push(opts); },
        scrollToIndex(opts) { fixture.scrollToIndexCalls.push(opts); return Promise.resolve(); },
        recomputeViewableItems() {},
      }), []);
      const items = props.data || [];
      return createElement('FlashList', props, items.map((item, index) => createElement('FlashListItem', { key: props.keyExtractor ? props.keyExtractor(item, index) : String(index) }, props.renderItem({ item, index }))));
    });`,
  'lucide-react-native': `export const AlertTriangle='AlertTriangle', ArrowDown='ArrowDown', ArrowUp='ArrowUp', Bot='Bot', Check='Check', ChevronDown='ChevronDown', ChevronRight='ChevronRight', Clock3='Clock3', Code2='Code2', Copy='Copy', FileText='FileText', History='History', Pencil='Pencil', Pin='Pin', RefreshCw='RefreshCw', RotateCcw='RotateCcw', Siren='Siren', Sparkles='Sparkles', Square='Square', Wrench='Wrench', MessageSquareShare='MessageSquareShare', X='X';`,
  'react-native-svg': `export default 'Svg'; export const Defs='Defs', LinearGradient='LinearGradient', Rect='Rect', Stop='Stop';`,
  'expo-clipboard': `export async function setStringAsync() {}`,
  'expo-haptics': `export const NotificationFeedbackType = { Success: 'success', Error: 'error' }; export async function notificationAsync() {}`,
  '../store/useAppStore': `import { useSyncExternalStore } from 'react';
    const fixture = globalThis.__traceExpandFixture;
    const listeners = globalThis.__traceExpandListeners;
    export const client = {};
    export function noteUserScroll() {}
    export const useAppStore = selector => useSyncExternalStore(
      cb => { listeners.add(cb); return () => listeners.delete(cb); },
      () => selector(fixture.state),
    );
    useAppStore.getState = () => fixture.state;`,
  './AppText': `export const Text = 'Text';`,
  './MarkdownContent': `import { createElement } from 'react'; export const MarkdownContent = props => createElement('MarkdownContent', props);`,
  './MediaGrid': `import { createElement } from 'react'; export const MediaGrid = props => createElement('MediaGrid', props);`,
  './ui': `import { createElement } from 'react'; export const Loading = props => createElement('Loading', props); export const IconButton = props => createElement('Pressable', { accessibilityRole: 'button', accessibilityLabel: props.label, onPress: props.onPress }, props.children);`,
}

const outfile = path.resolve('build/tmp', `trace-expand-scroll-tests-${process.pid}.mjs`)
await mkdir(path.dirname(outfile), { recursive: true })
await build({
  stdin: {
    contents: `export { Timeline } from './src/components/Timeline';`,
    resolveDir: process.cwd(),
    loader: 'ts',
  },
  outfile,
  bundle: true,
  format: 'esm',
  platform: 'node',
  packages: 'external',
  jsx: 'automatic',
  logLevel: 'silent',
  plugins: [{
    name: 'trace-expand-mocks',
    setup(context) {
      context.onResolve({ filter: /.*/ }, args => args.path === 'react'
        ? { path: args.path, external: true }
        : mocks[args.path] ? { path: args.path, namespace: 'trace-expand-mock' } : undefined)
      context.onLoad({ filter: /.*/, namespace: 'trace-expand-mock' }, args => ({ contents: mocks[args.path], loader: 'js' }))
    },
  }],
})
after(async () => {
  await unlink(outfile)
  delete globalThis.__traceExpandFixture
  delete globalThis.__traceExpandListeners
  globalThis.requestAnimationFrame = originalRaf
  globalThis.cancelAnimationFrame = originalCancelRaf
})

const { Timeline } = await import(pathToFileURL(outfile).href)
const ev = (seq, runId, type, patch = {}) => ({
  id: `ev-${seq}`,
  seq,
  ts: `2026-11-30T09:00:0${seq}Z`,
  session_id: 'chat',
  run_id: runId,
  backend: 'cursor',
  type,
  ...patch,
})
const hosts = (renderer, pred) => renderer.root.findAll(node => typeof node.type === 'string' && pred(node))
const flush = async (ms = 40) => {
  await act(async () => {
    await new Promise(resolve => setTimeout(resolve, ms))
  })
}

test('a tool-only tail backfills once on live, without paging normal chats or detached search results', async () => {
  const requests = []
  const tail = {
    session: fixture.state.sessions[0],
    events: [ev(101, 'run-1', 'tool_finished', { tool_id: '1', tool: { name: 'glob' } })],
    files: [], hasMore: true, latestSeq: 101,
  }
  const loadOlder = fixture.state.loadOlder
  fixture.setState({
    syncStatus: 'syncing', snapshots: { chat: tail }, timelineVisit: 1,
    loadOlder: async id => { requests.push(id); return 0 },
  })
  const view = React.createElement(Timeline, {
    sessionId: 'chat', scrollRequest: 0, keyboardVisible: false, keyboardSettleRequest: 0, bottomInset: 0, onReview() {},
  })
  let renderer
  try {
    await act(async () => { renderer = TestRenderer.create(view) })
    assert.deepEqual(requests, [])
    await act(async () => fixture.setState({ syncStatus: 'live' }))
    assert.deepEqual(requests, ['chat'])
    await act(async () => fixture.setState({ loadingOlder: { chat: true } }))
    await act(async () => fixture.setState({ loadingOlder: {}, snapshots: { chat: { ...tail, latestSeq: 102 } } }))
    assert.deepEqual(requests, ['chat'], 'no automatic retry loop on empty or failed pages')
    await act(async () => fixture.setState({ timelineVisit: 3 }))
    assert.deepEqual(requests, ['chat', 'chat'], 'a batched A-B-A is a fresh visit even without a remount')
    requests.length = 0
    await act(async () => renderer.unmount())
    const normal = { ...tail, events: [ev(1, 'run-1', 'turn_started', { prompt: 'Question' }), ...tail.events] }
    fixture.setState({ snapshots: { chat: normal } })
    await act(async () => { renderer = TestRenderer.create(view) })
    await act(async () => renderer.unmount())
    fixture.resetScrollTracking() // The previous live visit can legitimately follow seq 102 before unmount.
    fixture.setState({
      snapshots: { chat: tail },
      historyWindow: { sessionId: 'chat', profileGeneration: 1, detached: true, snapshot: normal },
    })
    await act(async () => { renderer = TestRenderer.create(view) })
    await act(async () => fixture.flashListProps.onContentSizeChange(360, 1400))
    await flush()
    assert.deepEqual(requests, [])
    assert.deepEqual(fixture.scrollToEndCalls, [])
    await act(async () => fixture.setState({ historyWindow: null }))
    assert.deepEqual(requests, ['chat'], 'returning from search must not leave a tool-only live screen')
  } finally {
    await act(async () => renderer.unmount())
    fixture.setState({ historyWindow: null, loadOlder })
  }
})

test('a first conversation page lays out the rows above a cached trace even when the native offset is already at the end', async () => {
  const tail = {
    session: fixture.state.sessions[0],
    events: [ev(101, 'run-1', 'tool_finished', { tool_id: '1', tool: { name: 'glob' } })],
    files: [], hasMore: true, latestSeq: 101,
  }
  const page = {
    sessionId: 'chat', profileGeneration: 1,
    snapshot: { ...tail, events: [ev(1, 'run-1', 'turn_started', { prompt: 'Question' }), ...tail.events] },
  }
  const loadOlder = fixture.state.loadOlder
  let complete
  fixture.setState({ snapshots: { chat: tail }, historyWindow: null, loadOlder: () => new Promise(resolve => { complete = resolve }) })
  fixture.resetScrollTracking()
  let renderer
  try {
    await act(async () => { renderer = TestRenderer.create(React.createElement(Timeline, {
      sessionId: 'chat', scrollRequest: 0, keyboardVisible: false, keyboardSettleRequest: 0, bottomInset: 0, onReview() {},
    })) })
    const sparseList = renderer.root.findByType('FlashList')
    await act(async () => {
      fixture.setState({ historyWindow: page })
      complete(1)
    })
    const restoredList = renderer.root.findByType('FlashList')
    assert.ok(restoredList !== sparseList, 'reset the native one-row layout with the conversation already present')
    assert.equal(restoredList.props.data[0].role, 'user')
    await act(async () => fixture.setState({ historyWindow: { ...page } }))
    assert.ok(renderer.root.findByType('FlashList') === restoredList, 'subsequent prepends must preserve the reading position')
    await act(async () => fixture.setState({ timelineVisit: 4, historyWindow: null }))
    const reading = renderer.root.findByType('FlashList')
    await act(async () => {
      fixture.flashListProps.onScrollBeginDrag({ nativeEvent: { contentOffset: { y: 0 } } })
      fixture.setState({ historyWindow: page })
      complete(1)
    })
    assert.ok(renderer.root.findByType('FlashList') === reading, 'a late bootstrap must respect a drag in progress')
  } finally {
    await act(async () => renderer.unmount())
    fixture.setState({ historyWindow: null, loadOlder })
  }
})

test('Android attaches older rows beyond the live edge without replacing the native viewport', async () => {
  const tail = {
    session: fixture.state.sessions[0], files: [], hasMore: true, latestSeq: 101,
    events: [ev(101, 'run-1', 'tool_finished', { tool_id: '1', tool: { name: 'glob' } })],
  }
  const page = {
    sessionId: 'chat', profileGeneration: 1,
    snapshot: { ...tail, events: [ev(1, 'run-1', 'turn_started', { prompt: 'Question' }), ...tail.events] },
  }
  const scroll = y => ({ nativeEvent: {
    contentSize: { height: 2000 }, contentOffset: { y }, layoutMeasurement: { height: 700 },
  } })
  const loadOlder = fixture.state.loadOlder
  let reads = 0
  let complete
  fixture.platform = 'android'
  fixture.resetScrollTracking()
  fixture.setState({ snapshots: { chat: tail }, historyWindow: null, loadOlder: () => ++reads === 1
    ? new Promise(resolve => { complete = resolve }) : Promise.resolve(0) })
  let renderer
  try {
    await act(async () => { renderer = TestRenderer.create(React.createElement(Timeline, {
      sessionId: 'chat', scrollRequest: 0, keyboardVisible: false, keyboardSettleRequest: 0, bottomInset: 0, onReview() {},
    })) })
    const first = renderer.root.findByType('FlashList')
    assert.equal(first.props.inverted, true)
    assert.equal(first.props.maintainVisibleContentPosition.startRenderingFromBottom, false)
    await act(async () => fixture.setState({ historyWindow: page }))
    assert.deepEqual(fixture.flashListProps.data.map(row => row.kind), ['trace', 'message'])
    assert.equal(fixture.flashListProps.ListFooterComponent.props.accessibilityLabel, 'Load older messages')
    await act(async () => complete(1))
    assert.ok(first === renderer.root.findByType('FlashList'))
    await act(async () => fixture.flashListProps.onContentSizeChange(360, 2000))
    await flush()
    assert.deepEqual(fixture.scrollToTopCalls, [{ animated: false }])
    assert.deepEqual(fixture.scrollToEndCalls, [])
    await act(async () => {
      fixture.flashListProps.onScrollBeginDrag(scroll(0))
      fixture.flashListProps.onScroll(scroll(500))
      fixture.flashListProps.onScrollEndDrag()
    })
    await flush()
    assert.equal(reads, 1, 'leaving the live edge must not trigger paging')
    await act(async () => {
      fixture.flashListProps.onScrollBeginDrag(scroll(500))
      fixture.flashListProps.onScroll(scroll(1300))
      fixture.flashListProps.onScrollEndDrag()
    })
    await flush()
    assert.equal(reads, 2)
    assert.equal(fixture.scrollToTopCalls.length, 1, 'manual reading keeps its anchor')
    await act(async () => fixture.setState({ historyWindow: { ...page, detached: true, anchorSeq: 1, anchorEventId: 'ev-1' } }))
    assert.equal(fixture.flashListProps.inverted, false)
    assert.ok(first !== renderer.root.findByType('FlashList'), 'search must mount its own list before changing native anchoring')
    assert.notEqual(fixture.flashListProps.maintainVisibleContentPosition.disabled, true)
    assert.equal(fixture.flashListProps.data[0].role, 'user')
    assert.equal(fixture.flashListProps.initialScrollIndex, 0)
  } finally {
    await act(async () => renderer.unmount())
    fixture.platform = 'ios'
    fixture.setState({ historyWindow: null, loadOlder })
  }
})

test('Android keeps the reply at the live edge when completion moves the trace above it', async () => {
  const events = [
    ev(1, 'run-1', 'turn_started', { prompt: 'Question' }),
    ev(2, 'run-1', 'assistant_text', { text: 'Checking' }),
    ev(3, 'run-1', 'tool_finished', { tool_id: '1', tool: { name: 'glob' } }),
  ]
  const snapshot = { session: fixture.state.sessions[0], files: [], events, latestSeq: 3 }
  fixture.platform = 'android'
  fixture.setState({ snapshots: { chat: snapshot }, historyWindow: null })
  let renderer
  try {
    await act(async () => { renderer = TestRenderer.create(React.createElement(Timeline, {
      sessionId: 'chat', scrollRequest: 0, keyboardVisible: false, keyboardSettleRequest: 0, bottomInset: 0, onReview() {},
    })) })
    const trace = fixture.flashListProps.data[0]
    assert.equal(trace.kind, 'trace')
    const position = fixture.flashListProps.maintainVisibleContentPosition
    await act(async () => fixture.setState({ snapshots: { chat: {
      ...snapshot, events: [...events, ev(4, 'run-1', 'turn_finished', { result_text: 'Done' })], latestSeq: 4,
    } } }))
    assert.equal(fixture.flashListProps.data[0].role, 'assistant')
    assert.equal(fixture.flashListProps.data[1].key, trace.key)
    assert.equal(fixture.flashListProps.maintainVisibleContentPosition, position)
    assert.equal(position.disabled, true, 'anchoring the previous first key scrolls by the entire height of the new answer')
  } finally {
    await act(async () => renderer.unmount())
    fixture.platform = 'ios'
  }
})

test('Android keeps a paragraph in place while its reply grows, then shows the latest text in one step', async () => {
  const start = ev(1, 'run-1', 'turn_started', { prompt: 'Question' })
  const snapshot = count => ({
    session: fixture.state.sessions[0], files: [], hasMore: false, latestSeq: count + 1,
    events: [start, ...Array.from({ length: count }, (_, i) => ev(i + 2, 'run-1', 'assistant_text', { text: `Paragraph ${i}` }))],
  })
  const drag = y => act(async () => {
    const event = { nativeEvent: { contentSize: { height: 3000 }, contentOffset: { y }, layoutMeasurement: { height: 700 } } }
    fixture.flashListProps.onScrollBeginDrag(event)
    fixture.flashListProps.onScroll(event)
    fixture.flashListProps.onScrollEndDrag()
  })
  const reply = () => fixture.flashListProps.data.find(row => row.role === 'assistant')
  fixture.platform = 'android'
  fixture.setState({ snapshots: { chat: snapshot(8) }, historyWindow: null })
  let renderer
  try {
    await act(async () => { renderer = TestRenderer.create(React.createElement(Timeline, {
      sessionId: 'chat', scrollRequest: 0, keyboardVisible: false, keyboardSettleRequest: 0, bottomInset: 0, onReview() {},
    })) })
    const original = reply()
    assert.equal(original.events.length, 8)
    await drag(850)
    await act(async () => fixture.setState({ snapshots: { chat: snapshot(16) } }))
    assert.ok(reply() === original, 'growing the inverted cell moves its first paragraph even without a scroll command')
    await act(async () => hosts(renderer, node => node.props.accessibilityLabel === 'Scroll to latest message')[0].props.onPress())
    assert.equal(reply().events.at(-1).text, 'Paragraph 15')
    await drag(850)
    await act(async () => fixture.setState({ snapshots: { chat: snapshot(17) } }))
    await drag(0)
    assert.equal(reply().events.at(-1).text, 'Paragraph 16')
    await drag(850)
    await act(async () => fixture.setState({ snapshots: { chat: { ...snapshot(1), historyRevision: 1 } } }))
    assert.equal(reply().events.length, 1, 'a rewind invalidates the reading position')
    await act(async () => fixture.setState({ timelineVisit: 7, snapshots: { chat: snapshot(3) } }))
    assert.equal(reply().events.length, 3, 'reopening starts at the live edge')
  } finally {
    await act(async () => renderer.unmount())
    fixture.platform = 'ios'
  }
})

test('long replies start in full and keep the latest updates when manually collapsed', async () => {
  const start = ev(1, 'run-1', 'turn_started', { prompt: 'Question' })
  const old = 'Old progress. '.repeat(250) + 'Last section $x^2$.'
  const reports = [old, 'Previous check', 'Latest check $x^2$']
  const events = [start, ...reports.map((text, i) => ev(i + 2, 'run-1', 'assistant_text', { text }))]
  const snapshot = { session: fixture.state.sessions[0], files: [], hasMore: false, events, latestSeq: 4 }
  fixture.setState({ snapshots: { chat: { ...snapshot, events: events.slice(0, 2), latestSeq: 2 } }, historyWindow: null })
  fixture.platform = 'android'
  let renderer
  const answer = () => hosts(renderer, node => node.type === 'MarkdownContent' && node.props.value !== 'Question')[0].props.value
  const press = label => act(async () => hosts(renderer, node => node.props.accessibilityLabel === label)[0].props.onPress())
  try {
    await act(async () => { renderer = TestRenderer.create(React.createElement(Timeline, {
      sessionId: 'chat', scrollRequest: 0, keyboardVisible: false, keyboardSettleRequest: 0, bottomInset: 0, onReview() {},
    })) })
    assert.equal(answer(), old)
    await act(async () => fixture.setState({ snapshots: { chat: snapshot } }))
    assert.equal(answer(), reports.join('\n\n'))
    await press('Collapse message')
    assert.ok(answer().endsWith('Previous check\n\nLatest check $x^2$'))
    assert.ok(answer().length <= 3_203)
    await press('Show full message')
    assert.equal(answer(), reports.join('\n\n'))
    await press('Collapse message')
    await act(async () => fixture.setState({ snapshots: { chat: {
      ...snapshot, events: [...events, ev(5, 'run-1', 'turn_finished', { result_text: 'All done' })], latestSeq: 5,
    } } }))
    assert.ok(answer().endsWith('Latest check $x^2$\n\nAll done'))
    await act(async () => fixture.setState({ snapshots: { chat: {
      ...snapshot, events: [...events, ev(5, 'run-1', 'assistant_text', { text: `New analysis ${'x'.repeat(3180)} $${'y'.repeat(50)}$` })], latestSeq: 5,
    } } }))
    assert.ok(answer().includes('New analysis') && !answer().includes('$'), 'a large newest update folds before a formula')
  } finally {
    await act(async () => renderer.unmount())
    fixture.platform = 'ios'
  }
})

test('measured rows and viewport follow once per frame, only while reading the live edge', async () => {
  const events = [ev(1, 'run-1', 'turn_started', { prompt: 'Question' })]
  const snapshot = { session: fixture.state.sessions[0], events, files: [], hasMore: false, latestSeq: 1 }
  fixture.setState({ snapshots: { chat: snapshot } })
  fixture.resetScrollTracking()
  const view = scrollRequest => React.createElement(Timeline, {
    sessionId: 'chat', scrollRequest, keyboardVisible: false, keyboardSettleRequest: 0, bottomInset: 0, onReview() {},
  })
  const scrollEvent = y => ({ nativeEvent: {
    contentSize: { height: 2000 }, contentOffset: { y }, layoutMeasurement: { height: 700 },
  } })
  let renderer
  await act(async () => { renderer = TestRenderer.create(view(0)) })
  try {
    const resize = height => renderer.root.findByType('View').props.onLayout({ nativeEvent: { layout: { width: 360, height } } })
    await act(async () => {
      fixture.flashListProps.onContentSizeChange(360, 1740)
      fixture.flashListProps.onScroll(scrollEvent(900))
      fixture.flashListProps.onContentSizeChange(360, 2000)
      resize(700)
    })
    await flush()
    assert.deepEqual(fixture.scrollToEndCalls, [{ animated: false }])
    fixture.resetScrollTracking()
    await act(async () => resize(420))
    await flush()
    assert.deepEqual(fixture.scrollToEndCalls, [{ animated: false }], 'keyboard or composer resized without a new event')
    await act(async () => renderer.update(view(1)))
    await flush()
    fixture.resetScrollTracking()
    await act(async () => {
      fixture.flashListProps.onContentSizeChange(360, 2040)
      fixture.flashListProps.onScrollBeginDrag(scrollEvent(1300))
      fixture.flashListProps.onScroll(scrollEvent(600))
      fixture.flashListProps.onScrollEndDrag()
    })
    await flush()
    await act(async () => {
      resize(700)
      fixture.flashListProps.onContentSizeChange(360, 2200)
      fixture.setState({ snapshots: { chat: {
        ...snapshot, events: [...events, ev(2, 'run-1', 'turn_finished', { result_text: 'Answer' })], latestSeq: 2,
      } } })
    })
    await flush()
    assert.deepEqual(fixture.scrollToEndCalls, [], 'a previous send must not animate the reader back on every new row')
    await act(async () => {
      fixture.flashListProps.onScrollBeginDrag(scrollEvent(600))
      fixture.flashListProps.onScroll(scrollEvent(1300))
      fixture.flashListProps.onScrollEndDrag()
    })
    await flush()
    fixture.resetScrollTracking()
    await act(async () => fixture.flashListProps.onContentSizeChange(360, 2450))
    await flush()
    assert.deepEqual(fixture.scrollToEndCalls, [{ animated: false }])
  } finally {
    await act(async () => renderer.unmount())
  }
})

for (const platform of ['ios', 'android']) test(`${platform}: expanding a mid-timeline trace aligns its visual bottom`, async () => {
  const events = [
    ev(1, 'run-1', 'turn_started', { prompt: 'First task' }),
    ev(2, 'run-1', 'reasoning_summary', { text: 'Step 1' }),
    ev(3, 'run-1', 'tool_started', { tool: { id: 't1', name: 'read_file', input: { path: 'a.ts' } } }),
    ev(4, 'run-1', 'tool_finished', { tool_id: 't1', tool: { id: 't1', name: 'read_file' }, output: 'contents', exit_code: 0 }),
    ev(5, 'run-1', 'turn_finished', { result_text: 'Done 1' }),
    ev(6, 'run-2', 'turn_started', { prompt: 'Second task' }),
    ev(7, 'run-2', 'turn_finished', { result_text: 'Done 2' }),
  ]
  fixture.platform = platform
  fixture.resetScrollTracking()
  fixture.setState({
    snapshots: {
      chat: {
        session: { id: 'chat', title: 'Cursor', backend: 'cursor', status: 'idle' },
        events,
        files: [],
        hasMore: false,
        latestSeq: 7,
      },
    },
  })

  let renderer
  await act(async () => {
    renderer = TestRenderer.create(React.createElement(Timeline, {
      sessionId: 'chat',
      scrollRequest: 0,
      keyboardVisible: false,
      keyboardSettleRequest: 0,
      bottomInset: 0,
      onReview() {},
    }))
  })
  try {
    const [traceHeader] = hosts(renderer, node => node.type === 'Pressable' && String(node.props.accessibilityLabel).startsWith('Reasoning trace.'))
    await act(async () => traceHeader.props.onPress())
    await flush(50)
    assert.deepEqual(fixture.scrollToIndexCalls, [platform === 'android'
      ? { index: 3, viewPosition: 0, viewOffset: -20, animated: false }
      : { index: 1, viewPosition: 1, viewOffset: 20, animated: false }])
    assert.equal(fixture.scrollToEndCalls.length, 0)

    // Collapsing the trace must not trigger auto-scroll.
    fixture.resetScrollTracking()
    await act(async () => traceHeader.props.onPress())
    await flush(200)
    assert.equal(fixture.scrollToIndexCalls.length, 0)
  } finally {
    await act(async () => renderer.unmount())
    fixture.platform = 'ios'
  }
})

test('expanding the last trace row scrolls to end and user drag cancels the delayed settle pass', async () => {
  const events = [
    ev(1, 'run-1', 'turn_started', { prompt: 'Work' }),
    ev(2, 'run-1', 'reasoning_summary', { text: 'Working through details' }),
  ]
  fixture.resetScrollTracking()
  fixture.setState({
    snapshots: {
      chat: {
        session: { id: 'chat', title: 'Cursor', backend: 'cursor', status: 'running' },
        events,
        files: [],
        hasMore: false,
        latestSeq: 2,
      },
    },
  })

  let renderer
  await act(async () => {
    renderer = TestRenderer.create(React.createElement(Timeline, {
      sessionId: 'chat',
      scrollRequest: 0,
      keyboardVisible: false,
      keyboardSettleRequest: 0,
      bottomInset: 0,
      onReview() {},
    }))
  })
  try {
    const [traceHeader] = hosts(renderer, node => node.type === 'Pressable' && String(node.props.accessibilityLabel).startsWith('Reasoning trace.'))
    await act(async () => traceHeader.props.onPress())
    await flush(50)
    assert.deepEqual(fixture.scrollToEndCalls, [{ animated: false }])

    // Immediately simulate user dragging before the 150ms settle pass fires.
    fixture.resetScrollTracking()
    await act(async () => {
      fixture.flashListProps.onScrollBeginDrag({ nativeEvent: { contentOffset: { y: 120 } } })
    })
    await flush(200)
    assert.equal(fixture.scrollToEndCalls.length, 0, 'user drag must cancel pending settle auto-scroll')
  } finally {
    await act(async () => renderer.unmount())
  }
})
