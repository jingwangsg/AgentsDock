import assert from 'node:assert/strict'
import { afterEach, test } from 'node:test'
import React from 'react'
import { act, create } from 'react-test-renderer'
import { AccessibilityInfo, Alert } from './component-mocks/react-native'
import { resetComponentStore, setTestClient, useAppStore } from './component-mocks/app-store'
import { Sidebar } from '../src/components/Sidebar'
import { NewAgentSheet } from '../src/components/NewAgentSheet'
import { HandoverTemplateSettings } from '../src/components/HandoverTemplateSettings'
import { buildHandoverMessage, DEFAULT_HANDOVER_TEMPLATE, validateHandoverTemplate, validChatReferences } from '../src/lib/chat-references'
import type { Health, NewAgentSettings, Session } from '../src/types'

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
      },
      agent_routes: {
        policy: 'default_deny',
        client_capability: 'agent_cross_chat_routes_v2',
      },
    },
    cross_server_mail_v1: { available: true },
  },
} as unknown as Health

const openChat = { id: 'sess_0000000000000000', title: 'Currently Open', folder: 'General', backend: 'claude' } as Session
const sourceChat = { id: 'sess_1111111111111111', title: 'Source Chat', folder: 'General', backend: 'claude', claude_session_id: 'claude-src-1' } as Session
const idleTarget = { id: 'sess_2222222222222222', title: 'Idle Target', folder: 'General', backend: 'codex', codex_thread_id: 'thread-idle-2' } as Session
const runningTarget = { id: 'sess_3333333333333333', title: 'Busy Target', folder: 'General', backend: 'claude' } as Session
const archivedChat = { id: 'sess_4444444444444444', title: 'Old Chat', folder: 'General', backend: 'claude', archived: true } as Session

let tree: ReturnType<typeof create> | null = null

afterEach(async () => {
  if (tree) await act(async () => { tree!.unmount() })
  tree = null
})

function findByTestID(id: string) {
  return tree!.root.findAll(node => node.props.testID === id)[0]
}

function textContent(node: { children?: unknown[] } | string | number | null | undefined): string {
  if (node == null) return ''
  if (typeof node === 'string' || typeof node === 'number') return String(node)
  return (node.children ?? []).map(child => textContent(child as never)).join('')
}

test('buildHandoverMessage creates a valid structured durable-route @ reference with {{chat}} and {{session_id}}', () => {
  const { prompt, reference } = buildHandoverMessage(
    { id: sourceChat.id, title: 'Design Notes' },
    DEFAULT_HANDOVER_TEMPLATE,
    { handoverArchive: true },
  )
  assert.match(prompt, new RegExp(`^All context from @Design Notes \\(session ${sourceChat.id}\\) is handed over to you\\.`))
  assert.match(prompt, /\.canvas\.tsx/)
  assert.match(prompt, /do not archive until I reply/)
  assert.deepEqual(reference, {
    session_id: sourceChat.id,
    display_title_snapshot: 'Design Notes',
    source_text_start: 'All context from '.length,
    source_text_end: 'All context from @Design Notes'.length,
    action: 'route',
    grant_intent: true,
    handover_archive: true,
  })
  assert.deepEqual(validChatReferences(prompt, [reference], idleTarget.id), [reference])
  assert.deepEqual(validateHandoverTemplate('Take over {{chat}} ({{session_id}})'), { ok: true, value: 'Take over {{chat}} ({{session_id}})' })
  assert.deepEqual(validateHandoverTemplate('No chat token'), { ok: false, reason: 'missing_chat_placeholder' })
  assert.deepEqual(validateHandoverTemplate(`{{chat}} ${'a'.repeat(8000)}`), { ok: false, reason: 'too_long' })
  const custom = buildHandoverMessage(
    { id: sourceChat.id, title: 'Design Notes' },
    'from{{chat}}to artifacts/handover/{{session_id}}/',
  )
  assert.equal(custom.prompt, `from @Design Notes to artifacts/handover/${sourceChat.id}/`)
  assert.deepEqual(validChatReferences(custom.prompt, [custom.reference], idleTarget.id), [custom.reference])
  assert.throws(() => buildHandoverMessage({ id: sourceChat.id, title: '@invalid' }), /beginning with @/i)
})

