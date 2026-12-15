import { act, cleanup, fireEvent, render } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { AgentsDockAPI } from '@shared/ipc'
import type { Event, Session, SessionSnapshot, ViewState } from '@shared/types'
import { clearTimelineProjectionCache } from '../lib/timeline-projection-cache'
import { clearTimelineViewStates, Timeline } from './Timeline'
import { useAppStore } from '../store/app-store'
import type { RenderTimelineItem } from '../lib/timeline'

const harness = vi.hoisted(() => ({
  rows: [] as RenderTimelineItem[],
  scrollToIndex: vi.fn(),
  initialLocations: [] as unknown[],
  totalListHeightChanged: null as ((height: number) => void) | null,
  atBottomStateChange: null as ((value: boolean) => void) | null
}))

vi.mock('react-virtuoso', async () => {
  const React = await import('react')
  return {
    Virtuoso: React.forwardRef(function MockVirtuoso(props: {
      data: RenderTimelineItem[]
      computeItemKey: (index: number, item: RenderTimelineItem) => string
      itemContent: (index: number, item: RenderTimelineItem) => React.ReactNode
      initialTopMostItemIndex?: unknown
      atBottomStateChange?: (value: boolean) => void
      totalListHeightChanged?: (height: number) => void
      scrollerRef?: (node: HTMLElement | Window | null) => void
    }, ref: React.ForwardedRef<unknown>) {
      harness.rows = props.data
      harness.atBottomStateChange = props.atBottomStateChange ?? null
      harness.totalListHeightChanged = props.totalListHeightChanged ?? null
      React.useEffect(() => {
        harness.initialLocations.push(props.initialTopMostItemIndex)
      }, [])
      React.useImperativeHandle(ref, () => ({ scrollToIndex: harness.scrollToIndex }))
      const setScroller = React.useCallback((node: HTMLDivElement | null) => props.scrollerRef?.(node), [props.scrollerRef])
      return <div ref={setScroller} data-testid="sync-scroll-list">
        {props.data.map((item, index) => (
          <div key={props.computeItemKey(index, item)} data-index={index}>
            {props.itemContent(index, item)}
          </div>
        ))}
      </div>
    })
  }
})

const SESSION_ID = 'sync-scroll-chat'
const session: Session = { id: SESSION_ID, title: 'Sync scroll test', backend: 'codex' }
const ev = (seq: number, type: string, fields: Partial<Event> = {}): Event => ({
  id: `ev-${seq}`,
  session_id: SESSION_ID,
  backend: 'codex',
  seq,
  type,
  ts: `2026-12-10T12:00:${String(seq).padStart(2, '0')}Z`,
  ...fields
})

function makeSnapshot(events: Event[], extras: Partial<SessionSnapshot> = {}): SessionSnapshot {
  return {
    session,
    events,
    files: [],
    queuedTurns: [],
    hasMoreEvents: false,
    historyVerified: true,
    filesTotal: 0,
    cachedAt: 0,
    ...extras
  }
}

