import assert from 'node:assert/strict'
import { afterEach, test } from 'node:test'
import { act, create, type ReactTestRenderer } from 'react-test-renderer'
import { RunActivityBar } from '../src/components/RunActivityBar'
import type { Event, Session } from '../src/types'
import { resetComponentStore } from './component-mocks/app-store'

const session = { id: 'chat-a', title: 'Scan', backend: 'cursor' } as Session
const event = (seq: number, type: string, extra: Partial<Event> = {}): Event => ({
  id: `event-${seq}`, seq, session_id: session.id, run_id: 'run-1', type, ts: `2026-07-10T14:29:0${seq}Z`, ...extra,
})
const task = (seq: number, id: string, description: string): Event => event(seq, 'tool_started', {
  tool: { id, name: 'task', input: { description, prompt: 'Scan it.' } },
})
const state = (seq: number, id: string, name: string, status: string, extra: Partial<Event> = {}): Event => event(seq, 'subagent_state', {
  id: `subagent:chat-a:run-1:${id}`, backend: 'cursor', subagent_id: id, subagent_tool_id: id, subagent_name: name,
  subagent_kind: 'generalPurpose', subagent_status: status, subagent_started_at: '2026-07-10T14:29:02Z', ...extra,
})
const calls = [event(1, 'turn_started', { backend: 'cursor' }), task(2, 'call-a', 'Scan the server'), task(3, 'call-b', 'Scan the clients')]

let tree: ReactTestRenderer | null = null
const texts = () => tree!.root.findAll(node => node.type === 'Text').map(node => node.props.children).flat().join(' | ')
const labels = () => tree!.root.findAll(node => typeof node.type === 'string' && node.props.accessibilityRole === 'button')
  .map(node => String(node.props.accessibilityLabel ?? ''))
async function mount(events: Event[], states: Event[], active: boolean): Promise<void> {
  resetComponentStore({
    sessions: [session],
    snapshots: { [session.id]: { session, events } } as never,
    activeSessionIds: new Set(active ? [session.id] : []),
    subagentsBySession: { [session.id]: Object.fromEntries(states.map(value => [value.subagent_id, value])) } as never,
  })
  await act(async () => { tree = create(<RunActivityBar sessionId={session.id} />) })
}
afterEach(async () => {
  if (tree) await act(async () => { tree!.unmount() })
  tree = null
})

test("a Cursor chat's running task sub-agents are named in the strip and listed with their latest step", async () => {
  // The first sub-agent has a server state; the second is known from its tool call alone.
  await mount(calls, [state(2, 'call-a', 'Scan the server', 'running', { subagent_activity: 'Read: server/routes.py' })], true)
  assert.match(texts(), /Working… · 2 subagents running \(Scan the server, Scan the clients\)/)
  assert.deepEqual(labels()[0], '2 subagents · 2 running')
  assert.match(labels()[1], /^Scan the server, running, /)
  assert.match(labels()[2], /^Scan the clients, starting, /)
  assert.match(texts(), /Scan the server \| generalPurpose \| .* \| Read: server\/routes\.py \| Scan the clients \| agent \| .* \| Starting Scan the clients/)
})

test('after the turn the rows fold into a summary and open to each answer and end state', async () => {
  await mount(
    [...calls, event(6, 'turn_finished', { backend: 'cursor', exit_code: 143, stopped: true })],
    [
      state(4, 'call-a', 'Scan the server', 'completed', { ts: '2026-07-10T14:29:30Z', subagent_summary: 'Found two routes.', subagent_activity: 'Subagent completed' }),
      state(5, 'call-b', 'Scan the clients', 'stopped', { ts: '2026-07-10T14:29:05Z', subagent_activity: 'Parent turn stopped' }),
    ],
    false,
  )
  assert.match(texts(), /You stopped after 5s/)
  assert.deepEqual(labels(), ['2 subagents · 1 completed · 1 stopped'], 'folded once the turn is over')
  await act(async () => { tree!.root.findByProps({ accessibilityLabel: '2 subagents · 1 completed · 1 stopped' }).props.onPress() })
  assert.deepEqual(labels().slice(1), ['Scan the server, completed, 28s', 'Scan the clients, stopped, 3s'])
  assert.match(texts(), /Found two routes\./)
  assert.match(texts(), /Parent turn stopped/)
})
