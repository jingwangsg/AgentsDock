import assert from 'node:assert/strict'
import { afterEach, test } from 'node:test'
import React from 'react'
import { act, create, type ReactTestInstance } from 'react-test-renderer'
import { resetComponentStore, setTestClient, useAppStore } from './component-mocks/app-store'
import { setMockDocumentPickerResult, setMockImagePickerResult } from './component-mocks/native-wrappers'
import { clipboardWrites, setClipboardImageResult } from './mocks/expo-clipboard'
import { mockCacheFiles } from './mocks/expo-file-system'
import { SideChatSheet } from '../src/components/SideChatSheet'
import type { SyncedSideChat } from '../src/lib/side-chat'
import type { AgentFile, Health, Session, UploadRef } from '../src/types'

let tree: ReturnType<typeof create> | null = null

const SESSION: Session = {
  id: 'chat-a',
  title: 'Research',
  folder: 'General',
  backend: 'codex',
} as Session

const HEALTH: Health = {
  ok: true,
  capabilities: {
    side_questions: {
      available: true,
      version: 2,
      native_context: true,
      sync: true,
      rewind: true,
      attachments: true,
      backends: ['codex', 'claude'],
      max_question_chars: 8000,
    },
  },
} as unknown as Health

const flush = () => new Promise(resolve => setTimeout(resolve, 0))

function byTestId(id: string): ReactTestInstance {
  const matches = tree!.root.findAll(node => node.props?.testID === id && typeof node.type === 'string')
  assert.ok(matches.length > 0, `expected host node with testID="${id}"`)
  return matches[0]
}

function queryTestId(id: string): ReactTestInstance | null {
  const matches = tree!.root.findAll(node => node.props?.testID === id && typeof node.type === 'string')
  return matches[0] ?? null
}

function setup(initial: SyncedSideChat, handlers: {
  submit?: (sessionId: string, input: any) => Promise<SyncedSideChat>
  rewind?: (sessionId: string, input: any) => Promise<SyncedSideChat>
  upload?: (sessionId: string, file: UploadRef) => Promise<AgentFile>
} = {}) {
  const calls: { submit: any[]; rewind: any[]; upload: UploadRef[] } = { submit: [], rewind: [], upload: [] }
  let current = initial
  setTestClient({
    isDisposed: false,
    isValidated: true,
    fileURL: (sessionId: string, fileId: string) => `http://127.0.0.1:7850/api/sessions/${sessionId}/files/${fileId}`,
    authHeaders: () => ({ 'X-AgentsDock-Token': 'test-token' }),
    readSideChat: async () => current,
    submitSideChat: async (sessionId, input) => {
      calls.submit.push(input)
      current = handlers.submit ? await handlers.submit(sessionId, input) : current
      return current
    },
    rewindSideChat: async (sessionId, input) => {
      calls.rewind.push(input)
      current = handlers.rewind ? await handlers.rewind(sessionId, input) : current
      return current
    },
    upload: async (sessionId, file) => {
      calls.upload.push(file)
      return handlers.upload
        ? await handlers.upload(sessionId, file)
        : { id: `file-${calls.upload.length}`, filename: file.name, content_type: file.type || 'image/png', size: 128, created_at: 'now' }
    },
    stopSideChat: async () => current,
    clearSideChat: async () => ({ session_id: SESSION.id, side_chat_id: 'side-fresh', revision: current.revision + 1, last_request_id: null, exchanges: [] }),
  })
  resetComponentStore({
    activeProfileId: 'profile-a',
    profileGeneration: 1,
    connected: true,
    connecting: false,
    switchingProfileId: null,
    selectedSessionId: SESSION.id,
    syncSessionId: SESSION.id,
    syncStatus: 'live',
    sessions: [SESSION],
    health: HEALTH,
  })
  clipboardWrites.length = 0
  mockCacheFiles.clear()
  setClipboardImageResult(null)
  setMockImagePickerResult({ canceled: true, assets: [] })
  setMockDocumentPickerResult({ canceled: true, assets: [] })
  return calls
}

afterEach(async () => {
  if (tree) await act(async () => { tree!.unmount() })
  tree = null
})

