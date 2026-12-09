// Ported from electron/src/renderer/src/lib/subagents.test.ts (English locale cases).
import assert from 'node:assert/strict'
import type { Event } from '../types'
import { isSubagentActive, subagentDetailText, subagentDisplayName, subagentLogText, subagentStatusLabel, subagentsFromEvents } from './subagents'

const event = (seq: number, type: string, patch: Partial<Event> = {}): Event => ({
  seq,
  id: `event-${seq}`,
  session_id: 'chat-1',
  run_id: 'run-1',
  type,
  ts: `2026-07-12T10:00:${String(seq).padStart(2, '0')}Z`,
  ...patch,
})

function matches(actual: unknown, expected: Record<string, unknown>, message: string): void {
  const record = actual as Record<string, unknown>
  for (const [key, value] of Object.entries(expected)) assert.deepEqual(record[key], value, `${message}: ${key}`)
}

// does not mislabel OpenCode tasks or their backend-less continuations as Codex agents
assert.deepEqual(subagentsFromEvents([
  event(1, 'turn_started', { backend: 'opencode' as unknown as Event['backend'] }),
  event(2, 'tool_started', { tool: { name: 'agent', input: { description: 'spawn_agent' } }, tool_id: 'task-a' }),
  event(3, 'subagent_state', { subagent_id: 'child', subagent_status: 'running' }),
]), [], 'unsupported backends never produce rows')

{
  const tool = { id: 'parent-wait', name: 'Agent', input: { description: 'Inspect output' } }
  const raw = (seq: number, subtype: string, data: Record<string, unknown>) => event(seq, 'raw_event', {
    backend: 'claude', raw: JSON.stringify({ type: 'system', subtype, task_id: 'child', tool_use_id: tool.id, ...data }),
  })
  const moved = [
    event(1, 'tool_started', { backend: 'claude', tool }),
    raw(2, 'task_started', { task_type: 'local_agent', description: 'Inspect output' }),
    raw(3, 'task_updated', { patch: { is_backgrounded: true } }),
    event(4, 'tool_finished', { backend: 'claude', tool_id: tool.id, tool, is_error: true, output: 'rejected' }),
  ]
  const [live] = subagentsFromEvents([...moved, event(5, 'turn_finished', { stopped: true })], 'claude')
  assert.equal(live.status, 'running')
  assert.equal(live.latestActivity, 'Inspect output')
  assert.ok(!live.log.some(item => item.text === 'rejected'))
  for (const [type, status] of [['turn_stopped', 'stopped'], ['error', 'failed']]) {
    assert.equal(subagentsFromEvents([...moved, event(5, type)], 'claude')[0].status, status)
  }
  assert.equal(subagentsFromEvents([moved[1]!], 'claude')[0]?.seq, 2)
}

for (const name of ['Agent', 'Task']) {
  const tool = { id: 'call-child', name, input: { description: 'Verify output' } }
  const rows = [
    event(1, 'tool_started', { backend: 'claude', tool }),
    event(2, 'tool_finished', { backend: 'claude', tool, tool_id: tool.id, is_error: true }),
    event(3, 'turn_finished', { backend: 'claude', stopped: true }),
  ]
  const child = event(4, 'subagent_state', { backend: 'claude', subagent_id: 'native-child',
    subagent_tool_id: tool.id, subagent_status: 'running' })
  assert.equal(subagentsFromEvents(rows, 'claude')[0]?.status, 'failed')
  assert.equal(subagentsFromEvents([...rows, child], 'claude')[0]?.status, 'running')
}

// keeps separator-only task labels visible
for (const task of ['___', '---']) {
  const [agent] = subagentsFromEvents([event(1, 'subagent_state', {
    backend: 'codex', subagent_id: 'child-live', subagent_status: 'running',
    subagent_task: task, subagent_nickname: 'Kuhn',
  })])
  assert.equal(subagentDisplayName(agent), task, `separator-only task ${task} stays visible`)
}

// uses a readable task path for untitled live provider records
for (const title of [null, undefined]) {
  const state = event(1, 'subagent_state', {
    backend: 'codex', subagent_id: 'child-live', subagent_status: 'running',
    subagent_title: title, subagent_name: 'Kuhn', subagent_nickname: 'Kuhn',
    subagent_path: '/root/prepare_release_notes',
  })
  const [agent] = subagentsFromEvents([state])
  assert.equal(subagentDisplayName(agent), 'Prepare release notes')
  assert.equal(subagentDetailText(agent), 'Kuhn')
  assert.ok(subagentLogText(agent).includes('/root/prepare_release_notes'))
  matches(agent, { id: 'child-live', nickname: 'Kuhn', path: '/root/prepare_release_notes', status: 'running' }, 'untitled live record')
  assert.equal(state.subagent_name, 'Kuhn', 'the source record is not mutated')
}

// falls back to the task after a title clear without renaming or duplicating the child
{
  const state = event(1, 'subagent_state', {
    backend: 'codex', subagent_id: 'child-live', subagent_status: 'running',
    subagent_title: 'Release review', subagent_name: 'Kuhn', subagent_nickname: 'Kuhn',
    subagent_path: '/root/prepare_release_notes',
  })
  assert.equal(subagentDisplayName(subagentsFromEvents([state])[0]), 'Release review')
  const after = subagentsFromEvents([state, { ...state, seq: 2, id: 'event-2', subagent_title: null }])
  assert.equal(after.length, 1)
  assert.equal(subagentDisplayName(after[0]), 'Prepare release notes')
  assert.equal(subagentDetailText(after[0]), 'Kuhn')
  assert.equal(after[0].title, null)
}

// retains the nickname when no usable task or child path exists
{
  const [agent] = subagentsFromEvents([event(1, 'subagent_state', {
    backend: 'codex', subagent_id: 'child-live', subagent_status: 'running',
    subagent_title: null, subagent_name: 'Kuhn', subagent_nickname: 'Kuhn', subagent_path: '/root',
  })])
  assert.equal(subagentDisplayName(agent), 'Kuhn')
}

// uses the exact Codex display title and retains its nickname and path separately
{
  const [agent] = subagentsFromEvents([event(1, 'subagent_state', {
    backend: 'codex', subagent_id: 'child-1', subagent_status: 'running',
    subagent_title: 'Public resources', subagent_nickname: 'Kepler the 2nd',
    subagent_name: 'Kepler the 2nd', subagent_path: '/root/public_resources',
  })])
  assert.equal(subagentDisplayName(agent), 'Public resources')
  assert.equal(subagentDetailText(agent), 'Kepler the 2nd')
  assert.ok(subagentLogText(agent).includes('Kepler the 2nd'))
  assert.ok(subagentLogText(agent).includes('/root/public_resources'))
}

