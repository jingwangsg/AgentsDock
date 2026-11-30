import assert from 'node:assert/strict'
import { afterEach, beforeEach, test } from 'node:test'
import { act, create, type ReactTestRenderer } from 'react-test-renderer'
import { CursorGoalBar, CursorGoalEditorSheet } from '../src/components/CursorGoalBar'
import { CursorRuntimeProvider } from '../src/components/CursorRuntimeContext'
import type { CursorGoal, CursorGoalInput, CursorRuntimeSnapshot, Health, Session } from '../src/types'
import { resetComponentStore, setTestClient, useAppStore } from './component-mocks/app-store'
import { Alert } from './component-mocks/react-native'

const health = {
  ok: true,
  capabilities: {
    cursor_controls: { available: true, version: 1, features: { goals: true } },
  },
} as unknown as Health
const session = { id: 'chat-cursor', backend: 'cursor', cursor_session_id: 'cursor-a' } as Session

function snapshot(
  goal: CursorGoal | null,
  status: 'idle' | 'active' | 'notLoaded' = 'idle',
  extra: Partial<CursorRuntimeSnapshot> = {},
): CursorRuntimeSnapshot {
  return {
    available: true,
    persisted_session: true,
    status: { type: status },
    features: { goals: true },
    goal,
    goal_starting: false,
    goal_clearing: false,
    ...extra,
  }
}

const mounted: ReactTestRenderer[] = []
const nodes = (tree: ReactTestRenderer, id: string) =>
  tree.root.findAll(node => typeof node.type === 'string' && node.props.testID === id)
const texts = (tree: ReactTestRenderer) =>
  tree.root.findAll(node => node.type === 'Text').map(node => node.props.children).flat().join(' ')

async function mount({
  runtime,
  setGoal,
  clearGoal,
  editorOpen = false,
  onEdit = () => {},
  onClose = () => {},
}: {
  runtime: () => Promise<CursorRuntimeSnapshot>
  setGoal?: (sessionId: string, input: CursorGoalInput) => Promise<CursorRuntimeSnapshot>
  clearGoal?: (sessionId: string) => Promise<CursorRuntimeSnapshot>
  editorOpen?: boolean
  onEdit?: () => void
  onClose?: () => void
}) {
  setTestClient({
    cursorRuntime: runtime,
    setCursorGoal: setGoal ?? (async () => snapshot(null)),
    clearCursorGoal: clearGoal ?? (async () => snapshot(null)),
  })
  let tree!: ReactTestRenderer
  await act(async () => {
    tree = create(
      <CursorRuntimeProvider sessionId="chat-cursor">
        <CursorGoalBar onEdit={onEdit} />
        <CursorGoalEditorSheet visible={editorOpen} onClose={onClose} />
      </CursorRuntimeProvider>,
    )
  })
  mounted.push(tree)
  return tree
}

beforeEach(() => {
  Alert.__reset()
  resetComponentStore({
    health,
    sessions: [session],
    selectedSessionId: 'chat-cursor',
    switchingProfileId: null,
    connected: true,
  } as never)
})
afterEach(async () => {
  for (const tree of mounted.splice(0)) await act(async () => tree.unmount())
})

test('stopped active Cursor goal shows Stopped badge, frozen elapsed time, Continue, Edit, and confirmed Clear', async () => {
  const goal: CursorGoal = {
    goal_id: 'g-1',
    objective: 'Run regression suite until green',
    status: 'active',
    active_duration_ms: 95_000,
    last_accrued_at_ms: Date.now() - 60_000,
    continuation_count: 2,
  }
  const setCalls: CursorGoalInput[] = []
  let clearCalls = 0
  let editCalls = 0
  let runtimeCalls = 0
  let current = snapshot(goal, 'idle')

  const tree = await mount({
    runtime: async () => { runtimeCalls += 1; return current },
    setGoal: async (_id, input) => {
      setCalls.push(input)
      current = snapshot(goal, 'active')
      return current
    },
    clearGoal: async () => {
      clearCalls += 1
      current = snapshot({ ...goal, status: 'cleared' }, 'idle')
      return current
    },
    onEdit: () => { editCalls += 1 },
  })

  assert.equal(runtimeCalls, 1)
  assert.equal(nodes(tree, 'cursor-goal-bar').length, 1)
  const summaryText = texts(tree)
  assert.match(summaryText, /Run regression suite until green/)
  assert.match(summaryText, /Stopped · 2 continuations · 01:35/)
  assert.equal(nodes(tree, 'cursor-goal-continue').length, 1)
  assert.equal(nodes(tree, 'cursor-goal-resume').length, 0)

  await act(async () => { nodes(tree, 'cursor-goal-edit')[0].props.onPress() })
  assert.equal(editCalls, 1)

  await act(async () => { nodes(tree, 'cursor-goal-continue')[0].props.onPress() })
  assert.deepEqual(setCalls, [{ action: 'continue' }])
  // Now active & running: Continue disappears, Clear becomes Clear & stop.
  assert.equal(nodes(tree, 'cursor-goal-continue').length, 0)
  assert.match(texts(tree), /Clear & stop/)

  await act(async () => { nodes(tree, 'cursor-goal-clear')[0].props.onPress() })
  assert.equal(Alert.__calls.length, 1)
  assert.equal(Alert.__calls[0].title, 'Clear the goal and stop current work?')
  await act(async () => { Alert.__calls[0].buttons?.find(button => button.style === 'destructive')?.onPress?.() })
  assert.equal(clearCalls, 1)
  assert.equal(nodes(tree, 'cursor-goal-bar').length, 0)
})

