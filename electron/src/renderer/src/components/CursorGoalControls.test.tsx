import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { AgentsDockAPI } from '@shared/ipc'
import type { CursorRuntimeSnapshot, Session } from '@shared/types'
import { setLocale } from '@shared/i18n'
import { useAppStore } from '../store/app-store'
import { CursorRuntimeProvider } from './CursorRuntimeContext'
import { CursorGoalControls } from './CursorGoalControls'

const session: Session = { id: 'cursor-chat', backend: 'cursor', title: 'Cursor chat' }
const capability = { available: true, features: { goals: true } }
const empty: CursorRuntimeSnapshot = {
  available: true,
  persisted_session: true,
  status: { type: 'idle' },
  features: { goals: true },
  goal: null,
  goal_starting: false,
  goal_clearing: false
}
const activeRunning: CursorRuntimeSnapshot = {
  ...empty,
  status: { type: 'active', activeFlags: [] },
  goal: {
    goal_id: '00000000-0000-4000-8000-000000000001',
    objective: 'Fix tests and verify build.',
    status: 'active',
    active_duration_ms: 15_000,
    last_accrued_at_ms: Date.now() - 5_000,
    continuation_count: 2,
    context_tokens_added: 12_400
  }
}
const activeStopped: CursorRuntimeSnapshot = {
  ...empty,
  status: { type: 'idle' },
  goal: {
    goal_id: '00000000-0000-4000-8000-000000000001',
    objective: 'Fix tests and verify build.',
    status: 'active',
    active_duration_ms: 18_000,
    last_accrued_at_ms: Date.now() - 120_000,
    continuation_count: 2
  }
}
const pausedGoal: CursorRuntimeSnapshot = {
  ...empty,
  status: { type: 'idle' },
  goal: {
    goal_id: '00000000-0000-4000-8000-000000000001',
    objective: 'Fix tests and verify build.',
    status: 'paused',
    active_duration_ms: 30_000,
    continuation_count: 1
  }
}

const runtime = vi.fn()
const setGoal = vi.fn()
const clearGoal = vi.fn()
const listeners = new Map<string, (payload: unknown) => void>()

function surface(open = true) {
  return <CursorRuntimeProvider session={session} capability={capability}>
    <CursorGoalControls open={open} onOpenChange={vi.fn()} />
  </CursorRuntimeProvider>
}

