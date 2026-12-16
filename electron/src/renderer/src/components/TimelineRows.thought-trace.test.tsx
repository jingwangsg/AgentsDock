import { cleanup, fireEvent, render } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { Event } from '@shared/types'
import { setLocale } from '@shared/i18n'
import { projectTimeline, renderTimelineItems, settleInactiveTimelineItems, type RenderTimelineItem } from '../lib/timeline'
import { setReasoningDisplay } from '../lib/reasoning-display'
import { useAppStore } from '../store/app-store'
import { TimelineRowView } from './TimelineRows'

const event = (seq: number, type: string, extra: Partial<Event> = {}): Event => ({
  id: `event-${seq}`, session_id: 'chat-1', seq, type, ts: `2026-11-29T09:00:${String(seq).padStart(2, '0')}Z`, ...extra
})

// One turn per chat, in the events that chat's server writes.
const chats = [
  { name: 'Cursor', backend: 'cursor' as const, thought: {}, native: {} },
  // A server from before 2026-11-28: every Cursor thought is commentary without a backend.
  { name: 'Cursor on an older server', backend: 'cursor' as const, thought: { phase: 'commentary' }, native: {} },
  { name: 'Antigravity', backend: 'gemini' as const, thought: { phase: 'summary' }, native: { backend: 'gemini' as const } },
  { name: 'Claude', backend: 'claude' as const, thought: {}, native: {} }
]

function turn({ backend, thought, native }: typeof chats[number]) {
  const live = { ...native, run_id: 'run-live' }
  const next = { ...native, run_id: 'run-next' }
  const item = (seq: number) => backend === 'gemini' ? { item_id: `thought-${seq}`, reasoning_after_seq: seq - 1 } : {}
  const tool = { id: 'tool-1', name: 'shell' }
  const running = [
    event(1, 'turn_started', { ...live, backend, prompt: 'Do the task' }),
    event(2, 'reasoning_summary', { ...live, ...thought, ...item(2), text: '**Planning**\n\nFirst thought.' }),
    event(3, 'tool_started', { ...live, tool }),
    event(4, 'tool_finished', { ...live, tool, tool_id: tool.id, output: 'ok' }),
    // Claude's own text between tool calls. It is not a thought: the running activity shows it as text.
    ...(backend === 'claude' ? [event(5, 'reasoning_summary', { ...live, backend, phase: 'commentary', text: 'The first check passed.' })] : []),
    event(6, 'reasoning_summary', { ...live, ...thought, ...item(6), text: '**Checking**\n\nSecond thought.' })
  ]
  const stopped = event(9, 'turn_finished', { ...live, backend, stopped: true, result_text: '' })
  const queued = [
    ...running,
    event(7, 'turn_queued', { backend, queued_id: 'queued-1', prompt: 'Change direction' }),
    event(8, 'reasoning_summary', { ...live, ...thought, ...item(8), ...(backend === 'gemini' ? { partial: true } : {}), text: '**Late**\n\nThought flushed by the interruption.' })
  ]
  const answer = backend === 'claude'
    ? event(7, 'reasoning_summary', { ...live, backend, phase: 'commentary', text: 'The answer.' })
    : event(7, 'assistant_text', { ...live, text: 'The answer.', ...(backend === 'gemini' ? { delta: true, item_id: 'text-7' } : {}) })
  return {
    running,
    stopped: [...running, stopped],
    queued,
    sentNow: [
      ...queued, stopped,
      event(10, 'turn_queue_run_now', { backend, queued_id: 'queued-1' }),
      event(11, 'turn_started', { ...next, backend, queued_id: 'queued-1', steer_interrupted_run_id: 'run-live', prompt: 'Change direction' })
    ],
    settled: [...running, answer, event(8, 'turn_finished', { ...live, backend, result_text: 'The answer.' })]
  }
}

