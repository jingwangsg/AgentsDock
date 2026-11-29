import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { AgentsDockAPI } from '@shared/ipc'
import type { Event, Session, SessionSnapshot, TimelinePage, TimelineSearchResult } from '@shared/types'
import { closeTopTransient, resetTransientCloseStackForTests } from '../lib/transient-close'
import { clearTimelineProjectionCache } from '../lib/timeline-projection-cache'
import { subagentsForRun } from '../lib/subagents'
import { useAppStore } from '../store/app-store'
import { clearTimelineViewStates, Timeline } from './Timeline'

const virtuosoHarness = vi.hoisted(() => ({
  scrollToIndex: vi.fn(),
  atBottomStateChange: null as ((value: boolean) => void) | null,
  totalListHeightChanged: null as ((height: number) => void) | null,
  isScrolling: null as ((value: boolean) => void) | null,
  startReached: null as (() => void) | null,
  initialLocation: undefined as unknown,
  renderCount: 0,
  rowSubagentEvents: new Map<string, Event[] | undefined>()
}))

vi.mock('react-virtuoso', async () => {
  const React = await import('react')
  return {
    Virtuoso: React.forwardRef(function MockVirtuoso(props: {
      data: unknown[]
      computeItemKey: (index: number, item: unknown) => string
      itemContent: (index: number, item: unknown) => React.ReactNode
      atBottomStateChange?: (value: boolean) => void
      totalListHeightChanged?: (height: number) => void
      isScrolling?: (value: boolean) => void
      scrollerRef?: (node: HTMLElement | Window | null) => void
      startReached?: () => void
      initialTopMostItemIndex?: unknown
    }, ref: React.ForwardedRef<unknown>) {
      virtuosoHarness.renderCount += 1
      React.useImperativeHandle(ref, () => ({
        scrollToIndex: virtuosoHarness.scrollToIndex
      }))
      virtuosoHarness.atBottomStateChange = props.atBottomStateChange ?? null
      virtuosoHarness.totalListHeightChanged = props.totalListHeightChanged ?? null
      virtuosoHarness.isScrolling = props.isScrolling ?? null
      virtuosoHarness.startReached = props.startReached ?? null
      virtuosoHarness.initialLocation = props.initialTopMostItemIndex
      const setScroller = React.useCallback((node: HTMLDivElement | null) => {
        props.scrollerRef?.(node)
      }, [props.scrollerRef])
      return <div ref={setScroller} data-testid="timeline-virtuoso">
        {props.data.map((item, index) => (
          <div key={props.computeItemKey(index, item)}>{props.itemContent(index, item)}</div>
        ))}
      </div>
    })
  }
})

vi.mock('./TimelineRows', () => ({
  TimelineRowView: ({ item, subagentEvents }: { item: { key: string }; subagentEvents?: Event[] }) => {
    virtuosoHarness.rowSubagentEvents.set(item.key, subagentEvents)
    return <div>{item.key}</div>
  }
}))

const SESSION_ID = 'timeline-search-chat'
const session: Session = { id: SESSION_ID, title: 'Searchable chat', backend: 'codex' }

function timelineEvent(seq: number, patch: Partial<Event> = {}): Event {
  return {
    id: `event-${seq}`,
    session_id: SESSION_ID,
    seq,
    type: 'assistant_text',
    ts: `2026-08-26T10:00:${String(seq).padStart(2, '0')}Z`,
    text: `Timeline message ${seq}`,
    ...patch
  }
}

function snapshot(events: Event[]): SessionSnapshot {
  return {
    session,
    events,
    queuedTurns: [],
    files: [],
    hasMoreEvents: false,
    historyVerified: true,
    filesTotal: 0,
    cachedAt: 0
  }
}

function result(eventId: string, seq: number, snippet = 'Matching timeline answer'): TimelineSearchResult {
  return {
    session_id: SESSION_ID,
    event_id: eventId,
    seq,
    ts: '2026-08-26T10:00:00Z',
    role: 'assistant',
    snippet
  }
}

