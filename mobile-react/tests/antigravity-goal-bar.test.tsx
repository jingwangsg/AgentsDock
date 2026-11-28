import assert from 'node:assert/strict'
import { afterEach, beforeEach, test } from 'node:test'
import { act, create, type ReactTestRenderer } from 'react-test-renderer'
import { AntigravityGoalBar } from '../src/components/AntigravityGoalBar'
import type { GeminiGoal, Health, Session } from '../src/types'
import { resetComponentStore } from './component-mocks/app-store'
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
