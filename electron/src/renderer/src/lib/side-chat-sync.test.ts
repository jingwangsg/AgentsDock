import { beforeEach, describe, expect, it, vi } from 'vitest'
import type { AppEventMap } from '@shared/types'
import type { SyncedSideChat } from '@shared/side-questions'
import { SideChatController } from './side-chat'
import { useAppStore } from '../store/app-store'

const scope = { profileId: 'a', profileGeneration: 7, serverIdentity: 'server-a' }
const session = { id: 'chat', title: 'Chat', backend: 'codex' as const }
function chat(revision = 0, exchange?: Partial<SyncedSideChat['exchanges'][number]>, sideId = 'side-a'): SyncedSideChat {
  return { session_id: session.id, side_chat_id: sideId, revision, last_request_id: exchange && exchange.status !== 'running' ? 'request-a' : null,
    exchanges: exchange ? [{ request_id: 'request-a', question: 'First question', status: 'completed', answer: 'First answer',
      created_at: 'now', updated_at: 'now', ...exchange }] : [] }
}
function deferred<T>() { let resolve!: (value: T) => void; const promise = new Promise<T>(done => { resolve = done }); return { promise, resolve } }
function fixture() {
  const api = { read: vi.fn().mockResolvedValue(chat()), submit: vi.fn(), stop: vi.fn(), clear: vi.fn(), rewind: vi.fn(), ask: vi.fn(), cancel: vi.fn().mockResolvedValue(undefined), close: vi.fn().mockResolvedValue(undefined) }
  const upload = vi.fn()
  const listeners = new Map<string, Set<(event: any) => void>>()
  Object.defineProperty(window, 'agentsDock', { configurable: true, value: { sideQuestions: api, files: { upload }, events: {
    on: (name: string, listener: (event: any) => void) => {
      const set = listeners.get(name) ?? new Set(); set.add(listener); listeners.set(name, set)
      return () => set.delete(listener)
    }
  } } })
  const emit = <K extends keyof AppEventMap>(name: K, event: AppEventMap[K]) => { for (const listener of listeners.get(name) ?? []) listener(event) }
  return { api, upload, emit, controller: new SideChatController() }
}
beforeEach(() => useAppStore.setState({ activeProfileId: 'a', profileGeneration: 7, switchingProfileId: null, connected: true,
  syncBySession: {}, syncSessionId: null, syncStatus: 'idle',
  profiles: [{ id: 'a', name: 'A', serverUrl: 'http://server-a', serverIdentity: 'server-a', hasAccessToken: true,
    connectionState: 'online', serverSetupComplete: true, cachedUnreadCount: 0 }],
  health: { ok: true, capabilities: { side_questions: { available: true, version: 2, native_context: true, sync: true, backends: ['codex'], max_question_chars: 8000 } } } }))

