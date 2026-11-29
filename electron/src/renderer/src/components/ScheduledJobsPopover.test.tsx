import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { AgentsDockAPI } from '@shared/ipc'
import type { Session } from '@shared/types'
import { useAppStore } from '../store/app-store'
import { JobDialog } from './Dialogs'
import { ScheduledJobsPopover } from './ScheduledJobsPopover'

const session: Session = { id: 'chat-1', title: 'Chat', backend: 'codex' }
const styles = readFileSync(resolve(process.cwd(), 'src/renderer/src/styles.css'), 'utf8')

describe('ScheduledJobsPopover', () => {
  beforeEach(() => {
    useAppStore.setState({
      sessions: [session],
      selectedSessionId: session.id,
      jobs: [{ id: 'job-1', session_id: session.id, title: 'Status', prompt: 'Check status', interval_seconds: 3600 }],
      health: null,
      runtimeCatalog: null,
      snapshots: {},
      activeSessionIds: new Set(),
      modals: { ...useAppStore.getState().modals, job: false }
    })
  })

  afterEach(() => {
    cleanup()
    vi.restoreAllMocks()
  })

  it('separates the add action from jobs and renders the schedule at row size', async () => {
    render(<ScheduledJobsPopover session={session} />)
    await userEvent.setup().click(screen.getByRole('button', { name: 'Scheduled jobs' }))

    const schedule = await screen.findByText('Every 1h')
    expect(schedule).toHaveClass('jobs-menu-schedule')
    expect(schedule.tagName).toBe('SPAN')

    const add = screen.getByRole('button', { name: 'Add scheduled job' })
    expect(add).toHaveClass('jobs-menu-add')
    expect(add.previousElementSibling).toHaveClass('menu-separator')
    expect(add.nextElementSibling).toHaveClass('menu-separator')
  })

  it('uses a clock for the scheduled-jobs header action', () => {
    render(<ScheduledJobsPopover session={session} />)

    expect(screen.getByRole('button', { name: 'Scheduled jobs' }).querySelector('svg')).toHaveClass('lucide-clock-3')
  })

  it('stretches every job, add action, and access option across the full menu row', async () => {
    render(<ScheduledJobsPopover session={session} />)
    await userEvent.setup().click(screen.getByRole('button', { name: 'Scheduled jobs' }))

    for (const name of ['Status, Every 1h, Scheduled', 'Add scheduled job', 'Full access', 'Read-only', 'Blocked']) {
      const row = screen.getByRole('button', { name })
      expect(row).toHaveClass('menu-item')
      expect(row.closest('.jobs-menu')).not.toBeNull()
    }

    const rowStyle = styles.match(/\.jobs-menu \.menu-item \{([^}]*)\}/)?.[1] ?? ''
    // Native buttons otherwise shrink to their labels, leaving the right side
    // outside both the shared hover highlight and the clickable hit area.
    expect(rowStyle).toMatch(/\bwidth:\s*100%;/)
    expect(rowStyle).toMatch(/\btext-align:\s*left;/)
  })

  it('contains long job names, keeps schedule metadata visible, and exposes the full name on hover', async () => {
    const title = 'Guard all Pat H100 Ray clusters across every production region'
    useAppStore.setState({
      jobs: [{ id: 'job-1', session_id: session.id, title, prompt: 'Check status', interval_seconds: 3600 }]
    })
    render(<ScheduledJobsPopover session={session} />)
    await userEvent.setup().click(screen.getByRole('button', { name: 'Scheduled jobs' }))

    const row = screen.getByRole('button', { name: `${title}, Every 1h, Scheduled` })
    expect(row).toHaveAttribute('title', `${title} — Scheduled`)
    expect(row.querySelector('.jobs-menu-title')).toHaveTextContent(title)
    expect(row.querySelector('.jobs-menu-schedule')).toHaveTextContent('Every 1h')
    expect(styles).toMatch(/\.jobs-menu \{[^}]*width:\s*min\(300px,[^}]*max-width:\s*300px;/s)
    expect(styles).toMatch(/\.jobs-menu-item \{[^}]*min-width:\s*0;[^}]*max-width:\s*100%;[^}]*overflow:\s*hidden;/s)
    expect(styles).toMatch(/\.jobs-menu-title \{[^}]*overflow:\s*hidden;[^}]*text-overflow:\s*ellipsis;[^}]*white-space:\s*nowrap;/s)
    expect(styles).toMatch(/\.jobs-menu-schedule \{[^}]*max-width:\s*50%;[^}]*overflow:\s*hidden;[^}]*text-overflow:\s*ellipsis;/s)
  })

  it('opens the scheduled-job dialog and closes it from its X button', async () => {
    const user = userEvent.setup()
    render(<><ScheduledJobsPopover session={session} /><JobDialog /></>)

    await user.click(screen.getByRole('button', { name: 'Scheduled jobs' }))
    await user.click(await screen.findByRole('button', { name: 'Add scheduled job' }))

    expect(await screen.findByRole('dialog', { name: 'Schedule a job' })).toBeVisible()
    await user.click(screen.getByRole('button', { name: 'Close Schedule a job' }))

    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Schedule a job' })).not.toBeInTheDocument())
    expect(useAppStore.getState().modals.job).toBe(false)
    expect(screen.queryByRole('button', { name: 'Add scheduled job' })).not.toBeInTheDocument()
  })

  it('keeps dialogs outside the native Electron drag region', () => {
    expect(styles).toMatch(/\.dialog-overlay \{[^}]*-webkit-app-region: no-drag;/s)
    expect(styles).toMatch(/\.form-dialog \{[^}]*-webkit-app-region: no-drag;/s)
  })

  it('keeps menu headings quiet and schedule metadata full-size and theme-blue', () => {
    expect(styles).toMatch(/\.jobs-menu \.menu-label \{[^}]*color: color-mix\(in srgb, var\(--faint\)[^}]*\}/s)
    expect(styles).toMatch(/\.jobs-menu-schedule \{[^}]*max-width: 50%;[^}]*color: color-mix\(in srgb, var\(--accent\) 82%, var\(--text\)\);[^}]*font: inherit;/s)
    // Schedule metadata keeps its meaning on hover; the shared menu row owns
    // the neutral highlight instead of turning the whole row blue and white.
    expect(styles).not.toMatch(/\.jobs-menu[^{}]*:hover[^{}]*\{[^}]*color: white;/s)
    expect(styles).toMatch(/\.menu-item:is\([^{}]*\):not\(\[data-disabled\]\):not\(:disabled\) \{ background: var\(--interaction-hover\); \}/)
  })

  it('distinguishes scheduled, disabled, and exactly attributed running jobs', async () => {
    useAppStore.setState({
      jobs: [
        { id: 'job-scheduled', session_id: session.id, title: 'Scheduled check', prompt: 'Check', interval_seconds: 3600 },
        { id: 'job-disabled', session_id: session.id, title: 'Disabled check', prompt: 'Check', interval_seconds: 3600, enabled: false },
        { id: 'job-running', session_id: session.id, title: 'Running check', prompt: 'Check', interval_seconds: 3600 }
      ],
      activeSessionIds: new Set([session.id]),
      health: { ok: true, active_runs: [{ session_id: session.id, run_id: 'run-current' }] },
      snapshots: {
        [session.id]: {
          session,
          events: [{ id: 'event-1', session_id: session.id, seq: 1, ts: '2026-09-11T00:00:00Z', type: 'turn_started', run_id: 'run-current', purpose: 'scheduled_job', job_id: 'job-running' }],
          queuedTurns: [], files: [], hasMoreEvents: false, filesTotal: 0, cachedAt: Date.now()
        }
      }
    })
    const user = userEvent.setup()
    render(<ScheduledJobsPopover session={session} />)
    await user.click(screen.getByRole('button', { name: 'Scheduled jobs' }))

    expect(screen.getByRole('button', { name: 'Scheduled check, Every 1h, Scheduled' }).querySelector('.jobs-menu-status')).toHaveClass('scheduled')
    expect(screen.getByRole('button', { name: 'Disabled check, Every 1h, Disabled' }).querySelector('.jobs-menu-status')).toHaveClass('disabled')
    const running = screen.getByRole('button', { name: 'Running check, Every 1h, Running' })
    expect(running.querySelector('.jobs-menu-status')).toHaveClass('running')

    fireEvent.contextMenu(running)
    expect(await screen.findByRole('menuitem', { name: 'Stop current run' })).toBeVisible()
  })

  it('does not show an old scheduled run as active during an unrelated chat turn', async () => {
    useAppStore.setState({
      activeSessionIds: new Set([session.id]),
      health: { ok: true, active_runs: [{ session_id: session.id, run_id: 'run-unrelated' }] },
      snapshots: {
        [session.id]: {
          session,
          events: [{ id: 'event-old', session_id: session.id, seq: 1, ts: '2026-09-11T00:00:00Z', type: 'turn_started', run_id: 'run-old', purpose: 'scheduled_job', job_id: 'job-1' }],
          queuedTurns: [], files: [], hasMoreEvents: false, filesTotal: 0, cachedAt: Date.now()
        }
      }
    })
    const user = userEvent.setup()
    render(<ScheduledJobsPopover session={session} />)
    await user.click(screen.getByRole('button', { name: 'Scheduled jobs' }))

    const row = screen.getByRole('button', { name: 'Status, Every 1h, Scheduled' })
    expect(row.querySelector('.jobs-menu-status')).toHaveClass('scheduled')
    fireEvent.contextMenu(row)
    expect(await screen.findByRole('menuitem', { name: 'Run once' })).toBeVisible()
    expect(screen.queryByRole('menuitem', { name: 'Stop current run' })).not.toBeInTheDocument()
  })

  it('does not enqueue another manual run while one is already pending', async () => {
    useAppStore.setState({
      jobs: [{ ...useAppStore.getState().jobs[0], manual_run_pending: true }]
    })
    const user = userEvent.setup()
    render(<ScheduledJobsPopover session={session} />)
    await user.click(screen.getByRole('button', { name: 'Scheduled jobs' }))
    fireEvent.contextMenu(screen.getByRole('button', { name: 'Status, Every 1h, Scheduled' }))

    expect(await screen.findByRole('menuitem', { name: 'Run pending' })).toHaveAttribute('aria-disabled', 'true')
  })

  it('runs once and pauses a schedule from its right-click menu', async () => {
    const job = useAppStore.getState().jobs[0]
    const run = vi.fn().mockResolvedValue({ ok: true, job_id: job.id, queued: false, deferred: true, manual_run_pending: true })
    const update = vi.fn().mockResolvedValue({ ...job, enabled: false })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { jobs: { run, update } } as unknown as AgentsDockAPI
    })
    const user = userEvent.setup()
    render(<ScheduledJobsPopover session={session} />)
    await user.click(screen.getByRole('button', { name: 'Scheduled jobs' }))
    const row = screen.getByRole('button', { name: 'Status, Every 1h, Scheduled' })

    fireEvent.contextMenu(row)
    await user.click(await screen.findByRole('menuitem', { name: 'Run once' }))
    await waitFor(() => expect(run).toHaveBeenCalledWith(job.id))

    fireEvent.contextMenu(row)
    expect(await screen.findByRole('menuitem', { name: 'Run pending' })).toHaveAttribute('aria-disabled', 'true')
    await user.click(await screen.findByRole('menuitem', { name: 'Pause schedule' }))
    await waitFor(() => expect(update).toHaveBeenCalledWith(job.id, { enabled: false }))
  })

  it.each(['chat', 'standalone'] as const)('uses the custom endpoint readiness for %s job run and resume actions', async contextMode => {
    const customSession: Session = { ...session, codex_provider: 'custom', model: 'shared-model' }
    useAppStore.setState({ sessions: [customSession], jobs: [{ ...useAppStore.getState().jobs[0], enabled: false, context_mode: contextMode, backend: 'codex' }],
      health: { ok: true, capabilities: { codex_provider_v1: { per_chat: true, per_chat_models: true } } }, runtimeCatalog: { backends: { codex: {
        models: [{ value: 'shared-model', label: 'Normal model', locked: true, locked_reason: 'Normal account model locked' }], efforts: [],
        custom_provider: { configured: true, available: true, model: 'shared-model', base_url: 'https://inference.example/v1' }
      } } }
    })
    const user = userEvent.setup()
    const { rerender } = render(<ScheduledJobsPopover session={customSession} />)
    await user.click(screen.getByRole('button', { name: 'Scheduled jobs' }))
    fireEvent.contextMenu(screen.getByRole('button', { name: 'Status, Every 1h, Disabled' }))
    expect(await screen.findByRole('menuitem', { name: 'Run once' })).not.toHaveAttribute('aria-disabled', 'true')
    expect(screen.getByRole('menuitem', { name: 'Resume schedule' })).not.toHaveAttribute('aria-disabled', 'true')
    useAppStore.setState(state => ({ runtimeCatalog: { backends: { codex: {
      ...state.runtimeCatalog!.backends.codex, custom_provider: { configured: false, available: false, model: null, base_url: null }
    } } } }))
    rerender(<ScheduledJobsPopover session={customSession} />)
    expect(screen.getByRole('menuitem', { name: 'Run once' })).toHaveAttribute('aria-disabled', 'true')
    expect(screen.getByRole('menuitem', { name: 'Resume schedule' })).toHaveAttribute('aria-disabled', 'true')
  })

  it('offers confirmed deletion when an existing job is right-clicked', async () => {
    const remove = vi.fn().mockResolvedValue(true)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { jobs: { remove } } as unknown as AgentsDockAPI
    })
    const user = userEvent.setup()
    render(<ScheduledJobsPopover session={session} />)
    await user.click(screen.getByRole('button', { name: 'Scheduled jobs' }))

    fireEvent.contextMenu(screen.getByRole('button', { name: 'Status, Every 1h, Scheduled' }))
    await user.click(await screen.findByRole('menuitem', { name: 'Delete scheduled job…' }))

    expect(await screen.findByRole('dialog', { name: 'Delete scheduled job?' })).toBeVisible()
    expect(remove).not.toHaveBeenCalled()
    await user.click(screen.getByRole('button', { name: 'Delete job' }))

    await waitFor(() => expect(remove).toHaveBeenCalledWith('job-1'))
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Delete scheduled job?' })).not.toBeInTheDocument())
  })

  it('keeps the confirmation open and explains a deletion failure', async () => {
    const remove = vi.fn().mockRejectedValue(new Error('The server refused this request.'))
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { jobs: { remove } } as unknown as AgentsDockAPI
    })
    const user = userEvent.setup()
    render(<ScheduledJobsPopover session={session} />)
    await user.click(screen.getByRole('button', { name: 'Scheduled jobs' }))

    fireEvent.contextMenu(screen.getByRole('button', { name: 'Status, Every 1h, Scheduled' }))
    await user.click(await screen.findByRole('menuitem', { name: 'Delete scheduled job…' }))
    await user.click(screen.getByRole('button', { name: 'Delete job' }))

    expect(await screen.findByRole('alert')).toHaveTextContent('The server refused this request.')
    expect(screen.getByRole('dialog', { name: 'Delete scheduled job?' })).toBeVisible()
    expect(screen.getByRole('button', { name: 'Delete job' })).toBeEnabled()
  })

  it('tracks an active standalone Cursor job run in its run chat and stops that run chat', async () => {
    const cursorSession: Session = { id: 'chat-cursor', title: 'Cursor', backend: 'cursor' }
    const runSession: Session = {
      id: 'run-cursor-1',
      title: 'Cursor standalone',
      backend: 'cursor',
      scheduled_job_run: { job_id: 'job-standalone-cursor', session_id: cursorSession.id }
    }
    const stopTurnForSession = vi.fn().mockResolvedValue(undefined)
    const originalStop = useAppStore.getState().stopTurnForSession
    useAppStore.setState({
      sessions: [cursorSession, runSession],
      selectedSessionId: cursorSession.id,
      jobs: [{
        id: 'job-standalone-cursor',
        session_id: cursorSession.id,
        title: 'Cursor standalone',
        prompt: 'Check status',
        interval_seconds: 3600,
        context_mode: 'standalone',
        backend: 'cursor'
      }],
      activeSessionIds: new Set([runSession.id]),
      health: {
        ok: true,
        active_runs: [{ session_id: runSession.id, run_id: 'run-standalone-1' }],
        capabilities: { cursor_backend: { available: true, required: false, version: 2, message: 'Ready', action: null } },
        runtimes: { cursor: { backend: 'cursor', status: 'ready', available: true, message: 'Ready' } }
      },
      snapshots: {
        [cursorSession.id]: {
          session: cursorSession,
          events: [{
            id: 'evt-ran-1',
            session_id: cursorSession.id,
            seq: 1,
            ts: '2026-11-29T00:00:00Z',
            type: 'job_ran',
            job_id: 'job-standalone-cursor',
            run_id: 'run-standalone-1',
            run_session_id: runSession.id
          }],
          queuedTurns: [],
          files: [],
          hasMoreEvents: false,
          filesTotal: 0,
          cachedAt: Date.now()
        }
      },
      stopTurnForSession
    })
    try {
      const user = userEvent.setup()
      render(<ScheduledJobsPopover session={cursorSession} />)
      await user.click(screen.getByRole('button', { name: 'Scheduled jobs' }))

      const row = screen.getByRole('button', { name: 'Cursor standalone, Every 1h, Running' })
      expect(row.querySelector('.jobs-menu-status')).toHaveClass('running')

      fireEvent.contextMenu(row)
      expect(await screen.findByRole('menuitem', { name: 'Run once' })).toHaveAttribute('aria-disabled', 'true')
      await user.click(await screen.findByRole('menuitem', { name: 'Stop current run' }))
      await waitFor(() => expect(stopTurnForSession).toHaveBeenCalledWith(runSession.id))
    } finally {
      useAppStore.setState({ stopTurnForSession: originalStop })
    }
  })

  it('disables Run once and Resume for a Cursor job when Cursor CLI is unavailable', async () => {
    const cursorSession: Session = { id: 'chat-cursor', title: 'Cursor', backend: 'cursor' }
    useAppStore.setState({
      sessions: [cursorSession],
      selectedSessionId: cursorSession.id,
      jobs: [{
        id: 'job-cursor-paused',
        session_id: cursorSession.id,
        title: 'Cursor check',
        prompt: 'Check status',
        interval_seconds: 3600,
        enabled: false,
        context_mode: 'chat',
        backend: 'cursor'
      }],
      health: {
        ok: true,
        capabilities: { cursor_backend: { available: true, required: false, version: 2, message: 'Ready', action: null } },
        runtimes: { cursor: { backend: 'cursor', status: 'missing', available: false, message: 'Cursor CLI not installed' } }
      }
    })
    const user = userEvent.setup()
    render(<ScheduledJobsPopover session={cursorSession} />)
    await user.click(screen.getByRole('button', { name: 'Scheduled jobs' }))

    fireEvent.contextMenu(screen.getByRole('button', { name: 'Cursor check, Every 1h, Disabled' }))
    expect(await screen.findByRole('menuitem', { name: 'Run once' })).toHaveAttribute('aria-disabled', 'true')
    expect(screen.getByRole('menuitem', { name: 'Resume schedule' })).toHaveAttribute('aria-disabled', 'true')
  })

  it('does not treat a follow-up user turn in a completed standalone run chat as the scheduled job running', async () => {
    const cursorSession: Session = { id: 'chat-cursor', title: 'Cursor', backend: 'cursor' }
    const runSession: Session = {
      id: 'run-chat-cursor-1',
      title: 'Cursor standalone · Run',
      backend: 'cursor',
      scheduled_job_run: { job_id: 'job-standalone-cursor', session_id: cursorSession.id }
    }
    useAppStore.setState({
      sessions: [cursorSession, runSession],
      selectedSessionId: cursorSession.id,
      activeSessionIds: new Set([runSession.id]),
      jobs: [{
        id: 'job-standalone-cursor',
        session_id: cursorSession.id,
        title: 'Cursor standalone',
        prompt: 'Audit status',
        interval_seconds: 3600,
        enabled: true,
        context_mode: 'standalone',
        backend: 'cursor'
      }],
      health: {
        ok: true,
        active: [runSession.id],
        active_runs: [{ session_id: runSession.id, run_id: 'run-user-followup' }],
        capabilities: { cursor_backend: { available: true, required: false, version: 2, message: 'Ready', action: null } },
        runtimes: { cursor: { backend: 'cursor', status: 'ready', available: true, message: 'Ready' } }
      },
      snapshots: {
        [cursorSession.id]: {
          session: cursorSession,
          events: [
            {
              id: 'evt-ran-1',
              session_id: cursorSession.id,
              seq: 1,
              ts: '2026-11-29T00:00:00Z',
              type: 'job_ran',
              job_id: 'job-standalone-cursor',
              run_id: 'run-standalone-1',
              run_session_id: runSession.id
            },
            {
              id: 'evt-finished-1',
              session_id: cursorSession.id,
              seq: 2,
              ts: '2026-11-29T00:01:00Z',
              type: 'job_finished',
              job_id: 'job-standalone-cursor',
              run_id: 'run-standalone-1',
              run_session_id: runSession.id
            }
          ],
          queuedTurns: [],
          files: [],
          hasMoreEvents: false,
          filesTotal: 0,
          cachedAt: Date.now()
        }
      }
    })
    const user = userEvent.setup()
    render(<ScheduledJobsPopover session={cursorSession} />)
    await user.click(screen.getByRole('button', { name: 'Scheduled jobs' }))

    const row = screen.getByRole('button', { name: 'Cursor standalone, Every 1h, Scheduled' })
    expect(row.querySelector('.jobs-menu-status')).toHaveClass('scheduled')

    fireEvent.contextMenu(row)
    expect(await screen.findByRole('menuitem', { name: 'Run once' })).not.toHaveAttribute('aria-disabled', 'true')
    expect(screen.queryByRole('menuitem', { name: 'Stop current run' })).not.toBeInTheDocument()
  })

  it('ignores a mismatched active run_id on a standalone run chat and keeps standalone events out of parent chat-mode state', async () => {
    const cursorSession: Session = { id: 'chat-cursor', title: 'Cursor', backend: 'cursor' }
    const runSession: Session = {
      id: 'run-chat-cursor-1',
      title: 'Cursor standalone · Run',
      backend: 'cursor',
      scheduled_job_run: { job_id: 'job-standalone-cursor', session_id: cursorSession.id }
    }
    useAppStore.setState({
      sessions: [cursorSession, runSession],
      selectedSessionId: cursorSession.id,
      activeSessionIds: new Set([cursorSession.id, runSession.id]),
      jobs: [{
        id: 'job-standalone-cursor',
        session_id: cursorSession.id,
        title: 'Cursor standalone',
        prompt: 'Audit status',
        interval_seconds: 3600,
        enabled: true,
        context_mode: 'standalone',
        backend: 'cursor'
      }],
      health: {
        ok: true,
        active: [cursorSession.id, runSession.id],
        active_runs: [{ session_id: runSession.id, run_id: 'run-user-followup' }],
        capabilities: { cursor_backend: { available: true, required: false, version: 2, message: 'Ready', action: null } },
        runtimes: { cursor: { backend: 'cursor', status: 'ready', available: true, message: 'Ready' } }
      },
      snapshots: {
        [cursorSession.id]: {
          session: cursorSession,
          events: [{
            id: 'evt-ran-1',
            session_id: cursorSession.id,
            seq: 1,
            ts: '2026-11-29T00:00:00Z',
            type: 'job_ran',
            job_id: 'job-standalone-cursor',
            run_id: 'run-standalone-1',
            run_session_id: runSession.id
          }],
          queuedTurns: [],
          files: [],
          hasMoreEvents: false,
          filesTotal: 0,
          cachedAt: Date.now()
        }
      }
    })
    const user = userEvent.setup()
    render(<ScheduledJobsPopover session={cursorSession} />)
    await user.click(screen.getByRole('button', { name: 'Scheduled jobs' }))

    const row = screen.getByRole('button', { name: 'Cursor standalone, Every 1h, Scheduled' })
    expect(row.querySelector('.jobs-menu-status')).toHaveClass('scheduled')

    fireEvent.contextMenu(row)
    expect(await screen.findByRole('menuitem', { name: 'Run once' })).not.toHaveAttribute('aria-disabled', 'true')
    expect(screen.queryByRole('menuitem', { name: 'Stop current run' })).not.toBeInTheDocument()
  })
})