/** The rows the timeline displays: a chat with no running turn settles its rows. `backend` is the chat's current one. */
const rows = (events: Event[], live: boolean, backend?: Event['backend']) => {
  const items = renderTimelineItems(projectTimeline(events, [], { backend }))
  return live ? items : settleInactiveTimelineItems(items)
}
const activities = (items: RenderTimelineItem[]) => <>{items.filter(item => item.kind === 'progress').map(item => (
  <div key={item.key} data-activity={item.key}>
    <TimelineRowView item={item} sessionId="chat-1" profileScope={null} onFindFile={() => {}} pinnedItemIds={new Set()} />
  </div>
))}</>
/** What the activity of `run-live` lays out, in order: text, one-line thoughts, tool groups. */
const shown = (container: HTMLElement) => [...container.querySelectorAll('[data-activity="turn:run-live:activity"] ol.trace-activity > li')].map(entry => {
  // An Antigravity thought is placed half a step after the event it started on.
  const seq = Math.ceil(Number(entry.getAttribute('data-event-seq')))
  return entry.classList.contains('commentary') ? `text:${seq}`
    : entry.classList.contains('reasoning') ? `${entry.querySelector('.trace-reasoning-body') ? 'open thought' : 'thought'}:${seq}`
      : 'tools'
})
const identity = (items: RenderTimelineItem[]) => items.map(item => `${item.kind}:${item.key}`)

beforeEach(() => {
  setReasoningDisplay('compact')
  setLocale('en')
  Object.defineProperty(window, 'agentsDock', { configurable: true, value: { timeline: { trace: vi.fn().mockResolvedValue({ events: [], has_more: false, next_after: null }) } } })
})
afterEach(cleanup)

describe.each(chats)('thoughts of a $name chat', chat => {
  const cuts = turn(chat)
  const interim = chat.backend === 'claude' ? ['text:5'] : []
  beforeEach(() => useAppStore.setState({ sessions: [{ id: 'chat-1', title: chat.name, backend: chat.backend }], snapshots: {} }))

  it('are one line each inside the running activity, never text', () => {
    const { container } = render(activities(rows(cuts.running, true)))
    expect(shown(container)).toEqual(chat.backend === 'claude'
      ? ['thought:2', 'tools', 'text:5', 'thought:6']
      : ['thought:2', 'tools', 'thought:6'])
  })

  it('stay out of the text and keep the live trace open when Stop ends the turn, and no row changes place', () => {
    const before = rows(cuts.running, true)
    const view = render(activities(before))
    const beforeShown = shown(view.container)
    const after = rows(cuts.stopped, false)
    view.rerender(activities(after))
    // Stopping before a final answer leaves the live trace open (thoughts stay one-line thoughts, never text).
    expect(shown(view.container)).toEqual(beforeShown)
    const toggle = view.container.querySelector<HTMLButtonElement>('.run-activity-summary')!
    expect(toggle).toHaveTextContent('You stopped after')
    expect(toggle).toHaveAttribute('aria-expanded', 'true')
    expect(identity(after)).toEqual(identity(before))
    // Manual collapse folds the trace cleanly; only text that was text stays laid out.
    fireEvent.click(toggle)
    expect(shown(view.container)).toEqual(interim)
  })

  it('stay out of the text and keep the live trace open when Send now interrupts the turn, and no row above the new message changes place', () => {
    const before = rows(cuts.queued, true)
    const view = render(activities(before))
    const beforeShown = shown(view.container)
    const after = rows(cuts.sentNow, true)
    view.rerender(activities(after))
    expect(shown(view.container)).toEqual(beforeShown)
    const toggle = view.container.querySelector<HTMLButtonElement>('[data-activity="turn:run-live:activity"] .run-activity-summary')!
    expect(toggle).toHaveAttribute('aria-expanded', 'true')
    expect(identity(after)).toEqual([...identity(before), 'message:turn:run-next:user:event-11'])
    fireEvent.click(toggle)
    expect(shown(view.container)).toEqual(interim)
  })

  it('are folded with the activity when the turn completes, and the answer is a message', () => {
    const view = render(activities(rows(cuts.running, true)))
    const settled = rows(cuts.settled, false)
    view.rerender(activities(settled))
    expect(view.container.querySelector('.trace-details')).toBeNull()
    const answer = settled.at(-1)
    expect(answer).toMatchObject({ kind: 'message', role: 'assistant' })
    expect(answer?.kind === 'message' && answer.events.at(-1)).toMatchObject(chat.backend === 'claude' ? { result_text: 'The answer.' } : { text: 'The answer.' })
  })
})

