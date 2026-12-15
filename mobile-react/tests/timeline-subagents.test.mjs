import assert from 'node:assert/strict'
import { mkdir, unlink } from 'node:fs/promises'
import path from 'node:path'
import { after, test } from 'node:test'
import { pathToFileURL } from 'node:url'
import React from 'react'
import TestRenderer, { act } from 'react-test-renderer'
import { build } from 'esbuild'

globalThis.IS_REACT_ACT_ENVIRONMENT = true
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
  scrollToEndCalls: [],
}
globalThis.__timelineSubagentsFixture = fixture
globalThis.__timelineSubagentsListeners = listeners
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
      const fixture = globalThis.__timelineSubagentsFixture;
      fixture.flashListProps = props;
      useImperativeHandle(ref, () => ({
        scrollToEnd(opts) { fixture.scrollToEndCalls.push(opts); },
        scrollToIndex() {},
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
    const fixture = globalThis.__timelineSubagentsFixture;
    const listeners = globalThis.__timelineSubagentsListeners;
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
const outfile = path.resolve('build/tmp', `timeline-subagents-tests-${process.pid}.mjs`)
await mkdir(path.dirname(outfile), { recursive: true })
await build({
  stdin: {
    contents: `export { Timeline } from './src/components/Timeline'; export { TimelineRowView } from './src/components/TimelineRows'; export { projectTimeline } from './src/lib/timeline'; export { subagentSnapshotMeta } from './src/lib/run-subagents';`,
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
    name: 'timeline-subagents-native-hosts',
    setup(context) {
      context.onResolve({ filter: /.*/ }, args => args.path === 'react'
        ? { path: args.path, external: true }
        : mocks[args.path] ? { path: args.path, namespace: 'timeline-subagents-mock' } : undefined)
      context.onLoad({ filter: /.*/, namespace: 'timeline-subagents-mock' }, args => ({
        contents: mocks[args.path],
        loader: 'js',
      }))
    },
  }],
})
after(async () => {
  await unlink(outfile)
  delete globalThis.__timelineSubagentsFixture
  delete globalThis.__timelineSubagentsListeners
})
const { Timeline, TimelineRowView, projectTimeline, subagentSnapshotMeta } = await import(pathToFileURL(outfile).href)

const ev = (seq, run_id, type, extra = {}) => ({
  id: `ev-${seq}`,
  seq,
  ts: `2026-11-29T10:00:${String(seq).padStart(2, '0')}Z`,
  session_id: 'chat',
  run_id,
  type,
  ...extra,
})

const buttons = renderer => renderer.root
  .findAll(node => typeof node.type === 'string' && node.props.accessibilityRole === 'button')
  .map(node => String(node.props.accessibilityLabel ?? ''))

for (const kind of ['progress', 'trace']) {
  test(`file links in Codex commentary keep their chat in the ${kind} row`, async () => {
    const text = '[Report](../../tmp/report.html) and [Results](../../tmp/results.csv)'
    const events = [
      ev(1, 'run', 'turn_started', { backend: 'codex' }),
      ev(2, 'run', 'reasoning_summary', { phase: 'commentary', text }),
    ]
    if (kind === 'trace') events.push(ev(3, 'run', 'turn_finished'))
    const row = projectTimeline(events, [], 'codex').find(item => item.kind === kind)
    assert.ok(row)
    let renderer
    await act(async () => {
      renderer = TestRenderer.create(React.createElement(TimelineRowView, {
        row, sessionId: 'chat', fontScale: 1, layoutWidth: 420, onReview() {},
      }))
    })
    try {
      if (kind === 'trace') {
        const label = buttons(renderer).find(value => value.startsWith('Reasoning trace.'))
        await act(async () => renderer.root.findByProps({ accessibilityLabel: label }).props.onPress())
      }
      const markdown = renderer.root.findByType('MarkdownContent')
      assert.equal(markdown.props.value, text)
      assert.equal(markdown.props.sourceSessionId, 'chat')
    } finally {
      await act(async () => renderer.unmount())
    }
  })
}

test('an interrupted Cursor turn keeps its stopped subagents visible on its timeline trace once Send now starts the next turn', async () => {
  const events = [
    ev(1, 'run-1', 'turn_started', { backend: 'cursor', prompt: 'Launch two workers' }),
    ev(2, 'run-1', 'tool_started', { tool: { id: 'call-a', name: 'task', input: { description: 'Worker Alpha' } } }),
    ev(3, 'run-1', 'tool_started', { tool: { id: 'call-b', name: 'task', input: { description: 'Worker Beta' } } }),
    ev(4, 'run-1', 'tool_finished', {
      tool_id: 'call-a',
      tool: { id: 'call-a', name: 'task', input: { description: 'Worker Alpha' } },
      output: 'Cursor tool stopped before completion.',
      exit_code: 1,
    }),
    ev(5, 'run-1', 'tool_finished', {
      tool_id: 'call-b',
      tool: { id: 'call-b', name: 'task', input: { description: 'Worker Beta' } },
      output: 'Cursor tool stopped before completion.',
      exit_code: 1,
    }),
    ev(6, 'run-1', 'turn_finished', { backend: 'cursor', stopped: true, exit_code: 143 }),
    ev(7, 'run-2', 'turn_started', {
      backend: 'cursor',
      prompt: 'Also check README.',
      steer_interrupted_run_id: 'run-1',
    }),
    ev(8, 'run-2', 'tool_started', { tool: { id: 'call-a2', name: 'task', input: { description: 'Worker Alpha', resume: 'agent-a' } } }),
  ]
  fixture.setState({
    sessions: [{ id: 'chat', title: 'Cursor', backend: 'cursor' }],
    snapshots: { chat: { session: { id: 'chat', backend: 'cursor' }, events } },
    subagentsBySession: {
      chat: {
        'call-a': ev(4, 'run-1', 'subagent_state', {
          id: 'subagent:chat:run-1:call-a',
          backend: 'cursor',
          subagent_id: 'call-a',
          subagent_tool_id: 'call-a',
          subagent_name: 'Worker Alpha',
          subagent_kind: 'generalPurpose',
          subagent_status: 'stopped',
          subagent_provider_ref: 'agent-a',
          subagent_started_at: '2026-11-29T10:00:02Z',
          subagent_activity: 'Parent turn stopped',
        }),
        'call-b': ev(5, 'run-1', 'subagent_state', {
          id: 'subagent:chat:run-1:call-b',
          backend: 'cursor',
          subagent_id: 'call-b',
          subagent_tool_id: 'call-b',
          subagent_name: 'Worker Beta',
          subagent_kind: 'generalPurpose',
          subagent_status: 'stopped',
          subagent_provider_ref: 'agent-b',
          subagent_started_at: '2026-11-29T10:00:03Z',
          subagent_activity: 'Parent turn stopped',
        }),
      },
    },
    subagentSnapshotMetaBySession: { chat: { complete: true, truncatedFloorSeq: null } },
  })

  const rows = projectTimeline(events, [], 'cursor')
  const turn1Trace = rows.find(row => row.kind === 'trace' && row.runId === 'run-1')
  const turn2Trace = rows.find(row => row.kind === 'trace' && row.runId === 'run-2')
  assert.ok(turn1Trace, 'Turn 1 has a trace row')
  assert.ok(turn2Trace, 'Turn 2 has a trace row')

  let renderer
  await act(async () => {
    renderer = TestRenderer.create(React.createElement(TimelineRowView, {
      row: turn1Trace,
      sessionId: 'chat',
      onReview() {},
      fontScale: 1,
      layoutWidth: 360,
    }))
  })
  try {
    assert.ok(buttons(renderer).includes('2 subagents · 2 stopped'), `Turn 1 trace renders folded stopped subagents: ${buttons(renderer).join(' | ')}`)
    const summaryBtn = renderer.root.findByProps({ accessibilityLabel: '2 subagents · 2 stopped' })
    await act(async () => summaryBtn.props.onPress())
    const expandedLabels = buttons(renderer)
    assert.ok(expandedLabels.some(label => label.startsWith('Worker Alpha, stopped, Resumed · starting,')))
    assert.ok(expandedLabels.some(label => label.startsWith('Worker Beta, stopped, ')))
  } finally {
    await act(async () => renderer.unmount())
  }

  // Latest turn (run-2) must NOT duplicate RunActivityBar's SubagentRows inside TraceRowView.
  await act(async () => {
    renderer = TestRenderer.create(React.createElement(TimelineRowView, {
      row: turn2Trace,
      sessionId: 'chat',
      onReview() {},
      fontScale: 1,
      layoutWidth: 360,
    }))
  })
  try {
    assert.ok(!buttons(renderer).some(label => label.includes('subagent')), `Latest turn trace must not duplicate RunActivityBar: ${buttons(renderer).join(' | ')}`)
  } finally {
    await act(async () => renderer.unmount())
  }
})

test('M1: a Claude turn split by turn_steered renders only each slice\'s own subagents', async () => {
  const events = [
    ev(1, 'run-1', 'turn_started', { backend: 'claude', prompt: 'Review server' }),
    ev(2, 'run-1', 'tool_started', { backend: 'claude', tool: { id: 'tool-srv', name: 'Agent', input: { description: 'Review server' } } }),
    ev(3, 'run-1', 'tool_finished', { backend: 'claude', tool_id: 'tool-srv', output: 'ok', exit_code: 0 }),
    ev(4, 'run-1', 'assistant_text', { backend: 'claude', text: 'Server reviewed.' }),
    ev(5, 'run-1', 'turn_steered', { backend: 'claude', prompt: 'Now review phone', native_steer: true, provider_user_authored: true }),
    ev(6, 'run-1', 'tool_started', { backend: 'claude', tool: { id: 'tool-phone', name: 'Agent', input: { description: 'Review phone' } } }),
    ev(7, 'run-1', 'tool_finished', { backend: 'claude', tool_id: 'tool-phone', output: 'ok', exit_code: 0 }),
    ev(8, 'run-1', 'assistant_text', { backend: 'claude', text: 'Phone reviewed.' }),
    ev(9, 'run-1', 'turn_finished', { backend: 'claude', exit_code: 0 }),
    ev(10, 'run-2', 'turn_started', { backend: 'claude', prompt: 'Thanks' }),
  ]
  fixture.setState({
    sessions: [{ id: 'chat', title: 'Claude', backend: 'claude' }],
    snapshots: { chat: { session: { id: 'chat', backend: 'claude' }, events } },
    subagentsBySession: {
      chat: {
        'task-srv': ev(3, 'run-1', 'subagent_state', {
          id: 'subagent:chat:run-1:task-srv',
          backend: 'claude',
          subagent_id: 'task-srv',
          subagent_tool_id: 'tool-srv',
          subagent_name: 'Review server',
          subagent_kind: 'agent',
          subagent_status: 'completed',
          subagent_started_at: '2026-11-29T10:00:02Z',
        }),
        'task-phone': ev(7, 'run-1', 'subagent_state', {
          id: 'subagent:chat:run-1:task-phone',
          backend: 'claude',
          subagent_id: 'task-phone',
          subagent_tool_id: 'tool-phone',
          subagent_name: 'Review phone',
          subagent_kind: 'agent',
          subagent_status: 'completed',
          subagent_started_at: '2026-11-29T10:00:06Z',
        }),
      },
    },
    subagentSnapshotMetaBySession: { chat: { complete: true, truncatedFloorSeq: null } },
  })

  const slices = projectTimeline(events, [], 'claude').filter(row => row.kind === 'trace' && row.runId === 'run-1')
  assert.equal(slices.length, 2)

  for (const [index, expectedName] of ['Review server', 'Review phone'].entries()) {
    let renderer
    await act(async () => {
      renderer = TestRenderer.create(React.createElement(TimelineRowView, {
        row: slices[index],
        sessionId: 'chat',
        onReview() {},
        fontScale: 1,
        layoutWidth: 360,
      }))
    })
    try {
      assert.ok(buttons(renderer).includes('1 subagent · 1 completed'), `slice ${index + 1} shows 1 subagent, not 2`)
      await act(async () => renderer.root.findByProps({ accessibilityLabel: '1 subagent · 1 completed' }).props.onPress())
      const expanded = buttons(renderer)
      assert.ok(expanded.some(label => label.startsWith(`${expectedName}, completed, `)), `slice ${index + 1} shows ${expectedName}`)
      const otherName = expectedName === 'Review server' ? 'Review phone' : 'Review server'
      assert.ok(!expanded.some(label => label.startsWith(`${otherName}, `)), `slice ${index + 1} omits ${otherName}`)
    } finally {
      await act(async () => renderer.unmount())
    }
  }
})

test('R3: appending live events to run-2 triggers zero re-renders on mounted earlier TraceRowView', async () => {
  const baseEvents = [
    ev(1, 'run-1', 'turn_started', { backend: 'cursor', prompt: 'First' }),
    ev(2, 'run-1', 'tool_started', { tool: { id: 'call-a', name: 'task', input: { description: 'Worker Alpha' } } }),
    ev(3, 'run-1', 'tool_finished', { tool_id: 'call-a', tool: { id: 'call-a', name: 'task', input: { description: 'Worker Alpha' } }, output: '{}', exit_code: 0 }),
    ev(4, 'run-1', 'turn_finished', { backend: 'cursor', exit_code: 0 }),
    ev(5, 'run-2', 'turn_started', { backend: 'cursor', prompt: 'Second' }),
  ]
  fixture.setState({
    sessions: [{ id: 'chat', title: 'Cursor', backend: 'cursor' }],
    snapshots: { chat: { session: { id: 'chat', backend: 'cursor' }, events: baseEvents } },
    subagentsBySession: {
      chat: {
        'call-a': ev(3, 'run-1', 'subagent_state', {
          id: 'subagent:chat:run-1:call-a',
          backend: 'cursor',
          subagent_id: 'call-a',
          subagent_tool_id: 'call-a',
          subagent_name: 'Worker Alpha',
          subagent_kind: 'generalPurpose',
          subagent_status: 'completed',
          subagent_started_at: '2026-11-29T10:00:02Z',
        }),
      },
    },
    subagentSnapshotMetaBySession: { chat: { complete: true, truncatedFloorSeq: null } },
  })
  const turn1Trace = projectTimeline(baseEvents, [], 'cursor').find(row => row.kind === 'trace' && row.runId === 'run-1')
  let commits = 0
  let renderer
  await act(async () => {
    renderer = TestRenderer.create(React.createElement(
      React.Profiler,
      { id: 'trace-run-1', onRender() { commits += 1 } },
      React.createElement(TimelineRowView, {
        row: turn1Trace,
        sessionId: 'chat',
        onReview() {},
        fontScale: 1,
        layoutWidth: 360,
      }),
    ))
  })
  try {
    assert.equal(commits, 1)
    await act(async () => {
      fixture.setState({
        snapshots: {
          chat: {
            session: { id: 'chat', backend: 'cursor' },
            events: [...baseEvents, ev(6, 'run-2', 'assistant_text', { backend: 'cursor', text: 'Streaming...' })],
          },
        },
      })
    })
    assert.equal(commits, 1, 'earlier finished TraceRowView must not re-render when live events append to run-2')
  } finally {
    await act(async () => renderer.unmount())
  }
})

test('R7 & R8: TraceRowView hides active earlier-turn children and incomplete truncated-snapshot turns', async () => {
  const events = [
    ev(1, 'run-1', 'turn_started', { backend: 'claude', prompt: 'Start bg' }),
    ev(2, 'run-1', 'tool_started', { backend: 'claude', tool: { id: 'bg-1', name: 'Agent', input: { description: 'Watch build', run_in_background: true } } }),
    ev(3, 'run-1', 'tool_finished', { backend: 'claude', tool_id: 'bg-1', output: 'Async agent launched' }),
    ev(4, 'run-1', 'turn_finished', { backend: 'claude', exit_code: 0 }),
    ev(5, 'run-2', 'turn_started', { backend: 'claude', prompt: 'Next' }),
  ]
  const runningState = ev(3, 'run-1', 'subagent_state', {
    id: 'subagent:chat:run-1:task-bg',
    backend: 'claude',
    subagent_id: 'task-bg',
    subagent_tool_id: 'bg-1',
    subagent_name: 'Watch build',
    subagent_kind: 'agent',
    subagent_status: 'running',
    subagent_started_at: '2026-11-29T10:00:02Z',
  })
  fixture.setState({
    sessions: [{ id: 'chat', title: 'Claude', backend: 'claude' }],
    snapshots: { chat: { session: { id: 'chat', backend: 'claude' }, events } },
    subagentsBySession: { chat: { 'task-bg': runningState } },
    subagentSnapshotMetaBySession: { chat: { complete: true, truncatedFloorSeq: null } },
  })
  const turn1Trace = projectTimeline(events, [], 'claude').find(row => row.kind === 'trace' && row.runId === 'run-1')
  let renderer
  await act(async () => {
    renderer = TestRenderer.create(React.createElement(TimelineRowView, {
      row: turn1Trace,
      sessionId: 'chat',
      onReview() {},
      fontScale: 1,
      layoutWidth: 360,
    }))
  })
  try {
    assert.ok(!buttons(renderer).some(label => label.includes('subagent')), 'R7: active child is owned by RunActivityBar, not TraceRowView')
    const doneState = { ...runningState, seq: 6, subagent_status: 'completed' }
    // R8: if snapshot is truncated with floor >= turn_started seq (6 >= 1), still hide partial count!
    await act(async () => {
      fixture.setState({
        subagentsBySession: { chat: { 'task-bg': doneState } },
        subagentSnapshotMetaBySession: { chat: subagentSnapshotMeta({ count: 70, subagents: [doneState] }) },
      })
    })
    assert.ok(!buttons(renderer).some(label => label.includes('subagent')), 'R8: truncated snapshot straddling run-1 must not show a partial count')
    // Once snapshot is complete, the finished child appears inline on Turn 1.
    await act(async () => {
      fixture.setState({
        subagentSnapshotMetaBySession: { chat: subagentSnapshotMeta({ count: 1, subagents: [doneState] }) },
      })
    })
    assert.ok(buttons(renderer).includes('1 subagent · 1 completed'))
  } finally {
    await act(async () => renderer.unmount())
  }
})

test('Timeline re-anchors to bottom on first /subagents hydration unless user scrolled away or detached', async () => {
  const frames = []
  let nextFrame = 1
  const origRAF = globalThis.requestAnimationFrame
  const origCAF = globalThis.cancelAnimationFrame
  globalThis.requestAnimationFrame = cb => {
    const id = nextFrame++
    frames.push({ id, cb, cancelled: false })
    return id
  }
  globalThis.cancelAnimationFrame = id => {
    const entry = frames.find(f => f.id === id)
    if (entry) entry.cancelled = true
  }
  const flushFrames = async () => {
    while (frames.length) {
      const batch = frames.splice(0, frames.length)
      for (const entry of batch) {
        if (!entry.cancelled) {
          await act(async () => { entry.cb(Date.now()) })
        }
      }
    }
  }
  const scrollEvent = distanceFromBottom => ({
    nativeEvent: {
      contentOffset: { y: 1000 - distanceFromBottom },
      contentSize: { height: 1500 },
      layoutMeasurement: { height: 500 },
    },
  })

  const events = [
    ev(1, 'run-1', 'turn_started', { backend: 'claude', prompt: 'Turn 1' }),
    ev(2, 'run-1', 'tool_started', { backend: 'claude', tool: { id: 'a-1', name: 'Agent', input: { description: 'Worker 1' } } }),
    ev(3, 'run-1', 'tool_finished', { backend: 'claude', tool_id: 'a-1', output: 'done' }),
    ev(4, 'run-1', 'assistant_message', { backend: 'claude', text: 'Done 1' }),
    ev(5, 'run-1', 'turn_finished', { backend: 'claude', exit_code: 0 }),
    ev(6, 'run-2', 'turn_started', { backend: 'claude', prompt: 'Turn 2' }),
    ev(7, 'run-2', 'assistant_message', { backend: 'claude', text: 'Done 2' }),
    ev(8, 'run-2', 'turn_finished', { backend: 'claude', exit_code: 0 }),
  ]
  const doneWorker = ev(3, 'run-1', 'subagent_state', {
    id: 'subagent:chat-hyd:run-1:a-1',
    session_id: 'chat-hyd',
    backend: 'claude',
    subagent_id: 'a-1',
    subagent_tool_id: 'a-1',
    subagent_name: 'Worker 1',
    subagent_kind: 'agent',
    subagent_status: 'completed',
  })

  try {
    // 1. Cached open: /subagents hydrates asynchronously after mount -> re-anchors even if a passive
    // resize onScroll shifts distanceFromBottom >= 120 during the two-frame layout settle.
    fixture.scrollToEndCalls = []
    fixture.setState({
      selectedSessionId: 'chat-hyd',
      sessions: [{ id: 'chat-hyd', title: 'Hydration', backend: 'claude' }],
      snapshots: { 'chat-hyd': { session: { id: 'chat-hyd', backend: 'claude' }, events, files: [], latestSeq: 8, hasMore: false } },
      historyWindow: null,
      subagentsBySession: {},
      subagentSnapshotMetaBySession: {},
    })
    let renderer
    await act(async () => {
      renderer = TestRenderer.create(React.createElement(Timeline, {
        sessionId: 'chat-hyd',
        scrollRequest: 0,
        keyboardVisible: false,
        keyboardSettleRequest: 0,
        bottomInset: 0,
        onReview() {},
      }))
    })
    try {
      await act(async () => {
        fixture.setState({
          subagentsBySession: { 'chat-hyd': { 'a-1': doneWorker } },
          subagentSnapshotMetaBySession: { 'chat-hyd': { complete: true, truncatedFloorSeq: null } },
        })
      })
      // Passive native resize onScroll before rAF settle pushes distanceFromBottom past 120.
      await act(async () => {
        fixture.flashListProps.onScroll(scrollEvent(420))
      })
      assert.ok(buttons(renderer).includes('Scroll to latest message'), 'passive resize flipped nearBottom before settle')
      await flushFrames()
      assert.deepEqual(fixture.scrollToEndCalls, [{ animated: false }], 'hydration re-anchors to bottom once')
      assert.ok(!buttons(renderer).includes('Scroll to latest message'), 're-anchor restores nearBottom and hides Scroll to latest message')
    } finally {
      await act(async () => renderer.unmount())
    }

    // 2. User scrolled away BEFORE /subagents hydrates -> must NOT jump back to bottom.
    fixture.scrollToEndCalls = []
    fixture.setState({
      subagentsBySession: {},
      subagentSnapshotMetaBySession: {},
    })
    await act(async () => {
      renderer = TestRenderer.create(React.createElement(Timeline, {
        sessionId: 'chat-hyd',
        scrollRequest: 0,
        keyboardVisible: false,
        keyboardSettleRequest: 0,
        bottomInset: 0,
        onReview() {},
      }))
    })
    try {
      await act(async () => {
        fixture.flashListProps.onScrollBeginDrag(scrollEvent(50))
        fixture.flashListProps.onScroll(scrollEvent(420))
        fixture.flashListProps.onScrollEndDrag()
      })
      await flushFrames()
      assert.equal(fixture.scrollToEndCalls.length, 0)
      await act(async () => {
        fixture.setState({
          subagentsBySession: { 'chat-hyd': { 'a-1': doneWorker } },
          subagentSnapshotMetaBySession: { 'chat-hyd': { complete: true, truncatedFloorSeq: null } },
        })
      })
      await flushFrames()
      assert.equal(fixture.scrollToEndCalls.length, 0, 'must not scroll to bottom when user already scrolled away')
      assert.ok(buttons(renderer).includes('Scroll to latest message'))
    } finally {
      await act(async () => renderer.unmount())
    }

    // 3. User starts dragging during the two-frame settle -> cancels pending re-anchor.
    fixture.scrollToEndCalls = []
    fixture.setState({
      subagentsBySession: {},
      subagentSnapshotMetaBySession: {},
    })
    await act(async () => {
      renderer = TestRenderer.create(React.createElement(Timeline, {
        sessionId: 'chat-hyd',
        scrollRequest: 0,
        keyboardVisible: false,
        keyboardSettleRequest: 0,
        bottomInset: 0,
        onReview() {},
      }))
    })
    try {
      await act(async () => {
        fixture.setState({
          subagentsBySession: { 'chat-hyd': { 'a-1': doneWorker } },
          subagentSnapshotMetaBySession: { 'chat-hyd': { complete: true, truncatedFloorSeq: null } },
        })
      })
      await act(async () => {
        fixture.flashListProps.onScrollBeginDrag(scrollEvent(200))
      })
      await flushFrames()
      assert.equal(fixture.scrollToEndCalls.length, 0, 'user drag cancels pending hydration scrollToEnd')
    } finally {
      await act(async () => renderer.unmount())
    }

    // 4. Detached search history window -> hydration must NOT scroll to end.
    fixture.scrollToEndCalls = []
    fixture.setState({
      historyWindow: {
        profileGeneration: 1,
        sessionId: 'chat-hyd',
        detached: true,
        anchorEventId: 'ev-1',
        anchorSeq: 1,
        anchorRevision: 1,
        snapshot: { session: { id: 'chat-hyd', backend: 'claude' }, events, files: [], latestSeq: 8, hasMore: false },
      },
      subagentsBySession: {},
      subagentSnapshotMetaBySession: {},
    })
    await act(async () => {
      renderer = TestRenderer.create(React.createElement(Timeline, {
        sessionId: 'chat-hyd',
        scrollRequest: 0,
        keyboardVisible: false,
        keyboardSettleRequest: 0,
        bottomInset: 0,
        onReview() {},
      }))
    })
    try {
      await act(async () => {
        fixture.setState({
          subagentsBySession: { 'chat-hyd': { 'a-1': doneWorker } },
          subagentSnapshotMetaBySession: { 'chat-hyd': { complete: true, truncatedFloorSeq: null } },
        })
      })
      await flushFrames()
      assert.equal(fixture.scrollToEndCalls.length, 0, 'detached search window must not re-anchor to bottom')
    } finally {
      await act(async () => renderer.unmount())
    }
  } finally {
    globalThis.requestAnimationFrame = origRAF
    globalThis.cancelAnimationFrame = origCAF
  }
})