// keeps one child through rename, missing or malformed titles, and explicit clear
{
  const state = (seq: number, extra: Partial<Event> = {}) => event(seq, 'subagent_state', {
    backend: 'codex', subagent_id: 'child-1', subagent_status: 'completed',
    subagent_started_at: '2026-07-12T09:00:00Z', ...extra,
  })
  const events = [
    state(1, { subagent_title: 'Initial audit', subagent_nickname: 'Kepler the 2nd' }),
    state(2, { subagent_title: 'Review letters audit' }),
    state(3), state(4, { subagent_title: { wrong: 'shape' } as unknown as string }),
    state(5, { subagent_title: '[AgentsDock context] internal context' }),
  ]
  const [agent] = subagentsFromEvents(events)
  assert.equal(subagentsFromEvents(events).length, 1)
  assert.equal(subagentDisplayName(agent), 'Review letters audit')
  matches(agent, { key: 'codex:subagent:child-1', status: 'completed', startedAt: '2026-07-12T09:00:00Z' }, 'renamed child')
  for (const cleared of [null, '', '  ']) {
    const [after] = subagentsFromEvents([...events, state(6, { subagent_title: cleared }), state(7)])
    assert.equal(subagentDisplayName(after), 'Kepler the 2nd', `title cleared with ${JSON.stringify(cleared)}`)
    assert.equal(after.key, agent.key)
    assert.equal(isSubagentActive(after), false)
  }
}

// does not turn a cleared title into a persistent fallback name
{
  const [agent] = subagentsFromEvents([
    event(1, 'subagent_state', { subagent_id: 'child-1', subagent_status: 'running',
      subagent_title: 'Publications audit', subagent_name: 'Codex subagent' }),
    event(2, 'subagent_state', { subagent_id: 'child-1', subagent_status: 'running', subagent_title: null }),
  ])
  assert.equal(subagentDisplayName(agent), 'Codex subagent')
}

// renames a completed child without changing its original lifecycle time or key
{
  const completed = event(1, 'subagent_state', { backend: 'codex', subagent_id: 'child-1',
    subagent_title: 'Initial audit', subagent_nickname: 'Kepler the 2nd', subagent_status: 'completed',
    subagent_started_at: '2026-07-12T09:59:00Z', subagent_activity: 'Audit complete' })
  // Identity snapshots carry a new sequence but the server retains lifecycle ts.
  const renamed = { ...completed, seq: 2, id: 'event-2', subagent_title: 'Public resources' }
  const [before] = subagentsFromEvents([completed])
  const [after] = subagentsFromEvents([completed, renamed])
  assert.equal(subagentDisplayName(after), 'Public resources')
  matches(after, { key: before.key, startedAt: before.startedAt, updatedAt: before.updatedAt, status: 'completed', log: before.log }, 'rename keeps lifecycle')
  assert.equal(isSubagentActive(after), false)
}

// keeps exact-owner tracking loss inactive despite late raw or structured progress
{
  const raw = (seq: number, subtype: string, run = 'run-1') => event(seq, 'raw_event', {
    backend: 'claude', run_id: run,
    raw: JSON.stringify({ type: 'system', subtype, task_id: 'same-task', task_type: 'local_agent', tool_use_id: 'tool-one', description: 'Late progress' }),
  })
  const state = (seq: number, status: string) => event(seq, 'subagent_state', {
    backend: 'claude', run_id: 'run-1', subagent_id: 'same-task', subagent_tool_id: 'tool-one',
    subagent_status: status, subagent_activity: 'Completion is not confirmed',
  })
  const agents = subagentsFromEvents([
    raw(1, 'task_started'), state(2, 'tracking_lost'), raw(3, 'task_progress'),
    raw(4, 'task_started'), state(5, 'running'), raw(6, 'task_started', 'new-owner'), raw(7, 'task_progress'),
  ])
  assert.equal(agents.length, 2)
  const lost = agents.find(agent => agent.runId === 'run-1')!
  assert.equal(lost.status, 'tracking_lost')
  assert.equal(lost.latestActivity, 'Completion is not confirmed')
  assert.equal(isSubagentActive(lost), false)
  assert.equal(isSubagentActive(agents.find(agent => agent.runId === 'new-owner')!), true)
  assert.equal(subagentStatusLabel(lost.status), 'Tracking lost')
  assert.ok(subagentLogText(lost).includes('Tracking lost'))
}

// recognizes an explicitly observed killed task as inactive
{
  const [agent] = subagentsFromEvents([event(1, 'subagent_state', { backend: 'claude', subagent_id: 'task', subagent_status: 'killed' })])
  assert.equal(agent.status, 'killed')
  assert.equal(isSubagentActive(agent), false)
  assert.equal(subagentStatusLabel(agent.status), 'Killed')
}

// generated progress lines are plain English; names, statuses and provider output pass through
{
  const [agent] = subagentsFromEvents([
    event(1, 'tool_started', { backend: 'claude', tool: { id: 'tool-a', name: 'Agent', input: { description: 'Review Prompt' } } }),
    event(2, 'tool_finished', { backend: 'claude', tool_id: 'tool-a', tool: { id: 'tool-a', name: 'Agent' }, output: 'Working on /tmp/Agent.txt' }),
  ])
  assert.equal(agent.name, 'Review Prompt')
  assert.equal(agent.status, 'completed')
  assert.deepEqual(agent.log.map(entry => entry.text), ['Starting Review Prompt', 'Working on /tmp/Agent.txt'])
  assert.ok(subagentLogText(agent).includes('completed'))
  assert.ok(subagentLogText(agent).includes('Working on /tmp/Agent.txt'))
}

// tracks a Claude local agent through progress, child tools, and completion
{
  const tool = { id: 'tool-agent', name: 'Agent', input: { description: 'Audit the renderer', subagent_type: 'general-purpose' } }
  const agents = subagentsFromEvents([
    event(1, 'tool_started', { backend: 'claude', tool }),
    event(2, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_started', task_id: 'task-1', tool_use_id: 'tool-agent', description: 'Audit the renderer', subagent_type: 'general-purpose', task_type: 'local_agent' }) }),
    event(3, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_progress', task_id: 'task-1', description: 'Reading Timeline.tsx' }) }),
    event(4, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'assistant', parent_tool_use_id: 'tool-agent', message: { content: [{ type: 'tool_use', name: 'Bash', input: { description: 'Running timeline tests' } }] } }) }),
    event(5, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_notification', task_id: 'task-1', status: 'completed', summary: 'Found one scroll race' }) }),
  ])
  assert.equal(agents.length, 1)
  matches(agents[0], { id: 'task-1', name: 'Audit the renderer', backend: 'claude', status: 'completed', latestActivity: 'Found one scroll race' }, 'claude lifecycle')
  const texts = agents[0].log.map(item => item.text)
  for (const expected of ['Reading Timeline.tsx', 'Running timeline tests', 'Found one scroll race']) assert.ok(texts.includes(expected), `log carries ${expected}`)
}

