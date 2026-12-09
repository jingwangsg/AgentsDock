import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { PublicServerProfile, WorkspaceProfileScope } from '@shared/types'
import { useAppStore } from '../store/app-store'
import { CrossChatPeerLink } from './CrossChatPeerLink'

afterEach(cleanup)

const originalSelectSession = useAppStore.getState().selectSession
const originalSwitchServer = useAppStore.getState().switchServer
afterEach(() => {
  useAppStore.setState({ selectSession: originalSelectSession, switchServer: originalSwitchServer })
})

const scope: WorkspaceProfileScope = { profileId: 'prof-a', profileGeneration: 1, serverIdentity: 'srv-a' }

beforeEach(() => {
  Object.defineProperty(window, 'agentsDock', { configurable: true, value: {} })
  useAppStore.setState({
    activeProfileId: 'prof-a',
    profileGeneration: 1,
    switchingProfileId: null,
    error: null,
    profiles: [
      { id: 'prof-a', name: 'Alpha', serverIdentity: 'srv-a' } as PublicServerProfile,
      { id: 'prof-b', name: 'Beta', serverIdentity: 'srv-b' } as PublicServerProfile
    ],
    sessions: [{ id: 'sess-local', title: 'Local', backend: 'codex' }],
    health: { ok: true, server_identity: 'srv-a' }
  })
})

describe('CrossChatPeerLink', () => {
  it('switches profile and selects the remote session for <server>/<session> and cross_server:<server>:<session>', async () => {
    const selectSession = vi.fn().mockResolvedValue(undefined)
    const switchServer = vi.fn().mockImplementation(async (profileId: string) => {
      useAppStore.setState({
        activeProfileId: profileId,
        profileGeneration: 2,
        sessions: [{ id: 'sess-remote', title: 'Remote', backend: 'claude' }],
        health: { ok: true, server_identity: 'srv-b' }
      })
      return true
    })
    useAppStore.setState({ selectSession, switchServer })

    const view = render(
      <CrossChatPeerLink peerId="srv-b/sess-remote" sessionId="sess-local" profileScope={scope}>
        Remote chat
      </CrossChatPeerLink>
    )
    fireEvent.click(screen.getByRole('button', { name: 'Remote chat' }))
    await waitFor(() => expect(selectSession).toHaveBeenCalledExactlyOnceWith('sess-remote'))
    expect(switchServer).toHaveBeenCalledExactlyOnceWith('prof-b')

    view.unmount()
    selectSession.mockClear()
    switchServer.mockClear()
    useAppStore.setState({
      activeProfileId: 'prof-a',
      profileGeneration: 1,
      sessions: [{ id: 'sess-local', title: 'Local', backend: 'codex' }],
      health: { ok: true, server_identity: 'srv-a' }
    })

    render(
      <CrossChatPeerLink peerId="cross_server:srv-b:sess-remote" sessionId="sess-local" profileScope={scope}>
        Remote colon chat
      </CrossChatPeerLink>
    )
    fireEvent.click(screen.getByRole('button', { name: 'Remote colon chat' }))
    await waitFor(() => expect(selectSession).toHaveBeenCalledExactlyOnceWith('sess-remote'))
    expect(switchServer).toHaveBeenCalledExactlyOnceWith('prof-b')
  })

  it('renders a non-interactive strong element when no matching profile exists or peer key is malformed', () => {
    render(
      <>
        <CrossChatPeerLink peerId="srv-unknown/sess-remote" sessionId="sess-local" profileScope={scope}>
          Unknown server
        </CrossChatPeerLink>
        <CrossChatPeerLink peerId="cross_server:broken" sessionId="sess-local" profileScope={scope}>
          Malformed peer
        </CrossChatPeerLink>
      </>
    )
    expect(screen.queryByRole('button')).not.toBeInTheDocument()
    expect(screen.getByText('Unknown server').tagName).toBe('STRONG')
    expect(screen.getByText('Malformed peer').tagName).toBe('STRONG')
  })
})