describe('Timeline search navigation', () => {
  const search = vi.fn<AgentsDockAPI['timeline']['search']>()
  const around = vi.fn<AgentsDockAPI['timeline']['around']>()
  const historicalOlder = vi.fn<AgentsDockAPI['timeline']['historicalOlder']>()

  beforeEach(() => {
    virtuosoHarness.scrollToIndex.mockReset()
    virtuosoHarness.atBottomStateChange = null
    virtuosoHarness.totalListHeightChanged = null
    virtuosoHarness.isScrolling = null
    virtuosoHarness.startReached = null
    virtuosoHarness.renderCount = 0
    virtuosoHarness.initialLocation = undefined
    search.mockReset()
    around.mockReset()
    historicalOlder.mockReset()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        timeline: {
          index: vi.fn().mockResolvedValue({
            session_id: SESSION_ID,
            landmarks: [],
            latest_seq: 100,
            event_count: 1
          }),
          search,
          around,
          historicalOlder,
          saveViewState: vi.fn().mockResolvedValue(undefined)
        },
        pins: { list: vi.fn().mockResolvedValue([]) },
        files: { findEvent: vi.fn().mockResolvedValue(null) },
        events: { on: vi.fn().mockReturnValue(() => undefined) },
        native: { log: vi.fn().mockResolvedValue(undefined) }
      } as unknown as AgentsDockAPI
    })
    useAppStore.setState({
      activeProfileId: null,
      profileGeneration: 0,
      profiles: [],
      selectedSessionId: SESSION_ID,
      sessions: [session],
      snapshots: { [SESSION_ID]: snapshot([timelineEvent(100)]) },
      health: null,
      activeSessionIds: new Set(),
      loadingSessionId: null,
      loadingSessionIds: new Set(),
      error: null
    })
  })

  afterEach(() => {
    vi.useRealTimers()
    cleanup()
    resetTransientCloseStackForTests()
    clearTimelineProjectionCache()
    clearTimelineViewStates()
    vi.restoreAllMocks()
  })

  async function showResult(searchResult: TimelineSearchResult): Promise<HTMLButtonElement> {
    search.mockResolvedValue([searchResult])
    render(<Timeline />)
    act(() => {
      window.dispatchEvent(new CustomEvent('agentsdock:find-in-chat', {
        detail: { sessionId: SESSION_ID }
      }))
    })
    fireEvent.change(screen.getByPlaceholderText('Search full chat history'), {
      target: { value: 'timeline' }
    })
    const snippet = await screen.findByText(searchResult.snippet)
    const button = snippet.closest('button')
    if (!(button instanceof HTMLButtonElement)) throw new Error('Search result button was not rendered')
    return button
  }

  it('restores an unloaded saved anchor without showing or saving the interim tail', async () => {
    let finish!: (page: TimelinePage) => void
    around.mockReturnValue(new Promise(resolve => { finish = resolve }))
    useAppStore.setState({ snapshots: { [SESSION_ID]: {
      ...snapshot([timelineEvent(100)]),
      viewState: { sessionId: SESSION_ID, topItemId: 'turn:seq-2:assistant', topItemSeq: 2, topOffset: -37, atBottom: false, updatedAt: 1 }
    } } })
    render(<Timeline />)
    expect(around).toHaveBeenCalledExactlyOnceWith(SESSION_ID, 2, expect.any(Number))
    expect(screen.queryByTestId('timeline-virtuoso')).not.toBeInTheDocument()
    act(() => { window.dispatchEvent(new CustomEvent('agentsdock:capture-timeline')) })
    expect(window.agentsDock.timeline.saveViewState).not.toHaveBeenCalled()
    await act(async () => { finish({ session, events: [timelineEvent(2)], has_more: false, next_before: null, latest_seq: 100 }) })
    expect(screen.getByText('turn:seq-2:assistant')).toBeInTheDocument()
    expect(virtuosoHarness.initialLocation).toEqual(expect.objectContaining({ align: 'start', offset: 37 }))
  })

  it('ignores a delayed saved-anchor response after the user scrolls', async () => {
    let finish!: (page: TimelinePage) => void
    around.mockReturnValue(new Promise(resolve => { finish = resolve }))
    useAppStore.setState({ snapshots: { [SESSION_ID]: {
      ...snapshot([timelineEvent(100)]),
      viewState: { sessionId: SESSION_ID, topItemId: 'turn:seq-2:assistant', topItemSeq: 2, topOffset: -37, atBottom: false, updatedAt: 1 }
    } } })
    const { container } = render(<Timeline />)
    fireEvent.wheel(container.querySelector('.timeline')!, { deltaY: -100 })
    expect(screen.getByText('turn:seq-100:assistant')).toBeInTheDocument()
    await act(async () => { finish({ session, events: [timelineEvent(2)], has_more: false, next_before: null, latest_seq: 100 }) })
    expect(screen.queryByText('turn:seq-2:assistant')).not.toBeInTheDocument()
    expect(screen.getByText('turn:seq-100:assistant')).toBeInTheDocument()
  })

  it('scrolls to a loaded result and closes the search overlay when clicked', async () => {
    const searchResult = result('event-100', 100)
    const button = await showResult(searchResult)

    fireEvent.click(button)

    expect(virtuosoHarness.scrollToIndex).toHaveBeenCalledWith(expect.objectContaining({
      index: expect.any(Number),
      align: 'center'
    }))
    expect(around).not.toHaveBeenCalled()
    expect(screen.queryByPlaceholderText('Search full chat history')).not.toBeInTheDocument()
  })

  it('dismisses search with Escape after focus moves from the input to a result', async () => {
    const button = await showResult(result('event-100', 100))
    button.focus()
    expect(document.activeElement).toBe(button)

    fireEvent.keyDown(button, { key: 'Escape' })

    expect(screen.queryByPlaceholderText('Search full chat history')).not.toBeInTheDocument()
    // Opening the chat may reassert the latest row while it settles; Escape
    // itself must not navigate to the result.
    expect(virtuosoHarness.scrollToIndex).not.toHaveBeenCalledWith(expect.objectContaining({ align: 'center' }))
  })

  it('registers search as the top transient surface', async () => {
    await showResult(result('event-100', 100))
    let consumed = false

    act(() => { consumed = closeTopTransient() })

    expect(consumed).toBe(true)
    expect(screen.queryByPlaceholderText('Search full chat history')).not.toBeInTheDocument()
    expect(closeTopTransient()).toBe(false)
  })

  it('loads historical context for an unloaded result and closes the search overlay', async () => {
    const historicalEvent = timelineEvent(2, { id: 'historical-event' })
    const page: TimelinePage = {
      session,
      events: [historicalEvent],
      has_more: false,
      next_before: null,
      latest_seq: 100
    }
    around.mockResolvedValue(page)
    const button = await showResult(result(historicalEvent.id, historicalEvent.seq, 'Older matching answer'))

    fireEvent.click(button)

    await waitFor(() => expect(around).toHaveBeenCalledWith(SESSION_ID, historicalEvent.seq, expect.any(Number)))
    // The historical window positions itself through Virtuoso's initial
    // location; the live list must not be scrolled to the result.
    expect(virtuosoHarness.scrollToIndex).not.toHaveBeenCalledWith(expect.objectContaining({ align: 'center' }))
    expect(screen.queryByPlaceholderText('Search full chat history')).not.toBeInTheDocument()
  })

  it('loads an unloaded pinned message from full chat history', async () => {
    const historicalEvent = timelineEvent(2, { id: 'pinned-event' })
    search.mockResolvedValue([result(historicalEvent.id, historicalEvent.seq, 'Pinned older answer')])
    around.mockResolvedValue({
      session,
      events: [historicalEvent],
      has_more: false,
      next_before: null,
      latest_seq: 100
    })
    render(<Timeline />)

    act(() => {
      window.dispatchEvent(new CustomEvent('agentsdock:find-event', {
        detail: {
          sessionId: SESSION_ID,
          eventId: historicalEvent.id,
          query: 'Pinned older answer'
        }
      }))
    })

    await waitFor(() => expect(search).toHaveBeenCalledWith(SESSION_ID, 'Pinned older answer', 100))
    await waitFor(() => expect(around).toHaveBeenCalledWith(SESSION_ID, historicalEvent.seq, expect.any(Number)))
    expect(await screen.findByText('turn:seq-2:assistant')).toBeInTheDocument()
  })

  it('uses the non-persistent history lane when paging an older search window', async () => {
    const historicalEvent = timelineEvent(40, { id: 'historical-edge' })
    around.mockResolvedValue({
      session,
      events: [historicalEvent, timelineEvent(50)],
      has_more: true,
      next_before: 20,
      latest_seq: 100,
      events_omitted_before: 39,
      events_omitted_after: 50
    })
    historicalOlder.mockResolvedValue({
      session,
      events: [timelineEvent(20)],
      has_more: true,
      next_before: 10,
      latest_seq: 100,
      events_omitted_before: 19,
      events_omitted_after: 80
    })
    const button = await showResult(result(historicalEvent.id, historicalEvent.seq, 'Historical edge'))
    fireEvent.click(button)
    await screen.findByText('turn:seq-40:assistant')

    act(() => virtuosoHarness.startReached?.())

    await waitFor(() => expect(historicalOlder).toHaveBeenCalledWith(
      SESSION_ID,
      historicalEvent.seq,
      expect.any(Number)
    ))
  })

  it('keeps a floating latest button in an older history window, even at that window bottom', async () => {
    const historicalEvent = timelineEvent(2)
    around.mockResolvedValue({ session, events: [historicalEvent], has_more: false, next_before: null, latest_seq: 100 })
    const resultButton = await showResult(result(historicalEvent.id, historicalEvent.seq, 'Older answer'))
    fireEvent.click(resultButton)
    await screen.findByText('turn:seq-2:assistant')
    act(() => virtuosoHarness.atBottomStateChange?.(true))
    fireEvent.click(screen.getByRole('button', { name: 'Jump to latest' }))
    await screen.findByText('turn:seq-100:assistant')
    await waitFor(() => expect(virtuosoHarness.scrollToIndex).toHaveBeenCalledWith({ index: 'LAST', align: 'end', behavior: 'auto' }))
    act(() => virtuosoHarness.atBottomStateChange?.(true))
    expect(screen.queryByRole('button', { name: 'Jump to latest' })).not.toBeInTheDocument()
  })

  it('jumps directly to the semantic last row from the New button', () => {
    useAppStore.setState({
      snapshots: {
        [SESSION_ID]: {
          ...snapshot([timelineEvent(100)]),
          viewState: {
            sessionId: SESSION_ID,
            topItemId: 'event-100',
            topOffset: 0,
            atBottom: false,
            updatedAt: 1
          }
        }
      }
    })
    vi.spyOn(window, 'requestAnimationFrame').mockImplementation(() => 1)
    render(<Timeline />)

    fireEvent.click(screen.getByRole('button', { name: 'Jump to latest' }))

    expect(virtuosoHarness.scrollToIndex).toHaveBeenCalledWith({
      index: 'LAST',
      align: 'end',
      behavior: 'auto'
    })
  })

  it('bounds the New-button settle pass when the live tail changes', () => {
    useAppStore.setState({
      snapshots: {
        [SESSION_ID]: {
          ...snapshot([timelineEvent(100)]),
          viewState: {
            sessionId: SESSION_ID,
            topItemId: 'event-100',
            topOffset: 0,
            atBottom: false,
            updatedAt: 1
          }
        }
      }
    })
    const frames: FrameRequestCallback[] = []
    vi.spyOn(window, 'requestAnimationFrame').mockImplementation(callback => {
      frames.push(callback)
      return frames.length
    })
    render(<Timeline />)
    frames.splice(0)

    fireEvent.click(screen.getByRole('button', { name: 'Jump to latest' }))
    expect(virtuosoHarness.scrollToIndex).toHaveBeenCalledTimes(1)
    expect(frames).toHaveLength(1)

    act(() => frames.shift()?.(0))
    expect(virtuosoHarness.scrollToIndex).toHaveBeenCalledTimes(2)
    expect(frames).toHaveLength(0)

    act(() => virtuosoHarness.atBottomStateChange?.(false))
    act(() => useAppStore.setState({
      snapshots: { [SESSION_ID]: snapshot([timelineEvent(100), timelineEvent(101)]) }
    }))
    expect(virtuosoHarness.scrollToIndex).toHaveBeenCalledTimes(2)
  })

  it('jumps directly to the semantic last row from the global shortcut', () => {
    render(<Timeline />)
    vi.spyOn(window, 'requestAnimationFrame').mockImplementation(callback => {
      callback(0)
      return 1
    })

    act(() => {
      window.dispatchEvent(new CustomEvent('agentsdock:jump-latest', {
        detail: { sessionId: SESSION_ID }
      }))
    })

    expect(virtuosoHarness.scrollToIndex).toHaveBeenCalledWith({
      index: 'LAST',
      align: 'end',
      behavior: 'auto'
    })
  })

  it.each([false, true])('follows initial row remeasurement only for a latest landing (saved reading position: %s)', async saved => {
    vi.useFakeTimers()
    try {
      if (saved) useAppStore.setState({ snapshots: { [SESSION_ID]: {
        ...snapshot([timelineEvent(100)]),
        viewState: { sessionId: SESSION_ID, topItemId: 'turn:seq-100:assistant', topOffset: -30, atBottom: false, updatedAt: 1 }
      } } })
      const { container } = render(<Timeline />)
      await act(async () => vi.advanceTimersByTimeAsync(50))
      virtuosoHarness.scrollToIndex.mockClear()
      act(() => virtuosoHarness.totalListHeightChanged?.(2000))
      await act(async () => vi.advanceTimersByTimeAsync(50))
      if (saved) expect(virtuosoHarness.scrollToIndex).not.toHaveBeenCalled()
      else expect(virtuosoHarness.scrollToIndex).toHaveBeenCalledWith({ index: 'LAST', align: 'end', behavior: 'auto' })
      virtuosoHarness.scrollToIndex.mockClear()
      fireEvent.wheel(container.querySelector('.timeline')!, { deltaY: -100 })
      act(() => virtuosoHarness.totalListHeightChanged?.(2500))
      await act(async () => vi.advanceTimersByTimeAsync(50))
      expect(virtuosoHarness.scrollToIndex).not.toHaveBeenCalled()
    } finally { vi.useRealTimers() }
  })

  it('does not rerender the virtual timeline when an unchanged parent rerenders', () => {
    const view = render(<Timeline />)
    const renders = virtuosoHarness.renderCount

    view.rerender(<Timeline />)

    expect(virtuosoHarness.renderCount).toBe(renders)
  })

  it('preserves the virtual scroller across live projection revisions', () => {
    const events = [timelineEvent(100)]
    useAppStore.setState({
      snapshots: { [SESSION_ID]: { ...snapshot(events), generation: 1 } }
    })
    render(<Timeline />)
    const scroller = screen.getByTestId('timeline-virtuoso')

    act(() => useAppStore.setState({
      snapshots: { [SESSION_ID]: { ...snapshot(events), generation: 2 } }
    }))

    expect(screen.getByTestId('timeline-virtuoso')).toBe(scroller)
  })

  it('keeps scroll-stop geometry measurement off the input frame', async () => {
    vi.useFakeTimers()
    useAppStore.setState({
      snapshots: {
        [SESSION_ID]: {
          ...snapshot([timelineEvent(100)]),
          viewState: {
            sessionId: SESSION_ID,
            topItemId: 'turn:seq-100:assistant',
            topOffset: 0,
            atBottom: false,
            updatedAt: 1
          }
        }
      }
    })
    const geometry = vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect')
    render(<Timeline />)
    await act(async () => vi.advanceTimersByTimeAsync(20))
    geometry.mockClear()

    act(() => virtuosoHarness.isScrolling?.(false))

    expect(geometry).not.toHaveBeenCalled()
    await act(async () => vi.advanceTimersByTimeAsync(499))
    expect(geometry).not.toHaveBeenCalled()
    await act(async () => vi.advanceTimersByTimeAsync(1))
    expect(geometry).toHaveBeenCalled()
  })

  it('resets the virtual scroller for an accepted disjoint timeline replacement', () => {
    const initial = [timelineEvent(100)]
    useAppStore.setState({
      snapshots: {
        [SESSION_ID]: {
          ...snapshot(initial),
          generation: 1,
          timelineListGeneration: 0
        }
      }
    })
    render(<Timeline />)
    const scroller = screen.getByTestId('timeline-virtuoso')

    act(() => useAppStore.setState({
      snapshots: {
        [SESSION_ID]: {
          ...snapshot([timelineEvent(500)]),
          generation: 2,
          timelineListGeneration: 1
        }
      }
    }))

    expect(screen.getByTestId('timeline-virtuoso')).not.toBe(scroller)
  })

  it('scrolls Virtuoso to the target turn when agentsdock:focus-subagent is dispatched (C2)', () => {
    const cursorSession: Session = { id: SESSION_ID, title: 'Cursor chat', backend: 'cursor' }
    const events: Event[] = [
      { id: 'u1', session_id: SESSION_ID, run_id: 'run-1', backend: 'cursor', seq: 1, type: 'user_message', ts: '2026-08-26T10:00:01Z', prompt: 'Turn 1' },
      { id: 'r1', session_id: SESSION_ID, run_id: 'run-1', backend: 'cursor', seq: 2, type: 'reasoning_summary', ts: '2026-08-26T10:00:02Z', text: 'Working 1' },
      { id: 'f1', session_id: SESSION_ID, run_id: 'run-1', backend: 'cursor', seq: 3, type: 'turn_finished', ts: '2026-08-26T10:00:03Z', stopped: true },
      { id: 'u2', session_id: SESSION_ID, run_id: 'run-2', backend: 'cursor', seq: 4, type: 'user_message', ts: '2026-08-26T10:01:01Z', prompt: 'Turn 2' },
      { id: 'a2', session_id: SESSION_ID, run_id: 'run-2', backend: 'cursor', seq: 5, type: 'assistant_text', ts: '2026-08-26T10:01:02Z', text: 'Long intervening answer' },
      { id: 'u3', session_id: SESSION_ID, run_id: 'run-3', backend: 'cursor', seq: 6, type: 'user_message', ts: '2026-08-26T10:02:01Z', prompt: 'Turn 3' },
      { id: 'r3', session_id: SESSION_ID, run_id: 'run-3', backend: 'cursor', seq: 7, type: 'reasoning_summary', ts: '2026-08-26T10:02:02Z', text: 'Working 3' },
      { id: 'f3', session_id: SESSION_ID, run_id: 'run-3', backend: 'cursor', seq: 8, type: 'turn_finished', ts: '2026-08-26T10:02:03Z', exit_code: 0 }
    ]
    useAppStore.setState({
      sessions: [cursorSession],
      snapshots: { [SESSION_ID]: { ...snapshot(events), session: cursorSession } }
    })
    render(<Timeline />)
    virtuosoHarness.scrollToIndex.mockClear()

    const detail = { sessionId: SESSION_ID, key: 'cursor:run-1:subagent:call-1', runId: 'run-1', seq: 2, scrolledByTimeline: false }
    act(() => {
      window.dispatchEvent(new CustomEvent('agentsdock:focus-subagent', { detail }))
    })
    expect(detail.scrolledByTimeline).toBe(true)
    expect(virtuosoHarness.scrollToIndex).toHaveBeenCalledWith(expect.objectContaining({
      index: 1,
      align: 'center',
      behavior: 'smooth'
    }))

    virtuosoHarness.scrollToIndex.mockClear()
    const detail3 = { sessionId: SESSION_ID, key: 'cursor:run-3:subagent:call-3', runId: 'run-3', seq: 7, scrolledByTimeline: false }
    act(() => {
      window.dispatchEvent(new CustomEvent('agentsdock:focus-subagent', { detail: detail3 }))
    })
    expect(detail3.scrolledByTimeline).toBe(true)
    expect(virtuosoHarness.scrollToIndex).toHaveBeenCalledWith(expect.objectContaining({
      index: 5,
      align: 'center',
      behavior: 'smooth'
    }))
  })

  it('aligns sub-agent continuation jumpability with the displayed historical window event set (C3)', async () => {
    const cursorSession: Session = { id: SESSION_ID, title: 'Cursor chat', backend: 'cursor' }
    const histRun1: Event[] = [
      { id: 'u1', session_id: SESSION_ID, run_id: 'run-1', backend: 'cursor', seq: 1, type: 'user_message', ts: '2026-08-26T10:00:01Z', prompt: 'Old search match' },
      { id: 'r1', session_id: SESSION_ID, run_id: 'run-1', backend: 'cursor', seq: 2, type: 'reasoning_summary', ts: '2026-08-26T10:00:02Z', text: 'Working 1' },
      { id: 'c1', session_id: SESSION_ID, run_id: 'run-1', backend: 'cursor', seq: 3, type: 'tool_started', ts: '2026-08-26T10:00:02Z', tool: { id: 'call-1', name: 'task', input: { description: 'Scan server' } } },
      { id: 'f1', session_id: SESSION_ID, run_id: 'run-1', backend: 'cursor', seq: 4, type: 'turn_finished', ts: '2026-08-26T10:00:05Z', stopped: true }
    ]
    const histRun2: Event[] = [
      { id: 'u2', session_id: SESSION_ID, run_id: 'run-2', backend: 'cursor', seq: 5, type: 'user_message', ts: '2026-08-26T10:01:01Z', prompt: 'Resume it' },
      { id: 'r2', session_id: SESSION_ID, run_id: 'run-2', backend: 'cursor', seq: 6, type: 'reasoning_summary', ts: '2026-08-26T10:01:02Z', text: 'Working 2' },
      { id: 'c2', session_id: SESSION_ID, run_id: 'run-2', backend: 'cursor', seq: 7, type: 'tool_started', ts: '2026-08-26T10:01:02Z', tool: { id: 'call-2', name: 'task', input: { description: 'Continue server scan', resume: 'agent-h' } } },
      { id: 'f2', session_id: SESSION_ID, run_id: 'run-2', backend: 'cursor', seq: 8, type: 'turn_finished', ts: '2026-08-26T10:01:05Z', exit_code: 0 }
    ]
    const subagentStates: Event[] = [
      { id: 's1', session_id: SESSION_ID, run_id: 'run-1', backend: 'cursor', seq: 3, type: 'subagent_state', ts: '2026-08-26T10:00:05Z', subagent_id: 'call-1', subagent_tool_id: 'call-1', subagent_name: 'Scan server', subagent_kind: 'generalPurpose', subagent_status: 'stopped', subagent_provider_ref: 'agent-h', subagent_run_index: 0, subagent_started_at: '2026-08-26T10:00:02Z' },
      { id: 's2', session_id: SESSION_ID, run_id: 'run-2', backend: 'cursor', seq: 7, type: 'subagent_state', ts: '2026-08-26T10:01:05Z', subagent_id: 'call-2', subagent_tool_id: 'call-2', subagent_name: 'Continue server scan', subagent_kind: 'generalPurpose', subagent_status: 'completed', subagent_provider_ref: 'agent-h', subagent_run_index: 1, subagent_started_at: '2026-08-26T10:01:02Z' }
    ]
    // Case 1: Live window holds run-2 (and subagent_states), while historical window holds ONLY run-1.
    // Turn 1's row MUST receive historical subagentEvents where run-2 is NOT loaded (static badge, no dead jump).
    const liveEventsWithRun2: Event[] = [...histRun2, ...subagentStates]
    around.mockResolvedValueOnce({
      session: cursorSession,
      events: histRun1,
      has_more: false,
      next_before: null,
      events_omitted_before: 0,
      events_omitted_after: 4,
      latest_seq: 8
    })
    useAppStore.setState({
      sessions: [cursorSession],
      snapshots: { [SESSION_ID]: { ...snapshot(liveEventsWithRun2), hasMoreEvents: true, session: cursorSession } }
    })
    virtuosoHarness.rowSubagentEvents.clear()
    const btn1 = await showResult(result('u1', 1, 'Old search match'))
    fireEvent.click(btn1)
    await waitFor(() => expect(virtuosoHarness.rowSubagentEvents.get('turn:run-1:activity')).toBeDefined())
    const passed1 = virtuosoHarness.rowSubagentEvents.get('turn:run-1:activity')!
    const [agentCase1] = subagentsForRun(passed1, 'cursor', 'run-1')
    expect(agentCase1.resumedByKey).toBeDefined()
    expect(agentCase1.resumedByLoaded).toBe(false)
    cleanup()

    // Case 2 (reverse): Live window holds ONLY run-3 (plus subagent_states), while historical window holds BOTH run-1 and run-2.
    // Turn 1's row MUST receive historical subagentEvents where run-2 IS loaded, and dispatching focus-subagent scrolls to index 3.
    const liveEventsRun3Only: Event[] = [
      { id: 'u3', session_id: SESSION_ID, run_id: 'run-3', backend: 'cursor', seq: 50, type: 'user_message', ts: '2026-08-26T10:50:01Z', prompt: 'Latest turn' },
      { id: 'a3', session_id: SESSION_ID, run_id: 'run-3', backend: 'cursor', seq: 51, type: 'assistant_text', ts: '2026-08-26T10:50:02Z', text: 'Latest answer' },
      ...subagentStates
    ]
    around.mockResolvedValueOnce({
      session: cursorSession,
      events: [...histRun1, ...histRun2],
      has_more: false,
      next_before: null,
      events_omitted_before: 0,
      events_omitted_after: 2,
      latest_seq: 51
    })
    useAppStore.setState({
      sessions: [cursorSession],
      snapshots: { [SESSION_ID]: { ...snapshot(liveEventsRun3Only), hasMoreEvents: true, session: cursorSession } }
    })
    virtuosoHarness.rowSubagentEvents.clear()
    const btn2 = await showResult(result('u1', 1, 'Old search match'))
    fireEvent.click(btn2)
    await waitFor(() => expect(virtuosoHarness.rowSubagentEvents.get('turn:run-1:activity')).toBeDefined())
    const passed2 = virtuosoHarness.rowSubagentEvents.get('turn:run-1:activity')!
    const [agentCase2] = subagentsForRun(passed2, 'cursor', 'run-1')
    expect(agentCase2.resumedByLoaded).toBe(true)
    virtuosoHarness.scrollToIndex.mockClear()
    const detail = { sessionId: SESSION_ID, key: agentCase2.resumedByKey!, runId: agentCase2.resumedByRunId, seq: agentCase2.resumedBySeq, scrolledByTimeline: false }
    act(() => {
      window.dispatchEvent(new CustomEvent('agentsdock:focus-subagent', { detail }))
    })
    expect(detail.scrolledByTimeline).toBe(true)
    expect(virtuosoHarness.scrollToIndex).toHaveBeenCalledWith(expect.objectContaining({
      index: 3,
      align: 'center',
      behavior: 'smooth'
    }))
  })
})
