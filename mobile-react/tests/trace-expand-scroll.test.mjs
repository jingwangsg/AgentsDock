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
  scrollToEndCalls: [],
  scrollToIndexCalls: [],
  resetScrollTracking() {
    fixture.scrollToEndCalls = []
    fixture.scrollToIndexCalls = []
  },
}
globalThis.__traceExpandFixture = fixture
globalThis.__traceExpandListeners = listeners

const mocks = {
  'react-native': `import { createElement } from 'react';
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

test('expanding a mid-timeline trace aligns its bottom (last item) via scrollToIndex viewPosition 1', async () => {
  const events = [
    ev(1, 'run-1', 'turn_started', { prompt: 'First task' }),
    ev(2, 'run-1', 'reasoning_summary', { text: 'Step 1' }),
    ev(3, 'run-1', 'tool_started', { tool: { id: 't1', name: 'read_file', input: { path: 'a.ts' } } }),
    ev(4, 'run-1', 'tool_finished', { tool_id: 't1', tool: { id: 't1', name: 'read_file' }, output: 'contents', exit_code: 0 }),
    ev(5, 'run-1', 'turn_finished', { result_text: 'Done 1' }),
  ]
  fixture.resetScrollTracking()
  fixture.setState({
    snapshots: {
      chat: {
        session: { id: 'chat', title: 'Cursor', backend: 'cursor', status: 'idle' },
        events,
        files: [],
        hasMore: false,
        latestSeq: 5,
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
    assert.deepEqual(fixture.scrollToIndexCalls, [{ index: 1, viewPosition: 1, viewOffset: 20, animated: false }])
    assert.equal(fixture.scrollToEndCalls.length, 0)

    // Collapsing the trace must not trigger auto-scroll.
    fixture.resetScrollTracking()
    await act(async () => traceHeader.props.onPress())
    await flush(200)
    assert.equal(fixture.scrollToIndexCalls.length, 0)
  } finally {
    await act(async () => renderer.unmount())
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
