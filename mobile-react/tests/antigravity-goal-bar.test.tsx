import assert from 'node:assert/strict'
import { afterEach, beforeEach, test } from 'node:test'
import { act, create, type ReactTestRenderer } from 'react-test-renderer'
import { AntigravityGoalBar, AntigravityGoalControls } from '../src/components/AntigravityGoalBar'
import type { GeminiGoal, Health, Session } from '../src/types'
import { resetComponentStore, setTestClient, useAppStore } from './component-mocks/app-store'
import { Alert } from './component-mocks/react-native'

const health = { ok: true, capabilities: { gemini_backend: { available: true, version: 1, goals: true } } } as unknown as Health
const goal: GeminiGoal = { objective: '最小化sim和real的gap', status: 'active', set_at: new Date(Date.now() - 65_000).toISOString() }
const mounted: ReactTestRenderer[] = []
const calls = { edit: 0, clear: 0 }
let finishClear: () => void = () => {}

function reset(value: GeminiGoal | null, { running = false, goals = true } = {}) {
  const session = { id: 'chat-a', backend: 'gemini', gemini_goal: value } as Session
  resetComponentStore({ health: goals ? health : { ok: true, capabilities: {} }, sessions: [session], selectedSessionId: 'chat-a',
    activeSessionIds: new Set(running ? ['chat-a'] : []), switchingProfileId: null, connected: true } as never)
}
async function mount() {
  let tree!: ReactTestRenderer
  await act(async () => {
    tree = create(<AntigravityGoalBar sessionId="chat-a" onEdit={() => { calls.edit++ }}
      onClear={() => { calls.clear++; return new Promise<void>(resolve => { finishClear = resolve }) }} />)
  })
  mounted.push(tree)
  return tree
}
const nodes = (tree: ReactTestRenderer, id: string) => tree.root.findAll(node => typeof node.type === 'string' && node.props.testID === id)
const texts = (tree: ReactTestRenderer) => tree.root.findAll(node => node.type === 'Text').map(node => node.props.children).flat().join(' ')

beforeEach(() => {
  Alert.__reset()
  calls.edit = 0
  calls.clear = 0
})
afterEach(async () => { for (const tree of mounted.splice(0)) await act(async () => tree.unmount()) })

test('an active Antigravity goal stays visible with its objective, and Clear asks first and waits for its request', async () => {
  reset(goal)
  const tree = await mount()
  assert.equal(nodes(tree, 'antigravity-goal-bar').length, 1)
  assert.match(texts(tree), /最小化sim和real的gap/)
  assert.match(texts(tree), /01:0\d/)
  await act(async () => { nodes(tree, 'antigravity-goal-edit')[0].props.onPress() })
  assert.equal(calls.edit, 1)
  await act(async () => { nodes(tree, 'antigravity-goal-clear')[0].props.onPress() })
  assert.equal(Alert.__calls[0].title, 'Clear Antigravity goal?')
  await act(async () => Alert.__calls[0].buttons?.find(button => button.style === 'destructive')?.onPress?.())
  assert.equal(calls.clear, 1)
  // While the request is in flight, the bar's controls wait for it.
  assert.equal(nodes(tree, 'antigravity-goal-clear')[0].props.disabled, true)
  await act(async () => finishClear())
  assert.equal(nodes(tree, 'antigravity-goal-clear')[0].props.disabled, false)
})

test('while Antigravity is working, clearing is offered as Clear & stop', async () => {
  reset(goal, { running: true })
  const tree = await mount()
  assert.equal(nodes(tree, 'antigravity-goal-clear')[0].props.accessibilityLabel, 'Clear the goal and stop current work')
  assert.match(texts(tree), /Clear & stop/)
  assert.equal(nodes(tree, 'antigravity-goal-edit')[0].props.disabled, false)
})

test('an achieved or cleared goal, or a server without Antigravity goals, shows no bar', async () => {
  for (const [value, goals] of [[{ ...goal, status: 'achieved' }, true], [{ ...goal, status: 'cleared' }, true], [goal, false]] as const) {
    reset(value, { goals })
    const tree = await mount()
    assert.equal(nodes(tree, 'antigravity-goal-bar').length, 0)
    await act(async () => mounted.splice(0).forEach(each => each.unmount()))
  }
})