describe('post-sync timeline landing', () => {
  const around = vi.fn<AgentsDockAPI['timeline']['around']>()
  const saveViewState = vi.fn<AgentsDockAPI['timeline']['saveViewState']>()
  const rafQueue: FrameRequestCallback[] = []
  const flushRafs = () => {
    while (rafQueue.length) {
      const next = rafQueue.shift()!
      next(performance.now())
    }
  }

  beforeEach(() => {
    vi.useFakeTimers()
    rafQueue.length = 0
    vi.spyOn(window, 'requestAnimationFrame').mockImplementation(cb => {
      rafQueue.push(cb)
      return rafQueue.length
    })
    vi.spyOn(window, 'cancelAnimationFrame').mockImplementation(() => {})
    harness.rows = []
    harness.scrollToIndex.mockReset()
    harness.initialLocations = []
    harness.atBottomStateChange = null
    around.mockReset()
    saveViewState.mockReset().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        timeline: {
          index: vi.fn().mockResolvedValue({ session_id: SESSION_ID, landmarks: [], latest_seq: 10, event_count: 4 }),
          search: vi.fn().mockResolvedValue([]),
          around,
          saveViewState,
          trace: vi.fn().mockResolvedValue({ events: [], has_more: false, next_after: null })
        },
        pins: { list: vi.fn().mockResolvedValue([]) },
        files: { findEvent: vi.fn().mockResolvedValue(null) },
        events: { on: vi.fn().mockReturnValue(() => {}) },
        native: { log: vi.fn().mockResolvedValue(undefined) }
      } as unknown as AgentsDockAPI
    })
  })

  afterEach(() => {
    cleanup()
    clearTimelineProjectionCache()
    clearTimelineViewStates()
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
    vi.useRealTimers()
  })

  it.each(['cached', 'live'] as const)('opens a %s chat at the tail without briefly seeking its previous reading position', status => {
    around.mockReturnValue(new Promise(() => {}))
    useAppStore.setState({
      selectedSessionId: SESSION_ID,
      snapshots: { [SESSION_ID]: makeSnapshot([ev(90, 'turn_started', { prompt: 'Latest' })], {
        viewState: { sessionId: SESSION_ID, topItemId: 'old', topItemSeq: 5, atBottom: false, updatedAt: Date.now() }
      }) },
      syncBySession: { [SESSION_ID]: { status, error: null } }
    })
    render(<Timeline />)
    expect(around).not.toHaveBeenCalled()
    expect(harness.initialLocations[0]).toEqual({ index: 'LAST', align: 'end' })
  })

  it('tracks the measured bottom after settling, including shrink and viewport resize, without overriding the reader', () => {
    let resize: () => void
    vi.stubGlobal('ResizeObserver', class {
      constructor(private callback: () => void) {}
      observe(node: HTMLElement) {
        if (node.dataset.testid === 'sync-scroll-list') resize = this.callback
      }
      unobserve() {}
      disconnect() {}
    })
    useAppStore.setState({
      selectedSessionId: SESSION_ID,
      snapshots: { [SESSION_ID]: makeSnapshot([ev(1, 'turn_started', { prompt: 'Latest' })]) },
      syncBySession: { [SESSION_ID]: { status: 'live', error: null } }
    })
    const { container, getByTestId } = render(<Timeline />)
    const list = getByTestId('sync-scroll-list')
    let height = 1200
    let viewport = 400
    Object.defineProperties(list, {
      scrollHeight: { get: () => height },
      clientHeight: { get: () => viewport }
    })
    list.scrollTop = 800
    act(() => { flushRafs(); vi.advanceTimersByTime(5000) })
    harness.scrollToIndex.mockClear()
    const grow = (by: number) => act(() => {
      height += by
      harness.atBottomStateChange?.(false)
      harness.totalListHeightChanged?.(height)
      flushRafs()
    })
    grow(350)
    expect(list.scrollTop).toBe(1150)
    expect(container.querySelector('.latest-button')).toBeNull()
    fireEvent.scroll(list)
    // Virtuoso adjusts the offset upwards as the first live row replaces
    // estimates, even though no wheel, keyboard or pointer action occurred.
    height += 95
    list.scrollTop -= 24
    fireEvent.scroll(list)
    grow(32)
    expect(list.scrollTop).toBe(1277)
    expect(container.querySelector('.latest-button')).toBeNull()
    height = 1050
    list.scrollTop = 650
    fireEvent.scroll(list)
    viewport = 300
    act(() => { resize(); flushRafs() })
    expect(list.scrollTop).toBe(750)
    expect(harness.scrollToIndex).not.toHaveBeenCalled()

    fireEvent.wheel(list, { deltaY: -250 })
    list.scrollTop = 500
    fireEvent.scroll(list)
    grow(240)
    expect(list.scrollTop).toBe(500)
    expect(container.querySelector('.latest-button')).not.toBeNull()
    list.scrollTop = 990
    act(() => harness.atBottomStateChange?.(true))
    grow(200)
    expect(list.scrollTop).toBe(1190)
  })

  it('lands on latest after a slow remote sync (> 4s) even with a pre-sync saved viewState and replacement generation', () => {
    const preSyncEvents = [
      ev(1, 'turn_started', { run_id: 'r1', prompt: 'Old question' }),
      ev(2, 'turn_finished', { run_id: 'r1', result_text: 'Old answer' }),
      ev(3, 'turn_started', { run_id: 'r2', prompt: 'Pre-sync question' }),
      ev(4, 'turn_finished', { run_id: 'r2', result_text: 'Pre-sync answer' })
    ]
    const preSyncView: ViewState = {
      sessionId: SESSION_ID,
      topItemId: 'ev-1',
      topItemSeq: 1,
      topOffset: 24,
      atBottom: false,
      updatedAt: Date.now() - 5000
    }

    useAppStore.setState({
      activeProfileId: 'remote-1',
      profileGeneration: 1,
      profiles: [{ id: 'remote-1', name: 'Remote', serverUrl: 'http://remote', serverIdentity: 'srv-1', hasAccessToken: true, connectionState: 'online', serverSetupComplete: true, cachedUnreadCount: 0 }],
      selectedSessionId: SESSION_ID,
      sessions: [session],
      snapshots: { [SESSION_ID]: makeSnapshot(preSyncEvents, { viewState: preSyncView }) },
      syncSessionId: SESSION_ID,
      syncStatus: 'syncing',
      syncBySession: { [SESSION_ID]: { status: 'syncing', error: null } },
      health: { ok: true, active: [], active_runs: [] },
      activeSessionIds: new Set(),
      loadingSessionId: null,
      loadingSessionIds: new Set(),
      error: null
    })

    render(<Timeline />)
    // Opening while syncing must start at latest and must not launch a pre-sync historical around() seek.
    expect(harness.initialLocations[0]).toEqual({ index: 'LAST', align: 'end' })
    expect(around).not.toHaveBeenCalled()

    // Wait longer than both OPEN_SETTLE_QUIET_MS (600ms) and OPEN_SETTLE_MAX_MS (4000ms) while still syncing.
    act(() => {
      flushRafs()
      vi.advanceTimersByTime(5000)
    })
    // Pre-sync position must not be persisted while sync is in flight.
    expect(saveViewState).not.toHaveBeenCalled()

    harness.scrollToIndex.mockClear()

    // Sync completes with an authoritative replacement containing newer messages.
    const syncedEvents = [
      ...preSyncEvents,
      ev(5, 'turn_started', { run_id: 'r3', prompt: 'New synced question' }),
      ev(6, 'turn_finished', { run_id: 'r3', result_text: 'New synced answer' })
    ]
    act(() => {
      harness.atBottomStateChange?.(false)
      useAppStore.setState({
        snapshots: {
          [SESSION_ID]: makeSnapshot(syncedEvents, {
            viewState: preSyncView,
            timelineListGeneration: 1
          })
        },
        syncStatus: 'live',
        syncBySession: { [SESSION_ID]: { status: 'live', error: null } }
      })
    })
    act(() => { flushRafs() })

    // Remount after sync must target LAST (not pre-sync topItemId) and scrollToLatest must fire.
    expect(harness.initialLocations.at(-1)).toEqual({ index: 'LAST', align: 'end' })
    expect(harness.scrollToIndex).toHaveBeenCalledWith({ index: 'LAST', align: 'end', behavior: 'auto' })
  })

  it('does not yank back to latest when the user explicitly scrolls up during sync', () => {
    const preSyncEvents = [
      ev(1, 'turn_started', { run_id: 'r1', prompt: 'First' }),
      ev(2, 'turn_finished', { run_id: 'r1', result_text: 'Reply 1' })
    ]
    useAppStore.setState({
      activeProfileId: 'remote-1',
      profileGeneration: 1,
      profiles: [{ id: 'remote-1', name: 'Remote', serverUrl: 'http://remote', serverIdentity: 'srv-1', hasAccessToken: true, connectionState: 'online', serverSetupComplete: true, cachedUnreadCount: 0 }],
      selectedSessionId: SESSION_ID,
      sessions: [session],
      snapshots: { [SESSION_ID]: makeSnapshot(preSyncEvents) },
      syncSessionId: SESSION_ID,
      syncStatus: 'syncing',
      syncBySession: { [SESSION_ID]: { status: 'syncing', error: null } },
      health: { ok: true, active: [], active_runs: [] },
      activeSessionIds: new Set(),
      loadingSessionId: null,
      loadingSessionIds: new Set(),
      error: null
    })

    const { container } = render(<Timeline />)
    act(() => { flushRafs() })
    harness.scrollToIndex.mockClear()

    // User intentionally wheels up while syncing.
    fireEvent.wheel(container.querySelector('.timeline')!, { deltaY: -120 })
    act(() => { harness.atBottomStateChange?.(false) })

    // Sync finishes and appends a new message.
    act(() => {
      useAppStore.setState({
        snapshots: {
          [SESSION_ID]: makeSnapshot([
            ...preSyncEvents,
            ev(3, 'turn_started', { run_id: 'r2', prompt: 'Second' }),
            ev(4, 'turn_finished', { run_id: 'r2', result_text: 'Reply 2' })
          ])
        },
        syncStatus: 'live',
        syncBySession: { [SESSION_ID]: { status: 'live', error: null } }
      })
    })
    act(() => { flushRafs() })

    expect(harness.scrollToIndex).not.toHaveBeenCalledWith({ index: 'LAST', align: 'end', behavior: 'auto' })
  })

  it('does not yank back to latest when user drags the native scrollbar away from bottom during sync (R1-22)', () => {
    const preSyncEvents = [
      ev(1, 'turn_started', { run_id: 'r1', prompt: 'First' }),
      ev(2, 'turn_finished', { run_id: 'r1', result_text: 'Reply 1' })
    ]
    useAppStore.setState({
      activeProfileId: 'remote-1',
      profileGeneration: 1,
      profiles: [{ id: 'remote-1', name: 'Remote', serverUrl: 'http://remote', serverIdentity: 'srv-1', hasAccessToken: true, connectionState: 'online', serverSetupComplete: true, cachedUnreadCount: 0 }],
      selectedSessionId: SESSION_ID,
      sessions: [session],
      snapshots: { [SESSION_ID]: makeSnapshot(preSyncEvents) },
      syncSessionId: SESSION_ID,
      syncStatus: 'syncing',
      syncBySession: { [SESSION_ID]: { status: 'syncing', error: null } },
      health: { ok: true, active: [], active_runs: [] },
      activeSessionIds: new Set(),
      loadingSessionId: null,
      loadingSessionIds: new Set(),
      error: null
    })

    const { container } = render(<Timeline />)
    act(() => { flushRafs() })
    harness.scrollToIndex.mockClear()

    // User grabs native scrollbar (pointerdown, no wheel event) and drags up from bottom.
    fireEvent.pointerDown(container.querySelector('.timeline')!)
    act(() => { harness.atBottomStateChange?.(false) })
    fireEvent.pointerUp(window)

    act(() => {
      useAppStore.setState({
        snapshots: {
          [SESSION_ID]: makeSnapshot([
            ...preSyncEvents,
            ev(3, 'turn_started', { run_id: 'r2', prompt: 'Second' }),
            ev(4, 'turn_finished', { run_id: 'r2', result_text: 'Reply 2' })
          ])
        },
        syncStatus: 'live',
        syncBySession: { [SESSION_ID]: { status: 'live', error: null } }
      })
    })
    act(() => { flushRafs() })

    expect(harness.scrollToIndex).not.toHaveBeenCalledWith({ index: 'LAST', align: 'end', behavior: 'auto' })
  })
})
