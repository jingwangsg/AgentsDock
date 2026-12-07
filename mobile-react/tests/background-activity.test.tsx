import assert from 'node:assert/strict'
import { afterEach, test } from 'node:test'
import React from 'react'
import { act, create } from 'react-test-renderer'
import { Alert, AppState } from './component-mocks/react-native'
import { resetComponentStore, setTestClient } from './component-mocks/app-store'
import { BackgroundActivityButton } from '../src/components/BackgroundActivity'
import type { BackgroundActivityItem } from '../src/lib/background-activity'
import { useAppStore } from './component-mocks/app-store'

const shell: BackgroundActivityItem = { id: 'b1', command: 'sleep 600' }
let tree: ReturnType<typeof create> | null = null
const texts = () => tree!.root.findAll(node => node.type === 'Text').map(node => node.props.children).flat().join(' ')
afterEach(async () => {
  if (tree) await act(async () => { tree!.unmount() })
  tree = null
})

test('the header chip lists background terminals, stops one after confirmation and reloads when a turn starts', async () => {
  let items = [shell]
  const stopped: string[] = []
  setTestClient({ backgroundActivity: async () => items, stopBackgroundActivity: async (_sessionId, id) => { stopped.push(id); items = []; return true } })
  resetComponentStore({ sessions: [{ id: 'chat-a', title: 'Research', backend: 'codex' }] as never, health: { ok: true, capabilities: { background_activity_v1: { available: true } } } as never })
  await act(async () => { tree = create(<BackgroundActivityButton sessionId="chat-a" />) })

  await act(async () => { tree!.root.findByProps({ testID: 'background-activity' }).props.onPress() })
  assert.match(texts(), /sleep 600/)
  Alert.__reset()
  await act(async () => { tree!.root.findByProps({ accessibilityLabel: 'Stop sleep 600' }).props.onPress() })
  assert.deepEqual(stopped, [], 'Stop asks first')
  await act(async () => { Alert.__calls.at(-1)!.buttons!.find(button => button.text === 'Stop')!.onPress!() })
  assert.deepEqual(stopped, ['b1'])
  assert.equal(tree!.root.findAll(node => node.props.testID === 'background-activity').length, 0, 'nothing left, no chip')

  items = [{ id: 'b2', command: 'npm run watch' }]
  await act(async () => { useAppStore.setState({ activeSessionIds: new Set(['chat-a']) }) })
  assert.equal(tree!.root.findAll(node => node.props.testID === 'background-activity').length, 1)
})

test("lists a Claude chat's agents and shells and stops one", async () => {
  // Stop ends a Claude turn and leaves these running, so this list is where each is stopped.
  const stopped: string[] = []
  setTestClient({
    backgroundActivity: async () => [{ id: 'a1', command: 'Review the diff', kind: 'agent' }, { id: 'b1', command: 'Download the weights' }],
    stopBackgroundActivity: async (_sessionId, id) => { stopped.push(id); return true },
  })
  resetComponentStore({ sessions: [{ id: 'chat-a', title: 'Research', backend: 'claude' }] as never, health: { ok: true, capabilities: { background_activity_v1: { available: true, claude_tasks: true } } } as never })
  await act(async () => { tree = create(<BackgroundActivityButton sessionId="chat-a" />) })
  const chip = tree!.root.findByProps({ testID: 'background-activity' })
  assert.equal(chip.props.accessibilityLabel, 'Background agents and shells: 2 running')
  await act(async () => { chip.props.onPress() })
  assert.match(texts(), /Agent · \s*Review the diff.*Download the weights/)
  Alert.__reset()
  await act(async () => { tree!.root.findByProps({ accessibilityLabel: 'Stop Review the diff' }).props.onPress() })
  assert.deepEqual(stopped, [], 'Stop asks first')
  await act(async () => { Alert.__calls.at(-1)!.buttons!.find(button => button.text === 'Stop')!.onPress!() })
  assert.deepEqual(stopped, ['a1'])
})

test("lists a Claude chat's background shells, without a stop, on an older server", async () => {
  setTestClient({ backgroundActivity: async () => [{ id: 'b1', command: 'Download the weights' }] })
  resetComponentStore({ sessions: [{ id: 'chat-a', title: 'Research', backend: 'claude' }] as never, health: { ok: true, capabilities: { background_activity_v1: { available: true } } } as never })
  await act(async () => { tree = create(<BackgroundActivityButton sessionId="chat-a" />) })
  const chip = tree!.root.findByProps({ testID: 'background-activity' })
  assert.equal(chip.props.accessibilityLabel, 'Background shells: 1 running')
  await act(async () => { chip.props.onPress() })
  assert.match(texts(), /Background shells.*Download the weights/)
  assert.equal(tree!.root.findAll(node => String(node.props.accessibilityLabel ?? '').startsWith('Stop ')).length, 0, 'that server cannot end one task')
})

test('stays hidden, without asking, on a server without it', async () => {
  let asked = false
  setTestClient({ backgroundActivity: async () => { asked = true; return [shell] } })
  resetComponentStore({ sessions: [{ id: 'chat-a', title: 'Research', backend: 'codex' }] as never, health: { ok: true, capabilities: {} } as never })
  await act(async () => { tree = create(<BackgroundActivityButton sessionId="chat-a" />) })
  assert.equal(tree!.toJSON(), null)
  assert.equal(asked, false)
})

test('does not poll while AppState is backgrounded and reloads once returning to active', async () => {
  let calls = 0
  const originalSetInterval = globalThis.setInterval
  const originalClearInterval = globalThis.clearInterval
  const intervals = new Map<number, () => void>()
  let nextId = 1
  globalThis.setInterval = ((fn: () => void) => {
    const id = nextId++
    intervals.set(id, fn)
    return id as unknown as ReturnType<typeof setInterval>
  }) as typeof setInterval
  globalThis.clearInterval = ((id: ReturnType<typeof setInterval>) => {
    intervals.delete(id as unknown as number)
  }) as typeof clearInterval
  try {
    AppState.__emitAppState('active')
    setTestClient({ backgroundActivity: async () => { calls += 1; return [shell] } })
    resetComponentStore({
      sessions: [{ id: 'chat-a', title: 'Research', backend: 'claude' }] as never,
      activeSessionIds: new Set(['chat-a']),
      health: { ok: true, capabilities: { background_activity_v1: { available: true } } } as never,
    })
    await act(async () => { tree = create(<BackgroundActivityButton sessionId="chat-a" />) })
    assert.equal(calls, 1)
    assert.equal(intervals.size, 1)

    await act(async () => { AppState.__emitAppState('background') })
    assert.equal(intervals.size, 0, 'backgrounding must clear the 15s recheck interval')

    await act(async () => { AppState.__emitAppState('active') })
    assert.equal(calls, 2, 'returning to foreground refreshes once')
    assert.equal(intervals.size, 1)
  } finally {
    AppState.__emitAppState('active')
    globalThis.setInterval = originalSetInterval
    globalThis.clearInterval = originalClearInterval
  }
})
