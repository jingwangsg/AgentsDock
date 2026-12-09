import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { Event, ProviderPendingInteraction, Session } from '@shared/types'
import { useAppStore } from '../store/app-store'
import { SessionInteractionShelf } from './SessionInteractionShelf'

function makeSession(overrides: Partial<Session>): Session {
  return {
    id: 'sess-gemini',
    title: 'Antigravity chat',
    backend: 'gemini',
    cwd: '/tmp',
    created_at: '2026-12-09T00:00:00Z',
    updated_at: '2026-12-09T00:00:00Z',
    ...overrides
  } as Session
}

const sampleInteraction: ProviderPendingInteraction = {
  id: 'gmi_1',
  session_id: 'sess-gemini',
  thread_id: '',
  turn_id: 'run_1',
  item_id: '99',
  method: 'item/tool/requestUserInput',
  params: {
    questions: [
      {
        id: 'q1',
        question: 'Favorite fruit?',
        isOther: true,
        multiSelect: false,
        options: [{ label: 'Apple' }, { label: 'Banana' }]
      },
      {
        id: 'q2',
        question: 'Select colors',
        isOther: true,
        multiSelect: true,
        options: [{ label: 'Red' }, { label: 'Blue' }]
      }
    ]
  },
  created_at: '2026-12-09T00:00:01Z'
}

describe('SessionInteractionShelf', () => {
  const listeners = new Map<string, Set<(payload: unknown) => void>>()
  let interactionsMock: ReturnType<typeof vi.fn>
  let resolveMock: ReturnType<typeof vi.fn>

  beforeEach(() => {
    listeners.clear()
    interactionsMock = vi.fn().mockResolvedValue({ session_id: 'sess-gemini', pending_interactions: [] })
    resolveMock = vi.fn().mockResolvedValue({ id: 'gmi_1' })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        sessions: {
          interactions: interactionsMock,
          resolveInteraction: resolveMock
        },
        events: {
          on: vi.fn((channel: string, cb: (payload: unknown) => void) => {
            if (!listeners.has(channel)) listeners.set(channel, new Set())
            listeners.get(channel)!.add(cb)
            return () => listeners.get(channel)?.delete(cb)
          })
        }
      }
    })
    useAppStore.setState({
      activeProfileId: 'prof-1',
      profileGeneration: 1,
      connected: true,
      activeSessionIds: new Set(['sess-gemini']),
      selectedSessionId: 'sess-gemini',
      sessions: [makeSession({ needs_user_action: true, pending_interaction_count: 1 })]
    })
  })

  afterEach(() => {
    cleanup()
    vi.restoreAllMocks()
  })

  it('renders Antigravity question cards from live events and resolves answers', async () => {
    interactionsMock.mockResolvedValueOnce({
      session_id: 'sess-gemini',
      pending_interactions: [sampleInteraction]
    })
    render(<SessionInteractionShelf />)

    await waitFor(() => {
      expect(screen.getByText('Favorite fruit?')).toBeInTheDocument()
    })
    expect(screen.getByText('Select colors')).toBeInTheDocument()

    fireEvent.click(screen.getByRole('radio', { name: 'Banana' }))
    fireEvent.click(screen.getByRole('checkbox', { name: 'Red' }))
    fireEvent.click(screen.getByRole('checkbox', { name: 'Blue' }))

    interactionsMock.mockResolvedValueOnce({ session_id: 'sess-gemini', pending_interactions: [] })
    fireEvent.click(screen.getByRole('button', { name: /Send answer/i }))

    await waitFor(() => {
      expect(resolveMock).toHaveBeenCalledWith('sess-gemini', 'gmi_1', {
        answers: {
          q1: { answers: ['Banana'] },
          q2: { answers: ['Red', 'Blue'] }
        }
      })
    })
  })

  it('shows incoming cursor_interaction_requested live events and clears on resolved', async () => {
    const cursorSession = makeSession({ id: 'sess-cursor', title: 'Cursor chat', backend: 'cursor' })
    useAppStore.setState({
      activeSessionIds: new Set(['sess-cursor']),
      selectedSessionId: 'sess-cursor',
      sessions: [cursorSession]
    })
    interactionsMock.mockResolvedValue({ session_id: 'sess-cursor', pending_interactions: [] })

    render(<SessionInteractionShelf session={cursorSession} />)

    const cursorInteraction: ProviderPendingInteraction = {
      ...sampleInteraction,
      id: 'ask_1',
      session_id: 'sess-cursor',
      params: {
        questions: [{ id: 'q1', question: 'Use TypeScript?', isOther: false, multiSelect: false, options: [{ label: 'Yes' }, { label: 'No' }] }]
      }
    }
    interactionsMock.mockResolvedValueOnce({ session_id: 'sess-cursor', pending_interactions: [cursorInteraction] })

    await act(async () => {
      for (const cb of listeners.get('server:event') ?? []) {
        cb({
          profileId: 'prof-1',
          profileGeneration: 1,
          event: {
            id: 'ev-req',
            seq: 5,
            session_id: 'sess-cursor',
            type: 'cursor_interaction_requested',
            ts: '2026-12-09T00:00:02Z',
            interaction: cursorInteraction
          } as Event
        })
      }
    })

    await waitFor(() => {
      expect(screen.getByText('Use TypeScript?')).toBeInTheDocument()
    })

    interactionsMock.mockResolvedValueOnce({ session_id: 'sess-cursor', pending_interactions: [] })
    await act(async () => {
      for (const cb of listeners.get('server:event') ?? []) {
        cb({
          profileId: 'prof-1',
          profileGeneration: 1,
          event: {
            id: 'ev-res',
            seq: 6,
            session_id: 'sess-cursor',
            type: 'cursor_interaction_resolved',
            ts: '2026-12-09T00:00:03Z',
            interaction_id: 'ask_1'
          } as Event
        })
      }
    })

    await waitFor(() => {
      expect(screen.queryByText('Use TypeScript?')).toBeNull()
    })
  })

  it('does not mount duplicate shelves for codex or claude sessions', () => {
    const claudeSession = makeSession({ id: 'sess-claude', backend: 'claude', needs_user_action: true })
    render(<SessionInteractionShelf session={claudeSession} />)
    expect(interactionsMock).not.toHaveBeenCalled()
  })
})