describe('commentary that is not a Cursor thought', () => {
  const run = { run_id: 'run-live' }
  const start = event(1, 'turn_started', { ...run, prompt: 'Go' })

  it("keeps the server's own Cursor notice as text", () => {
    useAppStore.setState({ sessions: [{ id: 'chat-1', title: 'Cursor', backend: 'cursor' }], snapshots: {} })
    const notice = event(2, 'reasoning_summary', { ...run, backend: 'cursor', phase: 'commentary', text: 'The turn is retried in 30 seconds.' })
    const { container } = render(activities(rows([{ ...start, backend: 'cursor' }, notice], true)))
    expect(shown(container)).toEqual(['text:2'])
  })

  it('uses the newer tool headline in collapsed trace preview after a Cursor retry notice resumes', () => {
    useAppStore.setState({ sessions: [{ id: 'chat-1', title: 'Cursor', backend: 'cursor' }], snapshots: {} })
    const notice = event(2, 'reasoning_summary', { ...run, backend: 'cursor', phase: 'commentary', text: "Cursor's service returned CANCELED. The turn is retried in 30 seconds." })
    const tool = event(3, 'tool_started', { ...run, tool: { id: 'tool-1', name: 'Bash', input: { command: 'cargo test --release' } } })
    const waiting = render(
      <TimelineRowView
        item={{ kind: 'trace', id: 'trace-wait', key: 'trace-wait', seq: 2, events: [notice], promotedCommentaryIds: [], active: false }}
        sessionId="chat-1"
        profileScope={null}
        onFindFile={() => {}}
        pinnedItemIds={new Set()}
      />
    )
    expect(waiting.container.querySelector('.trace-summary-preview')?.textContent).toContain('CANCELED')
    const resumed = render(
      <TimelineRowView
        item={{ kind: 'trace', id: 'trace-resumed', key: 'trace-resumed', seq: 2, events: [notice, tool], promotedCommentaryIds: [], active: false }}
        sessionId="chat-1"
        profileScope={null}
        onFindFile={() => {}}
        pinnedItemIds={new Set()}
      />
    )
    expect(resumed.container.querySelector('.trace-summary-preview')?.textContent).toContain('cargo test --release')
    expect(resumed.container.querySelector('.trace-summary-preview')?.textContent).not.toContain('CANCELED')
  })

  it('keeps commentary of a Codex chat as text', () => {
    useAppStore.setState({ sessions: [{ id: 'chat-1', title: 'Codex', backend: 'codex' }], snapshots: {} })
    const update = event(2, 'reasoning_summary', { ...run, phase: 'commentary', text: 'Checking the build.' })
    const { container } = render(activities(rows([{ ...start, backend: 'codex' }, update], true)))
    expect(shown(container)).toEqual(['text:2'])
  })
})

describe('a loaded trace page of an older Cursor server', () => {
  it('lists the stored thoughts as thoughts', async () => {
    useAppStore.setState({ sessions: [{ id: 'chat-1', title: 'Cursor', backend: 'cursor' }], snapshots: {} })
    const cuts = turn(chats[1])
    // The page holds the same events as the server stored them, and one the timeline window did not have.
    const earlier = event(0, 'reasoning_summary', { run_id: 'run-live', phase: 'commentary', text: '**Reading**\n\nEarlier thought.' })
    const trace = vi.fn().mockResolvedValue({ events: [earlier, ...cuts.running.slice(1)], has_more: false, next_after: null })
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: { timeline: { trace } } })
    const view = render(activities(rows(cuts.stopped, false)))
    expect(shown(view.container)).toEqual([])
    view.container.querySelector<HTMLButtonElement>('.run-activity-summary')!.click()
    await vi.waitFor(() => expect(shown(view.container)).toEqual(['thought:0', 'tools', 'thought:6']))
    expect(trace).toHaveBeenCalledOnce()
    expect(view.container.querySelector('.trace-commentary')).toBeNull()
  })
})