test('AntigravityGoalControls editor submits, shows waiting feedback until goal updates, and supports Clear & stop', async () => {
  reset(null)
  const setCalls: string[] = []
  let clearCalls = 0
  let open = true
  setTestClient({
    setGeminiGoal: async (_id, objective) => { setCalls.push(objective); return { accepted: true } },
    clearGeminiGoal: async () => { clearCalls += 1; return { accepted: true } },
  })
  let tree!: ReactTestRenderer
  const renderControls = () => (
    <AntigravityGoalControls
      sessionId="chat-a"
      open={open}
      onOpenChange={next => { open = next }}
      onEdit={() => { open = true }}
    />
  )
  await act(async () => { tree = create(renderControls()) })
  mounted.push(tree)

  assert.equal(nodes(tree, 'antigravity-goal-editor').length, 1)
  await act(async () => {
    nodes(tree, 'antigravity-goal-objective-input')[0].props.onChangeText('Ship Antigravity mobile parity')
  })
  await act(async () => { nodes(tree, 'antigravity-goal-submit')[0].props.onPress() })
  assert.deepEqual(setCalls, ['Ship Antigravity mobile parity'])
  assert.equal(open, false)

  // Re-render with closed sheet: waiting status shows above the composer until gemini_goal arrives.
  await act(async () => { tree.update(renderControls()) })
  assert.equal(nodes(tree, 'antigravity-goal-status').length, 1)
  assert.match(texts(tree), /Waiting for Antigravity/)

  // Server delivers gemini_goal_changed -> waiting clears and active bar appears.
  await act(async () => {
    useAppStore.setState({
      sessions: [{
        id: 'chat-a',
        backend: 'gemini',
        gemini_goal: { objective: 'Ship Antigravity mobile parity', status: 'active', set_at: new Date().toISOString() },
      } as Session],
      activeSessionIds: new Set(['chat-a']),
    })
  })
  assert.equal(nodes(tree, 'antigravity-goal-status').length, 0)
  assert.equal(nodes(tree, 'antigravity-goal-bar').length, 1)

  // Opening the editor while active shows current progress, busy notice, and Clear & stop confirmation.
  open = true
  await act(async () => { tree.update(renderControls()) })
  assert.equal(nodes(tree, 'antigravity-goal-progress').length, 1)
  assert.match(texts(tree), /Saving stops that work, then replaces this goal\./)
  await act(async () => { nodes(tree, 'antigravity-goal-editor-clear')[0].props.onPress() })
  assert.equal(Alert.__calls[0].title, 'Clear the goal and stop current work?')
  await act(async () => { Alert.__calls[0].buttons?.find(button => button.style === 'destructive')?.onPress?.() })
  assert.equal(clearCalls, 1)
  assert.equal(open, false)
})

test('a declined goal leaves the editor open and a batched failed turn releases waiting', async () => {
  reset(null)
  let accepted = false
  let open = true
  setTestClient({ setGeminiGoal: async () => ({ accepted }) })
  let tree!: ReactTestRenderer
  await act(async () => {
    tree = create(<AntigravityGoalControls sessionId="chat-a" open onOpenChange={value => { open = value }} onEdit={() => {}} />)
  })
  mounted.push(tree)
  await act(async () => nodes(tree, 'antigravity-goal-objective-input')[0].props.onChangeText('Retry me'))
  const submit = () => nodes(tree, 'antigravity-goal-submit')[0].props.onPress()
  await act(submit)
  assert.equal(open, true)
  assert.equal(nodes(tree, 'antigravity-goal-editor-error').length, 1)
  accepted = true
  await act(submit)
  assert.equal(nodes(tree, 'antigravity-goal-editor-waiting').length, 1)
  await act(async () => {
    useAppStore.setState({ snapshots: { 'chat-a': { events: [
      { seq: 3, type: 'turn_started', run_id: 'goal' },
      { seq: 4, type: 'error', run_id: 'goal', message: 'Denied' },
      { seq: 5, type: 'turn_finished', run_id: 'goal' },
    ] } } } as never)
  })
  assert.equal(nodes(tree, 'antigravity-goal-editor-waiting').length, 0)
})

test('AntigravityGoalControls preserves draft and displays inline error when save fails, allowing retry', async () => {
  reset({ ...goal, status: 'achieved', ended_at: new Date().toISOString() })
  let failOnce = true
  let open = true
  setTestClient({
    setGeminiGoal: async () => {
      if (failOnce) {
        failOnce = false
        throw new Error('Enter a goal for Antigravity')
      }
      return { accepted: true }
    },
  })
  let tree!: ReactTestRenderer
  const renderControls = () => (
    <AntigravityGoalControls sessionId="chat-a" open={open} onOpenChange={next => { open = next }} onEdit={() => { open = true }} />
  )
  await act(async () => { tree = create(renderControls()) })
  mounted.push(tree)

  assert.match(texts(tree), /Achieved/)
  await act(async () => { nodes(tree, 'antigravity-goal-objective-input')[0].props.onChangeText('Next milestone') })
  await act(async () => { nodes(tree, 'antigravity-goal-submit')[0].props.onPress() })
  assert.equal(open, true)
  assert.match(texts(tree), /Enter a goal for Antigravity/)
  assert.equal(nodes(tree, 'antigravity-goal-objective-input')[0].props.value, 'Next milestone')

  // Retry succeeds and closes the sheet.
  await act(async () => { nodes(tree, 'antigravity-goal-submit')[0].props.onPress() })
  assert.equal(open, false)
})
