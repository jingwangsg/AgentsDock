import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { setLocale } from '@shared/i18n'
import type { AgentsDockAPI } from '@shared/ipc'
import type { Health, PublicServerProfile, Session } from '@shared/types'
import { useAppStore } from '../store/app-store'
import { Sidebar } from './Sidebar'
import { ChatHeader } from './ChatHeader'
import { NewAgentDialog } from './Composer'
import { HandoverChatDialog, HandoverTemplateSettings } from './Dialogs'
import { DEFAULT_HANDOVER_TEMPLATE } from '../lib/chat-references'

const profile: PublicServerProfile = {
  id: 'profile-a',
  name: 'Alpha',
  serverUrl: 'https://alpha.example:7850',
  serverIdentity: 'server-a',
  hasAccessToken: true,
  serverSetupComplete: true,
  connectionState: 'online',
  cachedUnreadCount: 0
}

const health: Health = {
  status: 'ok',
  version: '2.0.0',
  server_identity: 'server-a',
  capabilities: {
    cross_chat_handoffs_v1: {
      available: true,
      version: 7,
      actions: ['route', 'instruction', 'request_reply'],
      supported_target_backends: ['codex', 'claude', 'cursor', 'gemini'],
      features: {
        durable_route_grants: true,
        agent_cross_chat_routes: true,
        agent_ambient_local_handoffs: false,
        handover_template: true,
        handover_archive_routes: true,
        new_agent_handover_and_archive: true
      },
      agent_routes: {
        policy: 'default_deny',
        client_capability: 'agent_cross_chat_routes_v2'
      }
    },
    cross_server_mail_v1: { available: true }
  }
} as unknown as Health

const sourceSession = {
  id: 'sess_1111111111111111',
  title: 'Source Chat',
  folder: 'Work',
  backend: 'claude',
  claude_session_id: 'claude-src-111'
} as Session

const idleTarget = {
  id: 'sess_2222222222222222',
  title: 'Idle Target',
  folder: 'Work',
  backend: 'codex',
  codex_thread_id: 'thread-idle-222'
} as Session

const runningTarget = {
  id: 'sess_3333333333333333',
  title: 'Busy Target',
  folder: 'Lab',
  backend: 'claude',
  claude_session_id: 'claude-busy-333'
} as Session

const archivedChat = {
  id: 'sess_4444444444444444',
  title: 'Archived Chat',
  folder: 'Work',
  backend: 'claude',
  archived: true
} as Session

const opencodeChat = {
  id: 'sess_5555555555555555',
  title: 'OpenCode Chat',
  folder: 'Work',
  backend: 'opencode'
} as Session

const originalSendPromptForSession = useAppStore.getState().sendPromptForSession