describe('a turn is read by its own backend, not by the chat\'s current one', () => {
  const run = { run_id: 'run-live' }
  const update = (seq: number, extra: Partial<Event> = {}) => event(seq, 'reasoning_summary', { ...run, phase: 'commentary', text: `Update ${seq}.`, ...extra })

  it('keeps the commentary of a Codex turn as text in a chat that is a Cursor chat now', () => {
    useAppStore.setState({ sessions: [{ id: 'chat-1', title: 'Switched', backend: 'cursor' }], snapshots: {} })
    const { container } = render(activities(rows([event(1, 'turn_started', { ...run, backend: 'codex', prompt: 'Go' }), update(2)], true, 'cursor')))
    expect(shown(container)).toEqual(['text:2'])
  })

  it('keeps an older server\'s Cursor thought a thought in a chat that is a Claude chat now', () => {
    useAppStore.setState({ sessions: [{ id: 'chat-1', title: 'Switched', backend: 'claude' }], snapshots: {} })
    const { container } = render(activities(rows([event(1, 'turn_started', { ...run, backend: 'cursor', prompt: 'Go' }), update(2)], true, 'claude')))
    expect(shown(container)).toEqual(['thought:2'])
  })

  it('reads a run whose start is outside the window by the chat\'s backend', () => {
    useAppStore.setState({ sessions: [{ id: 'chat-1', title: 'Cursor', backend: 'cursor' }], snapshots: {} })
    const { container } = render(activities(rows([update(2)], true, 'cursor')))
    expect(shown(container)).toEqual(['thought:2'])
  })

  it('reads a loaded trace page of a Cursor turn as thoughts in a chat that is a Claude chat now', async () => {
    useAppStore.setState({ sessions: [{ id: 'chat-1', title: 'Switched', backend: 'claude' }], snapshots: {} })
    const cuts = turn(chats[1])
    const trace = vi.fn().mockResolvedValue({ events: cuts.running.slice(1), has_more: false, next_after: null })
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: { timeline: { trace } } })
    const view = render(activities(rows(cuts.stopped, false, 'claude')))
    view.container.querySelector<HTMLButtonElement>('.run-activity-summary')!.click()
    await vi.waitFor(() => expect(shown(view.container)).toEqual(['thought:2', 'tools', 'thought:6']))
    expect(view.container.querySelector('.trace-commentary')).toBeNull()
  })

  it('keeps a thought that the older server stamped before the text item it follows', () => {
    useAppStore.setState({ sessions: [{ id: 'chat-1', title: 'Cursor', backend: 'cursor' }], snapshots: {} })
    const tool = { id: 'tool-1', name: 'shell' }
    const items = rows([
      event(1, 'turn_started', { ...run, backend: 'cursor', prompt: 'Go' }),
      event(2, 'assistant_text', { ...run, text: 'A first result.' }),
      // Read as commentary, the earlier time put it before the text; as a thought it was then outside both activities.
      update(3, { ts: '2026-11-29T09:00:01Z', text: '**Checking**\n\nA thought after the first result.' }),
      event(4, 'tool_started', { ...run, tool }),
      event(5, 'tool_finished', { ...run, tool, tool_id: tool.id, output: 'ok' })
    ], true, 'cursor')
    const { container } = render(activities(items))
    expect([...container.querySelectorAll('ol.trace-activity > li.reasoning')].map(entry => Number(entry.getAttribute('data-event-seq')))).toEqual([3])
    expect(container.querySelector('.trace-commentary')).toBeNull()
  })
})

