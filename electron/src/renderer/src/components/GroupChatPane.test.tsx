import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { AgentsDockAPI } from '@shared/ipc'
import type { GroupChat, GroupChatEvent, PublicServerProfile, Session } from '@shared/types'
import { useAppStore } from '../store/app-store'
import { GroupChatPane, groupVisibleForServer } from './GroupChatPane'

const profile: PublicServerProfile = {
  id: 'profile-hub',
  name: 'Hub',
  serverUrl: 'https://hub.example:7850',
  serverIdentity: 'hub-id',
  hasAccessToken: true,
  serverSetupComplete: true,
  connectionState: 'online',
  cachedUnreadCount: 0
}

const sampleGroup: GroupChat = {
  id: 'grp-1',
  title: 'Cross-Server War Room',
  folder: 'General',
  home_server_identity: 'hub-id',
  home_server_name: 'Hub',
  entry_server_identity: 'hub-id',
  max_relay_rounds: 3,
  wave_id: 1,
  stop_epoch: 0,
  created_at: '2026-11-30T10:00:00Z',
  updated_at: '2026-11-30T10:01:00Z',
  latest_event_at: '2026-11-30T10:01:00Z',
  latest_seq: 2,
  last_read_seq: 2,
  unread: false,
  member_count: 2,
  running: true,
  active_members: {
    'mem-1': {
      dispatch_id: 'disp-1',
      membership_id: 'mem-1',
      state: 'running',
      wave_id: 1,
      relay_round: 0,
      run_id: 'run-1',
      queued_id: null,
      started_at: '2026-11-30T10:00:50Z'
    }
  },
  pending_cancellations: [],
  members: [
    {
      membership_id: 'mem-1',
      key: 'hub-id:chat-local',
      server_identity: 'hub-id',
      server_name: '',
      session_id: 'chat-local',
      title: 'Local Codex',
      backend: 'codex',
      joined_seq: 0,
      last_delivered_seq: 1,
      joined_at: '2026-11-30T10:00:00Z'
    },
    {
      membership_id: 'mem-2',
      key: 'remote-a:chat-remote',
      server_identity: 'remote-a',
      server_name: 'MacStudio',
      session_id: 'chat-remote',
      title: 'Remote Claude',
      backend: 'claude',
      joined_seq: 0,
      last_delivered_seq: 2,
      joined_at: '2026-11-30T10:00:00Z'
    }
  ]
}

const sampleEvents: GroupChatEvent[] = [
  {
    id: 'evt-1',
    group_id: 'grp-1',
    seq: 1,
    type: 'group_user_message',
    wave_id: 1,
    relay_round: 0,
    sender_kind: 'user',
    sender_membership_id: null,
    sender_server_identity: null,
    sender_server_name: null,
    sender_session_id: null,
    sender_title: null,
    sender_backend: null,
    text: 'Compare the build logs.',
    dispatch_id: null,
    client_request_id: 'req-1',
    metadata: {},
    ts: '2026-11-30T10:00:50Z'
  },
  {
    id: 'evt-2',
    group_id: 'grp-1',
    seq: 2,
    type: 'group_agent_message',
    wave_id: 1,
    relay_round: 1,
    sender_kind: 'agent',
    sender_membership_id: 'mem-2',
    sender_server_identity: 'remote-a',
    sender_server_name: 'MacStudio',
    sender_session_id: 'chat-remote',
    sender_title: 'Remote Claude',
    sender_backend: 'claude',
    text: 'Looks clean on **MacStudio**.',
    dispatch_id: 'disp-2',
    client_request_id: null,
    metadata: {},
    ts: '2026-11-30T10:01:00Z'
  }
]

const localSession: Session = {
  id: 'chat-local',
  title: 'Local Codex',
  folder: 'General',
  backend: 'codex'
}