describe('Cursor native goals', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    listeners.clear()
    runtime.mockResolvedValue(empty)
    setGoal.mockResolvedValue(empty)
    clearGoal.mockResolvedValue(empty)
    setLocale('en')
    useAppStore.setState({ activeProfileId: 'a', profileGeneration: 1, switchingProfileId: null, connected: true })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        cursor: { runtime, setGoal, clearGoal },
        events: {
          on: (name: string, callback: (payload: unknown) => void) => {
            listeners.set(name, callback)
            return () => { listeners.delete(name) }
          }
        }
      } as unknown as AgentsDockAPI
    })
  })

  afterEach(() => {
    cleanup()
    setLocale('en')
  })

  it('starts a native goal, refreshes only on matching profile events, and supports busy clear', async () => {
    render(surface())
    const user = userEvent.setup()
    const field = await screen.findByRole('textbox', { name: 'Goal objective' })
    await waitFor(() => expect(field).toBeEnabled())
    await user.type(field, 'Fix tests and verify build.')
    setGoal.mockResolvedValue({ ...empty, goal_starting: true })
    runtime.mockResolvedValue({ ...empty, goal_starting: true })
    await user.click(screen.getByRole('button', { name: 'Start goal' }))
    expect(setGoal).toHaveBeenCalledWith(session.id, { objective: 'Fix tests and verify build.', action: 'start' })
    expect(await screen.findByText('Request sent to Cursor. Waiting for goal status…')).toBeInTheDocument()

    runtime.mockResolvedValue(activeRunning)
    act(() => listeners.get('server:event')?.({
      profileId: 'another-server',
      profileGeneration: 1,
      event: { session_id: session.id, type: 'cursor_goal_changed' }
    }))
    expect(screen.queryByText('Active goal')).not.toBeInTheDocument()

    act(() => listeners.get('server:event')?.({
      profileId: 'a',
      profileGeneration: 1,
      event: { session_id: session.id, type: 'cursor_goal_changed' }
    }))
    expect(await screen.findByText('Active goal')).toBeInTheDocument()
    expect(screen.getByText('12,400')).toBeInTheDocument()

    const complete: CursorRuntimeSnapshot = {
      ...empty,
      status: { type: 'idle' },
      goal: { ...activeRunning.goal!, status: 'complete', active_duration_ms: 22_000 }
    }
    runtime.mockResolvedValue(complete)
    clearGoal.mockResolvedValue(complete)
    const dialog = screen.getByRole('dialog')
    await user.click(within(dialog).getByRole('button', { name: 'Clear goal and stop current work' }))
    expect(clearGoal).toHaveBeenCalledWith(session.id)
    expect(await screen.findByText('Goal complete')).toBeInTheDocument()
    expect(screen.getByText('00:22')).toBeInTheDocument()
    expect(within(dialog).getByRole('button', { name: 'Start goal' })).toBeEnabled()
  })

  it('freezes elapsed duration and offers Continue when a Cursor goal is active but stopped', async () => {
    runtime.mockResolvedValue(activeStopped)
    render(surface(false))
    const user = userEvent.setup()
    const summaryBar = await screen.findByRole('region', { name: 'Cursor goal' })
    expect(summaryBar).toHaveTextContent('Fix tests and verify build.')
    expect(summaryBar).toHaveTextContent('Stopped')
    // Must display frozen active_duration_ms (00:18), NOT add 120s since last_accrued_at_ms.
    expect(summaryBar).toHaveTextContent('00:18')

    setGoal.mockResolvedValue(activeRunning)
    runtime.mockResolvedValue(activeRunning)
    await user.click(within(summaryBar).getByRole('button', { name: 'Continue' }))
    expect(setGoal).toHaveBeenCalledWith(session.id, { action: 'continue' })
  })

  it('offers Resume when a Cursor goal is paused', async () => {
    runtime.mockResolvedValue(pausedGoal)
    render(surface(false))
    const user = userEvent.setup()
    const summaryBar = await screen.findByRole('region', { name: 'Cursor goal' })
    expect(summaryBar).toHaveTextContent('Paused')
    expect(summaryBar).toHaveTextContent('00:30')

    setGoal.mockResolvedValue(activeRunning)
    runtime.mockResolvedValue(activeRunning)
    await user.click(within(summaryBar).getByRole('button', { name: 'Resume' }))
    expect(setGoal).toHaveBeenCalledWith(session.id, { action: 'resume' })
  })

  it('retains retryable errors and drops late snapshots after profile switches', async () => {
    render(surface())
    const field = screen.getByRole('textbox', { name: 'Goal objective' })
    await waitFor(() => expect(field).toBeEnabled())
    fireEvent.change(field, { target: { value: 'Ship it.' } })
    setGoal.mockRejectedValueOnce(new Error('Cursor CLI is unavailable.'))
    await userEvent.setup().click(screen.getByRole('button', { name: 'Start goal' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('Cursor CLI is unavailable.')
    expect(field).toHaveValue('Ship it.')

    let resolve!: (value: CursorRuntimeSnapshot) => void
    setGoal.mockImplementationOnce(() => new Promise<CursorRuntimeSnapshot>(done => { resolve = done }))
    await userEvent.setup().click(screen.getByRole('button', { name: 'Start goal' }))
    act(() => useAppStore.setState({ activeProfileId: 'b', profileGeneration: 2 }))
    await act(async () => resolve(activeRunning))
    expect(screen.queryByText('Active goal')).not.toBeInTheDocument()
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
  })
})