describe('Long assistant replies', () => {
  it('shows the last section of a single Cursor reply without expanding a preview', () => {
    const text = `${'正文'.repeat(3300)}\n\n## 最后一节\n\n结论。`
    const events = [
      event(1, 'turn_started', { run_id: 'r1', backend: 'cursor', prompt: 'Write long' }),
      event(2, 'assistant_text', { run_id: 'r1', backend: 'cursor', text }),
      event(3, 'turn_finished', { run_id: 'r1', backend: 'cursor', result_text: text })
    ]
    const reply = rows(events, false, 'cursor').find(item => item.kind === 'message' && item.role === 'assistant')!
    const { container } = render(
      <TimelineRowView item={reply} sessionId="chat-1" profileScope={null} onFindFile={() => {}} pinnedItemIds={new Set()} />
    )
    expect(container.querySelector('.message-parts h2')?.textContent).toBe('最后一节')
    expect(container.querySelector('.message-parts')?.textContent).toContain('结论。')
    expect(container.querySelector('.fold-notice')).toBeNull()
  })

  it('renders all lines of a multi-part Antigravity reply as one Markdown document', () => {
    useAppStore.setState({ sessions: [{ id: 'chat-1', title: 'Antigravity', backend: 'gemini' }], snapshots: {} })
    const partA = Array.from({ length: 45 }, (_, i) => `Line A-${i + 1}`).join('\n')
    const partB = Array.from({ length: 45 }, (_, i) => `Line B-${i + 1}`).join('\n')
    const events = [
      event(1, 'turn_started', { run_id: 'r1', backend: 'gemini', prompt: 'Write long' }),
      event(2, 'assistant_text', { run_id: 'r1', backend: 'gemini', delta: true, item_id: 'g-1', text: `${partA}\n` }),
      event(3, 'assistant_text', { run_id: 'r1', backend: 'gemini', delta: true, item_id: 'g-2', text: partB }),
      event(4, 'turn_finished', { run_id: 'r1', backend: 'gemini', result_text: `${partA}\n${partB}` })
    ]
    const messageRow = rows(events, false, 'gemini').find(item => item.kind === 'message' && item.role === 'assistant')!
    const { container } = render(
      <TimelineRowView item={messageRow} sessionId="chat-1" profileScope={null} onFindFile={() => {}} pinnedItemIds={new Set()} />
    )
    expect(container.querySelectorAll('.message-parts > .markdown')).toHaveLength(1)
    expect(container.querySelector('.message-parts')?.textContent).toContain('Line B-45')
    expect(container.querySelector('.fold-notice')).toBeNull()
  })
})

describe('Antigravity UI parity with Cursor, Claude, and Codex', () => {
  it('shows Antigravity run_command headline in collapsed trace preview and renders invoke_subagent rows under RunActivity', () => {
    const runEvents = [
      event(1, 'turn_started', { run_id: 'r2', backend: 'gemini', prompt: 'Inspect' }),
      event(2, 'tool_started', {
        run_id: 'r2', backend: 'gemini', tool_id: 'sub-1',
        tool: { id: 'sub-1', name: 'invoke_subagent', input: { TypeName: 'research', Role: 'Repo Scout', Prompt: 'Scan' } }
      }),
      event(3, 'tool_finished', {
        run_id: 'r2', backend: 'gemini', tool_id: 'sub-1', exit_code: 0,
        tool: { id: 'sub-1', name: 'invoke_subagent' }, output: 'Done'
      })
    ]
    useAppStore.setState({
      sessions: [{ id: 'chat-1', title: 'Antigravity', backend: 'gemini' }],
      snapshots: {
        'chat-1': {
          session: { id: 'chat-1', title: 'Antigravity', backend: 'gemini' },
          events: runEvents, queuedTurns: [], files: [], hasMoreEvents: false, eventsTotal: 3, filesTotal: 0, cachedAt: 1
        }
      }
    })
    const trace = render(
      <TimelineRowView
        item={{
          kind: 'trace', id: 'trace-g', key: 'trace-g', seq: 1, active: false, promotedCommentaryIds: [],
          events: [event(2, 'tool_started', {
            run_id: 'r2', backend: 'gemini',
            tool: { id: 'cmd-1', name: 'run_command', input: { CommandLine: 'pytest -q', toolSummary: 'Run tests' } }
          })]
        }}
        sessionId="chat-1" profileScope={null} onFindFile={() => {}} pinnedItemIds={new Set()}
      />
    )
    expect(trace.container.querySelector('.trace-summary-preview')?.textContent).toContain('pytest -q')

    const liveItems = rows(runEvents, true, 'gemini')
    const activity = render(activities(liveItems))
    const subagentToggle = activity.container.querySelector<HTMLButtonElement>('.subagent-rows-summary')!
    expect(subagentToggle).not.toBeNull()
    expect(subagentToggle.textContent).toContain('1 subagent · 1 completed')
    fireEvent.click(subagentToggle)
    expect(activity.container.textContent).toContain('Repo Scout')
  })
})