test('paused Cursor goal offers Resume and updates on cursor_goal_changed event without idle polling', async () => {
  const pausedGoal: CursorGoal = {
    goal_id: 'g-2',
    objective: 'Stabilize rollout',
    status: 'paused',
    active_duration_ms: 42_000,
    continuation_count: 1,
  }
  const setCalls: CursorGoalInput[] = []
  let runtimeCalls = 0
  let current = snapshot(pausedGoal, 'idle')

  const tree = await mount({
    runtime: async () => { runtimeCalls += 1; return current },
    setGoal: async (_id, input) => {
      setCalls.push(input)
      current = snapshot({ ...pausedGoal, status: 'active' }, 'active')
      return current
    },
  })

  assert.equal(runtimeCalls, 1)
  assert.match(texts(tree), /Paused · 1 continuation · 00:42/)
  assert.equal(nodes(tree, 'cursor-goal-resume').length, 1)

  await act(async () => { nodes(tree, 'cursor-goal-resume')[0].props.onPress() })
  assert.deepEqual(setCalls, [{ action: 'resume' }])

  // Emitting cursor_goal_changed schedules one coalesced event-driven refresh.
  const callsBeforeEvent = runtimeCalls
  current = snapshot({ ...pausedGoal, status: 'complete' }, 'idle')
  await act(async () => {
    useAppStore.setState({
      snapshots: {
        'chat-cursor': {
          session,
          events: [{ seq: 9, id: 'e9', session_id: 'chat-cursor', type: 'cursor_goal_changed', ts: '' }],
          queuedTurns: [],
        },
      } as never,
    })
    await new Promise(resolve => setTimeout(resolve, 90))
  })
  assert.equal(runtimeCalls, callsBeforeEvent + 1)
  assert.equal(nodes(tree, 'cursor-goal-bar').length, 0)
})

test('Cursor goal editor shows metrics, preserves unsaved edits, closes on save, and keeps draft on error', async () => {
  const existing: CursorGoal = {
    goal_id: 'g-3',
    objective: 'Old goal',
    status: 'active',
    active_duration_ms: 120_000,
    continuation_count: 3,
    context_tokens_added: 12_500,
  }
  const submitted: CursorGoalInput[] = []
  let failNext = true
  let closeCount = 0
  const current = snapshot(existing, 'idle')

  const tree = await mount({
    runtime: async () => current,
    setGoal: async (_id, input) => {
      submitted.push(input)
      if (failNext) {
        failNext = false
        throw new Error('Cursor CLI is unavailable.')
      }
      return snapshot(existing, 'active', { goal_starting: true })
    },
    editorOpen: true,
    onClose: () => { closeCount += 1 },
  })

  assert.equal(nodes(tree, 'cursor-goal-editor').length, 1)
  assert.match(texts(tree), /12,500/)
  assert.equal(nodes(tree, 'cursor-goal-objective-input')[0].props.value, 'Old goal')

  await act(async () => {
    nodes(tree, 'cursor-goal-objective-input')[0].props.onChangeText('Ship mobile Cursor goals')
  })
  assert.equal(nodes(tree, 'cursor-goal-objective-input')[0].props.value, 'Ship mobile Cursor goals')

  // First submit fails: error renders inline, sheet stays open, user's draft is preserved.
  await act(async () => { nodes(tree, 'cursor-goal-submit')[0].props.onPress() })
  assert.equal(closeCount, 0)
  assert.match(texts(tree), /Cursor CLI is unavailable\./)
  assert.equal(nodes(tree, 'cursor-goal-objective-input')[0].props.value, 'Ship mobile Cursor goals')

  // Retry succeeds: sends start action and closes editor.
  await act(async () => { nodes(tree, 'cursor-goal-submit')[0].props.onPress() })
  assert.deepEqual(submitted, [
    { objective: 'Ship mobile Cursor goals', action: 'start' },
    { objective: 'Ship mobile Cursor goals', action: 'start' },
  ])
  assert.equal(closeCount, 1)
})

test('goal_starting and goal_clearing show waiting feedback while keeping Clear usable during start', async () => {
  const goal: CursorGoal = {
    goal_id: 'g-4',
    objective: 'Build release candidate',
    status: 'active',
    active_duration_ms: 5_000,
  }
  const tree = await mount({
    runtime: async () => snapshot(goal, 'active', { goal_starting: true }),
  })
  assert.equal(nodes(tree, 'cursor-goal-status').length, 1)
  assert.match(texts(tree), /Starting goal…/)
  assert.equal(nodes(tree, 'cursor-goal-clear')[0].props.disabled, false)

  const clearingTree = await mount({
    runtime: async () => snapshot(goal, 'active', { goal_clearing: true }),
  })
  assert.match(texts(clearingTree), /Clearing goal…/)
  assert.equal(nodes(clearingTree, 'cursor-goal-clear')[0].props.disabled, true)
})

test('session switch drops stale Cursor goal runtime and late responses', async () => {
  let resolveSlow!: (value: CursorRuntimeSnapshot) => void
  const otherSession = { id: 'chat-other', backend: 'cursor', cursor_session_id: 'cursor-b' } as Session
  resetComponentStore({
    health,
    sessions: [session, otherSession],
    selectedSessionId: 'chat-cursor',
    switchingProfileId: null,
    connected: true,
  } as never)

  const tree = await mount({
    runtime: () => new Promise<CursorRuntimeSnapshot>(resolve => { resolveSlow = resolve }),
  })

  await act(async () => {
    useAppStore.setState({ selectedSessionId: 'chat-other' })
    resolveSlow(snapshot({ goal_id: 'stale', objective: 'Leaked goal', status: 'active' }, 'active'))
    await Promise.resolve()
  })
  assert.equal(nodes(tree, 'cursor-goal-bar').length, 0)
  assert.doesNotMatch(texts(tree), /Leaked goal/)
})