function setupMocks(overrides: {
  sendTurn?: ReturnType<typeof vi.fn>
  crossServerChats?: ReturnType<typeof vi.fn>
  handoverTemplate?: ReturnType<typeof vi.fn>
  setHandoverTemplate?: ReturnType<typeof vi.fn>
} = {}) {
  const handoverTemplate = overrides.handoverTemplate ?? vi.fn().mockResolvedValue({
    template: null,
    default_template: DEFAULT_HANDOVER_TEMPLATE,
    placeholders: ['{{chat}}', '{{session_id}}'],
    updated_at: null
  })
  const setHandoverTemplate = overrides.setHandoverTemplate ?? vi.fn().mockImplementation(async (template: string | null) => ({
    template,
    default_template: DEFAULT_HANDOVER_TEMPLATE,
    placeholders: ['{{chat}}', '{{session_id}}'],
    updated_at: template ? '2026-11-30T00:00:00Z' : null
  }))
  const sendTurn = overrides.sendTurn ?? vi.fn().mockImplementation(async (input: { sessionId: string }) => {
    const session = useAppStore.getState().sessions.find(s => s.id === input.sessionId) ?? idleTarget
    const isBusy = useAppStore.getState().activeSessionIds.has(input.sessionId)
    return {
      session,
      queued: isBusy,
      queued_id: isBusy ? 'q_1' : undefined,
      event: {
        seq: 10,
        session_id: input.sessionId,
        type: isBusy ? 'turn_queued' : 'turn_started',
        queued_id: isBusy ? 'q_1' : undefined,
        created_at: '2026-11-30T00:00:00Z'
      }
    }
  })
  const crossServerChats = overrides.crossServerChats ?? vi.fn().mockResolvedValue({
    create_chats: false,
    servers: [
      {
        server_identity: 'server-a',
        name: 'Alpha',
        hidden: false,
        chats: [
          { id: sourceSession.id, title: sourceSession.title, folder: 'Work', backend: 'claude', provider_session_id: 'claude-src-111', cross_chat_handoff_supported: true },
          { id: idleTarget.id, title: idleTarget.title, folder: 'Work', backend: 'codex', provider_session_id: 'hub-prov-idle-999', cross_chat_handoff_supported: true },
          { id: runningTarget.id, title: runningTarget.title, folder: 'Lab', backend: 'claude', provider_session_id: 'claude-busy-333', cross_chat_handoff_supported: true }
        ]
      },
      {
        server_identity: 'server-b',
        name: 'Beta',
        hidden: false,
        chats: [
          { id: 'sess_bbbbbbbbbbbbbbbb', title: 'Remote Beta Chat', folder: 'Ops', backend: 'claude', provider_session_id: 'remote-prov-b', cross_chat_handoff_supported: true }
        ]
      }
    ]
  })
  Object.defineProperty(window, 'agentsDock', {
    configurable: true,
    value: {
      preferences: {
        get: vi.fn().mockImplementation((_key: string, fallback: unknown) => Promise.resolve(fallback)),
        set: vi.fn().mockResolvedValue(undefined),
        getScoped: vi.fn().mockResolvedValue(null),
        setScoped: vi.fn().mockResolvedValue(undefined),
        handoverTemplate,
        setHandoverTemplate
      },
      turns: { send: sendTurn },
      crossServer: { chats: crossServerChats },
      routes: { list: vi.fn().mockResolvedValue({ routes: [], max_routes: 10 }) }
    } as unknown as AgentsDockAPI
  })
  return { sendTurn, crossServerChats, handoverTemplate, setHandoverTemplate }
}