test('copies user message, assistant answer, and step output', async () => {
  const initial: SyncedSideChat = {
    session_id: SESSION.id,
    side_chat_id: 'side-1',
    revision: 2,
    last_request_id: 'req-1',
    exchanges: [{
      request_id: 'req-1',
      question: 'Check disk usage',
      status: 'completed',
      answer: 'Directory is 12 MB.',
      steps: [{ id: 'step-1', kind: 'command', title: 'du -sh .', status: 'completed', output: '12M\t.' }],
    }],
  }
  setup(initial)
  await act(async () => {
    tree = create(<SideChatSheet sessionId={SESSION.id} onClose={() => {}} />)
    await flush()
  })

  // Expand folded steps so step output copy button mounts.
  const stepsToggle = tree!.root.find(node => typeof node.props?.onPress === 'function' && node.props?.accessibilityState?.expanded === false)
  await act(async () => { stepsToggle.props.onPress(); await flush() })

  await act(async () => {
    byTestId('side-chat-copy-user-req-1').props.onPress()
    byTestId('side-chat-copy-assistant-req-1').props.onPress()
    byTestId('side-chat-copy-step-step-1').props.onPress()
    await flush()
  })
  assert.deepEqual(clipboardWrites, ['Check disk usage', 'Directory is 12 MB.', '12M\t.'])
})

test('pastes clipboard image, sends attachment-only message, and opens in-modal image preview', async () => {
  const uploadedFile: AgentFile = { id: 'f-paste', filename: 'pasted.png', content_type: 'image/png', size: 256, created_at: 'now' }
  const initial: SyncedSideChat = {
    session_id: SESSION.id,
    side_chat_id: 'side-1',
    revision: 1,
    last_request_id: null,
    exchanges: [],
  }
  const calls = setup(initial, {
    upload: async () => uploadedFile,
    submit: async (_sid, input) => ({
      session_id: SESSION.id,
      side_chat_id: 'side-1',
      revision: 2,
      last_request_id: input.request_id,
      exchanges: [{
        request_id: input.request_id,
        question: input.question,
        file_ids: input.file_ids,
        files: [uploadedFile],
        status: 'completed',
        answer: 'I can see the screenshot.',
      }],
    }),
  })
  setClipboardImageResult({ data: 'data:image/png;base64,iVBORw0KGgo=', size: { width: 100, height: 100 } })

  let closed = false
  await act(async () => {
    tree = create(<SideChatSheet sessionId={SESSION.id} onClose={() => { closed = true }} />)
    await flush()
  })

  // Open attachment bar and paste clipboard image.
  await act(async () => { byTestId('side-chat-attach').props.onPress(); await flush() })
  assert.ok(queryTestId('side-chat-attach-menu'))
  await act(async () => { byTestId('side-chat-attach-paste').props.onPress(); await flush() })

  assert.equal(calls.upload.length, 1)
  assert.equal(calls.upload[0].type, 'image/png')
  assert.equal(mockCacheFiles.get(calls.upload[0].uri)?.text, 'iVBORw0KGgo=')
  assert.ok(queryTestId('side-chat-attachment-f-paste'))
  assert.equal(byTestId('side-chat-send').props.disabled, false)

  // Send attachment-only message (empty text).
  await act(async () => { byTestId('side-chat-send').props.onPress(); await flush() })
  assert.equal(calls.submit.length, 1)
  assert.equal(calls.submit[0].question, '')
  assert.deepEqual(calls.submit[0].file_ids, ['f-paste'])

  // Tap sent thumbnail to open in-modal preview overlay, then hardware back closes preview (not the sheet).
  const thumb = tree!.root.find(node => node.props?.accessibilityLabel === 'Preview pasted.png')
  await act(async () => { thumb.props.onPress(); await flush() })
  assert.ok(queryTestId('side-chat-preview-close'))

  const modal = tree!.root.findByType('Modal' as any)
  await act(async () => { modal.props.onRequestClose(); await flush() })
  assert.equal(queryTestId('side-chat-preview-close'), null)
  assert.equal(closed, false)
})