// ignores Claude background bash tasks that are not subagents
assert.deepEqual(subagentsFromEvents([
  event(1, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_started', task_id: 'bash-1', task_type: 'local_bash', description: 'Render video' }) }),
]), [], 'local_bash tasks are not subagents')

// merges a projected live state into the durable Claude tool lifecycle
{
  const tool = { id: 'tool-agent', name: 'Agent', input: { description: 'Audit the renderer' } }
  const agents = subagentsFromEvents([
    event(1, 'tool_started', { backend: 'claude', tool }),
    event(4, 'subagent_state', {
      backend: 'claude',
      subagent_id: 'task-1',
      subagent_tool_id: 'tool-agent',
      subagent_name: 'Audit the renderer',
      subagent_kind: 'general-purpose',
      subagent_status: 'running',
      subagent_activity: 'Running timeline tests',
      subagent_started_at: '2026-07-12T10:00:01Z',
      subagent_log: [{ ts: '2026-07-12T10:00:04Z', text: 'Running timeline tests' }],
    }),
  ])
  assert.equal(agents.length, 1)
  matches(agents[0], { id: 'task-1', status: 'running', latestActivity: 'Running timeline tests' }, 'projected state merge')
}

// keeps a Codex collaborator live after parent turn_finished / turn_stopped / error
for (const [terminalType, patch] of [
  ['turn_finished', { exit_code: 0 }],
  ['turn_stopped', {}],
  ['error', { error: 'parent failed' }],
] as Array<[string, Partial<Event>]>) {
  const tool = { id: 'spawn-1', name: 'spawn_agent', input: { task_name: 'scroll_audit', fork_turns: 'all' } }
  const agents = subagentsFromEvents([
    event(1, 'tool_started', { backend: 'codex', tool }),
    event(2, 'tool_finished', { backend: 'codex', tool_id: 'spawn-1', tool, output: '{"task_name":"/root/scroll_audit"}' }),
    event(3, terminalType, { backend: 'codex', ...patch }),
  ])
  matches(agents[0], { name: 'scroll_audit', backend: 'codex', status: 'running', providerRef: '/root/scroll_audit' }, `collaborator survives ${terminalType}`)
}

// uses a stopped parent turn only for a non-authoritative Claude fallback
{
  const tool = { id: 'claude-agent', name: 'Agent', input: { description: 'Audit the renderer' } }
  const agents = subagentsFromEvents([
    event(1, 'tool_started', { backend: 'claude', tool }),
    event(2, 'turn_finished', { backend: 'claude', stopped: true }),
  ])
  assert.equal(agents[0].status, 'stopped')
  assert.equal(agents[0].log.at(-1)?.text, 'Parent turn stopped')
}

// treats projected state as provider-neutral and keys it by child thread ID
{
  const tool = { id: 'spawn-1', name: 'spawn_agent', input: { task_name: 'lifecycle_audit' } }
  const agents = subagentsFromEvents([
    event(1, 'tool_started', { backend: 'codex', run_id: 'logical-run-1', tool }),
    event(2, 'subagent_state', {
      backend: 'codex', run_id: 'logical-run-1', subagent_id: 'child-thread-1', subagent_tool_id: 'spawn-1',
      subagent_name: 'Inspect lifecycle', subagent_kind: 'collaborator', subagent_status: 'pendingInit', subagent_provider_ref: 'child-thread-1',
    }),
    event(3, 'tool_finished', { backend: 'codex', run_id: 'logical-run-1', tool_id: 'spawn-1', tool, output: '{"task_name":"/root/lifecycle_audit"}' }),
    event(4, 'subagent_state', {
      backend: 'codex', run_id: 'logical-run-2', subagent_id: 'child-thread-1', subagent_tool_id: 'spawn-1',
      subagent_name: 'Inspect lifecycle', subagent_kind: 'collaborator', subagent_status: 'running', subagent_provider_ref: 'child-thread-1',
    }),
  ])
  assert.equal(agents.length, 1)
  matches(agents[0], { key: 'codex:subagent:child-thread-1', id: 'child-thread-1', runId: 'logical-run-2', backend: 'codex', status: 'running', providerRef: 'child-thread-1' }, 'child thread key')
}

// merges a cold-upgrade child snapshot with its prior Codex spawn card
{
  const tool = { id: 'spawn-legacy', name: 'spawn_agent', input: { task_name: 'lifecycle_audit' } }
  const agents = subagentsFromEvents([
    event(1, 'tool_started', { backend: 'codex', run_id: 'old-run', tool }),
    event(2, 'tool_finished', { backend: 'codex', run_id: 'old-run', tool_id: 'spawn-legacy', tool, output: '{"task_name":"/root/lifecycle_audit"}' }),
    event(10, 'subagent_state', {
      backend: 'codex', run_id: null, subagent_id: 'child-thread-1', subagent_tool_id: 'child-thread-1',
      subagent_name: 'Inspect lifecycle', subagent_status: 'running', subagent_provider_ref: 'child-thread-1',
    }),
  ])
  assert.equal(agents.length, 1)
  matches(agents[0], { key: 'codex:subagent:child-thread-1', id: 'child-thread-1', name: 'Inspect lifecycle', status: 'running', providerRef: 'child-thread-1' }, 'cold-upgrade merge')
}

// preserves a new unmatched spawn after a cold-upgrade child snapshot
{
  const legacy = { id: 'spawn-legacy', name: 'spawn_agent', input: { task_name: 'legacy_audit' } }
  const fresh = { id: 'spawn-fresh', name: 'spawn_agent', input: { task_name: 'fresh_audit' } }
  const agents = subagentsFromEvents([
    event(1, 'tool_started', { backend: 'codex', run_id: 'old-run', tool: legacy }),
    event(2, 'tool_finished', { backend: 'codex', run_id: 'old-run', tool_id: 'spawn-legacy', tool: legacy, output: '{"task_name":"/root/legacy_audit"}' }),
    event(10, 'subagent_state', { backend: 'codex', run_id: null, subagent_id: 'legacy-child', subagent_tool_id: 'legacy-child', subagent_status: 'completed' }),
    event(11, 'tool_started', { backend: 'codex', run_id: 'new-run', tool: fresh }),
    event(12, 'tool_finished', { backend: 'codex', run_id: 'new-run', tool_id: 'spawn-fresh', tool: fresh, output: '{"task_name":"/root/fresh_audit"}' }),
  ])
  assert.equal(agents.length, 2)
  assert.deepEqual(agents.map(agent => agent.id).sort(), ['legacy-child', 'spawn-fresh'])
  matches(agents.find(agent => agent.id === 'spawn-fresh'), { name: 'fresh_audit', status: 'running' }, 'fresh spawn survives')
}

// applies an explicit targeted state update to only that child
{
  const state = (seq: number, childId: string, status: string): Event => event(seq, 'subagent_state', {
    backend: 'codex', subagent_id: childId, subagent_tool_id: childId, subagent_name: childId, subagent_status: status, subagent_provider_ref: childId,
  })
  const agents = subagentsFromEvents([state(1, 'child-a', 'running'), state(2, 'child-b', 'running'), state(3, 'child-a', 'interrupted')])
  const byId = new Map(agents.map(agent => [agent.id, agent]))
  assert.equal(byId.get('child-a')?.status, 'stopped')
  assert.equal(byId.get('child-b')?.status, 'running')
}

// does not let a parent terminal event override authoritative Claude state
{
  const agents = subagentsFromEvents([
    event(1, 'subagent_state', { backend: 'claude', subagent_id: 'task-1', subagent_tool_id: 'tool-agent', subagent_status: 'running' }),
    event(2, 'turn_finished', { backend: 'claude', stopped: true }),
  ])
  assert.equal(agents[0].status, 'running')
}

// ignores generic Codex coordination calls while preserving explicit spawned agents
{
  const operations = ['wait', 'wait_agent', 'list_agents', 'sendInput', 'send_message', 'followup_task', 'interrupt_agent', 'resumeAgent', 'closeAgent']
  const coordinationEvents = operations.map((description, index) => event(index + 2, 'tool_started', {
    tool: { id: `coordination-${index}`, name: 'Agent', input: { description } },
  }))
  const spawn = { id: 'spawn-1', name: 'spawn_agent', input: { task_name: 'real_audit' } }
  const agents = subagentsFromEvents([
    event(1, 'turn_started', { backend: 'codex' }),
    ...coordinationEvents,
    event(20, 'tool_started', { tool: spawn }),
    event(21, 'tool_finished', { tool_id: 'spawn-1', tool: spawn, output: '{"task_name":"/root/real_audit"}' }),
  ], 'codex')
  assert.equal(agents.length, 1)
  matches(agents[0], { name: 'real_audit', backend: 'codex', status: 'running', providerRef: '/root/real_audit' }, 'coordination calls hidden')
}

// uses the owning chat backend for provider events that omit backend metadata
{
  const tool = { id: 'tool-agent', name: 'Agent', input: { description: 'Audit the renderer' } }
  const agents = subagentsFromEvents([event(1, 'tool_started', { backend: undefined, tool })], 'claude')
  assert.equal(agents.length, 1)
  matches(agents[0], { name: 'Audit the renderer', backend: 'claude', status: 'starting' }, 'owner backend fallback')
}

// keeps legacy Codex spawnAgent events while hiding legacy coordination calls
{
  const spawn = { id: 'legacy-spawn', name: 'Agent', input: { description: 'spawnAgent' } }
  const agents = subagentsFromEvents([
    event(1, 'tool_started', { backend: 'codex', tool: spawn }),
    event(2, 'tool_finished', { backend: 'codex', tool_id: 'legacy-spawn', tool: spawn, output: '{"task_name":"/root/legacy_audit"}' }),
    event(3, 'tool_started', { backend: 'codex', tool: { id: 'legacy-wait', name: 'Agent', input: { description: 'wait' } } }),
  ], 'codex')
  assert.equal(agents.length, 1)
  matches(agents[0], { backend: 'codex', status: 'running', providerRef: '/root/legacy_audit' }, 'legacy spawnAgent')
}

// does not hide a Claude agent merely because its description is wait
{
  const agents = subagentsFromEvents([
    event(1, 'tool_started', { backend: 'claude', tool: { id: 'claude-wait', name: 'Agent', input: { description: 'wait' } } }),
  ], 'claude')
  assert.equal(agents.length, 1)
  matches(agents[0], { backend: 'claude', name: 'wait', status: 'starting' }, 'claude wait agent')
}

// keeps a useful agent path when a later projected preview contains AgentsDock context
{
  const agents = subagentsFromEvents([
    event(1, 'subagent_state', { backend: 'codex', subagent_id: 'child-1', subagent_name: '/root/crash_log_correlation', subagent_status: 'running' }),
    event(2, 'subagent_state', { backend: 'codex', subagent_id: 'child-1', subagent_name: '[AgentsDock context] You are responding through AgentsDock.', subagent_status: 'completed' }),
  ])
  assert.equal(agents.length, 1)
  matches(agents[0], { name: '/root/crash_log_correlation', path: '/root/crash_log_correlation', status: 'completed' }, 'context preview ignored')
  assert.equal(subagentDisplayName(agents[0]), 'Crash log correlation')
  assert.equal(subagentDetailText(agents[0]), '/root/crash_log_correlation')
  assert.ok(!agents[0].name.includes('[AgentsDock context]'))
}

// keeps a useful spawn identity when a later projected name is only a provider placeholder
{
  const tool = { id: 'spawn-1', name: 'spawn_agent', input: { task_name: 'readonly_round2' } }
  const [agent] = subagentsFromEvents([
    event(1, 'tool_started', { backend: 'codex', tool }),
    event(2, 'tool_finished', { backend: 'codex', tool_id: 'spawn-1', tool, output: '{"task_name":"/root/readonly_round2"}' }),
    event(3, 'subagent_state', { backend: 'codex', subagent_id: 'child-1', subagent_tool_id: 'spawn-1', subagent_name: 'Codex subagent', subagent_status: 'running' }),
  ])
  matches(agent, { name: 'readonly_round2', task: 'readonly_round2', path: '/root/readonly_round2' }, 'placeholder name ignored')
  assert.equal(subagentDisplayName(agent), 'Readonly round2')
  assert.equal(subagentDetailText(agent), '/root/readonly_round2')
}

// does not let a native child-thread placeholder outrank an authoritative agent path
{
  const tool = { id: 'spawn-1', name: 'spawn_agent', input: { task_name: 'child-thread-1' } }
  const [agent] = subagentsFromEvents([
    event(1, 'tool_started', { backend: 'codex', tool }),
    event(2, 'subagent_state', { backend: 'codex', subagent_id: 'child-thread-1', subagent_tool_id: 'spawn-1', subagent_name: '/root/readonly_round2', subagent_path: '/root/readonly_round2', subagent_status: 'running' }),
  ])
  matches(agent, { task: 'child-thread-1', path: '/root/readonly_round2' }, 'thread placeholder')
  assert.equal(subagentDisplayName(agent), 'Readonly round2')
  assert.equal(subagentDetailText(agent), '/root/readonly_round2')
  assert.ok(!subagentLogText(agent).includes('Task: child-thread-1'))
}

// updates a Claude task label from its authoritative task-started event
{
  const tool = { id: 'tool-agent', name: 'Agent', input: { description: 'Initial wrapper description', subagent_type: 'general-purpose' } }
  const [agent] = subagentsFromEvents([
    event(1, 'tool_started', { backend: 'claude', tool }),
    event(2, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_started', task_id: 'task-1', tool_use_id: 'tool-agent', description: 'Authoritative task description', subagent_type: 'general-purpose', task_type: 'local_agent' }) }),
  ])
  matches(agent, { name: 'Authoritative task description', task: 'Authoritative task description' }, 'authoritative label')
  assert.equal(subagentDisplayName(agent), 'Authoritative task description')
}

// prefers the explicit task while retaining the authoritative nickname and path
{
  const state = event(1, 'subagent_state', { backend: 'codex', subagent_id: 'child-1', subagent_status: 'running' })
  Object.assign(state, { subagent_nickname: 'Leibniz the 2nd', subagent_path: '/root/readonly_round2', subagent_task: 'Investigate read-only files' })
  const [agent] = subagentsFromEvents([state])
  matches(agent, { name: 'Leibniz the 2nd', nickname: 'Leibniz the 2nd', path: '/root/readonly_round2', task: 'Investigate read-only files' }, 'explicit task')
  assert.equal(subagentDisplayName(agent), 'Investigate read-only files')
  assert.equal(subagentDetailText(agent), 'Leibniz the 2nd')
}

// unordered input (timeline events merged with snapshot records) is sorted by seq before parsing
{
  const agents = subagentsFromEvents([
    event(3, 'subagent_state', { backend: 'codex', subagent_id: 'child-a', subagent_status: 'completed' }),
    event(1, 'subagent_state', { backend: 'codex', subagent_id: 'child-a', subagent_status: 'running' }),
  ])
  assert.equal(agents.length, 1)
  assert.equal(agents[0].status, 'completed')
}

// Cursor task sub-agents
{
  const task = (seq: number, id: string, description: string): Event => event(seq, 'tool_started', {
    tool: { id, name: 'task', input: { description, prompt: 'Scan it.', subagentType: { unspecified: {} } } },
  })
  const returned = (seq: number, id: string, exitCode: number | null, output = '{"conversationSteps":[],"isBackground":false}'): Event => (
    event(seq, 'tool_finished', { tool_id: id, tool: { id, name: 'task' }, exit_code: exitCode, output })
  )
  const state = (seq: number, id: string, status: string, patch: Partial<Event> = {}): Event => event(seq, 'subagent_state', {
    id: `subagent:chat-1:run-1:${id}`, backend: 'cursor', subagent_id: id, subagent_tool_id: id,
    subagent_status: status, subagent_kind: 'generalPurpose', ...patch,
  })
  const statuses = (events: Event[]) => Object.fromEntries(
    subagentsFromEvents(events, 'cursor').map(agent => [subagentDisplayName(agent), agent.status]),
  )

  // shows each task call as a sub-agent from the tool events alone, as an older server leaves them
  const events = [
    event(1, 'turn_started', { backend: 'cursor' }),
    task(2, 'call-a', 'Scan the server'), task(3, 'call-b', 'Scan the clients'), task(4, 'call-c', 'Scan the docs'),
    task(5, 'call-d', 'Scan in the background'), task(6, 'call-e', 'Scan the tests'),
    returned(7, 'call-a', 0), returned(8, 'call-b', 1, 'Cursor tool did not emit a completion event.'),
    // An intermediate status has no exit code, and a background start returns at once: both still run.
    returned(9, 'call-c', null, 'Cursor reports that the underlying task is still running.'),
    returned(10, 'call-d', 0, '{"conversationSteps":[],"agentId":"agent-d","isBackground":true}'),
    // The server's record of a call that was open when its turn was stopped.
    returned(11, 'call-e', 1, 'Cursor tool stopped before completion.'),
  ]
  assert.deepEqual(
    subagentsFromEvents(events, 'cursor').map(agent => [agent.backend, agent.runId, agent.kind]),
    Array(5).fill(['cursor', 'run-1', 'agent']),
  )
  assert.deepEqual(statuses(events), {
    'Scan the server': 'completed', 'Scan the clients': 'failed', 'Scan the docs': 'starting', 'Scan in the background': 'running',
    'Scan the tests': 'stopped',
  })
  matches(subagentsFromEvents(events, 'cursor').find(agent => agent.id === 'call-a'), {
    startedAt: '2026-07-12T10:00:02Z', updatedAt: '2026-07-12T10:00:07Z', latestActivity: 'Subagent completed',
  }, 'a returned Cursor task')
  matches(subagentsFromEvents(events, 'cursor').find(agent => agent.id === 'call-e'), { latestActivity: 'Parent turn stopped' }, 'a call open at Stop')
  // The sub-agents run inside the turn's CLI process: none outlives the turn, a background one included.
  matches(statuses([...events, event(12, 'turn_finished', { backend: 'cursor', exit_code: 0 })]),
    { 'Scan the docs': 'completed', 'Scan in the background': 'completed' }, 'a turn that ended')
  matches(statuses([...events, event(12, 'turn_finished', { backend: 'cursor', exit_code: 143, stopped: true })]),
    { 'Scan the server': 'completed', 'Scan the docs': 'stopped', 'Scan in the background': 'stopped' }, 'a turn that was stopped')
  assert.deepEqual(subagentsFromEvents(events.slice(1), 'claude'), [], 'the same tool in a chat of another backend is not a sub-agent')

  // stops a background sub-agent at a turn_finished that reports a Stop, with or without a server state:
  // a Claude background agent outlives a turn, a Cursor one runs inside the turn's CLI process
  {
    const background = [
      event(1, 'turn_started', { backend: 'cursor' }),
      task(2, 'call-a', 'Scan in the background'), task(3, 'call-b', 'Scan with a state'),
      // The reason alone marks work that was left running; a foreground sub-agent's is ..._UNSPECIFIED.
      returned(4, 'call-a', 0, '{"conversationSteps":[],"isBackground":false,"backgroundReason":"SUBAGENT_BACKGROUND_REASON_AGENT_REQUEST"}'),
      returned(5, 'call-b', 0, '{"conversationSteps":[],"isBackground":true}'),
      state(5, 'call-b', 'running', { subagent_name: 'Scan with a state', subagent_activity: 'Read: server/routes.py' }),
    ]
    matches(statuses([...background.slice(0, 3), returned(4, 'call-a', 0, '{"conversationSteps":[],"isBackground":false,"backgroundReason":"SUBAGENT_BACKGROUND_REASON_UNSPECIFIED"}')]),
      { 'Scan in the background': 'completed' }, 'a foreground sub-agent that returned')
    const stillRunning = subagentsFromEvents(background, 'cursor')
    assert.deepEqual(stillRunning.map(agent => [agent.backend, agent.status]), [['cursor', 'running'], ['cursor', 'running']])
    assert.equal(stillRunning.find(agent => agent.id === 'call-a')?.background, true)
    for (const stop of [event(6, 'turn_finished', { backend: 'cursor', exit_code: 143, stopped: true }), event(6, 'turn_stopped')]) {
      assert.deepEqual(statuses([...background, stop]), { 'Scan in the background': 'stopped', 'Scan with a state': 'stopped' })
    }
  }

  // takes the steps and the answer from the server state and applies a chat event that is newer than it
  const running = state(2, 'call-a', 'running', {
    subagent_name: 'Scan the server', subagent_activity: 'Read: server/routes.py', subagent_provider_ref: 'agent-a',
    subagent_started_at: '2026-07-12T10:00:02Z',
    subagent_log: [{ ts: '2026-07-12T10:00:02Z', text: 'Starting Scan the server' }, { ts: '2026-07-12T10:00:04Z', text: 'Read: server/routes.py' }],
  })
  const live = [event(1, 'turn_started', { backend: 'cursor' }), task(2, 'call-a', 'Scan the server'), running]
  const [agent, ...others] = subagentsFromEvents(live, 'cursor')
  assert.deepEqual(others, [], 'the state and the tool call are one sub-agent')
  matches(agent, {
    id: 'call-a', backend: 'cursor', status: 'running', kind: 'generalPurpose', providerRef: 'agent-a', latestActivity: 'Read: server/routes.py',
  }, 'a running Cursor sub-agent')
  assert.deepEqual(agent.log.map(entry => entry.text), ['Starting Scan the server', 'Read: server/routes.py'])
  // The call returned and the turn ended after the last snapshot: the chat's own events end the sub-agent.
  assert.deepEqual(statuses([...live, returned(5, 'call-a', 0)]), { 'Scan the server': 'completed' })
  assert.deepEqual(statuses([...live, event(5, 'turn_finished', { backend: 'cursor', stopped: true })]), { 'Scan the server': 'stopped' })
  // A state as new as the event is the server's reading of that event, in either order of arrival: the receipt of
  // a background start does not replace the step the state carries.
  const receipt = returned(5, 'call-a', 0, '{"conversationSteps":[],"isBackground":true}')
  const stepped = { ...running, seq: 5, subagent_activity: 'Grep: add_api_route' }
  for (const ordered of [[...live, receipt, stepped], [...live, stepped, receipt]]) {
    matches(subagentsFromEvents(ordered, 'cursor')[0], { status: 'running', latestActivity: 'Grep: add_api_route' }, 'a state as new as the receipt')
  }
  const answered = state(5, 'call-a', 'completed', { subagent_name: 'Scan the server', subagent_activity: 'Subagent completed', subagent_summary: 'Found two routes.' })
  matches(subagentsFromEvents([...live, answered, returned(5, 'call-a', 0)], 'cursor')[0],
    { status: 'completed', summary: 'Found two routes.', updatedAt: '2026-07-12T10:00:05Z' }, 'an answered Cursor sub-agent')

  // links resumed Cursor sub-agents across turns, same-turn, missing earlier records, and rejects invalid/non-Cursor links
  {
    const chained = [
      event(1, 'turn_started', { run_id: 'run-1', backend: 'cursor' }),
      event(2, 'tool_started', { run_id: 'run-1', backend: 'cursor', tool: { id: 'call-1', name: 'task', input: { description: 'Scan server' } } }),
      event(3, 'subagent_state', {
        run_id: 'run-1', backend: 'cursor', subagent_id: 'call-1', subagent_tool_id: 'call-1',
        subagent_name: 'Scan server', subagent_kind: 'generalPurpose', subagent_status: 'stopped',
        subagent_activity: 'Parent turn stopped', subagent_provider_ref: 'agent-a', subagent_run_index: 0,
        subagent_started_at: '2026-07-12T10:00:02Z',
        subagent_log: [{ ts: '2026-07-12T10:00:02Z', text: 'Read: a.py' }],
      }),
      event(4, 'turn_finished', { run_id: 'run-1', backend: 'cursor', stopped: true }),
      event(5, 'turn_started', { run_id: 'run-2', backend: 'cursor' }),
      event(6, 'tool_started', { run_id: 'run-2', backend: 'cursor', tool: { id: 'call-2', name: 'task', input: { description: 'Continue server scan', resume: 'agent-a' } } }),
    ]
    const mid = subagentsFromEvents(chained, 'cursor')
    const r1 = mid.find(a => a.runId === 'run-1')!
    const r2 = mid.find(a => a.runId === 'run-2')!
    matches(r1, { status: 'stopped', resumedByKey: r2.key, resumedByStatus: 'starting', continuationIndex: 1, continuationTotal: 2 }, 'run 1 linked before snapshot')
    matches(r2, { status: 'starting', providerRef: 'agent-a', resumedFromKey: r1.key, continuationIndex: 2, continuationTotal: 2 }, 'run 2 linked from confirmed input.resume')
    assert.ok(subagentLogText(r1).includes('Run 1 of 2 · Resumed in a later turn'))
    assert.ok(subagentLogText(r2).includes('Run 2 of 2 · Resumed from an earlier turn'))

    // Same-turn resume wording (C5)
    const sameTurn = subagentsFromEvents([
      event(1, 'subagent_state', { run_id: 'run-s', backend: 'cursor', subagent_id: 's1', subagent_status: 'completed', subagent_provider_ref: 'agent-same', subagent_run_index: 0 }),
      event(2, 'subagent_state', { run_id: 'run-s', backend: 'cursor', subagent_id: 's2', subagent_status: 'completed', subagent_provider_ref: 'agent-same', subagent_run_index: 1 }),
    ], 'cursor')
    assert.ok(subagentLogText(sameTurn.find(a => a.id === 's1')!).includes('Run 1 of 2 · Resumed later in this turn'))
    assert.ok(subagentLogText(sameTurn.find(a => a.id === 's2')!).includes('Run 2 of 2 · Resumed earlier in this turn'))

    // Out-of-order input + missing earlier record with serverRunIndex (C8) + 3-run chain
    const aged = subagentsFromEvents([
      event(10, 'subagent_state', { run_id: 'run-3', backend: 'cursor', subagent_id: 'c3', subagent_status: 'completed', subagent_provider_ref: 'agent-aged', subagent_run_index: 2 }),
      event(5, 'subagent_state', { run_id: 'run-2', backend: 'cursor', subagent_id: 'c2', subagent_status: 'stopped', subagent_provider_ref: 'agent-aged', subagent_run_index: 1 }),
    ], 'cursor')
    const aged2 = aged.find(a => a.id === 'c2')!
    const aged3 = aged.find(a => a.id === 'c3')!
    matches(aged2, { continuationIndex: 2, continuationTotal: 3, resumedFromKey: undefined, resumedByKey: aged3.key }, 'run 2 of 3 when run 1 aged out')
    matches(aged3, { continuationIndex: 3, continuationTotal: 3, resumedFromKey: aged2.key }, 'run 3 of 3 when run 1 aged out')

    // Empty/missing Provider ids, equal Claude/Codex refs, and failed bogus resume ids are never linked
    const unlinked = subagentsFromEvents([
      event(1, 'subagent_state', { run_id: 'r1', backend: 'cursor', subagent_id: 'e1', subagent_status: 'completed', subagent_provider_ref: '' }),
      event(2, 'subagent_state', { run_id: 'r2', backend: 'cursor', subagent_id: 'e2', subagent_status: 'completed', subagent_provider_ref: '  ' }),
      event(3, 'subagent_state', { run_id: 'r3', backend: 'claude', subagent_id: 'cl1', subagent_status: 'completed', subagent_provider_ref: 'same' }),
      event(4, 'subagent_state', { run_id: 'r4', backend: 'claude', subagent_id: 'cl2', subagent_status: 'completed', subagent_provider_ref: 'same' }),
      event(5, 'subagent_state', { run_id: 'r5', backend: 'codex', subagent_id: 'cx1', subagent_status: 'completed', subagent_provider_ref: 'same' }),
      event(6, 'subagent_state', { run_id: 'r6', backend: 'codex', subagent_id: 'cx2', subagent_status: 'completed', subagent_provider_ref: 'same' }),
    ], 'cursor')
    assert.equal(unlinked.every(a => a.continuationTotal == null), true, 'empty refs and Claude/Codex equal refs are never linked')

    const bogusFailed = subagentsFromEvents([
      event(1, 'turn_started', { run_id: 'r1', backend: 'cursor' }),
      event(2, 'tool_started', { run_id: 'r1', backend: 'cursor', tool: { id: 'bf1', name: 'task', input: { description: 'Bogus 1', resume: 'missing-id' } } }),
      event(3, 'tool_finished', { run_id: 'r1', backend: 'cursor', tool_id: 'bf1', tool: { id: 'bf1', name: 'task' }, exit_code: 1, output: 'not found' }),
      event(4, 'turn_started', { run_id: 'r2', backend: 'cursor' }),
      event(5, 'tool_started', { run_id: 'r2', backend: 'cursor', tool: { id: 'bf2', name: 'task', input: { description: 'Bogus 2', resume: 'missing-id' } } }),
      event(6, 'tool_finished', { run_id: 'r2', backend: 'cursor', tool_id: 'bf2', tool: { id: 'bf2', name: 'task' }, exit_code: 1, output: 'not found' }),
    ], 'cursor')
    assert.equal(bogusFailed.every(a => a.providerRef == null && a.continuationTotal == null), true, 'two failed calls with unconfirmed resume id are not linked')

    // C2: Old hub without subagent_run_index (>64 task calls, Run 1 absent): Runs 2 and 3 show resumed without wrong N/M.
    const oldHubPartial = subagentsFromEvents([
      event(1, 'turn_started', { run_id: 'run-2', backend: 'cursor' }),
      event(2, 'tool_started', { run_id: 'run-2', backend: 'cursor', tool: { id: 'old-2', name: 'task', input: { description: 'Middle pass', resume: 'agent-old' } } }),
      event(3, 'subagent_state', { run_id: 'run-2', backend: 'cursor', subagent_id: 'old-2', subagent_tool_id: 'old-2', subagent_status: 'stopped', subagent_provider_ref: 'agent-old' }),
      event(4, 'turn_started', { run_id: 'run-3', backend: 'cursor' }),
      event(5, 'tool_started', { run_id: 'run-3', backend: 'cursor', tool: { id: 'old-3', name: 'task', input: { description: 'Final pass', resume: 'agent-old' } } }),
      event(6, 'subagent_state', { run_id: 'run-3', backend: 'cursor', subagent_id: 'old-3', subagent_tool_id: 'old-3', subagent_status: 'completed', subagent_provider_ref: 'agent-old' }),
    ], 'cursor')
    const old2 = oldHubPartial.find(a => a.id === 'old-2')!
    const old3 = oldHubPartial.find(a => a.id === 'old-3')!
    matches(old2, { resumed: true, continuationIndex: undefined, continuationTotal: undefined, resumedByKey: old3.key }, 'old hub run 2 omits wrong N/M and stays marked resumed')
    matches(old3, { resumed: true, continuationIndex: undefined, continuationTotal: undefined, resumedFromKey: old2.key }, 'old hub run 3 omits wrong 2/2 and stays marked resumed')
    assert.ok(subagentLogText(old2).includes('Resumed from an earlier turn'))
    assert.ok(!/Run \d+ of \d+/.test(subagentLogText(old2)))
    assert.ok(!/Run \d+ of \d+/.test(subagentLogText(old3)))

    // C2: Mixed hub (Run 2 without subagent_run_index, Run 3 with subagent_run_index=2).
    const mixed = subagentsFromEvents([
      event(3, 'subagent_state', { run_id: 'run-2', backend: 'cursor', subagent_id: 'mix-2', subagent_tool_id: 'mix-2', subagent_status: 'stopped', subagent_provider_ref: 'agent-mixed' }),
      event(6, 'subagent_state', { run_id: 'run-3', backend: 'cursor', subagent_id: 'mix-3', subagent_tool_id: 'mix-3', subagent_status: 'completed', subagent_provider_ref: 'agent-mixed', subagent_run_index: 2 }),
    ], 'cursor')
    const mix2 = mixed.find(a => a.id === 'mix-2')!
    const mix3 = mixed.find(a => a.id === 'mix-3')!
    matches(mix2, { continuationIndex: undefined, continuationTotal: undefined, resumedByKey: mix3.key }, 'mixed hub run 2 omits wrong Run 1 of 3')
    assert.ok(subagentLogText(mix2).includes('Resumed in a later turn'))
    assert.ok(!subagentLogText(mix2).includes('Run 1 of 3'))
    matches(mix3, { continuationIndex: 3, continuationTotal: 3, resumed: true, resumedFromKey: mix2.key }, 'mixed hub run 3 keeps exact 3/3')
  }

  // Partial history page: running Cursor tool call-a must not be merged into truncated Cursor subagent_state call-b.
  {
    const partial = subagentsFromEvents([
      event(1, 'tool_started', {
        run_id: 'run-1', backend: 'cursor', tool_id: 'call-a',
        tool: { id: 'call-a', name: 'Task', input: { description: 'First task', subagent_type: 'explore' } }
      }),
      event(2, 'tool_finished', {
        run_id: 'run-1', backend: 'cursor', tool_id: 'call-a', exit_code: 0,
        tool: { id: 'call-a', name: 'Task' },
        output: JSON.stringify({ isBackground: true })
      }),
      event(3, 'subagent_state', {
        run_id: 'run-1', backend: 'cursor', subagent_id: 'call-b', subagent_tool_id: 'call-b',
        subagent_name: 'Second task', subagent_kind: 'generalPurpose', subagent_status: 'completed',
        subagent_started_at: '2026-07-12T10:00:00Z'
      })
    ], 'cursor')
    assert.equal(partial.length, 2)
    assert.deepEqual(partial.map(a => a.id).sort(), ['call-a', 'call-b'])
    matches(partial.find(a => a.id === 'call-a'), { name: 'First task', status: 'running' }, 'partial page preserves call-a')
    matches(partial.find(a => a.id === 'call-b'), { name: 'Second task', status: 'completed' }, 'partial page keeps call-b separate')
  }
  // Antigravity invoke_subagent and invoke_agent lifecycle parity with Claude/Codex/Cursor.
  {
    const agents = subagentsFromEvents([
      event(1, 'tool_started', {
        run_id: 'run-g', backend: 'gemini', tool_id: 'call-1',
        tool: { id: 'call-1', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Codebase Researcher', Prompt: 'Scan repo' } },
      }),
      event(2, 'tool_finished', {
        run_id: 'run-g', backend: 'gemini', tool_id: 'call-1', exit_code: 0,
        tool: { id: 'call-1', name: 'invoke_subagent' }, output: 'Found 3 files',
      }),
      event(3, 'tool_started', {
        run_id: 'run-g', backend: 'gemini', tool_id: 'call-2',
        tool: { id: 'call-2', name: 'invoke_agent', input: { agent_name: 'code_explorer', prompt: 'Check callers' } },
      }),
      event(4, 'tool_finished', {
        run_id: 'run-g', backend: 'gemini', tool_id: 'call-2', exit_code: null,
        tool: { id: 'call-2', name: 'invoke_agent' }, output: 'Antigravity CLI stopped before reporting the tool result.',
      }),
    ], 'gemini')
    assert.equal(agents.length, 2)
    matches(agents.find(a => a.id === 'call-1'), { backend: 'gemini', name: 'Codebase Researcher', kind: 'research', status: 'completed' }, 'Antigravity invoke_subagent completes')
    matches(agents.find(a => a.id === 'call-2'), { backend: 'gemini', name: 'code_explorer', kind: 'code_explorer', status: 'stopped' }, 'Antigravity invoke_agent stopped output')
  }

  // keeps Antigravity invoke_subagent running on async launch receipt instead of completing in 0s
  {
    const launchReceipt = 'Created the following subagent:\n{\n  "conversationId": "conv-sub-1"\n}\nThe subagent will send you a message when it has completed its task.'
    const liveAgents = subagentsFromEvents([
      event(1, 'tool_started', {
        run_id: 'run-agy', backend: 'gemini', tool_id: 'call-empty', ts: '2026-12-06T23:00:00Z',
        tool: { id: 'call-empty', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Reviewer A', Prompt: 'Audit' } },
      }),
      event(2, 'tool_finished', {
        run_id: 'run-agy', backend: 'gemini', tool_id: 'call-empty', ts: '2026-12-06T23:00:00Z', exit_code: 0,
        tool: { id: 'call-empty', name: 'invoke_subagent' }, output: '',
      }),
      event(3, 'tool_started', {
        run_id: 'run-agy', backend: 'gemini', tool_id: 'call-json', ts: '2026-12-06T23:00:01Z',
        tool: { id: 'call-json', name: 'invoke_subagent', input: { TypeName: 'self', Role: 'Fix Worker', Prompt: 'Fix' } },
      }),
      event(4, 'tool_finished', {
        run_id: 'run-agy', backend: 'gemini', tool_id: 'call-json', ts: '2026-12-06T23:00:01Z', exit_code: 0,
        tool: { id: 'call-json', name: 'invoke_subagent' }, output: launchReceipt,
      }),
    ], 'gemini')

    assert.equal(liveAgents.length, 2)
    matches(liveAgents.find(a => a.id === 'call-empty'), {
      backend: 'gemini', name: 'Reviewer A', status: 'running', background: true, latestActivity: 'Running in the background',
    }, 'empty invoke_subagent output stays running in background')
    matches(liveAgents.find(a => a.id === 'call-json'), {
      backend: 'gemini', name: 'Fix Worker', status: 'running', background: true, providerRef: 'conv-sub-1', latestActivity: 'Running in the background',
    }, 'JSON launch receipt stays running with conversationId providerRef')

    // Mid-turn authoritative subagent_state binds via conversationId without affecting sibling
    const midTurn = subagentsFromEvents([
      event(1, 'tool_started', {
        run_id: 'run-agy', backend: 'gemini', tool_id: 'call-empty', ts: '2026-12-06T23:00:00Z',
        tool: { id: 'call-empty', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Reviewer A', Prompt: 'Audit' } },
      }),
      event(2, 'tool_finished', {
        run_id: 'run-agy', backend: 'gemini', tool_id: 'call-empty', ts: '2026-12-06T23:00:00Z', exit_code: 0,
        tool: { id: 'call-empty', name: 'invoke_subagent' }, output: '',
      }),
      event(3, 'tool_started', {
        run_id: 'run-agy', backend: 'gemini', tool_id: 'call-json', ts: '2026-12-06T23:00:01Z',
        tool: { id: 'call-json', name: 'invoke_subagent', input: { TypeName: 'self', Role: 'Fix Worker', Prompt: 'Fix' } },
      }),
      event(4, 'tool_finished', {
        run_id: 'run-agy', backend: 'gemini', tool_id: 'call-json', ts: '2026-12-06T23:00:01Z', exit_code: 0,
        tool: { id: 'call-json', name: 'invoke_subagent' }, output: launchReceipt,
      }),
      event(5, 'subagent_state', {
        run_id: 'run-agy', backend: 'gemini', ts: '2026-12-06T23:02:01Z',
        subagent_id: 'conv-sub-1', subagent_status: 'completed', subagent_summary: 'All fixes verified',
      }),
    ], 'gemini')

    const completed = midTurn.find(a => a.id === 'conv-sub-1')!
    matches(completed, {
      status: 'completed', summary: 'All fixes verified', updatedAt: '2026-12-06T23:02:01Z',
    }, 'authoritative subagent_state binds via conversationId')
    assert.equal(Date.parse(completed.updatedAt) - Date.parse(completed.startedAt), 120_000)
    matches(midTurn.find(a => a.id === 'call-empty'), { status: 'running' }, 'sibling remains running')

    // Non-authoritative sibling completes at turn_finished with real elapsed duration (not 0s)
    const ended = subagentsFromEvents([
      event(1, 'tool_started', {
        run_id: 'run-agy', backend: 'gemini', tool_id: 'call-empty', ts: '2026-12-06T23:00:00Z',
        tool: { id: 'call-empty', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Reviewer A', Prompt: 'Audit' } },
      }),
      event(2, 'tool_finished', {
        run_id: 'run-agy', backend: 'gemini', tool_id: 'call-empty', ts: '2026-12-06T23:00:00Z', exit_code: 0,
        tool: { id: 'call-empty', name: 'invoke_subagent' }, output: '',
      }),
      event(3, 'turn_finished', {
        run_id: 'run-agy', backend: 'gemini', ts: '2026-12-06T23:05:00Z', exit_code: 0,
      }),
    ], 'gemini')
    matches(ended[0], { status: 'completed', updatedAt: '2026-12-06T23:05:00Z' }, 'sibling completes at turn_finished')
    assert.equal(Date.parse(ended[0].updatedAt) - Date.parse(ended[0].startedAt), 300_000)

    // Parallel Gemini subagents bind via subagent_tool_id without duplicating rows,
    // and turn_stopped still closes a Gemini subagent whose last subagent_state was running.
    const parallelMid = subagentsFromEvents([
      event(1, 'tool_started', {
        run_id: 'run-par', backend: 'gemini', tool_id: 'call-1', ts: '2026-12-09T09:31:51Z',
        tool: { id: 'call-1', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Auditor 1', Prompt: 'A1' } },
      }),
      event(2, 'tool_finished', {
        run_id: 'run-par', backend: 'gemini', tool_id: 'call-1', ts: '2026-12-09T09:31:51Z', exit_code: 0,
        tool: { id: 'call-1', name: 'invoke_subagent' }, output: '',
      }),
      event(3, 'tool_started', {
        run_id: 'run-par', backend: 'gemini', tool_id: 'call-2', ts: '2026-12-09T09:31:52Z',
        tool: { id: 'call-2', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Auditor 2', Prompt: 'A2' } },
      }),
      event(4, 'tool_finished', {
        run_id: 'run-par', backend: 'gemini', tool_id: 'call-2', ts: '2026-12-09T09:31:52Z', exit_code: 0,
        tool: { id: 'call-2', name: 'invoke_subagent' }, output: '',
      }),
      event(5, 'subagent_state', {
        run_id: 'run-par', backend: 'gemini', ts: '2026-12-09T09:35:51Z',
        subagent_id: 'conv-1', subagent_tool_id: 'call-1', subagent_name: 'Auditor 1',
        subagent_kind: 'research', subagent_status: 'completed', subagent_summary: '23 findings sent',
        subagent_started_at: '2026-12-09T09:31:51Z',
      }),
      event(6, 'subagent_state', {
        run_id: 'run-par', backend: 'gemini', ts: '2026-12-09T09:35:52Z',
        subagent_id: 'conv-2', subagent_tool_id: 'call-2', subagent_name: 'Auditor 2',
        subagent_kind: 'research', subagent_status: 'running', subagent_activity: 'run_command: git log',
        subagent_started_at: '2026-12-09T09:31:52Z',
      }),
    ], 'gemini')
    assert.equal(parallelMid.length, 2, 'parallel Gemini subagents merge via subagent_tool_id without duplicates')
    matches(parallelMid.find(a => a.id === 'conv-1'), { status: 'completed', summary: '23 findings sent' }, 'conv-1 completed mid-turn')
    matches(parallelMid.find(a => a.id === 'conv-2'), { status: 'running', latestActivity: 'run_command: git log' }, 'conv-2 still running')

    const parallelStopped = subagentsFromEvents([
      event(1, 'tool_started', {
        run_id: 'run-par', backend: 'gemini', tool_id: 'call-1', ts: '2026-12-09T09:31:51Z',
        tool: { id: 'call-1', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Auditor 1' } },
      }),
      event(2, 'tool_started', {
        run_id: 'run-par', backend: 'gemini', tool_id: 'call-2', ts: '2026-12-09T09:31:52Z',
        tool: { id: 'call-2', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Auditor 2' } },
      }),
      event(3, 'subagent_state', {
        run_id: 'run-par', backend: 'gemini', ts: '2026-12-09T09:35:51Z',
        subagent_id: 'conv-1', subagent_tool_id: 'call-1', subagent_status: 'completed',
      }),
      event(4, 'subagent_state', {
        run_id: 'run-par', backend: 'gemini', ts: '2026-12-09T09:35:52Z',
        subagent_id: 'conv-2', subagent_tool_id: 'call-2', subagent_status: 'running',
      }),
      event(5, 'turn_stopped', { run_id: 'run-par', backend: 'gemini', ts: '2026-12-09T09:36:00Z' }),
    ], 'gemini')
    assert.equal(parallelStopped.find(a => a.id === 'conv-1')?.status, 'completed')
    assert.equal(parallelStopped.find(a => a.id === 'conv-2')?.status, 'stopped')
  }
}

console.log('subagent parser regressions passed')