test('Sidebar Handover to… works for a non-selected chat, excludes source, refuses cross-server targets, and sends to idle & running targets without switching chats', async () => {
  const sentCalls: Array<{ steer: boolean; generation: number | undefined; targetId: string | undefined; options: Record<string, unknown> | undefined }> = []
  setTestClient({
    handoverTemplate: async () => ({
      template: 'Take over {{chat}} and copy large files to artifacts/handover/{{session_id}}/',
      default_template: DEFAULT_HANDOVER_TEMPLATE,
      placeholders: ['{{chat}}', '{{session_id}}'],
      updated_at: '2026-11-30T00:00:00Z',
    }),
    crossServerChats: async () => ({
      create_chats: false,
      servers: [
        {
          server_identity: 'server-a',
          name: 'Alpha',
          hidden: false,
          chats: [
            { id: sourceChat.id, title: sourceChat.title, folder: 'General', backend: 'claude', provider_session_id: 'claude-src-1', cross_chat_handoff_supported: true },
            { id: idleTarget.id, title: idleTarget.title, folder: 'General', backend: 'codex', provider_session_id: 'hub-idle-prov-777', cross_chat_handoff_supported: true },
            { id: runningTarget.id, title: runningTarget.title, folder: 'General', backend: 'claude', provider_session_id: 'claude-busy-3', cross_chat_handoff_supported: true },
          ],
        },
        {
          server_identity: 'server-b',
          name: 'Beta',
          hidden: false,
          chats: [
            { id: 'sess_bbbbbbbbbbbbbbbb', title: 'Remote Beta', folder: 'Ops', backend: 'claude', provider_session_id: 'remote-b-1', cross_chat_handoff_supported: true },
          ],
        },
      ],
    }),
  })

  resetComponentStore({
    activeProfileId: 'profile-a',
    profileGeneration: 1,
    switchingProfileId: null,
    serverConfigured: true,
    serverURL: 'http://127.0.0.1:7850',
    connected: true,
    connecting: false,
    workspaceAdopting: false,
    health,
    runtime: null,
    sessions: [openChat, sourceChat, idleTarget, runningTarget, archivedChat],
    selectedSessionId: openChat.id,
    activeSessionIds: new Set([runningTarget.id]),
    surfaces: [],
    folderOrder: ['General'],
    collapsedFolders: [],
    searchResults: [],
    clearSearch: () => {},
    search: async () => {},
    clearError: () => { useAppStore.setState({ error: null }) },
    rememberRemoteChatTitles: () => {},
    sendPrompt: async (steer, generation, targetId, options) => {
      sentCalls.push({ steer: Boolean(steer), generation, targetId, options: options as Record<string, unknown> })
      const isQueued = Boolean(targetId && useAppStore.getState().activeSessionIds.has(targetId))
      options?.onAccepted?.({ queued: isQueued })
      return true
    },
  } as never)

  Alert.__reset()
  AccessibilityInfo.__reset()

  await act(async () => {
    tree = create(<Sidebar
      profiles={[]}
      activeProfileId="profile-a"
      onSwitchServer={async () => true}
      onSetupServer={() => {}}
      onManageServers={() => {}}
      onSettings={() => {}}
      onTeamNetwork={() => {}}
      onNewChat={() => {}}
      onResumeChat={() => {}}
      onNewChatIn={() => {}}
      onNewSurfaceIn={() => {}}
    />)
  })

  // Active row exposes Handover to… inside primary-actions; archived row does not
  const sourceMenu = tree!.root.findAll(node => node.props.testID === `chat-actions-${sourceChat.id}` && typeof node.props.onPressAction === 'function')[0]
  const primaryGroup = (sourceMenu.props.actions as Array<{ id: string; subactions?: Array<{ id: string; title: string }> }>).find(a => a.id === 'primary-actions')
  assert.ok(primaryGroup?.subactions?.some(action => action.id === 'handover' && action.title === 'Handover to…'))

  // Open Handover picker on non-selected Source Chat (selectedSessionId is Currently Open!)
  await act(async () => {
    sourceMenu.props.onPressAction({ nativeEvent: { event: 'handover' } })
    await new Promise(resolve => setTimeout(resolve, 0))
  })

  // Source chat is excluded; Idle Target, Busy Target, and Remote Beta are present
  assert.equal(findByTestID(`chat-target-${sourceChat.id}`), undefined)
  assert.ok(findByTestID(`chat-target-${idleTarget.id}`))
  assert.ok(findByTestID(`chat-target-${runningTarget.id}`))
  const remoteRow = findByTestID('chat-target-remote:server-b:sess_bbbbbbbbbbbbbbbb')
  assert.ok(remoteRow)

  // Selecting cross-server target refuses cleanly inline without calling sendPrompt
  await act(async () => {
    remoteRow.props.onPress()
  })
  assert.equal(sentCalls.length, 0)
  assert.match(textContent(findByTestID('chat-handover-error')), /another server.*Beta/i)

  // Search by hub provider session ID narrows to Idle Target
  await act(async () => {
    findByTestID('chat-target-search').props.onChangeText('hub-idle-prov-777')
  })
  assert.ok(findByTestID(`chat-target-${idleTarget.id}`))
  assert.equal(findByTestID(`chat-target-${runningTarget.id}`), undefined)

  // Select Idle Target -> sends non-steer turn with real structured @ reference, keeps selectedSessionId unchanged
  await act(async () => {
    findByTestID(`chat-target-${idleTarget.id}`).props.onPress()
    await new Promise(resolve => setTimeout(resolve, 0))
  })
  assert.equal(sentCalls.length, 1)
  assert.equal(sentCalls[0].steer, false)
  assert.equal(sentCalls[0].targetId, idleTarget.id)
  assert.equal(sentCalls[0].options?.consumeComposer, false)
  assert.equal(sentCalls[0].options?.allowBackgroundSession, true)
  assert.equal(sentCalls[0].options?.promptOverride, `Take over @Source Chat and copy large files to artifacts/handover/${sourceChat.id}/`)
  assert.deepEqual(sentCalls[0].options?.chatReferences, [{
    session_id: sourceChat.id,
    display_title_snapshot: 'Source Chat',
    source_text_start: 'Take over '.length,
    source_text_end: 'Take over @Source Chat'.length,
    action: 'route',
    grant_intent: true,
    handover_archive: true,
  }])
  assert.equal(useAppStore.getState().selectedSessionId, openChat.id)
  assert.match(textContent(findByTestID('sidebar-handover-notice')), /Handover message sent to “Idle Target”\./)

  // Open again and select running Busy Target -> reports queued notice without steering
  await act(async () => {
    sourceMenu.props.onPressAction({ nativeEvent: { event: 'handover' } })
    await new Promise(resolve => setTimeout(resolve, 0))
  })
  await act(async () => {
    findByTestID(`chat-target-${runningTarget.id}`).props.onPress()
    await new Promise(resolve => setTimeout(resolve, 0))
  })
  assert.equal(sentCalls.length, 2)
  assert.equal(sentCalls[1].steer, false)
  assert.equal(sentCalls[1].targetId, runningTarget.id)
  assert.equal(useAppStore.getState().selectedSessionId, openChat.id)
  assert.match(textContent(findByTestID('sidebar-handover-notice')), /Handover message queued for “Busy Target”\./)
})

