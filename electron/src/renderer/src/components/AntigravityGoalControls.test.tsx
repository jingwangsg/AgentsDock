import { act, cleanup, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { AgentsDockAPI } from '@shared/ipc'
import type { Health, Session } from '@shared/types'
import { setLocale } from '@shared/i18n'
import { useAppStore } from '../store/app-store'
import { AntigravityGoalControls } from './AntigravityGoalControls'

const session: Session = { id: 'gemini-chat', backend: 'gemini', title: 'Antigravity chat' }
const active: Session = { ...session, gemini_goal: {
  objective: 'The application builds.', status: 'active', set_at: new Date(Date.now() - 20_000).toISOString()
} }
const health = { ok: true, capabilities: { gemini_backend: { available: true, version: 1, goals: true } } } as Health
const setGoal = vi.fn()
const clearGoal = vi.fn()
const listeners = new Map<string, (payload: unknown) => void>()
const requested = 'Request sent to Antigravity. Waiting for goal status…'

function surface(chat: Session, { open = false, running = false } = {}) {
  return <AntigravityGoalControls session={chat} running={running} open={open} onOpenChange={vi.fn()} />
}

function serverEvent(type: string, sessionId = session.id) {
  act(() => listeners.get('server:event')?.({ profileId: 'a', profileGeneration: 1, event: { session_id: sessionId, type } }))
}

describe('Antigravity goals', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    listeners.clear()
    setGoal.mockResolvedValue({ accepted: true })
    clearGoal.mockResolvedValue({ accepted: true })
    setLocale('en')
    useAppStore.setState({ activeProfileId: 'a', profileGeneration: 1, switchingProfileId: null, health })
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      gemini: { setGoal, clearGoal },
      events: { on: (name: string, callback: (payload: unknown) => void) => {
        listeners.set(name, callback)
        return () => { listeners.delete(name) }
      } }
    } as unknown as AgentsDockAPI })
  })
  afterEach(() => { cleanup(); setLocale('en') })

  it('shows an active goal above the composer, and after Clear & stop waits through the stopped turn until the CLI ends it', async () => {
    const view = render(surface(active, { running: true }))
    const bar = screen.getByRole('region', { name: 'Antigravity goal' })
    expect(within(bar).getByText('The application builds.')).toBeInTheDocument()
    expect(within(bar).getByText(/^00:2\d$/)).toBeInTheDocument()
    await userEvent.setup().click(within(bar).getByRole('button', { name: 'Clear goal and stop current work' }))
    expect(clearGoal).toHaveBeenCalledWith(session.id)
    expect(await screen.findByText(requested)).toBeInTheDocument()
    // Force Send stops the running turn first; the command's own turn starts after it.
    serverEvent('turn_finished')
    serverEvent('turn_started', 'another-chat')
    serverEvent('turn_started')
    expect(screen.getByText(requested)).toBeInTheDocument()
    // The CLI's answer ends the goal: the bar and the wait go.
    view.rerender(surface({ ...active, gemini_goal: { ...active.gemini_goal!, status: 'cleared', ended_at: new Date().toISOString() } }))
    expect(screen.queryByRole('region', { name: 'Antigravity goal' })).not.toBeInTheDocument()
    expect(screen.queryByText(requested)).not.toBeInTheDocument()
  })

  it('stops waiting when the command\'s turn ends without a goal change, also when it ended before the answer', async () => {
    render(surface(session, { open: true }))
    const dialog = screen.getByRole('dialog', { name: 'Antigravity goal' })
    const user = userEvent.setup()
    await user.type(within(dialog).getByRole('textbox', { name: 'Goal' }), 'Ship it.')
    setGoal.mockImplementationOnce(async () => {
      serverEvent('turn_started')
      serverEvent('turn_finished')
      return { accepted: true }
    })
    await user.click(within(dialog).getByRole('button', { name: 'Start goal' }))
    expect(setGoal).toHaveBeenCalledWith(session.id, 'Ship it.')
    await waitFor(() => expect(within(dialog).getByRole('button', { name: 'Start goal' })).toBeEnabled())
    expect(screen.queryByText(requested)).not.toBeInTheDocument()
  })

  it('replaces a goal while Antigravity is working, which stops the current work first', async () => {
    render(surface(active, { open: true, running: true }))
    const dialog = screen.getByRole('dialog', { name: 'Antigravity goal' })
    expect(within(dialog).getByText('Replacing stops the current work; Antigravity then continues with the new goal.')).toBeInTheDocument()
    expect(within(dialog).getByRole('button', { name: 'Clear goal and stop current work' })).toHaveTextContent('Clear & stop')
    const field = within(dialog).getByRole('textbox', { name: 'Goal' })
    await waitFor(() => expect(field).toHaveValue('The application builds.'))
    const user = userEvent.setup()
    await user.clear(field)
    await user.type(field, 'All tests pass.')
    await user.click(within(dialog).getByRole('button', { name: 'Replace goal' }))
    expect(setGoal).toHaveBeenCalledWith(session.id, 'All tests pass.')
    // While the request waits, it is not sent again.
    expect(within(dialog).getByRole('button', { name: 'Replace goal' })).toBeDisabled()
  })

  it('stops waiting when the queue drops the command before its turn starts', async () => {
    render(surface(active, { open: true, running: true }))
    const dialog = screen.getByRole('dialog', { name: 'Antigravity goal' })
    const user = userEvent.setup()
    await user.click(within(dialog).getByRole('button', { name: 'Replace goal' }))
    expect(await within(dialog).findByText(requested)).toBeInTheDocument()
    // The server removes a queued turn it cannot start, for example when the runtime check refuses it.
    serverEvent('turn_stopped')
    serverEvent('turn_unqueued')
    expect(screen.queryByText(requested)).not.toBeInTheDocument()
    expect(within(dialog).getByRole('button', { name: 'Replace goal' })).toBeEnabled()
  })

  it('does not leave a declined goal request waiting or accept a second clear', async () => {
    clearGoal.mockResolvedValueOnce({ accepted: false })
    render(surface(active))
    const button = screen.getByRole('button', { name: 'Clear goal' })
    const user = userEvent.setup()
    await user.click(button)
    expect(await screen.findByRole('alert')).toBeVisible()
    expect(screen.queryByText(requested)).not.toBeInTheDocument()
    await user.click(button)
    expect(button).toBeDisabled()
    expect(clearGoal).toHaveBeenCalledTimes(2)
  })

  it('keeps a rejected request in the dialog with its reason', async () => {
    setGoal.mockRejectedValueOnce(new Error("Error invoking remote method 'gemini:goal:set': Error: Enter a goal for Antigravity"))
    render(surface(session, { open: true }))
    const dialog = screen.getByRole('dialog', { name: 'Antigravity goal' })
    const user = userEvent.setup()
    await user.type(within(dialog).getByRole('textbox', { name: 'Goal' }), 'clear')
    await user.click(within(dialog).getByRole('button', { name: 'Start goal' }))
    expect(await within(dialog).findByRole('alert')).toHaveTextContent(/^Enter a goal for Antigravity$/)
    expect(within(dialog).getByRole('textbox', { name: 'Goal' })).toHaveValue('clear')
    expect(screen.queryByText(requested)).not.toBeInTheDocument()
  })

  it('drops a rejected request\'s reason when the chat changes backend and back', async () => {
    setGoal.mockRejectedValueOnce(new Error('Enter a goal for Antigravity'))
    const view = render(surface(session, { open: true }))
    const dialog = screen.getByRole('dialog', { name: 'Antigravity goal' })
    const user = userEvent.setup()
    await user.type(within(dialog).getByRole('textbox', { name: 'Goal' }), 'clear')
    await user.click(within(dialog).getByRole('button', { name: 'Start goal' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('Enter a goal for Antigravity')
    // The composer closes the dialog on a backend change, so a kept reason would show above the composer.
    view.rerender(surface({ ...session, backend: 'cursor' }))
    view.rerender(surface(session))
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
  })

  it('leaves the dialog usable when a request returns while the chat is on another backend', async () => {
    let answer!: () => void
    setGoal.mockImplementationOnce(() => new Promise(resolve => { answer = () => resolve({ accepted: true }) }))
    const view = render(surface(session, { open: true }))
    const user = userEvent.setup()
    await user.type(within(screen.getByRole('dialog', { name: 'Antigravity goal' })).getByRole('textbox', { name: 'Goal' }), 'Ship it.')
    await user.click(screen.getByRole('button', { name: 'Start goal' }))
    view.rerender(surface({ ...session, backend: 'cursor' }, { open: true }))
    await act(async () => answer())
    view.rerender(surface(session, { open: true }))
    expect(within(screen.getByRole('dialog', { name: 'Antigravity goal' })).getByRole('textbox', { name: 'Goal' })).toBeEnabled()
  })

  it('shows an ended goal in the dialog only, in the chosen language', () => {
    setLocale('zh-CN')
    render(surface({ ...active, gemini_goal: { ...active.gemini_goal!, status: 'achieved', ended_at: new Date().toISOString() } }, { open: true }))
    expect(screen.getByText('目标已达成')).toBeInTheDocument()
    expect(screen.queryByRole('region', { name: 'Antigravity 目标' })).not.toBeInTheDocument()
    expect(screen.getByRole('button', { name: '开始目标' })).toBeEnabled()
  })

  it('offers nothing on a server without Antigravity goals', () => {
    useAppStore.setState({ health: { ok: true, capabilities: { gemini_backend: { available: true, version: 1 } } } as Health })
    render(surface(active, { open: true }))
    expect(screen.queryByRole('region')).not.toBeInTheDocument()
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
  })
})