test('edits an earlier turn, cancels back to prior draft, rewinds-only, and rewinds before resend', async () => {
  const file1: AgentFile = { id: 'f-1', filename: 'a.png', content_type: 'image/png', size: 64, created_at: 'now' }
  const initial: SyncedSideChat = {
    session_id: SESSION.id,
    side_chat_id: 'side-1',
    revision: 4,
    last_request_id: 'req-2',
    exchanges: [
      { request_id: 'req-1', question: 'First question', file_ids: ['f-1'], files: [file1], status: 'completed', answer: 'A1' },
      { request_id: 'req-2', question: 'Second question', status: 'completed', answer: 'A2' },
    ],
  }
  const calls = setup(initial, {
    rewind: async (_sid, input) => ({
      session_id: SESSION.id,
      side_chat_id: 'side-1',
      revision: 5,
      last_request_id: input.to_request_id === 'req-2' ? 'req-1' : null,
      exchanges: input.to_request_id === 'req-2' ? [initial.exchanges[0]] : [],
    }),
    submit: async (_sid, input) => ({
      session_id: SESSION.id,
      side_chat_id: 'side-1',
      revision: 6,
      last_request_id: input.request_id,
      exchanges: [
        initial.exchanges[0],
        { request_id: input.request_id, question: input.question, status: 'completed', answer: 'Revised A2' },
      ],
    }),
  })

  await act(async () => {
    tree = create(<SideChatSheet sessionId={SESSION.id} onClose={() => {}} />)
    await flush()
  })

  // Type a draft, then start editing turn 1, then cancel — original draft should return.
  await act(async () => { byTestId('side-chat-input').props.onChangeText('Unsent draft'); await flush() })
  await act(async () => { byTestId('side-chat-edit-req-1').props.onPress(); await flush() })
  assert.ok(queryTestId('side-chat-editing-banner'))
  assert.equal(byTestId('side-chat-input').props.value, 'First question')
  assert.ok(queryTestId('side-chat-attachment-f-1'))

  await act(async () => { byTestId('side-chat-cancel-edit').props.onPress(); await flush() })
  assert.equal(queryTestId('side-chat-editing-banner'), null)
  assert.equal(byTestId('side-chat-input').props.value, 'Unsent draft')
  assert.equal(queryTestId('side-chat-attachment-f-1'), null)

  // Edit turn 2 and send revised question -> rewinds first, then submits after req-1.
  await act(async () => { byTestId('side-chat-edit-req-2').props.onPress(); await flush() })
  await act(async () => { byTestId('side-chat-input').props.onChangeText('Revised second'); await flush() })
  await act(async () => { byTestId('side-chat-send').props.onPress(); await flush() })

  assert.deepEqual(calls.rewind, [{ side_chat_id: 'side-1', to_request_id: 'req-2', expected_revision: 4 }])
  assert.equal(calls.submit.length, 1)
  assert.equal(calls.submit[0].question, 'Revised second')
  assert.equal(calls.submit[0].after_request_id, 'req-1')
  assert.equal(queryTestId('side-chat-editing-banner'), null)

  // Rewind-only from turn 1 drops all turns and clears editing banner.
  await act(async () => { byTestId('side-chat-edit-req-1').props.onPress(); await flush() })
  await act(async () => { byTestId('side-chat-rewind-only').props.onPress(); await flush() })
  assert.deepEqual(calls.rewind[1], { side_chat_id: 'side-1', to_request_id: 'req-1', expected_revision: 6 })
  assert.equal(queryTestId('side-chat-editing-banner'), null)
  assert.equal(byTestId('side-chat-input').props.value, '')
})

test('attaches photos and files via pickers', async () => {
  const initial: SyncedSideChat = {
    session_id: SESSION.id,
    side_chat_id: 'side-1',
    revision: 1,
    last_request_id: null,
    exchanges: [],
  }
  const calls = setup(initial)
  setMockImagePickerResult({ canceled: false, assets: [{ uri: 'file:///photo.jpg', fileName: 'photo.jpg', mimeType: 'image/jpeg' }] })
  setMockDocumentPickerResult({ canceled: false, assets: [{ uri: 'file:///spec.pdf', name: 'spec.pdf', mimeType: 'application/pdf' }] })

  await act(async () => {
    tree = create(<SideChatSheet sessionId={SESSION.id} onClose={() => {}} />)
    await flush()
  })

  await act(async () => { byTestId('side-chat-attach').props.onPress(); await flush() })
  await act(async () => { byTestId('side-chat-attach-photos').props.onPress(); await flush() })
  await act(async () => { byTestId('side-chat-attach').props.onPress(); await flush() })
  await act(async () => { byTestId('side-chat-attach-files').props.onPress(); await flush() })

  assert.equal(calls.upload.length, 2)
  assert.equal(calls.upload[0].name, 'photo.jpg')
  assert.equal(calls.upload[1].name, 'spec.pdf')
  assert.ok(queryTestId('side-chat-attachment-file-1'))
  assert.ok(queryTestId('side-chat-attachment-file-2'))
})