test('NewAgentSheet Handover and archive defaults unchecked, toggles on local server, and disables on cross-server', async () => {
  const confirmed: Array<{ settings: NewAgentSettings; serverName: string }> = []
  await act(async () => {
    tree = create(<NewAgentSheet
      hosts={{
        localTag: 'Alpha',
        servers: [{ server_identity: 'server-b', name: 'Beta', hidden: false, chats: [] }],
      }}
      backends={['claude', 'codex']}
      backend="claude"
      model={null}
      effort={null}
      folder="General"
      defaultCwd="/tmp"
      runtime={null}
      handoverArchiveSupported
      onCancel={() => {}}
      onConfirm={(settings, serverName) => confirmed.push({ settings, serverName })}
      onDidDismiss={() => {}}
    />)
  })

  // Default unchecked on local server
  const checkbox = findByTestID('new-agent-handover-archive')
  assert.equal(checkbox.props.accessibilityState.checked, false)
  assert.equal(checkbox.props.accessibilityState.disabled, false)

  // Check it and confirm -> sets handover_and_archive: true
  await act(async () => { checkbox.props.onPress() })
  assert.equal(findByTestID('new-agent-handover-archive').props.accessibilityState.checked, true)
  await act(async () => { findByTestID('new-agent-confirm').props.onPress() })
  assert.equal(confirmed.length, 1)
  assert.equal(confirmed[0].settings.handover_and_archive, true)
  assert.equal(confirmed[0].settings.server_identity, null)

  // Switch to cross-server -> immediately unchecks and disables, confirm omits handover_and_archive
  await act(async () => { findByTestID('new-agent-server-server-b').props.onPress() })
  assert.equal(findByTestID('new-agent-handover-archive').props.accessibilityState.checked, false)
  assert.equal(findByTestID('new-agent-handover-archive').props.accessibilityState.disabled, true)
  await act(async () => { findByTestID('new-agent-confirm').props.onPress() })
  assert.equal(confirmed.length, 2)
  assert.equal(confirmed[1].settings.server_identity, 'server-b')
  assert.equal(confirmed[1].settings.handover_and_archive, undefined)
})