describe('GroupChatPane', () => {
  const sendMessage = vi.fn()
  const stopGroup = vi.fn()
  const removeMember = vi.fn()
  const addMembers = vi.fn()
  const updateGroup = vi.fn()
  const createCrossServerChat = vi.fn()
  const unsubscribe = vi.fn().mockResolvedValue(undefined)

  beforeEach(() => {
    vi.clearAllMocks()
    sendMessage.mockResolvedValue({
      group: { ...sampleGroup, latest_seq: 3 },
      event: {
        id: 'evt-3',
        group_id: 'grp-1',
        seq: 3,
        type: 'group_user_message',
        wave_id: 2,
        relay_round: 0,
        sender_kind: 'user',
        sender_membership_id: null,
        sender_server_identity: null,
        sender_server_name: null,
        sender_session_id: null,
        sender_title: null,
        sender_backend: null,
        text: '@Build Runner(MacStudio) Please check builds',
        dispatch_id: null,
        client_request_id: 'req-2',
        metadata: {},
        ts: '2026-11-30T10:02:00Z'
      },
      added_members: [],
      deduplicated: false
    })
    stopGroup.mockResolvedValue({
      group: { ...sampleGroup, running: false, active_members: {} },
      event: {
        id: 'evt-stop',
        group_id: 'grp-1',
        seq: 3,
        type: 'group_stopped',
        wave_id: 1,
        relay_round: 0,
        sender_kind: 'system',
        sender_membership_id: null,
        sender_server_identity: null,
        sender_server_name: null,
        sender_session_id: null,
        sender_title: null,
        sender_backend: null,
        text: 'Group chat stopped',
        dispatch_id: null,
        client_request_id: null,
        metadata: {},
        ts: '2026-11-30T10:02:05Z'
      },
      cancelled_count: 1
    })
    removeMember.mockResolvedValue({
      group: { ...sampleGroup, members: [sampleGroup.members[0]], member_count: 1 },
      event: {
        id: 'evt-rem',
        group_id: 'grp-1',
        seq: 3,
        type: 'group_member_removed',
        wave_id: 1,
        relay_round: 0,
        sender_kind: 'system',
        sender_membership_id: null,
        sender_server_identity: null,
        sender_server_name: null,
        sender_session_id: null,
        sender_title: null,
        sender_backend: null,
        text: 'Remote Claude left the group chat',
        dispatch_id: null,
        client_request_id: null,
        metadata: {},
        ts: '2026-11-30T10:02:10Z'
      }
    })
    addMembers.mockResolvedValue({
      group: sampleGroup,
      added: [],
      events: []
    })
    updateGroup.mockResolvedValue({ ...sampleGroup, max_relay_rounds: 5 })
    createCrossServerChat.mockResolvedValue({
      id: 'chat-new-remote',
      title: 'GPU Worker',
      folder: 'General',
      backend: 'claude'
    })

    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        crossServer: {
          chats: vi.fn().mockResolvedValue({
            create_chats: true,
            servers: [
              {
                server_identity: 'hub-id',
                name: '',
                group_chats_supported: true,
                default_cwd: '/workspace',
                chats: [
                  { id: 'chat-local', title: 'Local Codex', folder: 'General', backend: 'codex', cross_chat_handoff_supported: true }
                ]
              },
              {
                server_identity: 'remote-a',
                name: 'MacStudio',
                group_chats_supported: true,
                default_cwd: '/Users/dev',
                chats: [
                  { id: 'chat-remote', title: 'Remote Claude', folder: 'General', backend: 'claude', provider_session_id: '4c841ea8-d82d-4fc3-bff0-4f6f3168602d', cross_chat_handoff_supported: true },
                  { id: 'chat-remote-2', title: 'Build Runner', folder: 'Ops', backend: 'codex', cross_chat_handoff_supported: true }
                ]
              },
              {
                server_identity: 'remote-legacy',
                name: 'LegacyBox',
                group_chats_supported: false,
                chats: [
                  { id: 'chat-old', title: 'Old Agent', folder: 'General', backend: 'codex', cross_chat_handoff_supported: true }
                ]
              }
            ]
          }),
          createChat: createCrossServerChat
        },
        groupChats: {
          list: vi.fn().mockResolvedValue({ groups: [sampleGroup], server_identity: 'hub-id', revision: 1 }),
          get: vi.fn().mockResolvedValue({ group: sampleGroup, events: sampleEvents, has_more: false, latest_seq: 2 }),
          create: vi.fn().mockResolvedValue(sampleGroup),
          update: updateGroup,
          delete: vi.fn().mockResolvedValue(undefined),
          addMembers,
          removeMember,
          sendMessage,
          stop: stopGroup,
          markRead: vi.fn().mockResolvedValue(sampleGroup),
          subscribe: vi.fn().mockResolvedValue(undefined),
          unsubscribe
        }
      } as unknown as AgentsDockAPI
    })

    useAppStore.setState({
      profiles: [profile],
      activeProfileId: profile.id,
      profileGeneration: 1,
      switchingProfileId: null,
      connected: true,
      sessions: [localSession],
      selectedSessionId: localSession.id,
      chatPanes: { primary: localSession.id, secondary: null },
      selectedSurfaceId: null,
      groupChats: [sampleGroup],
      selectedGroupChatId: sampleGroup.id,
      groupChatEvents: { [sampleGroup.id]: sampleEvents },
      groupChatHasMore: { [sampleGroup.id]: false },
      groupChatLoading: false,
      health: {
        ok: true,
        server_identity: 'hub-id',
        capabilities: { group_chats_v1: { available: true, version: 1 } }
      } as never,
      runtimeCatalog: null,
      error: null
    })
  })

  afterEach(() => {
    cleanup()
  })

  it('renders cross-server members, round badge, @ picker with legacy server disabled, and sends with auto-add', async () => {
    render(<GroupChatPane group={sampleGroup} sidebarVisible onSidebarToggle={() => undefined} />)

    expect(screen.getByText('Cross-Server War Room')).toBeTruthy()
    expect(screen.getByText('Compare the build logs.')).toBeTruthy()
    expect(screen.getByText('Round 1')).toBeTruthy()
    expect(screen.getAllByText('MacStudio').length).toBeGreaterThan(0)

    const textarea = screen.getByPlaceholderText(/Type @ to invite/i)
    fireEvent.change(textarea, { target: { value: '@', selectionStart: 1 } })

    await waitFor(() => {
      expect(screen.getByText('Build Runner')).toBeTruthy()
      expect(screen.getByText('Old Agent')).toBeTruthy()
    })

    const legacyOption = screen.getByText('Old Agent').closest('button')
    expect(legacyOption?.disabled).toBe(true)
    expect(screen.getByText('Requires AgentsServer update')).toBeTruthy()

    fireEvent.mouseDown(screen.getByText('Build Runner').closest('button')!)
    fireEvent.change(textarea, { target: { value: 'Please check builds', selectionStart: 19 } })
    fireEvent.click(screen.getByRole('button', { name: 'Send' }))

    await waitFor(() => {
      expect(sendMessage).toHaveBeenCalledWith(
        expect.objectContaining({ profileId: 'profile-hub' }),
        'grp-1',
        expect.objectContaining({
          text: '@Build Runner(MacStudio) Please check builds',
          add_members: [{ server_identity: 'remote-a', session_id: 'chat-remote-2' }],
          client_request_id: expect.any(String)
        })
      )
    })
  })

  it('creates a new cross-server agent idempotently and adds it to the group', async () => {
    render(<GroupChatPane group={sampleGroup} sidebarVisible onSidebarToggle={() => undefined} />)
    fireEvent.click(screen.getByRole('button', { name: 'Add agent' }))

    await waitFor(() => {
      expect(screen.getByRole('button', { name: 'Create new agent…' })).toBeTruthy()
    })
    fireEvent.click(screen.getByRole('button', { name: 'Create new agent…' }))

    const serverSelect = screen.getByLabelText('Server') as HTMLSelectElement
    fireEvent.change(serverSelect, { target: { value: 'remote-a' } })
    fireEvent.change(screen.getByLabelText('Title'), { target: { value: 'GPU Worker' } })
    fireEvent.click(screen.getByRole('button', { name: 'Create & Add' }))

    await waitFor(() => {
      expect(createCrossServerChat).toHaveBeenCalledWith(
        expect.objectContaining({ profileId: 'profile-hub' }),
        expect.objectContaining({
          server_identity: 'remote-a',
          title: 'GPU Worker',
          client_request_id: expect.any(String)
        })
      )
      expect(addMembers).toHaveBeenCalledWith(
        expect.objectContaining({ profileId: 'profile-hub' }),
        'grp-1',
        [{ server_identity: 'remote-a', session_id: 'chat-new-remote' }]
      )
    })
  })

  it('stops running group chat and keeps underlying chat pane selection intact', async () => {
    render(<GroupChatPane group={sampleGroup} sidebarVisible onSidebarToggle={() => undefined} />)
    fireEvent.click(screen.getByRole('button', { name: 'Stop' }))

    await waitFor(() => {
      expect(stopGroup).toHaveBeenCalledWith(expect.objectContaining({ profileId: 'profile-hub' }), 'grp-1')
    })

    await useAppStore.getState().selectGroupChat('grp-1')
    expect(useAppStore.getState().selectedSessionId).toBe('chat-local')
    expect(useAppStore.getState().chatPanes.primary).toBe('chat-local')
  })

  it('filters visible groups accurately for Hub vs proxy remote servers', () => {
    expect(groupVisibleForServer(sampleGroup, 'hub-id')).toBe(true)
    expect(groupVisibleForServer(sampleGroup, 'remote-a')).toBe(true)
    expect(groupVisibleForServer(sampleGroup, 'remote-unrelated')).toBe(false)
    expect(groupVisibleForServer({ ...sampleGroup, entry_server_identity: 'remote-unrelated' }, 'remote-unrelated')).toBe(true)
  })

  it('finds chats by provider session id or chat id in group @ picker and Add agent modal', async () => {
    render(<GroupChatPane group={sampleGroup} sidebarVisible onSidebarToggle={() => undefined} />)
    const textarea = screen.getByPlaceholderText(/Type @ to invite/i)
    const uuid = '4c841ea8-d82d-4fc3-bff0-4f6f3168602d'

    fireEvent.change(textarea, { target: { value: `@${uuid.toUpperCase()}`, selectionStart: uuid.length + 1 } })
    await waitFor(() => {
      const options = within(screen.getByRole('listbox')).getAllByRole('option')
      expect(options.map(option => option.textContent)).toEqual([expect.stringContaining('Remote Claude')])
    })

    fireEvent.change(textarea, { target: { value: '@4c841ea8', selectionStart: 9 } })
    await waitFor(() => {
      const options = within(screen.getByRole('listbox')).getAllByRole('option')
      expect(options.map(option => option.textContent)).toEqual([expect.stringContaining('Remote Claude')])
    })

    fireEvent.click(screen.getByRole('button', { name: 'Add agent' }))
    const modalSearch = await screen.findByPlaceholderText(/Search agents/i)
    fireEvent.change(modalSearch, { target: { value: uuid } })
    await waitFor(() => {
      expect(screen.getAllByText('Remote Claude').length).toBeGreaterThan(0)
      expect(screen.queryByText('Build Runner')).toBeNull()
    })
  })
})