test('attaches full side chat, single messages, and custom selected messages to main chat composer', async () => {
  const shot: AgentFile = {
    id: 'f-shot',
    filename: 'shot.png',
    content_type: 'image/png',
    size: 128,
    created_at: '2026-12-04T00:00:00Z',
  }
  const initial: SyncedSideChat = {
    session_id: SESSION.id,
    side_chat_id: 'side-1',
    revision: 2,
    last_request_id: 'req-2',
    exchanges: [
      { request_id: 'req-1', question: 'First prompt', file_ids: ['f-shot'], files: [shot], status: 'completed', answer: 'First answer' },
      { request_id: 'req-2', question: '', file_ids: ['f-shot'], files: [shot], status: 'completed', answer: 'Second answer' },
    ],
  }
  const uploadedBodies: string[] = []
  const calls = setup(initial, {
    upload: async (_sessionId, file) => {
      uploadedBodies.push(mockCacheFiles.get(file.uri)?.text ?? '')
      return { id: `md-${calls.upload.length}`, filename: file.name, content_type: file.type, size: 64, created_at: 'now' }
    },
  })

  let closed = 0
  await act(async () => {
    tree = create(<SideChatSheet sessionId={SESSION.id} onClose={() => { closed += 1 }} />)
    await flush()
  })

  // 1. One-click attach full side chat -> uploads .md, cleans up cache file, carries shot.png, and closes sheet.
  await act(async () => { byTestId('side-chat-attach-all').props.onPress(); await flush() })
  assert.equal(calls.upload.length, 1)
  assert.match(calls.upload[0].name, /^side-chat-\d{8}-\d{6}\.md$/)
  assert.ok(uploadedBodies[0].includes('# Side chat'))
  assert.ok(uploadedBodies[0].includes('First prompt'))
  assert.ok(uploadedBodies[0].includes('Second answer'))
  assert.equal(mockCacheFiles.size, 0, 'temp markdown file is removed after upload')
  assert.deepEqual((useAppStore.getState().uploads[SESSION.id] ?? []).map(file => file.id), ['md-1', 'f-shot'])
  assert.equal(closed, 1)

  // 2. One-click attach single assistant message -> excerpt .md with only that reply.
  useAppStore.setState({ uploads: {} })
  await act(async () => { byTestId('side-chat-attach-assistant-req-1').props.onPress(); await flush() })
  assert.equal(calls.upload.length, 2)
  assert.match(calls.upload[1].name, /^side-chat-excerpt-\d{8}-\d{6}\.md$/)
  assert.ok(uploadedBodies[1].includes('First answer'))
  assert.ok(!uploadedBodies[1].includes('Second answer'))
  assert.deepEqual((useAppStore.getState().uploads[SESSION.id] ?? []).map(file => file.id), ['md-2'])
  assert.equal(closed, 2)

  // 3. Selection mode: Android hardware Back exits selection mode without closing sheet.
  await act(async () => { byTestId('side-chat-select-mode').props.onPress(); await flush() })
  assert.ok(queryTestId('side-chat-selection-bar'))
  const modal = tree!.root.find(node => node.props?.onRequestClose && node.props?.visible === true)
  await act(async () => { modal.props.onRequestClose(); await flush() })
  assert.equal(queryTestId('side-chat-selection-bar'), null)
  assert.equal(closed, 2)

  // 4. Selection mode: pick ONLY attachment-only user bubble (req-2:user) -> carries shot.png directly without uploading .md.
  useAppStore.setState({ uploads: {} })
  await act(async () => { byTestId('side-chat-select-mode').props.onPress(); await flush() })
  await act(async () => { byTestId('side-chat-select-user-req-2').props.onPress(); await flush() })
  await act(async () => { byTestId('side-chat-attach-selected').props.onPress(); await flush() })
  assert.equal(calls.upload.length, 2, 'no markdown upload needed for attachment-only selection')
  assert.deepEqual((useAppStore.getState().uploads[SESSION.id] ?? []).map(file => file.id), ['f-shot'])
  assert.equal(closed, 3)

  // 5. Selection mode: pick user 1 + assistant 2 -> uploads custom excerpt + carries shot.png.
  useAppStore.setState({ uploads: {} })
  await act(async () => { byTestId('side-chat-select-mode').props.onPress(); await flush() })
  await act(async () => { byTestId('side-chat-select-user-req-1').props.onPress(); await flush() })
  await act(async () => { byTestId('side-chat-select-assistant-req-2').props.onPress(); await flush() })
  await act(async () => { byTestId('side-chat-attach-selected').props.onPress(); await flush() })
  assert.equal(calls.upload.length, 3)
  assert.ok(uploadedBodies[2].includes('First prompt'))
  assert.ok(uploadedBodies[2].includes('Second answer'))
  assert.ok(!uploadedBodies[2].includes('First answer'))
  assert.deepEqual((useAppStore.getState().uploads[SESSION.id] ?? []).map(file => file.id), ['md-3', 'f-shot'])
  assert.equal(closed, 4)
})
