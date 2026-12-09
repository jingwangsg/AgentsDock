import { afterEach, describe, expect, it } from 'vitest'
import { setLocale } from '@shared/i18n'
import type { Event } from '@shared/types'
import { consolidateSubagents, isSubagentActive, subagentActiveElapsedMs, subagentDetailText, subagentDisplayName, subagentLogText, subagentStatusLabel, subagentsForRun, subagentsFromEvents } from './subagents'
afterEach(() => setLocale('en'))

const event = (seq: number, type: string, patch: Partial<Event> = {}): Event => ({
  seq,
  id: `event-${seq}`,
  session_id: 'chat-1',
  run_id: 'run-1',
  type,
  ts: `2026-07-12T10:00:${String(seq).padStart(2, '0')}Z`,
  ...patch
})

describe('subagentsFromEvents', () => {
  it('separates a moved Claude child from its rejected parent wait and hard stops', () => {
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
    expect(live.status).toBe('running')
    expect(live.latestActivity).toBe('Inspect output')
    expect(live.log.map(item => item.text)).not.toContain('rejected')
    for (const [type, status] of [['turn_stopped', 'stopped'], ['error', 'failed']]) {
      expect(subagentsFromEvents([...moved, event(5, type)], 'claude')[0].status).toBe(status)
    }
    expect(subagentsFromEvents([moved[1]], 'claude')[0].seq).toBe(2)
  })

  it.each(['Agent', 'Task'])('shows a running Claude %s after Stop interrupts its foreground wait', name => {
    const tool = { id: 'call-child', name, input: { description: 'Verify output' } }
    const rows = [
      event(1, 'tool_started', { backend: 'claude', tool }),
      event(2, 'tool_finished', { backend: 'claude', tool, tool_id: tool.id, is_error: true }),
      event(3, 'turn_finished', { backend: 'claude', stopped: true }),
    ]
    const child = event(4, 'subagent_state', { backend: 'claude', subagent_id: 'native-child',
      subagent_tool_id: tool.id, subagent_status: 'running' })
    expect(subagentsFromEvents(rows, 'claude')[0]?.status).toBe('failed')
    expect(subagentsFromEvents([...rows, child], 'claude')[0]?.status).toBe('running')
  })

  it('does not mislabel OpenCode tasks or their backend-less continuations as Codex agents', () => {
    expect(subagentsFromEvents([
      event(1, 'turn_started', { backend: 'opencode' }),
      event(2, 'tool_started', { tool: { name: 'agent', input: { description: 'spawn_agent' } }, tool_id: 'task-a' }),
      event(3, 'subagent_state', { subagent_id: 'child', subagent_status: 'running' })
    ])).toEqual([])
  })
  it.each(['___', '---'])('keeps separator-only task labels visible (%s)', task => {
    const [agent] = subagentsFromEvents([event(1, 'subagent_state', {
      backend: 'codex', subagent_id: 'child-live', subagent_status: 'running',
      subagent_task: task, subagent_nickname: 'Kuhn'
    })])
    expect(subagentDisplayName(agent)).toBe(task)
  })

  it.each([null, undefined])('uses a readable task path for untitled live provider records (%s)', title => {
    const state = event(1, 'subagent_state', {
      backend: 'codex', subagent_id: 'child-live', subagent_status: 'running',
      subagent_title: title, subagent_name: 'Kuhn', subagent_nickname: 'Kuhn',
      subagent_path: '/root/prepare_release_notes'
    })
    const [agent] = subagentsFromEvents([state])
    expect(subagentDisplayName(agent)).toBe('Prepare release notes')
    expect(subagentDetailText(agent)).toBe('Kuhn')
    expect(subagentLogText(agent)).toContain('/root/prepare_release_notes')
    expect(agent).toMatchObject({ id: 'child-live', nickname: 'Kuhn', path: '/root/prepare_release_notes', status: 'running' })
    expect(state.subagent_name).toBe('Kuhn')
    setLocale('zh-CN')
    expect(subagentDisplayName(agent)).toBe('Prepare release notes')
  })

  it('falls back to the task after a title clear without renaming or duplicating the child', () => {
    const state = event(1, 'subagent_state', {
      backend: 'codex', subagent_id: 'child-live', subagent_status: 'running',
      subagent_title: 'Release review', subagent_name: 'Kuhn', subagent_nickname: 'Kuhn',
      subagent_path: '/root/prepare_release_notes'
    })
    expect(subagentDisplayName(subagentsFromEvents([state])[0])).toBe('Release review')
    expect(subagentsFromEvents([state])[0].seq).toBe(state.seq)
    const after = subagentsFromEvents([state, { ...state, seq: 2, id: 'event-2', subagent_title: null }])
    expect(after).toHaveLength(1)
    expect(subagentDisplayName(after[0])).toBe('Prepare release notes')
    expect(subagentDetailText(after[0])).toBe('Kuhn')
    expect(after[0].title).toBeNull()
  })

  it('retains the nickname when no usable task or child path exists', () => {
    const [agent] = subagentsFromEvents([event(1, 'subagent_state', {
      backend: 'codex', subagent_id: 'child-live', subagent_status: 'running',
      subagent_title: null, subagent_name: 'Kuhn', subagent_nickname: 'Kuhn', subagent_path: '/root'
    })])
    expect(subagentDisplayName(agent)).toBe('Kuhn')
  })

  it('uses the exact Codex display title and retains its nickname and path separately', () => {
    const [agent] = subagentsFromEvents([event(1, 'subagent_state', {
      backend: 'codex', subagent_id: 'child-1', subagent_status: 'running',
      subagent_title: 'Public resources', subagent_nickname: 'Kepler the 2nd',
      subagent_name: 'Kepler the 2nd', subagent_path: '/root/public_resources'
    })])
    expect(subagentDisplayName(agent)).toBe('Public resources')
    expect(subagentDetailText(agent)).toBe('Kepler the 2nd')
    expect(subagentLogText(agent)).toContain('Kepler the 2nd')
    expect(subagentLogText(agent)).toContain('/root/public_resources')
    setLocale('zh-CN')
    expect(subagentDisplayName(agent)).toBe('Public resources')
  })

  it('keeps one child through rename, missing or malformed titles, and explicit clear', () => {
    const state = (seq: number, extra: Partial<Event> = {}) => event(seq, 'subagent_state', {
      backend: 'codex', subagent_id: 'child-1', subagent_status: 'completed',
      subagent_started_at: '2026-07-12T09:00:00Z', ...extra
    })
    const events = [
      state(1, { subagent_title: 'Initial audit', subagent_nickname: 'Kepler the 2nd' }),
      state(2, { subagent_title: 'Review letters audit' }),
      state(3), state(4, { subagent_title: { wrong: 'shape' } as unknown as string }),
      state(5, { subagent_title: '[AgentsDock context] internal context' })
    ]
    const [agent] = subagentsFromEvents(events)
    expect(subagentsFromEvents(events)).toHaveLength(1)
    expect(subagentDisplayName(agent)).toBe('Review letters audit')
    expect(agent).toMatchObject({ key: 'codex:subagent:child-1', status: 'completed',
      startedAt: '2026-07-12T09:00:00Z' })
    for (const cleared of [null, '', '  ']) {
      const [after] = subagentsFromEvents([...events, state(6, { subagent_title: cleared }), state(7)])
      expect(subagentDisplayName(after)).toBe('Kepler the 2nd')
      expect(after.key).toBe(agent.key)
      expect(isSubagentActive(after)).toBe(false)
    }
  })

  it('does not turn a cleared title into a persistent fallback name', () => {
    const [agent] = subagentsFromEvents([
      event(1, 'subagent_state', { subagent_id: 'child-1', subagent_status: 'running',
        subagent_title: 'Publications audit', subagent_name: 'Codex subagent' }),
      event(2, 'subagent_state', { subagent_id: 'child-1', subagent_status: 'running', subagent_title: null })
    ])
    expect(subagentDisplayName(agent)).toBe('Codex subagent')
  })

  it('renames a completed child without changing its original lifecycle time or key', () => {
    const completed = event(1, 'subagent_state', { backend: 'codex', subagent_id: 'child-1',
      subagent_title: 'Initial audit', subagent_nickname: 'Kepler the 2nd', subagent_status: 'completed',
      subagent_started_at: '2026-07-12T09:59:00Z', subagent_activity: 'Audit complete' })
    // Identity snapshots carry a new sequence but the server retains lifecycle ts.
    const renamed = { ...completed, seq: 2, id: 'event-2', subagent_title: 'Public resources' }
    const [before] = subagentsFromEvents([completed])
    const [after] = subagentsFromEvents([completed, renamed])
    expect(subagentDisplayName(after)).toBe('Public resources')
    expect(after).toMatchObject({ key: before.key, startedAt: before.startedAt,
      updatedAt: before.updatedAt, status: 'completed', log: before.log })
    expect(isSubagentActive(after)).toBe(false)
  })

  it('keeps exact-owner tracking loss inactive despite late raw or structured progress', () => {
    const raw = (seq: number, subtype: string, run = 'run-1') => event(seq, 'raw_event', {
      backend: 'claude', run_id: run,
      raw: JSON.stringify({ type: 'system', subtype, task_id: 'same-task', task_type: 'local_agent', tool_use_id: 'tool-one', description: 'Late progress' })
    })
    const state = (seq: number, status: string) => event(seq, 'subagent_state', {
      backend: 'claude', run_id: 'run-1', subagent_id: 'same-task', subagent_tool_id: 'tool-one',
      subagent_status: status, subagent_activity: 'Completion is not confirmed'
    })
    const agents = subagentsFromEvents([
      raw(1, 'task_started'), state(2, 'tracking_lost'), raw(3, 'task_progress'),
      raw(4, 'task_started'), state(5, 'running'), raw(6, 'task_started', 'new-owner'), raw(7, 'task_progress')
    ])
    expect(agents).toHaveLength(2)
    const lost = agents.find(agent => agent.runId === 'run-1')!
    expect(lost.status).toBe('tracking_lost')
    expect(lost.latestActivity).toBe('Completion is not confirmed')
    expect(isSubagentActive(lost)).toBe(false)
    expect(isSubagentActive(agents.find(agent => agent.runId === 'new-owner')!)).toBe(true)
    setLocale('en')
    expect(subagentStatusLabel(lost.status)).toBe('Tracking lost')
    expect(subagentLogText(lost)).toContain('Tracking lost')
  })

  it('recognizes an explicitly observed killed task as inactive', () => {
    const [agent] = subagentsFromEvents([event(1, 'subagent_state', { backend: 'claude', subagent_id: 'task', subagent_status: 'killed' })])
    expect(agent.status).toBe('killed')
    expect(isSubagentActive(agent)).toBe(false)
  })
  it('localizes generated progress and logs without translating names, statuses, or provider output', () => {
    const events = [
      event(1, 'tool_started', { backend: 'claude', tool: { id: 'tool-a', name: 'Agent', input: { description: 'Review Prompt' } } }),
      event(2, 'tool_finished', { backend: 'claude', tool_id: 'tool-a', tool: { id: 'tool-a', name: 'Agent' }, output: 'Working on /tmp/Agent.txt' })
    ]
    setLocale('zh-CN')
    const [agent] = subagentsFromEvents(events)
    expect(agent.name).toBe('Review Prompt')
    expect(agent.status).toBe('completed')
    expect(agent.log.map(entry => entry.text)).toEqual(['正在启动 Review Prompt', 'Working on /tmp/Agent.txt'])
    expect(subagentLogText(agent)).toContain('已完成')
    expect(subagentLogText(agent)).toContain('Working on /tmp/Agent.txt')
    setLocale('en')
    expect(subagentsFromEvents(events)[0].log[0].text).toBe('Starting Review Prompt')
  })

  it('keeps a background Claude agent running after its launch receipt until its task frame ends it', () => {
    const tool = { id: 'tool-bg', name: 'Agent', input: { description: 'Slow background probe', run_in_background: true } }
    const launched = [
      event(1, 'tool_started', { backend: 'claude', tool }),
      event(2, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_started', task_id: 'task-bg', tool_use_id: 'tool-bg', description: 'Slow background probe', is_backgrounded: true, task_type: 'local_agent' }) }),
      event(3, 'tool_finished', { backend: 'claude', tool_id: 'tool-bg', tool, output: 'Async agent launched successfully. (This tool result is internal metadata)' })
    ]
    const [running] = subagentsFromEvents(launched)
    expect(running).toMatchObject({ id: 'task-bg', status: 'running', background: true })
    expect(isSubagentActive(running)).toBe(true)
    expect(running.log.map(entry => entry.text)).toEqual(['Starting Slow background probe', 'Slow background probe', 'Running in the background'])
    // The parent's turn ending does not finish it either while the run stays open for it.
    const [done] = subagentsFromEvents([
      ...launched,
      event(4, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_notification', task_id: 'task-bg', status: 'completed', summary: 'PROBE_DONE' }) }),
      event(5, 'turn_finished', { backend: 'claude', exit_code: 0 })
    ])
    expect(done).toMatchObject({ status: 'completed', summary: 'PROBE_DONE' })
    // Without run_in_background the receipt still completes the agent.
    const foreground = { id: 'tool-fg', name: 'Agent', input: { description: 'Quick check' } }
    const [quick] = subagentsFromEvents([
      event(1, 'tool_started', { backend: 'claude', tool: foreground }),
      event(2, 'tool_finished', { backend: 'claude', tool_id: 'tool-fg', tool: foreground, output: 'All good' })
    ])
    expect(quick.status).toBe('completed')
  })

  it('completes a background Claude agent from a task frame in a later run and ignores the launching run ending', () => {
    const tool = { id: 'tool-bg', name: 'Agent', input: { description: 'Seventy second probe', run_in_background: true } }
    const agents = subagentsFromEvents([
      event(1, 'tool_started', { backend: 'claude', tool }),
      event(2, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_started', task_id: 'task-bg', tool_use_id: 'tool-bg', description: 'Seventy second probe', is_backgrounded: true, task_type: 'local_agent' }) }),
      event(3, 'tool_finished', { backend: 'claude', tool_id: 'tool-bg', tool, output: 'Async agent launched successfully.' }),
      // A queued message released this run; the agent keeps running on the chat's CLI connection.
      event(4, 'turn_finished', { backend: 'claude', exit_code: 0 }),
      event(5, 'turn_started', { backend: 'claude', run_id: 'run-2' }),
      event(6, 'raw_event', { backend: 'claude', run_id: 'run-2', raw: JSON.stringify({ type: 'system', subtype: 'task_progress', task_id: 'task-bg', description: 'Running python3' }) }),
      event(7, 'raw_event', { backend: 'claude', run_id: 'run-2', raw: JSON.stringify({ type: 'system', subtype: 'task_notification', task_id: 'task-bg', status: 'completed', summary: 'AGENT_DONE' }) }),
      event(8, 'turn_finished', { backend: 'claude', run_id: 'run-2', exit_code: 0 })
    ])
    expect(agents).toHaveLength(1)
    expect(agents[0]).toMatchObject({ id: 'task-bg', runId: 'run-1', status: 'completed', summary: 'AGENT_DONE' })
    expect(agents[0].log.map(entry => entry.text)).toContain('Running python3')
    // Up to the release, the agent is still running.
    const [live] = subagentsFromEvents([
      event(1, 'tool_started', { backend: 'claude', tool }),
      event(2, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_started', task_id: 'task-bg', tool_use_id: 'tool-bg', is_backgrounded: true, task_type: 'local_agent' }) }),
      event(3, 'tool_finished', { backend: 'claude', tool_id: 'tool-bg', tool, output: 'Async agent launched successfully.' }),
      event(4, 'turn_finished', { backend: 'claude', exit_code: 0 })
    ])
    expect(live.status).toBe('running')
  })

  it('tracks a Claude local agent through progress, child tools, and completion', () => {
    const tool = { id: 'tool-agent', name: 'Agent', input: { description: 'Audit the renderer', subagent_type: 'general-purpose' } }
    const agents = subagentsFromEvents([
      event(1, 'tool_started', { backend: 'claude', tool }),
      event(2, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_started', task_id: 'task-1', tool_use_id: 'tool-agent', description: 'Audit the renderer', subagent_type: 'general-purpose', task_type: 'local_agent' }) }),
      event(3, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_progress', task_id: 'task-1', description: 'Reading Timeline.tsx' }) }),
      event(4, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'assistant', parent_tool_use_id: 'tool-agent', message: { content: [{ type: 'tool_use', name: 'Bash', input: { description: 'Running timeline tests' } }] } }) }),
      event(5, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_notification', task_id: 'task-1', status: 'completed', summary: 'Found one scroll race' }) })
    ])

    expect(agents).toHaveLength(1)
    expect(agents[0]).toMatchObject({ id: 'task-1', name: 'Audit the renderer', backend: 'claude', status: 'completed', latestActivity: 'Found one scroll race' })
    expect(agents[0].log.map(item => item.text)).toEqual(expect.arrayContaining(['Reading Timeline.tsx', 'Running timeline tests', 'Found one scroll race']))
  })

  it('ignores Claude background bash tasks that are not subagents', () => {
    const agents = subagentsFromEvents([
      event(1, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_started', task_id: 'bash-1', task_type: 'local_bash', description: 'Render video' }) })
    ])
    expect(agents).toEqual([])
  })

  it('merges a projected live state into the durable Claude tool lifecycle', () => {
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
        subagent_log: [{ ts: '2026-07-12T10:00:04Z', text: 'Running timeline tests' }]
      })
    ])
    expect(agents).toHaveLength(1)
    expect(agents[0]).toMatchObject({ id: 'task-1', status: 'running', latestActivity: 'Running timeline tests' })
  })

  it.each([
    ['turn_finished', { exit_code: 0 }],
    ['turn_stopped', {}],
    ['error', { error: 'parent failed' }]
  ])('keeps a Codex collaborator live after parent %s', (terminalType, patch) => {
    const tool = { id: 'spawn-1', name: 'spawn_agent', input: { task_name: 'scroll_audit', fork_turns: 'all' } }
    const agents = subagentsFromEvents([
      event(1, 'tool_started', { backend: 'codex', tool }),
      event(2, 'tool_finished', { backend: 'codex', tool_id: 'spawn-1', tool, output: '{"task_name":"/root/scroll_audit"}' }),
      event(3, terminalType, { backend: 'codex', ...patch })
    ])
    expect(agents[0]).toMatchObject({ name: 'scroll_audit', backend: 'codex', status: 'running', providerRef: '/root/scroll_audit' })
  })

  it('keeps a background Claude agent running after the user stops its turn, until its task frame or a hard stop', () => {
    const tool = { id: 'tool-bg', name: 'Agent', input: { description: 'Long review', run_in_background: true } }
    const stopped = [
      event(1, 'tool_started', { backend: 'claude', tool }),
      event(2, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_started', task_id: 'task-bg', tool_use_id: 'tool-bg', description: 'Long review', is_backgrounded: true, task_type: 'local_agent' }) }),
      event(3, 'tool_finished', { backend: 'claude', tool_id: 'tool-bg', tool, output: 'Async agent launched successfully.' }),
      event(4, 'turn_finished', { backend: 'claude', stopped: true })
    ]
    expect(subagentsFromEvents(stopped)[0].status).toBe('running')
    // It ends while no turn is open; the server records the frame under the run it started in.
    const [ended] = subagentsFromEvents([
      ...stopped,
      event(5, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_notification', task_id: 'task-bg', status: 'completed', summary: 'REVIEW_DONE' }) })
    ])
    expect(ended).toMatchObject({ status: 'completed', summary: 'REVIEW_DONE' })
    // A hard stop retired the chat's process, and the agent with it.
    expect(subagentsFromEvents([...stopped.slice(0, 3), event(4, 'turn_stopped', { backend: 'claude' })])[0].status).toBe('stopped')
  })

  it('ends a background Claude agent from a task_updated frame alone', () => {
    // Stop on one agent (the CLI's stop_task) and an older CLI's interrupt report the end as a patch.
    const tool = { id: 'tool-bg', name: 'Agent', input: { description: 'Long review', run_in_background: true } }
    const running = [
      event(1, 'tool_started', { backend: 'claude', tool }),
      event(2, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_started', task_id: 'task-bg', tool_use_id: 'tool-bg', description: 'Long review', is_backgrounded: true, task_type: 'local_agent' }) }),
      event(3, 'turn_finished', { backend: 'claude', stopped: true }),
      // A patch without a status (the task moved to the background) changes nothing.
      event(4, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_updated', task_id: 'task-bg', patch: { is_backgrounded: true } }) })
    ]
    expect(subagentsFromEvents(running)[0].status).toBe('running')
    const [killed] = subagentsFromEvents([
      ...running,
      event(5, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_updated', task_id: 'task-bg', patch: { status: 'killed' } }) })
    ])
    expect(killed.status).toBe('killed')
    // A late patch cannot make an ended agent run again.
    const [still] = subagentsFromEvents([
      ...running,
      event(5, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_updated', task_id: 'task-bg', patch: { status: 'killed' } }) }),
      event(6, 'raw_event', { backend: 'claude', raw: JSON.stringify({ type: 'system', subtype: 'task_updated', task_id: 'task-bg', patch: { status: 'running' } }) })
    ])
    expect(still.status).toBe('killed')
  })

  it('uses a stopped parent turn only for a non-authoritative Claude fallback', () => {
    const tool = { id: 'claude-agent', name: 'Agent', input: { description: 'Audit the renderer' } }
    const agents = subagentsFromEvents([
      event(1, 'tool_started', { backend: 'claude', tool }),
      event(2, 'turn_finished', { backend: 'claude', stopped: true })
    ])
    expect(agents[0].status).toBe('stopped')
  })

  it('treats projected state as provider-neutral and keys it by child thread ID', () => {
    const tool = { id: 'spawn-1', name: 'spawn_agent', input: { task_name: 'lifecycle_audit' } }
    const agents = subagentsFromEvents([
      event(1, 'tool_started', { backend: 'codex', run_id: 'logical-run-1', tool }),
      event(2, 'subagent_state', {
        backend: 'codex',
        run_id: 'logical-run-1',
        subagent_id: 'child-thread-1',
        subagent_tool_id: 'spawn-1',
        subagent_name: 'Inspect lifecycle',
        subagent_kind: 'collaborator',
        subagent_status: 'pendingInit',
        subagent_provider_ref: 'child-thread-1'
      }),
      event(3, 'tool_finished', {
        backend: 'codex',
        run_id: 'logical-run-1',
        tool_id: 'spawn-1',
        tool,
        output: '{"task_name":"/root/lifecycle_audit"}'
      }),
      event(4, 'subagent_state', {
        backend: 'codex',
        run_id: 'logical-run-2',
        subagent_id: 'child-thread-1',
        subagent_tool_id: 'spawn-1',
        subagent_name: 'Inspect lifecycle',
        subagent_kind: 'collaborator',
        subagent_status: 'running',
        subagent_provider_ref: 'child-thread-1'
      })
    ])

    expect(agents).toHaveLength(1)
    expect(agents[0]).toMatchObject({
      key: 'codex:subagent:child-thread-1',
      id: 'child-thread-1',
      runId: 'logical-run-2',
      backend: 'codex',
      status: 'running',
      providerRef: 'child-thread-1'
    })
  })

  it('merges a cold-upgrade child snapshot with its prior Codex spawn card', () => {
    const tool = { id: 'spawn-legacy', name: 'spawn_agent', input: { task_name: 'lifecycle_audit' } }
    const agents = subagentsFromEvents([
      event(1, 'tool_started', { backend: 'codex', run_id: 'old-run', tool }),
      event(2, 'tool_finished', {
        backend: 'codex',
        run_id: 'old-run',
        tool_id: 'spawn-legacy',
        tool,
        output: '{"task_name":"/root/lifecycle_audit"}'
      }),
      event(10, 'subagent_state', {
        backend: 'codex',
        run_id: null,
        subagent_id: 'child-thread-1',
        subagent_tool_id: 'child-thread-1',
        subagent_name: 'Inspect lifecycle',
        subagent_status: 'running',
        subagent_provider_ref: 'child-thread-1'
      })
    ])

    expect(agents).toHaveLength(1)
    expect(agents[0]).toMatchObject({
      key: 'codex:subagent:child-thread-1',
      id: 'child-thread-1',
      name: 'Inspect lifecycle',
      status: 'running',
      providerRef: 'child-thread-1'
    })
  })

  it('preserves a new unmatched spawn after a cold-upgrade child snapshot', () => {
    const legacy = { id: 'spawn-legacy', name: 'spawn_agent', input: { task_name: 'legacy_audit' } }
    const fresh = { id: 'spawn-fresh', name: 'spawn_agent', input: { task_name: 'fresh_audit' } }
    const agents = subagentsFromEvents([
      event(1, 'tool_started', { backend: 'codex', run_id: 'old-run', tool: legacy }),
      event(2, 'tool_finished', {
        backend: 'codex',
        run_id: 'old-run',
        tool_id: 'spawn-legacy',
        tool: legacy,
        output: '{"task_name":"/root/legacy_audit"}'
      }),
      event(10, 'subagent_state', {
        backend: 'codex',
        run_id: null,
        subagent_id: 'legacy-child',
        subagent_tool_id: 'legacy-child',
        subagent_status: 'completed'
      }),
      event(11, 'tool_started', { backend: 'codex', run_id: 'new-run', tool: fresh }),
      event(12, 'tool_finished', {
        backend: 'codex',
        run_id: 'new-run',
        tool_id: 'spawn-fresh',
        tool: fresh,
        output: '{"task_name":"/root/fresh_audit"}'
      })
    ])

    expect(agents).toHaveLength(2)
    expect(agents.map(agent => agent.id)).toEqual(expect.arrayContaining(['legacy-child', 'spawn-fresh']))
    expect(agents.find(agent => agent.id === 'spawn-fresh')).toMatchObject({
      name: 'fresh_audit',
      status: 'running'
    })
  })

  it('applies an explicit targeted state update to only that child', () => {
    const state = (seq: number, childId: string, status: string): Event => event(seq, 'subagent_state', {
      backend: 'codex',
      subagent_id: childId,
      subagent_tool_id: childId,
      subagent_name: childId,
      subagent_status: status,
      subagent_provider_ref: childId
    })
    const agents = subagentsFromEvents([
      state(1, 'child-a', 'running'),
      state(2, 'child-b', 'running'),
      state(3, 'child-a', 'interrupted')
    ])
    const byId = new Map(agents.map(agent => [agent.id, agent]))

    expect(byId.get('child-a')?.status).toBe('stopped')
    expect(byId.get('child-b')?.status).toBe('running')
  })

  it('does not let a parent terminal event override authoritative Claude state', () => {
    const agents = subagentsFromEvents([
      event(1, 'subagent_state', {
        backend: 'claude',
        subagent_id: 'task-1',
        subagent_tool_id: 'tool-agent',
        subagent_status: 'running'
      }),
      event(2, 'turn_finished', { backend: 'claude', stopped: true })
    ])

    expect(agents[0].status).toBe('running')
  })

  it('ignores generic Codex coordination calls while preserving explicit spawned agents', () => {
    const operations = [
      'wait',
      'wait_agent',
      'list_agents',
      'sendInput',
      'send_message',
      'followup_task',
      'interrupt_agent',
      'resumeAgent',
      'closeAgent'
    ]
    const coordinationEvents = operations.map((description, index) => event(index + 2, 'tool_started', {
      tool: { id: `coordination-${index}`, name: 'Agent', input: { description } }
    }))
    const spawn = { id: 'spawn-1', name: 'spawn_agent', input: { task_name: 'real_audit' } }

    const agents = subagentsFromEvents([
      event(1, 'turn_started', { backend: 'codex' }),
      ...coordinationEvents,
      event(20, 'tool_started', { tool: spawn }),
      event(21, 'tool_finished', {
        tool_id: 'spawn-1',
        tool: spawn,
        output: '{"task_name":"/root/real_audit"}'
      })
    ], 'codex')

    expect(agents).toHaveLength(1)
    expect(agents[0]).toMatchObject({
      name: 'real_audit',
      backend: 'codex',
      status: 'running',
      providerRef: '/root/real_audit'
    })
  })

  it('uses the owning chat backend for provider events that omit backend metadata', () => {
    const tool = { id: 'tool-agent', name: 'Agent', input: { description: 'Audit the renderer' } }
    const agents = subagentsFromEvents([
      event(1, 'tool_started', { backend: undefined, tool })
    ], 'claude')

    expect(agents).toHaveLength(1)
    expect(agents[0]).toMatchObject({
      name: 'Audit the renderer',
      backend: 'claude',
      status: 'starting'
    })
  })

  it('keeps legacy Codex spawnAgent events while hiding legacy coordination calls', () => {
    const spawn = {
      id: 'legacy-spawn',
      name: 'Agent',
      input: { description: 'spawnAgent' }
    }
    const agents = subagentsFromEvents([
      event(1, 'tool_started', { backend: 'codex', tool: spawn }),
      event(2, 'tool_finished', {
        backend: 'codex',
        tool_id: 'legacy-spawn',
        tool: spawn,
        output: '{"task_name":"/root/legacy_audit"}'
      }),
      event(3, 'tool_started', {
        backend: 'codex',
        tool: { id: 'legacy-wait', name: 'Agent', input: { description: 'wait' } }
      })
    ], 'codex')

    expect(agents).toHaveLength(1)
    expect(agents[0]).toMatchObject({
      backend: 'codex',
      status: 'running',
      providerRef: '/root/legacy_audit'
    })
  })

  it('does not hide a Claude agent merely because its description is wait', () => {
    const agents = subagentsFromEvents([
      event(1, 'tool_started', {
        backend: 'claude',
        tool: { id: 'claude-wait', name: 'Agent', input: { description: 'wait' } }
      })
    ], 'claude')

    expect(agents).toHaveLength(1)
    expect(agents[0]).toMatchObject({
      backend: 'claude',
      name: 'wait',
      status: 'starting'
    })
  })

  it('keeps a useful agent path when a later projected preview contains AgentsDock context', () => {
    const agents = subagentsFromEvents([
      event(1, 'subagent_state', {
        backend: 'codex',
        subagent_id: 'child-1',
        subagent_name: '/root/crash_log_correlation',
        subagent_status: 'running'
      }),
      event(2, 'subagent_state', {
        backend: 'codex',
        subagent_id: 'child-1',
        subagent_name: '[AgentsDock context] You are responding through AgentsDock.',
        subagent_status: 'completed'
      })
    ])

    expect(agents).toHaveLength(1)
    expect(agents[0]).toMatchObject({
      name: '/root/crash_log_correlation',
      path: '/root/crash_log_correlation',
      status: 'completed'
    })
    expect(subagentDisplayName(agents[0])).toBe('Crash log correlation')
    expect(subagentDetailText(agents[0])).toBe('/root/crash_log_correlation')
    expect(agents[0].name).not.toContain('[AgentsDock context]')
  })

  it('keeps a useful spawn identity when a later projected name is only a provider placeholder', () => {
    const tool = { id: 'spawn-1', name: 'spawn_agent', input: { task_name: 'readonly_round2' } }
    const [agent] = subagentsFromEvents([
      event(1, 'tool_started', { backend: 'codex', tool }),
      event(2, 'tool_finished', {
        backend: 'codex',
        tool_id: 'spawn-1',
        tool,
        output: '{"task_name":"/root/readonly_round2"}'
      }),
      event(3, 'subagent_state', {
        backend: 'codex',
        subagent_id: 'child-1',
        subagent_tool_id: 'spawn-1',
        subagent_name: 'Codex subagent',
        subagent_status: 'running'
      })
    ])

    expect(agent).toMatchObject({
      name: 'readonly_round2',
      task: 'readonly_round2',
      path: '/root/readonly_round2'
    })
    expect(subagentDisplayName(agent)).toBe('Readonly round2')
    expect(subagentDetailText(agent)).toBe('/root/readonly_round2')
  })

  it('does not let a native child-thread placeholder outrank an authoritative agent path', () => {
    const tool = { id: 'spawn-1', name: 'spawn_agent', input: { task_name: 'child-thread-1' } }
    const [agent] = subagentsFromEvents([
      event(1, 'tool_started', { backend: 'codex', tool }),
      event(2, 'subagent_state', {
        backend: 'codex',
        subagent_id: 'child-thread-1',
        subagent_tool_id: 'spawn-1',
        subagent_name: '/root/readonly_round2',
        subagent_path: '/root/readonly_round2',
        subagent_status: 'running'
      })
    ])

    expect(agent).toMatchObject({
      task: 'child-thread-1',
      path: '/root/readonly_round2'
    })
    expect(subagentDisplayName(agent)).toBe('Readonly round2')
    expect(subagentDetailText(agent)).toBe('/root/readonly_round2')
    expect(subagentLogText(agent)).not.toContain('Task: child-thread-1')
  })

  it('updates a Claude task label from its authoritative task-started event', () => {
    const tool = {
      id: 'tool-agent',
      name: 'Agent',
      input: { description: 'Initial wrapper description', subagent_type: 'general-purpose' }
    }
    const [agent] = subagentsFromEvents([
      event(1, 'tool_started', { backend: 'claude', tool }),
      event(2, 'raw_event', {
        backend: 'claude',
        raw: JSON.stringify({
          type: 'system',
          subtype: 'task_started',
          task_id: 'task-1',
          tool_use_id: 'tool-agent',
          description: 'Authoritative task description',
          subagent_type: 'general-purpose',
          task_type: 'local_agent'
        })
      })
    ])

    expect(agent).toMatchObject({
      name: 'Authoritative task description',
      task: 'Authoritative task description'
    })
    expect(subagentDisplayName(agent)).toBe('Authoritative task description')
  })

  it('prefers the explicit task while retaining the authoritative nickname and path', () => {
    const state = event(1, 'subagent_state', {
      backend: 'codex',
      subagent_id: 'child-1',
      subagent_status: 'running'
    })
    Object.assign(state, {
      subagent_nickname: 'Leibniz the 2nd',
      subagent_path: '/root/readonly_round2',
      subagent_task: 'Investigate read-only files'
    })

    const [agent] = subagentsFromEvents([state])

    expect(agent).toMatchObject({
      name: 'Leibniz the 2nd',
      nickname: 'Leibniz the 2nd',
      path: '/root/readonly_round2',
      task: 'Investigate read-only files'
    })
    expect(subagentDisplayName(agent)).toBe('Investigate read-only files')
    expect(subagentDetailText(agent)).toBe('Leibniz the 2nd')
  })

  describe('Cursor task sub-agents', () => {
    const task = (seq: number, id: string, description: string): Event => event(seq, 'tool_started', {
      tool: { id, name: 'task', input: { description, prompt: 'Scan it.', subagentType: { unspecified: {} } } }
    })
    const returned = (seq: number, id: string, exitCode: number | null, output = '{"conversationSteps":[],"isBackground":false}'): Event => (
      event(seq, 'tool_finished', { tool_id: id, tool: { id, name: 'task' }, exit_code: exitCode, output })
    )
    const state = (seq: number, id: string, status: string, patch: Partial<Event> = {}): Event => event(seq, 'subagent_state', {
      id: `subagent:chat-1:run-1:${id}`, backend: 'cursor', subagent_id: id, subagent_tool_id: id,
      subagent_status: status, subagent_kind: 'generalPurpose', ...patch
    })
    const statuses = (events: Event[]) => Object.fromEntries(
      subagentsFromEvents(events, 'cursor').map(agent => [subagentDisplayName(agent), agent.status])
    )

    it('shows each task call as a sub-agent from the tool events alone, as an older server leaves them', () => {
      const events = [
        event(1, 'turn_started', { backend: 'cursor' }),
        task(2, 'call-a', 'Scan the server'), task(3, 'call-b', 'Scan the clients'), task(4, 'call-c', 'Scan the docs'),
        task(5, 'call-d', 'Scan in the background'), task(6, 'call-e', 'Scan the tests'),
        returned(7, 'call-a', 0), returned(8, 'call-b', 1, 'Cursor tool did not emit a completion event.'),
        // An intermediate status has no exit code, and a background start returns at once: both still run.
        returned(9, 'call-c', null, 'Cursor reports that the underlying task is still running.'),
        returned(10, 'call-d', 0, '{"conversationSteps":[],"agentId":"agent-d","isBackground":true}'),
        // The server's record of a call that was open when its turn was stopped.
        returned(11, 'call-e', 1, 'Cursor tool stopped before completion.')
      ]
      const agents = subagentsFromEvents(events, 'cursor')
      expect(agents.map(agent => [agent.backend, agent.runId, agent.kind])).toEqual(Array(5).fill(['cursor', 'run-1', 'agent']))
      expect(statuses(events)).toEqual({
        'Scan the server': 'completed', 'Scan the clients': 'failed', 'Scan the docs': 'starting', 'Scan in the background': 'running',
        'Scan the tests': 'stopped'
      })
      expect(agents.find(agent => agent.id === 'call-a')).toMatchObject({ startedAt: '2026-07-12T10:00:02Z', updatedAt: '2026-07-12T10:00:07Z', latestActivity: 'Subagent completed' })
      expect(agents.find(agent => agent.id === 'call-e')).toMatchObject({ latestActivity: 'Parent turn stopped' })
      // The sub-agents run inside the turn's CLI process: none outlives the turn, a background one included.
      expect(statuses([...events, event(12, 'turn_finished', { backend: 'cursor', exit_code: 0 })]))
        .toMatchObject({ 'Scan the docs': 'completed', 'Scan in the background': 'completed' })
      expect(statuses([...events, event(12, 'turn_finished', { backend: 'cursor', exit_code: 143, stopped: true })]))
        .toMatchObject({ 'Scan the server': 'completed', 'Scan the docs': 'stopped', 'Scan in the background': 'stopped' })
      // The same tool in a chat of another backend is not a sub-agent.
      expect(subagentsFromEvents(events.slice(1), 'claude')).toEqual([])
    })

    it('stops a background sub-agent at a turn_finished that reports a Stop, with or without a server state', () => {
      // A Claude background agent outlives a turn; a Cursor one runs inside the turn's CLI process.
      const events = [
        event(1, 'turn_started', { backend: 'cursor' }),
        task(2, 'call-a', 'Scan in the background'), task(3, 'call-b', 'Scan with a state'),
        // The reason alone marks work that was left running; a foreground sub-agent's is ..._UNSPECIFIED.
        returned(4, 'call-a', 0, '{"conversationSteps":[],"isBackground":false,"backgroundReason":"SUBAGENT_BACKGROUND_REASON_AGENT_REQUEST"}'),
        returned(5, 'call-b', 0, '{"conversationSteps":[],"isBackground":true}'),
        state(5, 'call-b', 'running', { subagent_name: 'Scan with a state', subagent_activity: 'Read: server/routes.py' })
      ]
      expect(statuses([...events.slice(0, 3), returned(4, 'call-a', 0, '{"conversationSteps":[],"isBackground":false,"backgroundReason":"SUBAGENT_BACKGROUND_REASON_UNSPECIFIED"}')]))
        .toMatchObject({ 'Scan in the background': 'completed' })
      const running = subagentsFromEvents(events, 'cursor')
      expect(running.map(agent => [agent.backend, agent.status])).toEqual([['cursor', 'running'], ['cursor', 'running']])
      expect(running.find(agent => agent.id === 'call-a')?.background).toBe(true)
      for (const stop of [event(6, 'turn_finished', { backend: 'cursor', exit_code: 143, stopped: true }), event(6, 'turn_stopped')]) {
        expect(statuses([...events, stop])).toEqual({ 'Scan in the background': 'stopped', 'Scan with a state': 'stopped' })
      }
    })

    it('takes the steps and the answer from the server state and applies a chat event that is newer than it', () => {
      const running = state(2, 'call-a', 'running', {
        subagent_name: 'Scan the server', subagent_activity: 'Read: server/routes.py', subagent_provider_ref: 'agent-a',
        subagent_started_at: '2026-07-12T10:00:02Z',
        subagent_log: [{ ts: '2026-07-12T10:00:02Z', text: 'Starting Scan the server' }, { ts: '2026-07-12T10:00:04Z', text: 'Read: server/routes.py' }]
      })
      const live = [event(1, 'turn_started', { backend: 'cursor' }), task(2, 'call-a', 'Scan the server'), running]
      const [agent, ...others] = subagentsFromEvents(live, 'cursor')
      expect(others).toEqual([])
      expect(agent).toMatchObject({
        id: 'call-a', backend: 'cursor', status: 'running', kind: 'generalPurpose', providerRef: 'agent-a',
        latestActivity: 'Read: server/routes.py', seq: 2
      })
      expect(agent.log.map(entry => entry.text)).toEqual(['Starting Scan the server', 'Read: server/routes.py'])

      // The call returned and the turn ended after the last snapshot: the chat's own events end the sub-agent.
      expect(statuses([...live, returned(5, 'call-a', 0)])).toEqual({ 'Scan the server': 'completed' })
      expect(statuses([...live, event(5, 'turn_finished', { backend: 'cursor', stopped: true })])).toEqual({ 'Scan the server': 'stopped' })

      // A state as new as the event is the server's reading of that event, in either order of arrival: the receipt
      // of a background start does not replace the step the state carries.
      const receipt = returned(5, 'call-a', 0, '{"conversationSteps":[],"isBackground":true}')
      const stepped = { ...running, seq: 5, subagent_activity: 'Grep: add_api_route' }
      for (const events of [[...live, receipt, stepped], [...live, stepped, receipt]]) {
        expect(subagentsFromEvents(events, 'cursor')[0]).toMatchObject({ status: 'running', latestActivity: 'Grep: add_api_route' })
      }
      const answered = state(5, 'call-a', 'completed', { subagent_name: 'Scan the server', subagent_activity: 'Subagent completed', subagent_summary: 'Found two routes.' })
      const [done] = subagentsFromEvents([...live, answered, returned(5, 'call-a', 0)], 'cursor')
      expect(done).toMatchObject({ status: 'completed', summary: 'Found two routes.', updatedAt: '2026-07-12T10:00:05Z' })
    })

    it('links resumed Cursor sub-agents across turns and consolidates them for session-wide summaries', () => {
      const events = [
        event(1, 'turn_started', { run_id: 'run-1', backend: 'cursor' }),
        event(2, 'tool_started', { run_id: 'run-1', backend: 'cursor', tool: { id: 'call-1', name: 'task', input: { description: 'Scan server' } } }),
        event(3, 'subagent_state', {
          run_id: 'run-1', backend: 'cursor', subagent_id: 'call-1', subagent_tool_id: 'call-1',
          subagent_name: 'Scan server', subagent_kind: 'generalPurpose', subagent_status: 'stopped',
          subagent_activity: 'Parent turn stopped', subagent_provider_ref: 'agent-a',
          subagent_started_at: '2026-07-12T10:00:02Z',
          subagent_log: [{ ts: '2026-07-12T10:00:02Z', text: 'Starting Scan server' }, { ts: '2026-07-12T10:00:03Z', text: 'Read: a.py' }]
        }),
        event(4, 'turn_finished', { run_id: 'run-1', backend: 'cursor', stopped: true }),
        event(5, 'turn_started', { run_id: 'run-2', backend: 'cursor' }),
        // Immediately on tool_started (before any 5s snapshot), input.resume links the two runs.
        event(6, 'tool_started', { run_id: 'run-2', backend: 'cursor', tool: { id: 'call-2', name: 'task', input: { description: 'Continue server scan', resume: 'agent-a' } } })
      ]
      const midResume = subagentsFromEvents(events, 'cursor')
      const run1Live = midResume.find(a => a.runId === 'run-1')!
      const run2Live = midResume.find(a => a.runId === 'run-2')!
      expect(run2Live.providerRef).toBe('agent-a')
      expect(run1Live).toMatchObject({ status: 'stopped', resumedByKey: run2Live.key, resumedByStatus: 'starting', continuationIndex: 1, continuationTotal: 2 })
      expect(run2Live).toMatchObject({ status: 'starting', resumedFromKey: run1Live.key, continuationIndex: 2, continuationTotal: 2 })
      expect(consolidateSubagents(midResume)).toHaveLength(1)
      expect(consolidateSubagents(midResume)[0]).toMatchObject({ key: 'cursor:provider:agent-a', status: 'starting', runCount: 2 })

      const completedEvents = [
        ...events,
        event(7, 'subagent_state', {
          run_id: 'run-2', backend: 'cursor', subagent_id: 'call-2', subagent_tool_id: 'call-2',
          subagent_name: 'Continue server scan', subagent_kind: 'generalPurpose', subagent_status: 'completed',
          subagent_activity: 'Subagent completed', subagent_summary: 'All routes scanned.',
          subagent_provider_ref: 'agent-a', subagent_started_at: '2026-07-12T10:00:06Z',
          subagent_log: [{ ts: '2026-07-12T10:00:06Z', text: 'Starting Continue server scan' }, { ts: '2026-07-12T10:00:07Z', text: 'Read: b.py' }]
        }),
        event(8, 'turn_finished', { run_id: 'run-2', backend: 'cursor', exit_code: 0 })
      ]
      const perTurn1 = subagentsForRun(completedEvents, 'cursor', 'run-1')
      const perTurn2 = subagentsForRun(completedEvents, 'cursor', 'run-2')
      expect(perTurn1).toHaveLength(1)
      expect(perTurn1[0]).toMatchObject({ status: 'stopped', resumedByKey: perTurn2[0].key, resumedByStatus: 'completed' })
      expect(perTurn2).toHaveLength(1)
      expect(perTurn2[0]).toMatchObject({ status: 'completed', resumedFromKey: perTurn1[0].key, summary: 'All routes scanned.' })
      expect(subagentLogText(perTurn2[0])).toContain('Run 2 of 2 · Resumed from an earlier turn')

      const consolidated = consolidateSubagents(subagentsFromEvents(completedEvents, 'cursor'))
      expect(consolidated).toHaveLength(1)
      expect(consolidated[0]).toMatchObject({
        key: 'cursor:provider:agent-a', backend: 'cursor', status: 'completed',
        runCount: 2, summary: 'All routes scanned.', startedAt: '2026-07-12T10:00:02Z'
      })
      const combinedText = subagentLogText(consolidated[0])
      expect(combinedText).toContain('2 runs (resumed)')
      expect(combinedText).toContain('--- Run 1 ---')
      expect(combinedText).toContain('Read: a.py')
      expect(combinedText).toContain('--- Run 2 (resumed) ---')
      expect(combinedText).toContain('Read: b.py')
    })

    it('bounds consolidated logs per run and sums active run durations without idle gaps (C3, C4)', () => {
      const log1 = Array.from({ length: 80 }, (_, idx) => ({ ts: '2026-07-12T10:00:05Z', text: `Run1 step ${idx + 1}` }))
      const log2 = Array.from({ length: 80 }, (_, idx) => ({ ts: '2026-07-13T09:00:10Z', text: `Run2 step ${idx + 1}` }))
      const events = [
        event(1, 'subagent_state', {
          run_id: 'run-1', backend: 'cursor', subagent_id: 'call-1', subagent_tool_id: 'call-1',
          subagent_name: 'Audit', subagent_kind: 'generalPurpose', subagent_status: 'stopped',
          subagent_provider_ref: 'agent-a', subagent_run_index: 0,
          subagent_started_at: '2026-07-12T10:00:00Z', ts: '2026-07-12T10:00:30Z',
          subagent_log: log1
        }),
        event(2, 'subagent_state', {
          run_id: 'run-2', backend: 'cursor', subagent_id: 'call-2', subagent_tool_id: 'call-2',
          subagent_name: 'Audit resumed', subagent_kind: 'generalPurpose', subagent_status: 'completed',
          subagent_provider_ref: 'agent-a', subagent_run_index: 1,
          subagent_started_at: '2026-07-13T09:00:00Z', ts: '2026-07-13T09:01:00Z',
          subagent_log: log2
        })
      ]
      const [merged] = consolidateSubagents(subagentsFromEvents(events, 'cursor'))
      const text = subagentLogText(merged)
      expect(text).toContain('--- Run 1 ---')
      expect(text).toContain('Run1 step 1')
      expect(text).toContain('Run1 step 80')
      expect(text).toContain('--- Run 2 (resumed) ---')
      expect(text).toContain('Run2 step 1')
      expect(text).toContain('Run2 step 80')
      // 30s + 60s = 90s, excluding the 23h overnight gap.
      expect(subagentActiveElapsedMs(merged)).toBe(90_000)

      // Active second run ticks from latestStartedAt plus prior active duration.
      const liveEvents = [
        events[0],
        { ...events[1], subagent_status: 'running', ts: '2026-07-13T09:00:10Z' }
      ]
      const [liveMerged] = consolidateSubagents(subagentsFromEvents(liveEvents, 'cursor'))
      expect(subagentActiveElapsedMs(liveMerged, Date.parse('2026-07-13T09:00:45Z'))).toBe(75_000)
    })

    it('uses same-turn continuation wording when resumed within the same turn (C5)', () => {
      const events = [
        event(1, 'turn_started', { run_id: 'run-1', backend: 'cursor' }),
        event(2, 'subagent_state', {
          run_id: 'run-1', backend: 'cursor', subagent_id: 'call-1', subagent_tool_id: 'call-1',
          subagent_name: 'Pass 1', subagent_kind: 'generalPurpose', subagent_status: 'completed',
          subagent_provider_ref: 'agent-same', subagent_run_index: 0,
          subagent_started_at: '2026-07-12T10:00:01Z'
        }),
        event(3, 'subagent_state', {
          run_id: 'run-1', backend: 'cursor', subagent_id: 'call-2', subagent_tool_id: 'call-2',
          subagent_name: 'Pass 2', subagent_kind: 'generalPurpose', subagent_status: 'completed',
          subagent_provider_ref: 'agent-same', subagent_run_index: 1,
          subagent_started_at: '2026-07-12T10:00:05Z'
        })
      ]
      const agents = subagentsFromEvents(events, 'cursor')
      const r1 = agents.find(a => a.id === 'call-1')!
      const r2 = agents.find(a => a.id === 'call-2')!
      expect(subagentLogText(r1)).toContain('Run 1 of 2 · Resumed later in this turn')
      expect(subagentLogText(r2)).toContain('Run 2 of 2 · Resumed earlier in this turn')
      setLocale('zh-CN')
      expect(subagentLogText(r1)).toContain('第 1/2 次运行 · 已在本轮后续恢复')
      expect(subagentLogText(r2)).toContain('第 2/2 次运行 · 续接自本轮此前调用')
    })

    it('uses server subagent_run_index when earlier records are missing and handles 3+ runs and out-of-order input (C8)', () => {
      // Out-of-order input with Run 1 aged out (only serverRunIndex 1 and 2 remain).
      const missingEarlier = [
        event(10, 'subagent_state', {
          run_id: 'run-3', backend: 'cursor', subagent_id: 'call-3', subagent_tool_id: 'call-3',
          subagent_name: 'Final pass', subagent_kind: 'generalPurpose', subagent_status: 'completed',
          subagent_provider_ref: 'agent-aged', subagent_run_index: 2,
          subagent_started_at: '2026-07-12T10:02:00Z'
        }),
        event(5, 'subagent_state', {
          run_id: 'run-2', backend: 'cursor', subagent_id: 'call-2', subagent_tool_id: 'call-2',
          subagent_name: 'Middle pass', subagent_kind: 'generalPurpose', subagent_status: 'stopped',
          subagent_provider_ref: 'agent-aged', subagent_run_index: 1,
          subagent_started_at: '2026-07-12T10:01:00Z'
        })
      ]
      const parsed = subagentsFromEvents(missingEarlier, 'cursor')
      const r2 = parsed.find(a => a.id === 'call-2')!
      const r3 = parsed.find(a => a.id === 'call-3')!
      expect(r2).toMatchObject({ continuationIndex: 2, continuationTotal: 3, resumedByKey: r3.key })
      expect(r2.resumedFromKey).toBeUndefined()
      expect(r3).toMatchObject({ continuationIndex: 3, continuationTotal: 3, resumedFromKey: r2.key })
      expect(r3.resumedByKey).toBeUndefined()
      expect(subagentLogText(r2)).toContain('Run 2 of 3 · Resumed from an earlier turn')
      const [merged] = consolidateSubagents(parsed)
      expect(merged).toMatchObject({ runCount: 3, continuationIndex: 3, continuationTotal: 3 })
      expect(subagentLogText(merged)).toContain('--- Run 2 (resumed) ---')
      expect(subagentLogText(merged)).toContain('--- Run 3 (resumed) ---')
      expect(subagentLogText(merged)).not.toContain('--- Run 1 ---')

      // Single surviving resumed record (run 1 aged out, only run 2 present).
      const [soloResumed] = subagentsFromEvents([missingEarlier[1]], 'cursor')
      expect(soloResumed).toMatchObject({ continuationIndex: 2, continuationTotal: 2 })
      expect(soloResumed.resumedFromKey).toBeUndefined()
      expect(subagentLogText(soloResumed)).toContain('Run 2 of 2 · Resumed from an earlier turn')

      // Full 3-run chain has both resumedFromKey and resumedByKey on the middle run.
      const threeRuns = [
        missingEarlier[0],
        event(1, 'subagent_state', {
          run_id: 'run-1', backend: 'cursor', subagent_id: 'call-1', subagent_tool_id: 'call-1',
          subagent_name: 'Initial pass', subagent_kind: 'generalPurpose', subagent_status: 'stopped',
          subagent_provider_ref: 'agent-aged', subagent_run_index: 0,
          subagent_started_at: '2026-07-12T10:00:00Z'
        }),
        missingEarlier[1]
      ]
      const full = subagentsFromEvents(threeRuns, 'cursor')
      const m = full.find(a => a.id === 'call-2')!
      expect(m).toMatchObject({
        continuationIndex: 2, continuationTotal: 3,
        resumedFromKey: full.find(a => a.id === 'call-1')!.key,
        resumedByKey: full.find(a => a.id === 'call-3')!.key,
        resumedByStatus: 'completed'
      })
    })

    it('never links empty/missing provider refs, non-Cursor equal refs, or unconfirmed failed resume ids', () => {
      const emptyRef = subagentsFromEvents([
        event(1, 'subagent_state', { run_id: 'run-1', backend: 'cursor', subagent_id: 'c1', subagent_status: 'stopped', subagent_provider_ref: '' }),
        event(2, 'subagent_state', { run_id: 'run-2', backend: 'cursor', subagent_id: 'c2', subagent_status: 'completed', subagent_provider_ref: '   ' }),
        event(3, 'subagent_state', { run_id: 'run-3', backend: 'cursor', subagent_id: 'c3', subagent_status: 'completed', subagent_provider_ref: null })
      ], 'cursor')
      for (const a of emptyRef) {
        expect(a.providerRef).toBeUndefined()
        expect(a.continuationTotal).toBeUndefined()
      }
      expect(consolidateSubagents(emptyRef)).toHaveLength(3)

      const claudeEqual = subagentsFromEvents([
        event(1, 'subagent_state', { run_id: 'run-1', backend: 'claude', subagent_id: 't1', subagent_status: 'completed', subagent_provider_ref: 'same-id' }),
        event(2, 'subagent_state', { run_id: 'run-2', backend: 'claude', subagent_id: 't2', subagent_status: 'completed', subagent_provider_ref: 'same-id' })
      ], 'claude')
      expect(claudeEqual.every(a => a.continuationTotal == null)).toBe(true)
      expect(consolidateSubagents(claudeEqual)).toHaveLength(2)

      const codexEqual = subagentsFromEvents([
        event(1, 'subagent_state', { run_id: 'run-1', backend: 'codex', subagent_id: 'x1', subagent_status: 'completed', subagent_provider_ref: 'same-id' }),
        event(2, 'subagent_state', { run_id: 'run-2', backend: 'codex', subagent_id: 'x2', subagent_status: 'completed', subagent_provider_ref: 'same-id' })
      ], 'codex')
      expect(codexEqual.every(a => a.continuationTotal == null)).toBe(true)
      expect(consolidateSubagents(codexEqual)).toHaveLength(2)

      // Two failed calls naming an id that no sub-agent actually has are NOT linked as "Resumed 2/2".
      const bogusFailed = subagentsFromEvents([
        event(1, 'turn_started', { run_id: 'run-1', backend: 'cursor' }),
        event(2, 'tool_started', { run_id: 'run-1', backend: 'cursor', tool: { id: 'f1', name: 'task', input: { description: 'Bogus 1', resume: 'no-such-agent' } } }),
        event(3, 'tool_finished', { run_id: 'run-1', backend: 'cursor', tool_id: 'f1', tool: { id: 'f1', name: 'task' }, exit_code: 1, output: 'not found' }),
        event(4, 'turn_started', { run_id: 'run-2', backend: 'cursor' }),
        event(5, 'tool_started', { run_id: 'run-2', backend: 'cursor', tool: { id: 'f2', name: 'task', input: { description: 'Bogus 2', resume: 'no-such-agent' } } }),
        event(6, 'tool_finished', { run_id: 'run-2', backend: 'cursor', tool_id: 'f2', tool: { id: 'f2', name: 'task' }, exit_code: 1, output: 'not found' })
      ], 'cursor')
      expect(bogusFailed).toHaveLength(2)
      expect(bogusFailed.every(a => a.providerRef == null && a.continuationTotal == null)).toBe(true)
    })

    it('omits N/M numbering on old-hub partial chains and mixed chains without serverRunIndex (C2)', () => {
      // Old hub (no subagent_run_index), >64 task calls so Run 1's record is absent; Runs 2 and 3 remain.
      const oldHubPartial = subagentsFromEvents([
        event(1, 'turn_started', { run_id: 'run-2', backend: 'cursor' }),
        event(2, 'tool_started', { run_id: 'run-2', backend: 'cursor', tool: { id: 'call-2', name: 'task', input: { description: 'Middle pass', resume: 'agent-old' } } }),
        event(3, 'subagent_state', {
          run_id: 'run-2', backend: 'cursor', subagent_id: 'call-2', subagent_tool_id: 'call-2',
          subagent_name: 'Middle pass', subagent_kind: 'generalPurpose', subagent_status: 'stopped',
          subagent_provider_ref: 'agent-old', subagent_started_at: '2026-07-12T10:01:00Z',
          subagent_log: [{ ts: '2026-07-12T10:01:02Z', text: 'Read: m.py' }]
        }),
        event(4, 'turn_started', { run_id: 'run-3', backend: 'cursor' }),
        event(5, 'tool_started', { run_id: 'run-3', backend: 'cursor', tool: { id: 'call-3', name: 'task', input: { description: 'Final pass', resume: 'agent-old' } } }),
        event(6, 'subagent_state', {
          run_id: 'run-3', backend: 'cursor', subagent_id: 'call-3', subagent_tool_id: 'call-3',
          subagent_name: 'Final pass', subagent_kind: 'generalPurpose', subagent_status: 'completed',
          subagent_provider_ref: 'agent-old', subagent_started_at: '2026-07-12T10:02:00Z',
          subagent_log: [{ ts: '2026-07-12T10:02:02Z', text: 'Read: f.py' }]
        })
      ], 'cursor')
      const old2 = oldHubPartial.find(a => a.id === 'call-2')!
      const old3 = oldHubPartial.find(a => a.id === 'call-3')!
      expect(old2).toMatchObject({ resumed: true, resumedByKey: old3.key, resumedByStatus: 'completed' })
      expect(old2.continuationIndex).toBeUndefined()
      expect(old2.continuationTotal).toBeUndefined()
      expect(old3).toMatchObject({ resumed: true, resumedFromKey: old2.key })
      expect(old3.continuationIndex).toBeUndefined()
      expect(old3.continuationTotal).toBeUndefined()
      expect(subagentLogText(old2)).toContain('Resumed from an earlier turn')
      expect(subagentLogText(old2)).not.toMatch(/Run \d+ of \d+/)
      expect(subagentLogText(old3)).toContain('Resumed from an earlier turn')
      expect(subagentLogText(old3)).not.toMatch(/Run \d+ of \d+/)

      const [oldMerged] = consolidateSubagents(oldHubPartial)
      expect(oldMerged.runCount).toBeUndefined()
      expect(oldMerged.consolidatedResumed).toBe(true)
      expect(subagentLogText(oldMerged)).toContain('Resumed across turns')
      expect(subagentLogText(oldMerged)).toContain('--- Resumed run ---')
      expect(subagentLogText(oldMerged)).not.toContain('--- Run 1 ---')
      expect(subagentLogText(oldMerged)).not.toContain('2 runs')

      // Old hub solo resumed record (run 1 absent, only run 2 present).
      const [soloOld] = subagentsFromEvents([
        event(1, 'turn_started', { run_id: 'run-2', backend: 'cursor' }),
        event(2, 'tool_started', { run_id: 'run-2', backend: 'cursor', tool: { id: 'call-2', name: 'task', input: { description: 'Solo resumed', resume: 'agent-solo' } } }),
        event(3, 'subagent_state', {
          run_id: 'run-2', backend: 'cursor', subagent_id: 'call-2', subagent_tool_id: 'call-2',
          subagent_name: 'Solo resumed', subagent_kind: 'generalPurpose', subagent_status: 'completed',
          subagent_provider_ref: 'agent-solo', subagent_started_at: '2026-07-12T10:01:00Z'
        })
      ], 'cursor')
      expect(soloOld.resumed).toBe(true)
      expect(soloOld.continuationIndex).toBeUndefined()
      expect(soloOld.continuationTotal).toBeUndefined()

      // Mixed hub (run 2 without subagent_run_index, run 3 with subagent_run_index=2):
      // run 2 must NOT claim "Run 1 of 3 · Resumed in a later turn".
      const mixed = subagentsFromEvents([
        event(3, 'subagent_state', {
          run_id: 'run-2', backend: 'cursor', subagent_id: 'call-2', subagent_tool_id: 'call-2',
          subagent_name: 'Old-hub pass', subagent_kind: 'generalPurpose', subagent_status: 'stopped',
          subagent_provider_ref: 'agent-mixed', subagent_started_at: '2026-07-12T10:01:00Z'
        }),
        event(6, 'subagent_state', {
          run_id: 'run-3', backend: 'cursor', subagent_id: 'call-3', subagent_tool_id: 'call-3',
          subagent_name: 'New-hub pass', subagent_kind: 'generalPurpose', subagent_status: 'completed',
          subagent_provider_ref: 'agent-mixed', subagent_run_index: 2, subagent_started_at: '2026-07-12T10:02:00Z'
        })
      ], 'cursor')
      const mix2 = mixed.find(a => a.id === 'call-2')!
      const mix3 = mixed.find(a => a.id === 'call-3')!
      expect(mix2.continuationIndex).toBeUndefined()
      expect(mix2.continuationTotal).toBeUndefined()
      expect(subagentLogText(mix2)).toContain('Resumed in a later turn')
      expect(subagentLogText(mix2)).not.toContain('Run 1 of 3')
      expect(mix3).toMatchObject({ continuationIndex: 3, continuationTotal: 3, resumed: true, resumedFromKey: mix2.key })
      const [mixedMerged] = consolidateSubagents(mixed)
      expect(mixedMerged.runCount).toBe(3)
      expect(subagentLogText(mixedMerged)).toContain('--- Run ---')
      expect(subagentLogText(mixedMerged)).toContain('--- Run 3 (resumed) ---')
      expect(subagentLogText(mixedMerged)).not.toContain('--- Run 1 ---')
    })

    it('keeps referentially stable per-backend cache entries when interleaved across mixed backends on one events array', () => {
      const mixedEvents: Event[] = [
        event(1, 'turn_started', { run_id: 'run-cursor', backend: 'cursor' }),
        event(2, 'subagent_state', {
          run_id: 'run-cursor', backend: 'cursor', subagent_id: 'cursor-call-1', subagent_tool_id: 'cursor-call-1',
          subagent_name: 'Cursor helper', subagent_kind: 'generalPurpose', subagent_status: 'completed',
          subagent_started_at: '2026-07-12T10:00:01Z'
        }),
        event(3, 'turn_started', { run_id: 'run-claude', backend: 'claude' }),
        event(4, 'tool_started', {
          run_id: 'run-claude', backend: 'claude',
          tool: { id: 'claude-call-1', name: 'Agent', input: { description: 'Claude helper', subagent_type: 'Explore' } }
        }),
        event(5, 'tool_finished', {
          run_id: 'run-claude', backend: 'claude', tool_id: 'claude-call-1',
          output: 'Done', exit_code: 0
        })
      ]
      const cursorFirst = subagentsForRun(mixedEvents, 'cursor', 'run-cursor')
      const claudeFirst = subagentsForRun(mixedEvents, 'claude', 'run-claude')
      const cursorSecond = subagentsForRun(mixedEvents, 'cursor', 'run-cursor')
      const claudeSecond = subagentsForRun(mixedEvents, 'claude', 'run-claude')
      expect(cursorFirst).toHaveLength(1)
      expect(claudeFirst).toHaveLength(1)
      expect(cursorSecond).toBe(cursorFirst)
      expect(claudeSecond).toBe(claudeFirst)
    })

    it('keeps two distinct Cursor subagents separate on a partial history page when one tool_started was truncated', () => {
      const agents = subagentsFromEvents([
        event(1, 'tool_started', {
          run_id: 'run-1', backend: 'cursor', tool_id: 'call-a',
          tool: { id: 'call-a', name: 'Task', input: { description: 'First task', subagent_type: 'explore' } }
        }),
        event(2, 'tool_finished', {
          run_id: 'run-1', backend: 'cursor', tool_id: 'call-a', exit_code: 0,
          tool: { id: 'call-a', name: 'Task' },
          output: JSON.stringify({ isBackground: true })
        }),
        // Task B's tool_started predates the partial history page; only its subagent_state is present.
        event(3, 'subagent_state', {
          run_id: 'run-1', backend: 'cursor', subagent_id: 'call-b', subagent_tool_id: 'call-b',
          subagent_name: 'Second task', subagent_kind: 'generalPurpose', subagent_status: 'completed',
          subagent_started_at: '2026-07-12T10:00:00Z'
        })
      ], 'cursor')
      expect(agents).toHaveLength(2)
      expect(agents.map(a => a.id).sort()).toEqual(['call-a', 'call-b'])
      expect(agents.find(a => a.id === 'call-a')).toMatchObject({ name: 'First task', status: 'running' })
      expect(agents.find(a => a.id === 'call-b')).toMatchObject({ name: 'Second task', status: 'completed' })
    })

    it('tracks Antigravity invoke_subagent and invoke_agent lifecycles cleanly', () => {
      const agents = subagentsFromEvents([
        event(1, 'tool_started', {
          run_id: 'run-g', backend: 'gemini', tool_id: 'call-1',
          tool: { id: 'call-1', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Codebase Researcher', Prompt: 'Scan repo' } }
        }),
        event(2, 'tool_finished', {
          run_id: 'run-g', backend: 'gemini', tool_id: 'call-1', exit_code: 0,
          tool: { id: 'call-1', name: 'invoke_subagent' }, output: 'Found 3 files'
        }),
        event(3, 'tool_started', {
          run_id: 'run-g', backend: 'gemini', tool_id: 'call-2',
          tool: { id: 'call-2', name: 'invoke_agent', input: { agent_name: 'code_explorer', prompt: 'Check callers' } }
        }),
        event(4, 'tool_finished', {
          run_id: 'run-g', backend: 'gemini', tool_id: 'call-2', exit_code: null,
          tool: { id: 'call-2', name: 'invoke_agent' }, output: 'Antigravity CLI stopped before reporting the tool result.'
        })
      ], 'gemini')
      expect(agents).toHaveLength(2)
      expect(agents.find(a => a.id === 'call-1')).toMatchObject({
        backend: 'gemini', name: 'Codebase Researcher', kind: 'research', status: 'completed'
      })
      expect(agents.find(a => a.id === 'call-2')).toMatchObject({
        backend: 'gemini', name: 'code_explorer', kind: 'code_explorer', status: 'stopped'
      })
    })

    it('keeps Antigravity invoke_subagent running on async launch receipt instead of completing in 0s', () => {
      const launchReceipt = 'Created the following subagent:\n{\n  "conversationId": "conv-sub-1"\n}\nThe subagent will send you a message when it has completed its task.'
      const liveAgents = subagentsFromEvents([
        event(1, 'tool_started', {
          run_id: 'run-agy', backend: 'gemini', tool_id: 'call-empty', ts: '2026-12-06T23:00:00Z',
          tool: { id: 'call-empty', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Reviewer A', Prompt: 'Audit' } }
        }),
        event(2, 'tool_finished', {
          run_id: 'run-agy', backend: 'gemini', tool_id: 'call-empty', ts: '2026-12-06T23:00:00Z', exit_code: 0,
          tool: { id: 'call-empty', name: 'invoke_subagent' }, output: ''
        }),
        event(3, 'tool_started', {
          run_id: 'run-agy', backend: 'gemini', tool_id: 'call-json', ts: '2026-12-06T23:00:01Z',
          tool: { id: 'call-json', name: 'invoke_subagent', input: { TypeName: 'self', Role: 'Fix Worker', Prompt: 'Fix' } }
        }),
        event(4, 'tool_finished', {
          run_id: 'run-agy', backend: 'gemini', tool_id: 'call-json', ts: '2026-12-06T23:00:01Z', exit_code: 0,
          tool: { id: 'call-json', name: 'invoke_subagent' }, output: launchReceipt
        }),
      ], 'gemini')

      expect(liveAgents).toHaveLength(2)
      expect(liveAgents.find(a => a.id === 'call-empty')).toMatchObject({
        backend: 'gemini', name: 'Reviewer A', status: 'running', background: true
      })
      expect(liveAgents.find(a => a.id === 'call-json')).toMatchObject({
        backend: 'gemini', name: 'Fix Worker', status: 'running', background: true, providerRef: 'conv-sub-1'
      })

      // Mid-turn authoritative subagent_state binds via conversationId without affecting sibling
      const midTurn = subagentsFromEvents([
        event(1, 'tool_started', {
          run_id: 'run-agy', backend: 'gemini', tool_id: 'call-empty', ts: '2026-12-06T23:00:00Z',
          tool: { id: 'call-empty', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Reviewer A', Prompt: 'Audit' } }
        }),
        event(2, 'tool_finished', {
          run_id: 'run-agy', backend: 'gemini', tool_id: 'call-empty', ts: '2026-12-06T23:00:00Z', exit_code: 0,
          tool: { id: 'call-empty', name: 'invoke_subagent' }, output: ''
        }),
        event(3, 'tool_started', {
          run_id: 'run-agy', backend: 'gemini', tool_id: 'call-json', ts: '2026-12-06T23:00:01Z',
          tool: { id: 'call-json', name: 'invoke_subagent', input: { TypeName: 'self', Role: 'Fix Worker', Prompt: 'Fix' } }
        }),
        event(4, 'tool_finished', {
          run_id: 'run-agy', backend: 'gemini', tool_id: 'call-json', ts: '2026-12-06T23:00:01Z', exit_code: 0,
          tool: { id: 'call-json', name: 'invoke_subagent' }, output: launchReceipt
        }),
        event(5, 'subagent_state', {
          run_id: 'run-agy', backend: 'gemini', ts: '2026-12-06T23:02:01Z',
          subagent_id: 'conv-sub-1', subagent_status: 'completed', subagent_summary: 'All fixes verified'
        }),
      ], 'gemini')

      expect(midTurn.find(a => a.id === 'conv-sub-1')).toMatchObject({
        status: 'completed', summary: 'All fixes verified', updatedAt: '2026-12-06T23:02:01Z'
      })
      expect(subagentActiveElapsedMs(midTurn.find(a => a.id === 'conv-sub-1')!)).toBe(120_000)
      expect(midTurn.find(a => a.id === 'call-empty')).toMatchObject({ status: 'running' })

      // Non-authoritative sibling completes at turn_finished with real elapsed duration (not 0s)
      const ended = subagentsFromEvents([
        event(1, 'tool_started', {
          run_id: 'run-agy', backend: 'gemini', tool_id: 'call-empty', ts: '2026-12-06T23:00:00Z',
          tool: { id: 'call-empty', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Reviewer A', Prompt: 'Audit' } }
        }),
        event(2, 'tool_finished', {
          run_id: 'run-agy', backend: 'gemini', tool_id: 'call-empty', ts: '2026-12-06T23:00:00Z', exit_code: 0,
          tool: { id: 'call-empty', name: 'invoke_subagent' }, output: ''
        }),
        event(3, 'turn_finished', {
          run_id: 'run-agy', backend: 'gemini', ts: '2026-12-06T23:05:00Z', exit_code: 0
        }),
      ], 'gemini')
      expect(ended[0]).toMatchObject({ status: 'completed', updatedAt: '2026-12-06T23:05:00Z' })
      expect(subagentActiveElapsedMs(ended[0])).toBe(300_000)
    })

    it('reconciles parallel Gemini subagents via subagent_tool_id and closes stale running state on turn end', () => {
      const mid = subagentsFromEvents([
        event(1, 'tool_started', {
          run_id: 'run-par', backend: 'gemini', tool_id: 'call-1', ts: '2026-12-09T09:31:51Z',
          tool: { id: 'call-1', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Auditor 1', Prompt: 'A1' } }
        }),
        event(2, 'tool_finished', {
          run_id: 'run-par', backend: 'gemini', tool_id: 'call-1', ts: '2026-12-09T09:31:51Z', exit_code: 0,
          tool: { id: 'call-1', name: 'invoke_subagent' }, output: ''
        }),
        event(3, 'tool_started', {
          run_id: 'run-par', backend: 'gemini', tool_id: 'call-2', ts: '2026-12-09T09:31:52Z',
          tool: { id: 'call-2', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Auditor 2', Prompt: 'A2' } }
        }),
        event(4, 'tool_finished', {
          run_id: 'run-par', backend: 'gemini', tool_id: 'call-2', ts: '2026-12-09T09:31:52Z', exit_code: 0,
          tool: { id: 'call-2', name: 'invoke_subagent' }, output: ''
        }),
        event(5, 'subagent_state', {
          run_id: 'run-par', backend: 'gemini', ts: '2026-12-09T09:32:10Z',
          subagent_id: 'conv-1', subagent_tool_id: 'call-1', subagent_name: 'Auditor 1',
          subagent_kind: 'research', subagent_status: 'running', subagent_activity: 'read_file: store.rs',
          subagent_started_at: '2026-12-09T09:31:51Z',
        }),
        event(6, 'subagent_state', {
          run_id: 'run-par', backend: 'gemini', ts: '2026-12-09T09:32:12Z',
          subagent_id: 'conv-2', subagent_tool_id: 'call-2', subagent_name: 'Auditor 2',
          subagent_kind: 'research', subagent_status: 'running', subagent_activity: 'run_command: git log',
          subagent_started_at: '2026-12-09T09:31:52Z',
        }),
        event(7, 'subagent_state', {
          run_id: 'run-par', backend: 'gemini', ts: '2026-12-09T09:35:51Z',
          subagent_id: 'conv-1', subagent_tool_id: 'call-1', subagent_name: 'Auditor 1',
          subagent_kind: 'research', subagent_status: 'completed', subagent_summary: '23 findings sent',
          subagent_started_at: '2026-12-09T09:31:51Z',
        }),
      ], 'gemini')

      expect(mid).toHaveLength(2)
      expect(mid.find(a => a.id === 'conv-1')).toMatchObject({
        status: 'completed', name: 'Auditor 1', summary: '23 findings sent', updatedAt: '2026-12-09T09:35:51Z'
      })
      expect(subagentActiveElapsedMs(mid.find(a => a.id === 'conv-1')!)).toBe(240_000)
      expect(mid.find(a => a.id === 'conv-2')).toMatchObject({
        status: 'running', name: 'Auditor 2', latestActivity: 'run_command: git log'
      })

      // If turn stops while conv-2's last subagent_state was running, turn_stopped closes conv-2 without overwriting conv-1.
      const stopped = subagentsFromEvents([
        event(1, 'tool_started', {
          run_id: 'run-par', backend: 'gemini', tool_id: 'call-1', ts: '2026-12-09T09:31:51Z',
          tool: { id: 'call-1', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Auditor 1', Prompt: 'A1' } }
        }),
        event(2, 'tool_started', {
          run_id: 'run-par', backend: 'gemini', tool_id: 'call-2', ts: '2026-12-09T09:31:52Z',
          tool: { id: 'call-2', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Auditor 2', Prompt: 'A2' } }
        }),
        event(3, 'subagent_state', {
          run_id: 'run-par', backend: 'gemini', ts: '2026-12-09T09:35:51Z',
          subagent_id: 'conv-1', subagent_tool_id: 'call-1', subagent_status: 'completed', subagent_summary: '23 findings sent',
        }),
        event(4, 'subagent_state', {
          run_id: 'run-par', backend: 'gemini', ts: '2026-12-09T09:35:52Z',
          subagent_id: 'conv-2', subagent_tool_id: 'call-2', subagent_status: 'running', subagent_activity: 'Still scanning',
        }),
        event(5, 'turn_stopped', {
          run_id: 'run-par', backend: 'gemini', ts: '2026-12-09T09:36:00Z',
        }),
      ], 'gemini')

      expect(stopped.find(a => a.id === 'conv-1')?.status).toBe('completed')
      expect(stopped.find(a => a.id === 'conv-2')?.status).toBe('stopped')
    })
  })
})
