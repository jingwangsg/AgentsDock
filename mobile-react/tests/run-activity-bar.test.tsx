import assert from 'node:assert/strict'
import { afterEach, test } from 'node:test'
import { act, create, type ReactTestRenderer } from 'react-test-renderer'
import { RunActivityBar } from '../src/components/RunActivityBar'
import type { Event, Session } from '../src/types'
import { resetComponentStore } from './component-mocks/app-store'

const session = { id: 'chat-a', title: 'Scan', backend: 'cursor' } as Session
const event = (seq: number, type: string, extra: Partial<Event> = {}): Event => ({
  id: `event-${seq}`, seq, session_id: session.id, run_id: 'run-1', type, ts: `2026-07-10T14:29:${String(seq).padStart(2, '0')}Z`, ...extra,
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
  if (tree) {
    await act(async () => { tree!.unmount() })
    tree = null
  }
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

test('Send now keeps interrupted Cursor subagents visible as stopped and transitions them as they resume', async () => {
  const sendNowEvents: Event[] = [
    ...calls,
    event(4, 'tool_finished', {
      tool_id: 'call-a',
      tool: { id: 'call-a', name: 'task', input: { description: 'Scan the server' } },
      output: 'Cursor tool stopped before completion.',
      exit_code: 1,
    }),
    event(5, 'tool_finished', {
      tool_id: 'call-b',
      tool: { id: 'call-b', name: 'task', input: { description: 'Scan the clients' } },
      output: 'Cursor tool stopped before completion.',
      exit_code: 1,
    }),
    event(6, 'turn_finished', { backend: 'cursor', exit_code: 143, stopped: true }),
    event(7, 'turn_started', {
      run_id: 'run-2',
      backend: 'cursor',
      prompt: 'Also check README.',
      steer_interrupted_run_id: 'run-1',
    }),
  ]
  const stoppedStates: Event[] = [
    state(4, 'call-a', 'Scan the server', 'stopped', {
      ts: '2026-07-10T14:29:05Z',
      subagent_provider_ref: 'agent-a',
      subagent_activity: 'Parent turn stopped',
    }),
    state(5, 'call-b', 'Scan the clients', 'stopped', {
      ts: '2026-07-10T14:29:05Z',
      subagent_provider_ref: 'agent-b',
      subagent_activity: 'Parent turn stopped',
    }),
  ]

  // Right after Send now starts run-2 (before run-2 invokes Task(resume=...)): both stopped subagents stay visible.
  await mount(sendNowEvents, stoppedStates, true)
  assert.match(texts(), /Working…/)
  assert.deepEqual(labels(), ['2 subagents · 2 stopped'])

  // Once run-2 resumes agent-a, it replaces call-a without duplicating it, while agent-b remains visible as stopped.
  const resumedOne: Event[] = [
    ...sendNowEvents,
    event(8, 'tool_started', {
      run_id: 'run-2',
      tool: { id: 'call-a2', name: 'task', input: { description: 'Scan the server', resume: 'agent-a' } },
    }),
  ]
  await mount(resumedOne, stoppedStates, true)
  assert.match(texts(), /Working… · 1 subagent running \(Scan the server\)/)
  assert.equal(labels()[0], '2 subagents · 1 running · 1 stopped')
  assert.match(labels()[1], /^Scan the clients, stopped, /)
  assert.match(labels()[2], /^Scan the server, starting, /)

  // Once run-2 resumes both and completes, only run-2's completed subagents remain in RunActivityBar.
  const bothCompleted: Event[] = [
    ...resumedOne,
    event(9, 'tool_started', {
      run_id: 'run-2',
      tool: { id: 'call-b2', name: 'task', input: { description: 'Scan the clients', resume: 'agent-b' } },
    }),
    event(10, 'tool_finished', {
      run_id: 'run-2',
      tool_id: 'call-a2',
      tool: { id: 'call-a2', name: 'task', input: { description: 'Scan the server', resume: 'agent-a' } },
      output: '{}',
      exit_code: 0,
    }),
    event(11, 'tool_finished', {
      run_id: 'run-2',
      tool_id: 'call-b2',
      tool: { id: 'call-b2', name: 'task', input: { description: 'Scan the clients', resume: 'agent-b' } },
      output: '{}',
      exit_code: 0,
    }),
    event(12, 'turn_finished', { run_id: 'run-2', backend: 'cursor', exit_code: 0, stopped: false }),
  ]
  await mount(bothCompleted, stoppedStates, false)
  assert.deepEqual(labels(), ['2 subagents · 2 completed'])
})

test('a 3-run Cursor middle row renders both continuation badges and includes them in accessibilityLabel (C7, C8)', async () => {
  await mount(
    [
      event(1, 'turn_started', { run_id: 'run-2', backend: 'cursor' }),
      event(2, 'tool_started', { run_id: 'run-2', backend: 'cursor', tool: { id: 'call-2', name: 'task', input: { description: 'Middle pass', resume: 'agent-3' } } }),
      event(4, 'tool_started', { run_id: 'run-2', backend: 'cursor', tool: { id: 'call-3', name: 'task', input: { description: 'Final pass', resume: 'agent-3' } } }),
      event(6, 'turn_finished', { run_id: 'run-2', backend: 'cursor', exit_code: 0 }),
    ],
    [
      // Run 1 aged out; server subagent_run_index still identifies call-2 as 2/3 and call-3 as 3/3.
      state(3, 'call-2', 'Middle pass', 'stopped', {
        run_id: 'run-2', ts: '2026-07-10T14:29:12Z', subagent_started_at: '2026-07-10T14:29:02Z',
        subagent_provider_ref: 'agent-3', subagent_run_index: 1, subagent_activity: 'Interrupted',
      }),
      state(5, 'call-3', 'Final pass', 'completed', {
        run_id: 'run-2', ts: '2026-07-10T14:29:22Z', subagent_started_at: '2026-07-10T14:29:15Z',
        subagent_provider_ref: 'agent-3', subagent_run_index: 2, subagent_summary: 'All done.',
      }),
    ],
    false,
  )
  await act(async () => { tree!.root.findByProps({ accessibilityLabel: '2 subagents · 1 completed · 1 stopped' }).props.onPress() })
  const rendered = texts()
  assert.match(rendered, /Middle pass.*Resumed 2\/3.*Resumed · completed/)
  assert.match(rendered, /Final pass.*Resumed 3\/3/)
  assert.deepEqual(labels().slice(1), [
    'Middle pass, stopped, Resumed 2/3, Resumed · completed, 10s',
    'Final pass, completed, Resumed 3/3, 7s',
  ])
})

test('an old hub without subagent_run_index shows unnumbered Resumed badges when Run 1 is absent (C2)', async () => {
  await mount(
    [
      event(1, 'turn_started', { run_id: 'run-2', backend: 'cursor' }),
      event(2, 'tool_started', { run_id: 'run-2', backend: 'cursor', tool: { id: 'call-2', name: 'task', input: { description: 'Middle pass', resume: 'agent-old' } } }),
      event(4, 'tool_started', { run_id: 'run-2', backend: 'cursor', tool: { id: 'call-3', name: 'task', input: { description: 'Final pass', resume: 'agent-old' } } }),
      event(6, 'turn_finished', { run_id: 'run-2', backend: 'cursor', exit_code: 0 }),
    ],
    [
      state(3, 'call-2', 'Middle pass', 'stopped', {
        run_id: 'run-2', ts: '2026-07-10T14:29:12Z', subagent_started_at: '2026-07-10T14:29:02Z',
        subagent_provider_ref: 'agent-old', subagent_activity: 'Interrupted',
      }),
      state(5, 'call-3', 'Final pass', 'completed', {
        run_id: 'run-2', ts: '2026-07-10T14:29:22Z', subagent_started_at: '2026-07-10T14:29:15Z',
        subagent_provider_ref: 'agent-old', subagent_summary: 'All done.',
      }),
    ],
    false,
  )
  await act(async () => { tree!.root.findByProps({ accessibilityLabel: '2 subagents · 1 completed · 1 stopped' }).props.onPress() })
  const rendered = texts()
  assert.doesNotMatch(rendered, /Resumed \d+\/\d+/)
  assert.deepEqual(labels().slice(1), [
    'Middle pass, stopped, Resumed, Resumed · completed, 10s',
    'Final pass, completed, Resumed, 7s',
  ])
})
