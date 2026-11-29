import assert from 'node:assert/strict'
import { mkdir, unlink } from 'node:fs/promises'
import path from 'node:path'
import { after, test } from 'node:test'
import { pathToFileURL } from 'node:url'
import React from 'react'
import TestRenderer, { act } from 'react-test-renderer'
import { build } from 'esbuild'

globalThis.IS_REACT_ACT_ENVIRONMENT = true
const fixture = {
  state: {
    activeProfileId: 'profile',
    profileGeneration: 1,
    pins: [],
    snapshots: {},
    subagentsBySession: {},
    selectedSessionId: 'chat',
    sessions: [{ id: 'chat', title: 'Cursor', backend: 'cursor' }],
    loadRunTrace: async () => ({ events: [], has_more: false, next_after: null }),
  },
}
globalThis.__timelineSubagentsFixture = fixture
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
  '../store/useAppStore': `const fixture = globalThis.__timelineSubagentsFixture; export const client = {}; export const useAppStore = selector => selector(fixture.state); useAppStore.getState = () => fixture.state;`,
  './AppText': `export const Text = 'Text';`,
  './MarkdownContent': `import { createElement } from 'react'; export const MarkdownContent = props => createElement('MarkdownContent', props);`,
  './MediaGrid': `import { createElement } from 'react'; export const MediaGrid = props => createElement('MediaGrid', props);`,
}
const outfile = path.resolve('build/tmp', `timeline-subagents-tests-${process.pid}.mjs`)
await mkdir(path.dirname(outfile), { recursive: true })
await build({
  stdin: {
    contents: `export { TimelineRowView } from './src/components/TimelineRows'; export { projectTimeline } from './src/lib/timeline';`,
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
})
const { TimelineRowView, projectTimeline } = await import(pathToFileURL(outfile).href)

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
  fixture.state.snapshots = { chat: { session: { id: 'chat', backend: 'cursor' }, events } }
  fixture.state.subagentsBySession = {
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
  }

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
    assert.ok(expandedLabels.some(label => label.startsWith('Worker Alpha, stopped, ')))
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