test('Sidebar shows Handover & archive badge and Cancel handover & archive action on marked active chat', async () => {
  const updates: Array<{ id: string; patch: Record<string, unknown> }> = []
  const markedChat = { ...sourceChat, handover_and_archive: true }
  resetComponentStore({
    activeProfileId: 'profile-a',
    profileGeneration: 1,
    switchingProfileId: null,
    serverConfigured: true,
    serverURL: 'http://127.0.0.1:7850',
    connected: true,
    connecting: false,
    workspaceAdopting: false,
    health,
    runtime: null,
    sessions: [openChat, markedChat],
    selectedSessionId: openChat.id,
    activeSessionIds: new Set(),
    surfaces: [],
    folderOrder: ['General'],
    collapsedFolders: [],
    searchResults: [],
    clearSearch: () => {},
    search: async () => {},
    updateSession: async (id, patch) => {
      updates.push({ id, patch: patch as Record<string, unknown> })
      return true
    },
  } as never)

  await act(async () => {
    tree = create(<Sidebar
      profiles={[]}
      activeProfileId="profile-a"
      onSwitchServer={async () => true}
      onSetupServer={() => {}}
      onManageServers={() => {}}
      onSettings={() => {}}
      onTeamNetwork={() => {}}
      onNewChat={() => {}}
      onResumeChat={() => {}}
      onNewChatIn={() => {}}
      onNewSurfaceIn={() => {}}
    />)
  })

  assert.match(textContent(findByTestID(`chat-handover-badge-${markedChat.id}`)), /Handover & archive/)
  const menu = tree!.root.findAll(node => node.props.testID === `chat-actions-${markedChat.id}` && typeof node.props.onPressAction === 'function')[0]
  const primaryGroup = (menu.props.actions as Array<{ id: string; subactions?: Array<{ id: string; title: string }> }>).find(a => a.id === 'primary-actions')
  assert.ok(primaryGroup?.subactions?.some(action => action.id === 'cancel-handover-archive' && action.title === 'Cancel handover & archive'))
  await act(async () => {
    menu.props.onPressAction({ nativeEvent: { event: 'cancel-handover-archive' } })
  })
  assert.deepEqual(updates, [{ id: markedChat.id, patch: { handover_and_archive: false } }])
})