describe('server-owned side chat', () => {
  it('restores completed history on a fresh client and only refreshes from notices or reconnect', async () => {
    const { api, emit, controller } = fixture()
    api.read.mockResolvedValue(chat(2, {}))
    const stop = controller.connect(scope, session)
    await vi.waitFor(() => expect(controller.snapshot(scope, session.id).revision).toBe(2))
    expect(controller.snapshot(scope, session.id).exchanges[0].answer).toBe('First answer')
    for (let index = 0; index < 50; index++) controller.setDraft(scope, session.id, `Local ${index}`)
    expect(api.read).toHaveBeenCalledOnce()
    emit('side-chat:changed', { ...scope, sessionId: 'other', revision: 3 })
    emit('side-chat:changed', { ...scope, profileGeneration: 6, sessionId: session.id, revision: 3 })
    emit('side-chat:changed', { ...scope, sessionId: session.id, revision: 2 })
    expect(api.read).toHaveBeenCalledOnce()
    api.read.mockResolvedValue(chat(3, { answer: 'Updated answer' }))
    emit('side-chat:changed', { ...scope, sessionId: session.id, revision: 3 })
    await vi.waitFor(() => expect(controller.snapshot(scope, session.id).revision).toBe(3))
    expect(controller.snapshot(scope, session.id).draft).toBe('Local 49')
    emit('server:sync', { ...scope, sessionId: session.id, state: 'live' })
    await vi.waitFor(() => expect(api.read).toHaveBeenCalledTimes(3))
    stop()
    emit('side-chat:changed', { ...scope, sessionId: session.id, revision: 4 })
    expect(api.read).toHaveBeenCalledTimes(3)
  })

  it.each(['session', 'legacy'] as const)('ignores repeated live heartbeats when opened on an already-live %s stream', async kind => {
    const { api, emit, controller } = fixture()
    useAppStore.setState(kind === 'session' ? { syncBySession: { [session.id]: { status: 'live', error: null } } }
      : { syncSessionId: session.id, syncStatus: 'live' })
    api.read.mockResolvedValue(chat(2, {}))
    const stop = controller.connect(scope, session)
    await vi.waitFor(() => expect(controller.snapshot(scope, session.id).revision).toBe(2))
    for (let count = 0; count < 6; count++) emit('server:sync', { ...scope, sessionId: session.id, state: 'live' })
    expect(api.read).toHaveBeenCalledOnce()
    emit('server:sync', { ...scope, profileGeneration: 6, sessionId: session.id, state: 'reconnecting' })
    emit('server:sync', { ...scope, sessionId: session.id, state: 'live' })
    expect(api.read).toHaveBeenCalledOnce()

    api.read.mockResolvedValue(chat(3, { answer: 'Completed while disconnected' }))
    emit('server:sync', { ...scope, sessionId: session.id, state: 'reconnecting' })
    emit('server:sync', { ...scope, sessionId: session.id, state: 'live' })
    await vi.waitFor(() => expect(controller.snapshot(scope, session.id).revision).toBe(3))
    expect(controller.snapshot(scope, session.id).exchanges[0].answer).toBe('Completed while disconnected')
    expect(api.read).toHaveBeenCalledTimes(2)
    emit('server:sync', { ...scope, sessionId: session.id, state: 'live' })
    expect(api.read).toHaveBeenCalledTimes(2)
    stop()
  })

  it('reconciles once when the stream first becomes live after the initial open read', async () => {
    const { api, emit, controller } = fixture()
    useAppStore.setState({ syncBySession: { [session.id]: { status: 'syncing', error: null } } })
    const stop = controller.connect(scope, session)
    await vi.waitFor(() => expect(controller.snapshot(scope, session.id).revision).toBe(0))
    api.read.mockResolvedValue(chat(1, { answer: 'Arrived before websocket connected' }))
    emit('server:sync', { ...scope, sessionId: session.id, state: 'live' })
    await vi.waitFor(() => expect(controller.snapshot(scope, session.id).revision).toBe(1))
    emit('server:sync', { ...scope, sessionId: session.id, state: 'live' })
    expect(api.read).toHaveBeenCalledTimes(2)
    stop()
  })

  it('can stop work started by another client and clear it for both clients', async () => {
    const { api, controller } = fixture()
    api.read.mockResolvedValue(chat(1, { status: 'running', answer: undefined }))
    api.stop.mockResolvedValue(chat(2, { status: 'cancelled', answer: undefined }))
    api.clear.mockResolvedValue(chat(3, undefined, 'side-b'))
    await controller.refresh(scope, session.id)
    expect(controller.snapshot(scope, session.id).pending).toBe('request-a')
    await controller.cancel(scope, session.id)
    expect(api.stop).toHaveBeenCalledExactlyOnceWith(scope, session.id, 'request-a')
    expect(controller.snapshot(scope, session.id).exchanges[0].state).toBe('cancelled')
    controller.clear(scope, session.id)
    await vi.waitFor(() => expect(controller.snapshot(scope, session.id).sideChatId).toBe('side-b'))
    expect(controller.snapshot(scope, session.id).exchanges).toEqual([])
    expect(api.close).not.toHaveBeenCalled()
    expect(api.cancel).not.toHaveBeenCalled()
  })

  it('preserves a new draft typed while Clear is awaiting the server', async () => {
    const { api, controller } = fixture()
    api.read.mockResolvedValue(chat(2, {}))
    await controller.refresh(scope, session.id)
    controller.setDraft(scope, session.id, 'Old unsent draft')
    const cleared = deferred<SyncedSideChat>()
    api.clear.mockReturnValue(cleared.promise)
    controller.clear(scope, session.id)
    expect(controller.snapshot(scope, session.id).draft).toBe('')
    controller.setDraft(scope, session.id, 'New question after Clear')
    cleared.resolve(chat(3, undefined, 'side-b'))
    await vi.waitFor(() => expect(controller.snapshot(scope, session.id).sideChatId).toBe('side-b'))
    expect(controller.snapshot(scope, session.id)).toMatchObject({ draft: 'New question after Clear', exchanges: [], pending: null })
  })

  it('cannot overwrite a new connection after a failed Clear awaits an old-generation read', async () => {
    const { api, controller } = fixture()
    api.read.mockResolvedValue(chat(2, {}))
    await controller.refresh(scope, session.id)
    const oldRead = deferred<SyncedSideChat>()
    api.clear.mockRejectedValue(new Error('Clear failed'))
    api.read.mockReturnValueOnce(oldRead.promise)
    controller.clear(scope, session.id)
    await vi.waitFor(() => expect(api.read).toHaveBeenCalledTimes(2))
    useAppStore.setState({ profileGeneration: 9 })
    const returned = { ...scope, profileGeneration: 9 }
    api.read.mockResolvedValue(chat(3, { answer: 'New connection answer' }))
    await controller.refresh(returned, session.id)
    controller.setDraft(returned, session.id, 'New connection draft')
    oldRead.resolve(chat(2, {}))
    await new Promise(resolve => setTimeout(resolve, 0))
    expect(controller.snapshot(returned, session.id)).toMatchObject({ revision: 3, draft: 'New connection draft', error: null,
      exchanges: [{ answer: 'New connection answer' }] })
  })

  it('does not drop optimistic pending when an older same-conversation read finishes before POST acceptance', async () => {
    const { api, controller } = fixture()
    await controller.refresh(scope, session.id)
    const accepted = deferred<SyncedSideChat>()
    api.submit.mockReturnValue(accepted.promise)
    controller.setDraft(scope, session.id, 'New question')
    const send = controller.send(scope, session)
    const request = api.submit.mock.calls[0][2]
    await controller.refresh(scope, session.id)
    expect(controller.snapshot(scope, session.id).pending).toBe(request.request_id)
    accepted.resolve(chat(1, { request_id: request.request_id, question: request.question, status: 'running', answer: undefined }))
    await send
    expect(controller.snapshot(scope, session.id).exchanges).toHaveLength(1)
    expect(api.ask).not.toHaveBeenCalled()
  })

  it('orders an immediate Stop after POST acceptance so it cannot miss the request', async () => {
    const { api, controller } = fixture()
    await controller.refresh(scope, session.id)
    const accepted = deferred<SyncedSideChat>()
    api.submit.mockReturnValue(accepted.promise)
    controller.setDraft(scope, session.id, 'Please think')
    const send = controller.send(scope, session)
    const request = api.submit.mock.calls[0][2]
    const cancel = controller.cancel(scope, session.id)
    expect(api.stop).not.toHaveBeenCalled()
    api.stop.mockResolvedValue(chat(2, { request_id: request.request_id, status: 'cancelled', answer: undefined }))
    accepted.resolve(chat(1, { request_id: request.request_id, status: 'running', answer: undefined }))
    await Promise.all([send, cancel])
    expect(api.stop).toHaveBeenCalledExactlyOnceWith(scope, session.id, request.request_id)
    expect(controller.snapshot(scope, session.id).pending).toBeNull()
    expect(controller.snapshot(scope, session.id).exchanges[0].state).toBe('cancelled')
  })

  it('a lost acknowledgement shows no error and keeps the draft cleared while the server answers', async () => {
    const { api, controller } = fixture()
    await controller.refresh(scope, session.id)
    api.submit.mockRejectedValue(new Error('The operation was aborted due to timeout'))
    controller.setDraft(scope, session.id, 'Slow link question')
    const send = controller.send(scope, session)
    const request = api.submit.mock.calls[0][2]
    api.read.mockResolvedValue(chat(1, { request_id: request.request_id, question: request.question, status: 'running', answer: undefined }))
    await send
    expect(controller.snapshot(scope, session.id)).toMatchObject({ pending: request.request_id, draft: '', error: null })
    expect(controller.snapshot(scope, session.id).exchanges.map(item => item.state)).toEqual(['pending'])
  })

  it('gives an unconfirmed question back to the draft when the reconcile read fails too', async () => {
    const { api, controller } = fixture()
    await controller.refresh(scope, session.id)
    api.submit.mockRejectedValue(new Error('The operation was aborted due to timeout'))
    api.read.mockRejectedValue(new Error('Connection failed'))
    controller.setDraft(scope, session.id, 'Unconfirmed question')
    await controller.send(scope, session)
    expect(controller.snapshot(scope, session.id)).toMatchObject({ pending: null, draft: 'Unconfirmed question', exchanges: [] })
    expect(controller.snapshot(scope, session.id).error).toMatch(/timeout/)
  })

  it('restores an unaccepted question to the local draft without retrying submission', async () => {
    const { api, controller } = fixture()
    await controller.refresh(scope, session.id)
    api.submit.mockRejectedValue(new Error('Connection failed'))
    controller.setDraft(scope, session.id, 'Keep this question')
    await controller.send(scope, session)
    expect(api.submit).toHaveBeenCalledOnce()
    expect(controller.snapshot(scope, session.id)).toMatchObject({ draft: 'Keep this question', error: 'Connection failed', exchanges: [] })
  })

  it('resumes a restored conversation using its native cursor, never copied history', async () => {
    const { api, controller } = fixture()
    api.read.mockResolvedValue(chat(2, {}))
    await controller.refresh(scope, session.id)
    api.submit.mockResolvedValue(chat(3, { status: 'running', answer: undefined }))
    controller.setDraft(scope, session.id, 'Follow up from another device')
    await controller.send(scope, session)
    expect(api.submit.mock.calls[0][2]).toMatchObject({ side_chat_id: 'side-a', after_request_id: 'request-a' })
    expect(api.submit.mock.calls[0][2]).not.toHaveProperty('history')
  })

  it('a remote clear cannot be resurrected by a delayed accepted POST response', async () => {
    const { api, controller } = fixture()
    await controller.refresh(scope, session.id)
    const accepted = deferred<SyncedSideChat>()
    api.submit.mockReturnValue(accepted.promise)
    controller.setDraft(scope, session.id, 'Old question')
    const send = controller.send(scope, session)
    const request = api.submit.mock.calls[0][2]
    api.read.mockResolvedValue(chat(3, undefined, 'side-b'))
    await controller.refresh(scope, session.id)
    expect(controller.snapshot(scope, session.id).exchanges).toEqual([])
    accepted.resolve(chat(1, { request_id: request.request_id, status: 'running', answer: undefined }))
    await send
    expect(controller.snapshot(scope, session.id)).toMatchObject({ sideChatId: 'side-b', revision: 3, exchanges: [], pending: null })
  })

  it('coalesces a notice arriving during a read and rejects stale revisions', async () => {
    const { api, controller } = fixture()
    await controller.refresh(scope, session.id)
    const first = deferred<SyncedSideChat>()
    api.read.mockReturnValueOnce(first.promise).mockResolvedValueOnce(chat(4, {}))
    const refresh = controller.refresh(scope, session.id)
    void controller.refresh(scope, session.id)
    void controller.refresh(scope, session.id)
    first.resolve(chat(3, { status: 'running', answer: undefined }))
    await refresh
    expect(api.read).toHaveBeenCalledTimes(3)
    expect(controller.snapshot(scope, session.id).revision).toBe(4)
    api.read.mockResolvedValue(chat(1))
    await controller.refresh(scope, session.id)
    expect(controller.snapshot(scope, session.id).revision).toBe(4)
  })

  it('does not cancel or clear server-owned work on shutdown, profile removal, or server switches', async () => {
    const { api, controller } = fixture()
    api.read.mockResolvedValue(chat(1, { status: 'running', answer: undefined }))
    await controller.refresh(scope, session.id)
    controller.reconcileProfiles([])
    await controller.refresh(scope, session.id)
    controller.reset()
    expect(api.stop).not.toHaveBeenCalled()
    expect(api.clear).not.toHaveBeenCalled()
    expect(api.cancel).not.toHaveBeenCalled()
    expect(api.close).not.toHaveBeenCalled()
  })

  it('keeps a revisited server\'s history and draft while the reconnect read runs, and applies that read whatever it holds', async () => {
    const { api, controller } = fixture()
    api.read.mockResolvedValue(chat(2, {}))
    await controller.refresh(scope, session.id)
    controller.setDraft(scope, session.id, 'Unsent draft')
    // Every server switch bumps the generation: the same verified server shows its last state at once and stays typeable.
    useAppStore.setState({ profileGeneration: 9 })
    const next = { ...scope, profileGeneration: 9 }
    expect(controller.snapshot(next, session.id)).toMatchObject({ revision: 2, draft: 'Unsent draft', loading: false, connectionGeneration: 9 })
    expect(controller.snapshot(next, session.id).exchanges[0].answer).toBe('First answer')
    // A plain failure (timeout, dead link) keeps what was shown and offers a retry.
    api.read.mockRejectedValue(new Error('timeout'))
    await controller.refresh(next, session.id)
    expect(controller.snapshot(next, session.id)).toMatchObject({ revision: 2, draft: 'Unsent draft', error: 'side_chat_sync_failed' })
    // The server keeps one conversation per credential: the new connection's first read may hold
    // another owner's, with a lower revision, and replaces what was kept.
    api.read.mockResolvedValue(chat(1, undefined, 'other-owner-side'))
    await controller.refresh(next, session.id)
    expect(controller.snapshot(next, session.id)).toMatchObject({ sideChatId: 'other-owner-side', revision: 1, exchanges: [], error: null })
    // From then on a lower revision is a stale read again.
    api.read.mockResolvedValue(chat(0, {}, 'side-a'))
    await controller.refresh(next, session.id)
    expect(controller.snapshot(next, session.id).sideChatId).toBe('other-owner-side')
  })

  it('clears a revisited server\'s history when its first read is refused', async () => {
    const { api, controller } = fixture()
    api.read.mockResolvedValue(chat(2, {}))
    await controller.refresh(scope, session.id)
    controller.setDraft(scope, session.id, 'Unsent draft')
    useAppStore.setState({ profileGeneration: 9 })
    const refused = { ...scope, profileGeneration: 9 }
    // A refused read means these credentials no longer own the history: nothing of the previous connection stays visible.
    api.read.mockRejectedValue(new Error('side_question_http_401: unauthorized'))
    await controller.refresh(refused, session.id)
    expect(controller.snapshot(refused, session.id)).toMatchObject({ exchanges: [], draft: '', pending: null, error: 'side_question_http_401: unauthorized' })
    expect(controller.snapshot(refused, session.id).revision).toBeUndefined()
  })

  it('starts a fresh read after revisiting a server even if the old-generation read is still pending', async () => {
    const { api, controller } = fixture()
    const old = deferred<SyncedSideChat>()
    api.read.mockReturnValueOnce(old.promise).mockResolvedValueOnce(chat(2, {}))
    const previous = controller.refresh(scope, session.id)
    useAppStore.setState({ profileGeneration: 9 })
    const returned = { ...scope, profileGeneration: 9 }
    await controller.refresh(returned, session.id)
    expect(api.read).toHaveBeenCalledTimes(2)
    expect(controller.snapshot(returned, session.id).revision).toBe(2)
    old.resolve(chat(1))
    await previous
    expect(controller.snapshot(returned, session.id).revision).toBe(2)
  })

  it('ignores reads from a retired server generation or reset controller', async () => {
    const { api, controller } = fixture()
    const read = deferred<SyncedSideChat>()
    api.read.mockReturnValue(read.promise)
    const refresh = controller.refresh(scope, session.id)
    useAppStore.setState({ profileGeneration: 8 })
    read.resolve(chat(2, {}))
    await refresh
    expect(controller.snapshot(scope, session.id).exchanges).toEqual([])
    expect(controller.snapshot({ ...scope, serverIdentity: 'another-server' }, session.id).exchanges).toEqual([])
    controller.reset()
    expect(controller.snapshot(scope, session.id).revision).toBeUndefined()
  })

  it('reconciles a lost acknowledgement without resubmitting', async () => {
    const { api, controller } = fixture()
    await controller.refresh(scope, session.id)
    api.submit.mockImplementation(async (_scope, _id, input) => {
      api.read.mockResolvedValue(chat(1, { request_id: input.request_id, question: input.question, status: 'running', answer: undefined }))
      throw new Error('Network lost')
    })
    controller.setDraft(scope, session.id, 'Question accepted before disconnect')
    await controller.send(scope, session)
    expect(api.submit).toHaveBeenCalledOnce()
    expect(controller.snapshot(scope, session.id).exchanges).toMatchObject([{ state: 'pending' }])
  })

  it('edits an earlier turn by rewinding before submitting and restores drafts on cancel', async () => {
    useAppStore.setState({ health: { ok: true, capabilities: { side_questions: {
      available: true, version: 2, native_context: true, sync: true, rewind: true, attachments: true, backends: ['codex'], max_question_chars: 8000
    } } } })
    const { api, controller } = fixture()
    const file = { id: 'f-1', filename: 'diagram.png', content_type: 'image/png', size: 120, created_at: 'now' }
    const twoTurns: SyncedSideChat = {
      session_id: session.id,
      side_chat_id: 'side-a',
      revision: 4,
      last_request_id: 'req-2',
      exchanges: [
        { request_id: 'req-1', question: 'First?', file_ids: ['f-1'], files: [file], status: 'completed', answer: 'A1', created_at: 'now', updated_at: 'now' },
        { request_id: 'req-2', question: 'Second?', status: 'completed', answer: 'A2', created_at: 'now', updated_at: 'now' }
      ]
    }
    api.read.mockResolvedValue(twoTurns)
    await controller.refresh(scope, session.id)
    controller.setDraft(scope, session.id, 'Unsent draft')

    controller.beginEditing(scope, session.id, controller.snapshot(scope, session.id).exchanges[0])
    expect(controller.snapshot(scope, session.id)).toMatchObject({
      draft: 'First?',
      uploads: [file],
      editing: { requestId: 'req-1', previousDraft: 'Unsent draft' }
    })

    controller.cancelEditing(scope, session.id)
    expect(controller.snapshot(scope, session.id)).toMatchObject({ draft: 'Unsent draft', uploads: [], editing: null })

    controller.beginEditing(scope, session.id, controller.snapshot(scope, session.id).exchanges[1])
    controller.setDraft(scope, session.id, 'Revised second?')
    const rewound: SyncedSideChat = {
      session_id: session.id,
      side_chat_id: 'side-a',
      revision: 5,
      last_request_id: 'req-1',
      exchanges: [twoTurns.exchanges[0]]
    }
    api.rewind.mockResolvedValue(rewound)
    api.submit.mockImplementation(async (_scope, _id, payload) => ({
      ...rewound,
      revision: 6,
      last_request_id: 'req-1',
      exchanges: [...rewound.exchanges, { request_id: payload.request_id, question: payload.question, status: 'running', created_at: 'now', updated_at: 'now' }]
    }))

    await controller.send(scope, session)
    expect(api.rewind).toHaveBeenCalledExactlyOnceWith(scope, session.id, { side_chat_id: 'side-a', to_request_id: 'req-2', expected_revision: 4 })
    expect(api.submit).toHaveBeenCalledOnce()
    expect(api.submit.mock.calls[0][2]).toMatchObject({ side_chat_id: 'side-a', after_request_id: 'req-1', question: 'Revised second?' })
    expect(controller.snapshot(scope, session.id).editing).toBeNull()
  })

  it('uploads attachments, supports attachment-only sends, and restores uploads on failure', async () => {
    useAppStore.setState({ health: { ok: true, capabilities: { side_questions: {
      available: true, version: 2, native_context: true, sync: true, rewind: true, attachments: true, backends: ['codex'], max_question_chars: 8000
    } } } })
    const { api, upload, controller } = fixture()
    const file = { id: 'f-9', filename: 'shot.png', content_type: 'image/png', size: 256, created_at: 'now' }
    await controller.refresh(scope, session.id)
    upload.mockResolvedValueOnce([file])
    await controller.attachFiles(scope, session.id, [{ path: '/tmp/shot.png', name: 'shot.png' }])
    expect(upload).toHaveBeenCalledExactlyOnceWith(session.id, ['/tmp/shot.png'])
    expect(controller.snapshot(scope, session.id).uploads).toEqual([file])

    api.submit.mockRejectedValueOnce(new Error('Connection failed'))
    await controller.send(scope, session)
    expect(api.submit.mock.calls[0][2]).toMatchObject({ question: '', file_ids: ['f-9'] })
    expect(controller.snapshot(scope, session.id).uploads).toEqual([file])
    expect(controller.snapshot(scope, session.id).error).toBe('Connection failed')

    api.submit.mockImplementationOnce(async (_scope, _id, payload) => ({
      session_id: session.id,
      side_chat_id: 'side-a',
      revision: 1,
      last_request_id: null,
      exchanges: [{ request_id: payload.request_id, question: '', file_ids: ['f-9'], files: [file], status: 'running', created_at: 'now', updated_at: 'now' }]
    }))
    await controller.send(scope, session)
    expect(controller.snapshot(scope, session.id).uploads).toEqual([])
    expect(controller.snapshot(scope, session.id).exchanges[0].files).toEqual([file])
  })

  it('tracks clearing state while Clear is in flight and awaits an initial read instead of silently dropping the click', async () => {
    const { api, controller } = fixture()
    const initialRead = deferred<SyncedSideChat>()
    const cleared = deferred<SyncedSideChat>()
    api.read.mockReturnValueOnce(initialRead.promise)
    api.clear.mockReturnValueOnce(cleared.promise)

    const refresh = controller.refresh(scope, session.id)
    expect(controller.snapshot(scope, session.id).revision).toBeUndefined()

    // Clicking Clear before the initial synced read settles must wait for it instead of silently no-oping.
    controller.clear(scope, session.id)
    expect(controller.snapshot(scope, session.id).clearing).toBe(true)
    expect(api.clear).not.toHaveBeenCalled()

    initialRead.resolve(chat(4, {}))
    await refresh
    await vi.waitFor(() => expect(api.clear).toHaveBeenCalledExactlyOnceWith(scope, session.id, 'side-a'))
    expect(controller.snapshot(scope, session.id).clearing).toBe(true)

    cleared.resolve(chat(5, undefined, 'side-b'))
    await vi.waitFor(() => expect(controller.snapshot(scope, session.id).clearing).toBe(false))
    expect(controller.snapshot(scope, session.id)).toMatchObject({ sideChatId: 'side-b', revision: 5, exchanges: [] })
  })

  it('releases clearing lock even when a newer GET rev3 arrives before clear rev2 resolves (R1-11)', async () => {
    const { api, controller } = fixture()
    api.read.mockResolvedValueOnce(chat(1, {}))
    await controller.refresh(scope, session.id)

    const cleared = deferred<SyncedSideChat>()
    api.clear.mockReturnValueOnce(cleared.promise)
    controller.clear(scope, session.id)
    expect(controller.snapshot(scope, session.id).clearing).toBe(true)

    // Concurrent GET rev3 lands while clear is in flight.
    api.read.mockResolvedValueOnce(chat(3, { question: 'Newer from another tab' }, 'side-c'))
    await controller.refresh(scope, session.id)
    expect(controller.snapshot(scope, session.id)).toMatchObject({ revision: 3, sideChatId: 'side-c', clearing: true })

    // Clear returns older rev2 -> applySynced preserves rev3 AND clearing must still flip back to false.
    cleared.resolve(chat(2, undefined, 'side-b'))
    await vi.waitFor(() => expect(controller.snapshot(scope, session.id).clearing).toBe(false))
    expect(controller.snapshot(scope, session.id)).toMatchObject({ revision: 3, sideChatId: 'side-c', clearing: false })
  })
})