describe('Chat menu Handover to… (Desktop)', () => {
  beforeEach(() => {
    setLocale('en')
    useAppStore.setState({
      profiles: [profile],
      activeProfileId: profile.id,
      profileGeneration: 1,
      switchingProfileId: null,
      connected: true,
      health,
      runtimeCatalog: null,
      sessions: [sourceSession, idleTarget, runningTarget, archivedChat, opencodeChat],
      selectedSessionId: sourceSession.id,
      chatPanes: { primary: sourceSession.id, secondary: null },
      focusedChatPane: 'primary',
      folderOrder: ['Work', 'Lab'],
      collapsedFolders: new Set(),
      archivedCollapsed: false,
      activeSessionIds: new Set([runningTarget.id]),
      turnAdmissionTokens: {},
      pendingTurnSubmissions: {},
      drafts: { [idleTarget.id]: 'unsent draft in target' },
      chatReferencesBySession: {},
      teamReferencesBySession: {},
      uploadsBySession: {},
      uploadPathsBySession: {},
      snapshots: {},
      agentRoutesBySession: {},
      surfaces: [],
      selectedSurfaceId: null,
      error: null,
      sendPromptForSession: originalSendPromptForSession
    })
  })

  afterEach(() => {
    cleanup()
    setLocale('en')
    vi.restoreAllMocks()
    useAppStore.setState({ sendPromptForSession: originalSendPromptForSession })
  })

  it('exposes Handover to… in right-click context menu, row menu button, and ChatHeader menu; hides on archived and disables on opencode', async () => {
    setupMocks()
    const user = userEvent.setup()
    render(<><Sidebar /><ChatHeader /><HandoverChatDialog /></>)

    // 1. Right-click context menu on active chat
    fireEvent.contextMenu(screen.getByText('Source Chat').closest('.session-row')!)
    expect(await screen.findByRole('menuitem', { name: 'Handover to…' })).toBeEnabled()
    await user.keyboard('{Escape}')

    // 2. Right-click context menu on archived chat hides Handover to…
    fireEvent.contextMenu(screen.getByText('Archived Chat').closest('.session-row')!)
    expect(await screen.findByRole('menuitem', { name: 'Unarchive Chat' })).toBeInTheDocument()
    expect(screen.queryByRole('menuitem', { name: 'Handover to…' })).not.toBeInTheDocument()
    await user.keyboard('{Escape}')

    // 3. Right-click context menu on opencode chat disables Handover to…
    fireEvent.contextMenu(screen.getByText('OpenCode Chat').closest('.session-row')!)
    expect(await screen.findByRole('menuitem', { name: 'Handover to…' })).toHaveAttribute('data-disabled')
    await user.keyboard('{Escape}')

    // 4. Row menu button opens the same menu without selecting another chat
    const rowMenuBtn = screen.getByRole('button', { name: 'Chat actions: Idle Target' })
    await user.click(rowMenuBtn)
    expect(useAppStore.getState().selectedSessionId).toBe(sourceSession.id)
    expect(await screen.findByRole('menuitem', { name: 'Handover to…' })).toBeEnabled()
    await user.keyboard('{Escape}')

    // 5. ChatHeader Chat actions menu includes Handover to…
    await user.click(screen.getByRole('button', { name: 'Chat actions' }))
    expect(await screen.findByRole('menuitem', { name: 'Handover to…' })).toBeEnabled()
  })

  it('reuses the @ picker (excluding source, supporting session ID search & cross-server refusal) and sends structured @ reference to idle and running targets without navigating or clobbering drafts', async () => {
    const { sendTurn } = setupMocks()
    const notices: string[] = []
    const onNotice = (event: Event) => notices.push((event as CustomEvent<{ message: string }>).detail.message)
    window.addEventListener('agentsdock:status-notice', onNotice)
    const user = userEvent.setup()

    render(<><Sidebar /><HandoverChatDialog /></>)

    // Open Handover to… from row menu button on Source Chat
    await user.click(screen.getByRole('button', { name: 'Chat actions: Source Chat' }))
    await user.click(await screen.findByRole('menuitem', { name: 'Handover to…' }))

    expect(await screen.findByRole('dialog')).toBeInTheDocument()
    const listbox = screen.getByRole('listbox', { name: 'Chats' })

    // Source chat itself is excluded; remote cross-server chat arrives via hub fetch
    await waitFor(() => {
      expect(screen.getByRole('option', { name: /Remote Beta Chat/ })).toBeInTheDocument()
    })
    expect(screen.queryByRole('option', { name: /Source Chat/ })).not.toBeInTheDocument()
    expect(listbox).toBeInTheDocument()

    // Selecting a cross-server target refuses cleanly without sending
    await user.click(screen.getByRole('option', { name: /Remote Beta Chat/ }))
    expect(await screen.findByRole('alert')).toHaveTextContent(/another server.*Beta/i)
    expect(sendTurn).not.toHaveBeenCalled()

    // Search by provider session ID from hub's localSessionIds finds Idle Target
    const search = screen.getByPlaceholderText('Search chats by title, folder, or session ID')
    await user.type(search, 'hub-prov-idle-999')
    expect(screen.getByRole('option', { name: /Idle Target/ })).toBeInTheDocument()
    expect(screen.queryByRole('option', { name: /Busy Target/ })).not.toBeInTheDocument()

    // Select Idle Target -> sends normal turn (not steer) with real structured @ reference
    await user.click(screen.getByRole('option', { name: /Idle Target/ }))
    await waitFor(() => expect(sendTurn).toHaveBeenCalledTimes(1))

    const idleCall = sendTurn.mock.calls[0][0]
    expect(idleCall.sessionId).toBe(idleTarget.id)
    expect(idleCall.prompt).toContain(`All context from @Source Chat (session ${sourceSession.id}) is handed over to you.`)
    expect(idleCall.prompt).toContain('.canvas.tsx')
    expect(idleCall.prompt).toContain('do not archive until I reply')
    expect(idleCall.chatReferences).toEqual([{
      session_id: sourceSession.id,
      display_title_snapshot: 'Source Chat',
      source_text_start: 'All context from '.length,
      source_text_end: 'All context from @Source Chat'.length,
      action: 'route',
      grant_intent: true,
      handover_archive: true
    }])
    // Did NOT navigate to target or clobber target's unsent draft
    expect(useAppStore.getState().selectedSessionId).toBe(sourceSession.id)
    expect(useAppStore.getState().drafts[idleTarget.id]).toBe('unsent draft in target')
    expect(notices).toEqual(['Handover message sent to “Idle Target”.'])

    // Now test running target -> queues without steering and reports queued notice
    await user.click(screen.getByRole('button', { name: 'Chat actions: Source Chat' }))
    await user.click(await screen.findByRole('menuitem', { name: 'Handover to…' }))
    await user.click(await screen.findByRole('option', { name: /Busy Target/ }))
    await waitFor(() => expect(sendTurn).toHaveBeenCalledTimes(2))
    expect(sendTurn.mock.calls[1][0].sessionId).toBe(runningTarget.id)
    expect(useAppStore.getState().selectedSessionId).toBe(sourceSession.id)
    expect(notices).toEqual([
      'Handover message sent to “Idle Target”.',
      'Handover message queued for “Busy Target”.'
    ])

    window.removeEventListener('agentsdock:status-notice', onNotice)
  })

  it('uses zh-CN menu label, handover prompt, and queued feedback in Chinese locale', async () => {
    setLocale('zh-CN')
    const { sendTurn } = setupMocks()
    const notices: string[] = []
    const onNotice = (event: Event) => notices.push((event as CustomEvent<{ message: string }>).detail.message)
    window.addEventListener('agentsdock:status-notice', onNotice)
    const user = userEvent.setup()

    render(<><Sidebar /><HandoverChatDialog /></>)

    fireEvent.contextMenu(screen.getByText('Source Chat').closest('.session-row')!)
    await user.click(await screen.findByRole('menuitem', { name: '交接给…' }))
    await user.click(await screen.findByRole('option', { name: /Busy Target/ }))
    await waitFor(() => expect(sendTurn).toHaveBeenCalledTimes(1))

    expect(sendTurn.mock.calls[0][0].prompt).toContain(`@Source Chat （会话 ID：${sourceSession.id}）的所有 context 全都交给你`)
    expect(sendTurn.mock.calls[0][0].prompt).toContain('.canvas.tsx')
    expect(sendTurn.mock.calls[0][0].prompt).toContain('先问我怎么处理')
    expect(sendTurn.mock.calls[0][0].chatReferences).toEqual([{
      session_id: sourceSession.id,
      display_title_snapshot: 'Source Chat',
      source_text_start: 0,
      source_text_end: '@Source Chat'.length,
      action: 'route',
      grant_intent: true,
      handover_archive: true
    }])
    expect(notices).toEqual(['已向“Busy Target”排队交接消息。'])
    window.removeEventListener('agentsdock:status-notice', onNotice)
  })

  it('shows failure reason inline and stays open when the send fails', async () => {
    const sendTurn = vi.fn().mockRejectedValue(new Error('Target chat rejected the turn'))
    setupMocks({ sendTurn })
    const user = userEvent.setup()

    render(<><Sidebar /><HandoverChatDialog /></>)
    await act(async () => {
      window.dispatchEvent(new CustomEvent('agentsdock:handover-chat', { detail: sourceSession }))
    })
    await user.click(await screen.findByRole('option', { name: /Idle Target/ }))
    expect(await screen.findByRole('alert')).toHaveTextContent(/Target chat rejected the turn/)
    expect(screen.getByRole('dialog')).toBeInTheDocument()
  })

  it('uses custom server handover template with {{chat}} and {{session_id}} and validates/saves/resets in settings', async () => {
    const customTemplate = 'Take over {{chat}} and mirror oversized outputs to artifacts/handover/{{session_id}}/'
    const { sendTurn, setHandoverTemplate } = setupMocks({
      handoverTemplate: vi.fn().mockResolvedValue({
        template: customTemplate,
        default_template: DEFAULT_HANDOVER_TEMPLATE,
        placeholders: ['{{chat}}', '{{session_id}}'],
        updated_at: '2026-11-30T00:00:00Z'
      })
    })
    const user = userEvent.setup()

    render(<><Sidebar /><HandoverChatDialog /><HandoverTemplateSettings connected profileId={profile.id} profileGeneration={1} /></>)

    // Settings shows loaded custom template, blocks saving without {{chat}}, saves valid edit, and resets
    const editor = await screen.findByLabelText('Handover message template')
    await waitFor(() => expect(editor).toHaveValue(customTemplate))

    await user.clear(editor)
    await user.type(editor, 'Missing placeholder only {{session_id}}')
    await user.click(screen.getByRole('button', { name: 'Save template' }))
    expect(await screen.findByRole('alert')).toHaveTextContent(/\{\{chat\}\}/)
    expect(setHandoverTemplate).not.toHaveBeenCalled()

    fireEvent.change(editor, { target: { value: `{{chat}} ${'a'.repeat(8000)}` } })
    await user.click(screen.getByRole('button', { name: 'Save template' }))
    expect(await screen.findByRole('alert')).toHaveTextContent(/8000/)
    expect(setHandoverTemplate).not.toHaveBeenCalled()

    const edited = 'Please absorb {{chat}} ({{session_id}}) and verify artifacts before archiving.'
    await user.clear(editor)
    fireEvent.change(editor, { target: { value: edited } })
    await user.click(screen.getByRole('button', { name: 'Save template' }))
    await waitFor(() => expect(setHandoverTemplate).toHaveBeenCalledWith(edited))

    await user.click(screen.getByRole('button', { name: 'Reset to default' }))
    await waitFor(() => expect(setHandoverTemplate).toHaveBeenCalledWith(null))

    // Handover dialog sends using the server-returned custom template
    await act(async () => {
      window.dispatchEvent(new CustomEvent('agentsdock:handover-chat', { detail: sourceSession }))
    })
    await user.click(await screen.findByRole('option', { name: /Idle Target/ }))
    await waitFor(() => expect(sendTurn).toHaveBeenCalledTimes(1))
    expect(sendTurn.mock.calls[0][0].prompt).toBe(
      `Take over @Source Chat and mirror oversized outputs to artifacts/handover/${sourceSession.id}/`
    )
    expect(sendTurn.mock.calls[0][0].chatReferences).toEqual([{
      session_id: sourceSession.id,
      display_title_snapshot: 'Source Chat',
      source_text_start: 'Take over '.length,
      source_text_end: 'Take over @Source Chat'.length,
      action: 'route',
      grant_intent: true,
      handover_archive: true
    }])
  })

  it('resets HandoverTemplateSettings state on server switch even when new server read fails, and HandoverChatDialog surfaces non-404 template load errors without flashing max-references', async () => {
    const serverATemplate = 'Server A template {{chat}}'
    const readMock = vi.fn()
      .mockResolvedValueOnce({
        template: serverATemplate,
        default_template: DEFAULT_HANDOVER_TEMPLATE,
        placeholders: ['{{chat}}', '{{session_id}}'],
        updated_at: '2026-11-30T00:00:00Z',
        supported: true
      })
      .mockRejectedValueOnce(new Error('Server B unavailable'))
    const { sendTurn } = setupMocks({ handoverTemplate: readMock })
    const user = userEvent.setup()

    const { rerender } = render(
      <HandoverTemplateSettings connected profileId="profile-a" profileGeneration={1} />
    )
    const editor = await screen.findByLabelText('Handover message template')
    await waitFor(() => expect(editor).toHaveValue(serverATemplate))

    // Switch to Server B while connected stays true -> old Server A template clears even though Server B GET fails
    rerender(<HandoverTemplateSettings connected profileId="profile-b" profileGeneration={2} />)
    expect(await screen.findByRole('alert')).toHaveTextContent(/Server B unavailable/)
    expect(screen.getByLabelText('Handover message template')).not.toHaveValue(serverATemplate)

    // HandoverChatDialog surfaces non-404 template read failure and does not silently fall back to default
    const failDialogRead = vi.fn().mockRejectedValue(new Error('503 backend down'))
    setupMocks({ handoverTemplate: failDialogRead })
    const dialogView = render(<HandoverChatDialog />)
    await act(async () => {
      window.dispatchEvent(new CustomEvent('agentsdock:handover-chat', { detail: sourceSession }))
    })
    expect(await screen.findByRole('alert')).toHaveTextContent(/503 backend down/)
    await user.click(await screen.findByRole('option', { name: /Idle Target/ }))
    await waitFor(() => expect(failDialogRead).toHaveBeenCalledTimes(2))
    expect(sendTurn).not.toHaveBeenCalled()
    dialogView.unmount()

    // While sending a handover in HandoverChatDialog, ChatMentionPalette must NOT flash "Maximum 5 chat references reached"
    let resolveSend!: (value: unknown) => void
    const pendingSend = new Promise(resolve => { resolveSend = resolve })
    setupMocks({
      sendTurn: vi.fn().mockReturnValue(pendingSend),
      handoverTemplate: vi.fn().mockResolvedValue({
        template: null,
        default_template: DEFAULT_HANDOVER_TEMPLATE,
        placeholders: ['{{chat}}', '{{session_id}}'],
        updated_at: null,
        supported: true
      })
    })
    render(<HandoverChatDialog />)
    await act(async () => {
      window.dispatchEvent(new CustomEvent('agentsdock:handover-chat', { detail: sourceSession }))
    })
    await user.click(await screen.findByRole('option', { name: /Idle Target/ }))
    expect(screen.getByText(/Sending handover to/)).toBeInTheDocument()
    expect(screen.queryByText(/Maximum 5 chats/i)).not.toBeInTheDocument()
    expect(screen.queryByText(/remove a chat reference/i)).not.toBeInTheDocument()
    resolveSend({ run_id: 'run_done', queued: false })
  })

  it('shows Handover & archive badge on marked active chat and cancels via Sidebar and ChatHeader menus', async () => {
    const updateSession = vi.fn().mockResolvedValue(undefined)
    setupMocks()
    const markedSession = { ...sourceSession, handover_and_archive: true }
    useAppStore.setState({
      sessions: [markedSession, idleTarget, runningTarget, archivedChat, opencodeChat],
      selectedSessionId: markedSession.id,
      updateSession
    })
    const user = userEvent.setup()

    render(<><Sidebar /><ChatHeader /></>)

    // Badge is rendered on the marked active chat row
    expect(screen.getByText('Handover & archive')).toBeInTheDocument()

    // Sidebar context menu exposes Cancel handover & archive and dispatches { handover_and_archive: false }
    fireEvent.contextMenu(screen.getByText('Source Chat').closest('.session-row')!)
    await user.click(await screen.findByRole('menuitem', { name: 'Cancel handover & archive' }))
    expect(updateSession).toHaveBeenCalledWith(markedSession.id, { handover_and_archive: false })

    // ChatHeader menu also exposes Cancel handover & archive
    await user.click(screen.getByRole('button', { name: 'Chat actions' }))
    await user.click(await screen.findByRole('menuitem', { name: 'Cancel handover & archive' }))
    expect(updateSession).toHaveBeenCalledTimes(2)
    expect(updateSession).toHaveBeenLastCalledWith(markedSession.id, { handover_and_archive: false })
  })

  it('NewAgentDialog Handover and archive checkbox defaults unchecked, toggles on local server, and disables on cross-server', async () => {
    setupMocks()
    const onConfirm = vi.fn()
    const user = userEvent.setup()
    render(
      <NewAgentDialog
        trigger={{ kind: '@', start: 0, end: 1, query: '' }}
        session={sourceSession}
        backends={['claude', 'codex']}
        servers={[{ server_identity: 'server-b', name: 'Beta', hidden: false, chats: [] }]}
        localServerName="Alpha"
        onOpenChange={() => {}}
        onConfirm={onConfirm}
      />
    )

    const checkbox = screen.getByRole('checkbox', { name: /Handover and archive/i })
    expect(checkbox).not.toBeChecked()
    expect(checkbox).toBeEnabled()

    // Check and submit on local server
    await user.click(checkbox)
    expect(checkbox).toBeChecked()
    await user.click(screen.getByRole('button', { name: 'Add @New agent' }))
    expect(onConfirm).toHaveBeenCalledTimes(1)
    expect(onConfirm.mock.calls[0][1]).toMatchObject({
      server_identity: null,
      handover_and_archive: true
    })

    // Switch to cross-server -> immediately unchecks and disables, omits handover_and_archive
    const serverSelect = screen.getByLabelText('Server')
    await user.selectOptions(serverSelect, 'server-b')
    expect(checkbox).not.toBeChecked()
    expect(checkbox).toBeDisabled()
    await user.click(screen.getByRole('button', { name: 'Add @New agent' }))
    expect(onConfirm).toHaveBeenCalledTimes(2)
    expect(onConfirm.mock.calls[1][1].server_identity).toBe('server-b')
    expect(onConfirm.mock.calls[1][1].handover_and_archive).toBeUndefined()
  })

  it('NewAgentDialog gates Handover and archive on new_agent_handover_and_archive and preserves edits across background prop updates', async () => {
    setupMocks()
    const health = useAppStore.getState().health!
    useAppStore.setState({
      health: {
        ...health,
        capabilities: {
          ...health.capabilities,
          cross_chat_handoffs_v1: {
            ...health.capabilities!.cross_chat_handoffs_v1!,
            features: {
              ...health.capabilities!.cross_chat_handoffs_v1!.features,
              handover_archive_routes: true,
              new_agent_handover_and_archive: false
            }
          }
        }
      }
    })
    const onConfirm = vi.fn()
    const user = userEvent.setup()
    const trigger = { kind: '@' as const, start: 0, end: 1, query: '' }
    const { rerender } = render(
      <NewAgentDialog
        trigger={trigger}
        session={sourceSession}
        backends={['claude', 'codex']}
        servers={[]}
        localServerName="Alpha"
        onOpenChange={() => {}}
        onConfirm={onConfirm}
      />
    )
    expect(screen.queryByRole('checkbox', { name: /Handover and archive/i })).not.toBeInTheDocument()

    const folderInput = screen.getByRole('combobox', { name: 'Folder' })
    await user.clear(folderInput)
    await user.type(folderInput, 'CustomFolder')
    // Background session update while dialog remains open must not reset user input.
    rerender(
      <NewAgentDialog
        trigger={trigger}
        session={{ ...sourceSession, folder: 'UpdatedFolder', model: 'gpt-5-codex' }}
        backends={['claude', 'codex']}
        servers={[]}
        localServerName="Alpha"
        onOpenChange={() => {}}
        onConfirm={onConfirm}
      />
    )
    expect(folderInput).toHaveValue('CustomFolder')
  })

  it('HandoverChatDialog resolves cross-server candidates when profile.serverIdentity is null and health.server_identity is set', async () => {
    setupMocks()
    useAppStore.setState({
      profiles: [{ id: 'profile-a', name: 'Local', serverIdentity: null } as unknown as PublicServerProfile],
      health: { ...useAppStore.getState().health!, server_identity: 'server-a' }
    })
    render(<HandoverChatDialog />)
    act(() => {
      window.dispatchEvent(new CustomEvent('agentsdock:handover-chat', { detail: sourceSession }))
    })
    expect(await screen.findByText('Remote Beta Chat')).toBeInTheDocument()
  })
})