test('HandoverTemplateSettings resets across profile switches, clears saving if switched mid-save, and distinguishes too_long validation', async () => {
  const serverATemplate = 'Server A custom {{chat}} ({{session_id}})'
  let resolveSaveA!: (value: unknown) => void
  const saveAPromise = new Promise(resolve => { resolveSaveA = resolve })

  setTestClient({
    handoverTemplate: async () => ({
      template: serverATemplate,
      default_template: DEFAULT_HANDOVER_TEMPLATE,
      placeholders: ['{{chat}}', '{{session_id}}'],
      updated_at: '2026-11-30T00:00:00Z',
    }),
    setHandoverTemplate: () => saveAPromise as Promise<never>,
  })
  resetComponentStore({
    activeProfileId: 'profile-a',
    profileGeneration: 1,
    switchingProfileId: null,
    connected: true,
    connecting: false,
    workspaceAdopting: false,
  })

  await act(async () => {
    tree = create(<HandoverTemplateSettings visible />)
    await new Promise(resolve => setTimeout(resolve, 0))
  })
  assert.equal(findByTestID('settings-handover-template').props.value, serverATemplate)

  // Too-long draft shows character limit message, not missing {{chat}} message
  await act(async () => {
    findByTestID('settings-handover-template').props.onChangeText(`{{chat}} ${'z'.repeat(8000)}`)
  })
  await act(async () => {
    findByTestID('settings-handover-template-save').props.onPress()
  })
  assert.match(textContent(findByTestID('settings-handover-template-error')), /8000/)

  // Start an in-flight save on Server A, then switch to Server B whose GET fails
  await act(async () => {
    findByTestID('settings-handover-template').props.onChangeText('Server A edited {{chat}}')
  })
  await act(async () => {
    findByTestID('settings-handover-template-save').props.onPress()
  })
  assert.match(textContent(findByTestID('settings-handover-template-save')), /Saving/)

  setTestClient({
    handoverTemplate: async () => {
      throw Object.assign(new Error('Server B unreachable'), { status: 503 })
    },
    setHandoverTemplate: async () => ({
      template: null,
      default_template: DEFAULT_HANDOVER_TEMPLATE,
      placeholders: ['{{chat}}', '{{session_id}}'],
      updated_at: null,
    }),
  })
  await act(async () => {
    useAppStore.setState({ activeProfileId: 'profile-b', profileGeneration: 2 })
    await new Promise(resolve => setTimeout(resolve, 0))
  })

  // Saving state must be cleared and Server A's template must NOT leak into Server B
  assert.match(textContent(findByTestID('settings-handover-template-save')), /Save template/)
  assert.equal(findByTestID('settings-handover-template').props.value, DEFAULT_HANDOVER_TEMPLATE)
  assert.match(textContent(findByTestID('settings-handover-template-error')), /Server B unreachable/)

  // Late resolution of Server A's save must be ignored completely
  await act(async () => {
    resolveSaveA({
      template: 'Server A edited {{chat}}',
      default_template: DEFAULT_HANDOVER_TEMPLATE,
      placeholders: ['{{chat}}', '{{session_id}}'],
      updated_at: '2026-11-30T00:01:00Z',
    })
    await new Promise(resolve => setTimeout(resolve, 0))
  })
  assert.equal(findByTestID('settings-handover-template').props.value, DEFAULT_HANDOVER_TEMPLATE)
})

test('Sidebar Handover to… surfaces non-404 template load error instead of silently sending default', async () => {
  const sentCalls: unknown[] = []
  let readAttempts = 0
  setTestClient({
    handoverTemplate: async () => {
      readAttempts += 1
      throw Object.assign(new Error('503 template read failed'), { status: 503 })
    },
    crossServerChats: async () => ({ create_chats: false, servers: [] }),
  })
  resetComponentStore({
    activeProfileId: 'profile-a',
    profileGeneration: 1,
    switchingProfileId: null,
    serverConfigured: true,
    serverURL: 'http://127.0.0.1:7850',
    connected: true,
    connecting: false,
    workspaceAdopting: false,
    health,
    runtime: null,
    sessions: [openChat, sourceChat, idleTarget],
    selectedSessionId: openChat.id,
    activeSessionIds: new Set(),
    surfaces: [],
    folderOrder: ['General'],
    collapsedFolders: [],
    searchResults: [],
    clearSearch: () => {},
    search: async () => {},
    clearError: () => {},
    sendPrompt: async (...args: unknown[]) => {
      sentCalls.push(args)
      return true
    },
  } as never)

  await act(async () => {
    tree = create(<Sidebar
      profiles={[]}
      activeProfileId="profile-a"
      onSwitchServer={async () => true}
      onSetupServer={() => {}}
      onManageServers={() => {}}
      onSettings={() => {}}
      onTeamNetwork={() => {}}
      onNewChat={() => {}}
      onResumeChat={() => {}}
      onNewChatIn={() => {}}
      onNewSurfaceIn={() => {}}
    />)
  })

  const sourceMenu = tree!.root.findAll(node => node.props.testID === `chat-actions-${sourceChat.id}` && typeof node.props.onPressAction === 'function')[0]
  await act(async () => {
    sourceMenu.props.onPressAction({ nativeEvent: { event: 'handover' } })
    await new Promise(resolve => setTimeout(resolve, 0))
  })
  assert.match(textContent(findByTestID('chat-handover-error')), /503 template read failed/)

  await act(async () => {
    findByTestID(`chat-target-${idleTarget.id}`).props.onPress()
    await new Promise(resolve => setTimeout(resolve, 0))
  })
  assert.equal(readAttempts, 2)
  assert.equal(sentCalls.length, 0)
  assert.match(textContent(findByTestID('chat-handover-error')), /503 template read failed/)
})
