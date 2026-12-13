import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { AgentsDockAPI } from '@shared/ipc'
import type { SideQuestionAnswer } from '@shared/side-questions'
import { setLocale } from '@shared/i18n'
import { SideChatController } from '../lib/side-chat'
import { useAppStore } from '../store/app-store'
import { SideQuestionPanel } from './SideQuestionPanel'

const session = { id: 'chat-a', title: 'Research', backend: 'codex' as const }
const scope = { profileId: 'server-a', profileGeneration: 7 }
const capability = { available: true, version: 2, native_context: true,
  backends: ['codex', 'claude'] as Array<'codex' | 'claude'>, max_question_chars: 8000 }
let controller: SideChatController
let ask: ReturnType<typeof vi.fn>
let cancel: ReturnType<typeof vi.fn>
let close: ReturnType<typeof vi.fn>
let sendTurn: ReturnType<typeof vi.fn>

function deferred<T>() {
  let resolve!: (value: T) => void
  const promise = new Promise<T>(res => { resolve = res })
  return { promise, resolve }
}
function submit(question = 'What does this step mean?') {
  fireEvent.change(screen.getByLabelText('Side message'), { target: { value: question } })
  fireEvent.click(screen.getByRole('button', { name: 'Send side message' }))
}
function panel(target = session) { return <SideQuestionPanel session={target} scope={scope} controller={controller} /> }

beforeEach(() => {
  setLocale('en')
  controller = new SideChatController()
  ask = vi.fn()
  cancel = vi.fn().mockImplementation((_scope, _sessionId, requestId) => Promise.resolve({ request_id: requestId, status: 'cancelled' }))
  close = vi.fn().mockResolvedValue(undefined)
  sendTurn = vi.fn()
  Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
    sideQuestions: { ask, cancel, close }, turns: { send: sendTurn }, native: { openExternal: vi.fn() }
  } as unknown as AgentsDockAPI })
  useAppStore.setState({ activeProfileId: scope.profileId, profileGeneration: scope.profileGeneration,
    switchingProfileId: null, connected: true, health: { ok: true, capabilities: { side_questions: capability } },
    sessions: [session], selectedSessionId: session.id })
})
afterEach(() => { cleanup(); controller.reset(); setLocale('en'); vi.useRealTimers(); vi.restoreAllMocks() })

describe('Side chat panel', () => {
  it('shows native followups without copying old messages or writing the main conversation store', async () => {
    ask.mockImplementation((_scope, sessionId, input) => Promise.resolve({ request_id: input.request_id,
      session_id: sessionId, backend: 'codex', answer: input.after_request_id ? 'Follow-up answer.' : 'First answer.', context_note: 'Native ephemeral fork.' }))
    render(panel())
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    expect(screen.getByLabelText('Side message')).toHaveFocus()
    const listener = vi.fn()
    const unsubscribe = useAppStore.subscribe(listener)
    submit('First question?')
    expect(await screen.findByText('First answer.')).toBeVisible()
    submit('And why?')
    expect(await screen.findByText('Follow-up answer.')).toBeVisible()
    expect(screen.getByText('First answer.')).toBeVisible()
    const first = ask.mock.calls[0][2], followup = ask.mock.calls[1][2]
    expect(followup).toMatchObject({ side_chat_id: first.side_chat_id, after_request_id: first.request_id, question: 'And why?' })
    expect(first).not.toHaveProperty('history')
    expect(followup).not.toHaveProperty('history')
    expect(listener).not.toHaveBeenCalled()
    expect(sendTurn).not.toHaveBeenCalled()
    unsubscribe()
  })

  it('retains an active answer and a next-message draft while the view is unmounted', async () => {
    const response = deferred<SideQuestionAnswer>()
    ask.mockReturnValue(response.promise)
    const view = render(panel())
    submit()
    const requestId = ask.mock.calls[0][2].request_id
    fireEvent.change(screen.getByLabelText('Side message'), { target: { value: 'Next draft' } })
    view.unmount()
    expect(cancel).not.toHaveBeenCalled()
    expect(close).not.toHaveBeenCalled()
    await act(async () => response.resolve({ request_id: requestId, session_id: session.id, backend: 'codex', answer: 'Completed while hidden.' }))
    render(panel())
    expect(screen.getByText('Completed while hidden.')).toBeVisible()
    expect(screen.getByLabelText('Side message')).toHaveValue('Next draft')
  })

  it('cancels only its request and ignores the eventual response without erasing messages', async () => {
    const response = deferred<SideQuestionAnswer>()
    ask.mockReturnValue(response.promise)
    render(panel())
    submit()
    const requestId = ask.mock.calls[0][2].request_id
    fireEvent.click(screen.getByRole('button', { name: 'Cancel side response' }))
    expect(cancel).toHaveBeenCalledExactlyOnceWith(scope, session.id, requestId)
    await act(async () => response.resolve({ request_id: requestId, session_id: session.id, backend: 'codex', answer: 'Too late' }))
    expect(screen.queryByText('Too late')).not.toBeInTheDocument()
    expect(screen.getByText('What does this step mean?')).toBeVisible()
    expect(screen.getByText('Response cancelled.')).toBeVisible()
  })

  it('keeps another session separate and restores the original session conversation', async () => {
    ask.mockImplementation((_scope, sessionId, input) => Promise.resolve({ request_id: input.request_id, session_id: sessionId, backend: 'codex', answer: 'Owned answer.' }))
    const view = render(panel())
    submit()
    await screen.findByText('Owned answer.')
    view.rerender(panel({ ...session, id: 'chat-b', title: 'Other' }))
    expect(screen.queryByText('Owned answer.')).not.toBeInTheDocument()
    view.rerender(panel())
    expect(screen.getByText('Owned answer.')).toBeVisible()
  })

  it('lets users draft while a clear is pending but enables Send and Enter only after it completes', async () => {
    const initial = { session_id: session.id, side_chat_id: 'old', revision: 1, exchanges: [] }
    const cleared = deferred<typeof initial>()
    const submit = vi.fn().mockResolvedValue({ ...initial, side_chat_id: 'new', revision: 3 })
    Object.assign(window.agentsDock, {
      sideQuestions: { read: async () => initial, clear: () => cleared.promise, submit },
      events: { on: vi.fn(() => () => undefined) }
    })
    useAppStore.setState({ health: { ok: true, capabilities: { side_questions: { ...capability, sync: true } } } })
    await act(async () => { render(panel()) })
    const input = screen.getByLabelText('Side message')
    const send = screen.getByRole('button', { name: 'Send side message' })
    act(() => controller.clear(scope, session.id))
    expect(input).toBeEnabled()
    fireEvent.change(input, { target: { value: 'New draft' } })
    expect(send).toBeDisabled()
    fireEvent.keyDown(input, { key: 'Enter' })
    expect(submit).not.toHaveBeenCalled()
    await act(async () => cleared.resolve({ ...initial, side_chat_id: 'new', revision: 2 }))
    expect(input).toHaveValue('New draft')
    expect(send).toBeEnabled()
    await act(async () => { fireEvent.keyDown(input, { key: 'Enter' }) })
    expect(submit).toHaveBeenCalledExactlyOnceWith(scope, session.id, expect.objectContaining({ side_chat_id: 'new', question: 'New draft' }))
  })

  it('requires no legacy snapshot-history flag for native followups', async () => {
    ask.mockImplementation((_scope, sessionId, input) => Promise.resolve({ request_id: input.request_id, session_id: sessionId, backend: 'codex', answer: 'First answer.' }))
    render(panel())
    submit()
    await screen.findByText('First answer.')
    submit('Follow up')
    await act(async () => undefined)
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
    expect(ask).toHaveBeenCalledTimes(2)
    expect(ask.mock.calls[1][2].after_request_id).toBe(ask.mock.calls[0][2].request_id)
  })

  it.each(['old-server', 'snapshot-v1', 'native-unconfirmed', 'cursor', 'shared-guest'] as const)('keeps %s read-only without fallback', kind => {
    if (kind === 'old-server') useAppStore.setState({ health: { ok: true } })
    if (kind === 'snapshot-v1') useAppStore.setState({ health: { ok: true, capabilities: { side_questions: { ...capability, version: 1, history: true } } } })
    if (kind === 'native-unconfirmed') useAppStore.setState({ health: { ok: true, capabilities: { side_questions: { ...capability, native_context: undefined } } } })
    if (kind === 'shared-guest') Object.defineProperty(window.agentsDock, 'sharedChat', { value: true })
    render(<SideQuestionPanel session={kind === 'cursor' ? { ...session, backend: 'cursor' } : session} scope={scope} controller={controller} />)
    expect(screen.getByRole('status')).toHaveTextContent('Native Side chat requires an updated AgentsServer')
    expect(screen.queryByLabelText('Side message')).not.toBeInTheDocument()
    expect(sendTurn).not.toHaveBeenCalled()
    expect(ask).not.toHaveBeenCalled()
  })

  it('does not fetch or create provider work while typing, hiding, or idling', async () => {
    vi.useFakeTimers()
    const fetch = vi.spyOn(globalThis, 'fetch')
    const view = render(panel())
    for (let length = 1; length <= 40; length++) {
      fireEvent.change(screen.getByLabelText('Side message'), { target: { value: 'q'.repeat(length) } })
    }
    view.rerender(<SideQuestionPanel session={session} scope={scope} controller={controller} active={false} />)
    await act(async () => { await vi.advanceTimersByTimeAsync(30_000) })
    expect(fetch).not.toHaveBeenCalled()
    expect(ask).not.toHaveBeenCalled()
    expect(cancel).not.toHaveBeenCalled()
    expect(close).not.toHaveBeenCalled()
    expect(sendTurn).not.toHaveBeenCalled()
    view.unmount()
    expect(close).not.toHaveBeenCalled()
    expect(controller.snapshot(scope, session.id).draft).toBe('q'.repeat(40))
  })

  it('sends Enter, preserves Shift+Enter and does not send during IME composition or WebKit keyCode 229', async () => {
    ask.mockReturnValue(new Promise(() => undefined))
    render(panel())
    const field = screen.getByLabelText('Side message')
    fireEvent.change(field, { target: { value: 'Why?' } })
    fireEvent.keyDown(field, { key: 'Enter', shiftKey: true })
    fireEvent.keyDown(field, { key: 'Enter', isComposing: true })
    fireEvent.compositionStart(field)
    fireEvent.compositionEnd(field)
    fireEvent.keyDown(field, { key: 'Enter', isComposing: false, keyCode: 229 })
    expect(ask).not.toHaveBeenCalled()
    fireEvent.keyDown(field, { key: 'Enter', isComposing: false, keyCode: 13 })
    expect(ask).toHaveBeenCalledTimes(1)
  })

  it('shows a Codex side answer\'s tool steps while it runs and folds them under the answer', async () => {
    const command = { id: 'cmd1', kind: 'command' as const, title: 'du -sh checkpoints/*', status: 'running' as const }
    const exchange = { request_id: 'request1', question: 'Which is largest?', status: 'running' as const,
      steps: [command], created_at: 'now', updated_at: 'now' }
    const chat = { session_id: session.id, side_chat_id: 'side1', revision: 1, last_request_id: null, exchanges: [exchange] }
    const read = vi.fn().mockResolvedValueOnce(chat).mockResolvedValueOnce({ ...chat, revision: 2, last_request_id: 'request1',
      exchanges: [{ ...exchange, status: 'completed', answer: 'sleng is largest.',
        steps: [{ ...command, status: 'completed', output: '4.0T\tsleng' }, { id: 'cmd2', kind: 'command', title: 'ls missing', status: 'failed' },
          { id: 'img1', kind: 'image_view', title: 'chart.png', status: 'completed' }] }] })
    let changed: ((event: object) => void) | undefined
    Object.assign(window.agentsDock, { sideQuestions: { ask, cancel, close, read },
      events: { on: vi.fn((channel: string, listener: (event: object) => void) => { if (channel === 'side-chat:changed') changed = listener; return () => undefined }) } })
    useAppStore.setState({ health: { ok: true, capabilities: { side_questions: { ...capability, sync: true } } } })
    render(panel())

    const running = await screen.findByText('du -sh checkpoints/*')
    expect(running.closest('li')).toHaveClass('running')
    expect(screen.getByText('Answering…')).toBeVisible()

    await act(async () => { changed!({ profileId: scope.profileId, profileGeneration: scope.profileGeneration, sessionId: session.id, revision: 2 }) })
    expect(await screen.findByText('sleng is largest.')).toBeVisible()
    // A kind this client does not know (added by a newer server) renders with a generic icon.
    expect(screen.getByText('chart.png')).toBeInTheDocument()
    const steps = screen.getByText('Steps (3)').closest('details')!
    expect(steps).not.toHaveAttribute('open')
    expect(screen.getByText('ls missing').closest('li')).toHaveClass('failed')
    expect(screen.getByText('4.0T\tsleng', { normalizer: text => text })).toBeInTheDocument()
  })

  it('asks to connect before the server answers and to update when it answers without side chat', () => {
    useAppStore.setState({ connected: false, health: null })
    const view = render(panel())
    expect(screen.getByText('Connect to the server to ask a side question.')).toBeInTheDocument()
    expect(screen.queryByText(/requires an updated AgentsServer/)).not.toBeInTheDocument()
    view.unmount()

    useAppStore.setState({ connected: true, health: { ok: true, capabilities: {} } })
    render(panel())
    expect(screen.getByText(/requires an updated AgentsServer/)).toBeInTheDocument()
  })

  it('uses Chinese side-chat labels', () => {
    setLocale('zh-CN')
    render(panel())
    expect(screen.getByRole('region', { name: '侧边对话' })).toBeVisible()
    expect(screen.getByRole('button', { name: '发送侧边消息' })).toBeDisabled()
  })

  it('copies user questions, assistant answers, and step outputs to clipboard', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } })
    const synced = {
      session_id: session.id,
      side_chat_id: 'side1',
      revision: 2,
      last_request_id: 'req1',
      exchanges: [{
        request_id: 'req1',
        question: 'Inspect this output',
        status: 'completed' as const,
        answer: 'Everything looks healthy.',
        steps: [{ id: 's1', kind: 'command' as const, title: 'ls', status: 'completed' as const, output: 'file-a\nfile-b' }],
        created_at: 'now',
        updated_at: 'now'
      }]
    }
    Object.assign(window.agentsDock, {
      sideQuestions: { ask, cancel, close, read: vi.fn().mockResolvedValue(synced) },
      events: { on: vi.fn(() => () => undefined) }
    })
    useAppStore.setState({ health: { ok: true, capabilities: { side_questions: { ...capability, sync: true } } } })
    render(panel())
    await screen.findByText('Everything looks healthy.')
    const copyButtons = screen.getAllByRole('button', { name: 'Copy message' })
    expect(copyButtons).toHaveLength(3)
    await act(async () => { fireEvent.click(copyButtons[0]) })
    await act(async () => { fireEvent.click(copyButtons[1]) })
    await act(async () => { fireEvent.click(copyButtons[2]) })
    expect(writeText.mock.calls.map(call => call[0])).toEqual(['Inspect this output', 'file-a\nfile-b', 'Everything looks healthy.'])
  })

  it('attaches pasted/chosen files, sends attachment-only side messages, and rewinds or edits turns', async () => {
    const uploaded = { id: 'file-1', filename: 'pasted.png', content_type: 'image/png', size: 512, created_at: 'now' }
    const stageNativeFile = vi.fn().mockResolvedValue(null)
    const stageClipboardImage = vi.fn().mockResolvedValue({ path: '/tmp/staged-pasted.png', name: 'pasted.png', type: 'image/png' })
    const choose = vi.fn().mockResolvedValue([{ path: '/tmp/picked.txt', name: 'picked.txt' }])
    const upload = vi.fn()
      .mockResolvedValueOnce([uploaded])
      .mockResolvedValueOnce([{ id: 'file-2', filename: 'picked.txt', content_type: 'text/plain', size: 64, created_at: 'now' }])
    const mediaURL = vi.fn((_p: string, _g: number, _s: string, id: string) => `agentsdock-media://${id}`)
    const initial = {
      session_id: session.id,
      side_chat_id: 'side1',
      revision: 1,
      last_request_id: 'req1',
      exchanges: [{
        request_id: 'req1',
        question: 'Old question',
        status: 'completed' as const,
        answer: 'Old answer',
        created_at: 'now',
        updated_at: 'now'
      }]
    }
    const read = vi.fn().mockResolvedValue(initial)
    const rewind = vi.fn().mockResolvedValue({ ...initial, revision: 2, last_request_id: null, exchanges: [] })
    const submit = vi.fn().mockImplementation(async (_scope, _sid, payload) => ({
      session_id: session.id,
      side_chat_id: 'side1',
      revision: 3,
      last_request_id: 'req-new',
      exchanges: [{
        request_id: payload.request_id,
        question: payload.question,
        file_ids: payload.file_ids,
        files: [uploaded],
        status: 'completed' as const,
        answer: 'Saw your image.',
        created_at: 'now',
        updated_at: 'now'
      }]
    }))
    Object.assign(window.agentsDock, {
      sideQuestions: { ask, cancel, close, read, submit, rewind },
      files: { stageNativeFile, stageClipboardImage, choose, upload, mediaURL },
      events: { on: vi.fn(() => () => undefined) }
    })
    useAppStore.setState({
      health: { ok: true, capabilities: { side_questions: { ...capability, sync: true, rewind: true, attachments: true } } }
    })

    render(panel())
    await screen.findByText('Old answer')

    // Paste an image into the side-chat textarea and verify attachment chip + attachment-only send button state.
    const textarea = screen.getByLabelText('Side message')
    const png = new File([new Uint8Array([137, 80, 78, 71])], 'pasted.png', { type: 'image/png' })
    Object.defineProperty(png, 'arrayBuffer', { value: async () => new Uint8Array([137, 80, 78, 71]).buffer })
    await act(async () => {
      fireEvent.paste(textarea, { clipboardData: { files: [png], items: [] } })
    })
    expect(await screen.findByText('pasted.png')).toBeVisible()
    expect(screen.getByRole('button', { name: 'Send side message' })).toBeEnabled()

    // Attach via picker button as well, then remove the picked file.
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Attach files' }))
    })
    expect(await screen.findByText('picked.txt')).toBeVisible()
    fireEvent.click(screen.getByRole('button', { name: 'Remove picked.txt' }))
    expect(screen.queryByText('picked.txt')).not.toBeInTheDocument()

    // Edit & rewind earlier turn: Escape cancels and restores pasted.png upload; clicking again + Rewind calls rewind.
    fireEvent.click(screen.getByRole('button', { name: 'Edit or rewind to this message' }))
    expect(screen.getByText('Editing an earlier side message. Sending replaces it and everything after it.')).toBeVisible()
    expect(textarea).toHaveValue('Old question')
    fireEvent.keyDown(textarea, { key: 'Escape' })
    expect(screen.queryByText('Editing an earlier side message. Sending replaces it and everything after it.')).not.toBeInTheDocument()
    expect(screen.getByText('pasted.png')).toBeVisible()

    // Rewind-only from editing banner
    fireEvent.click(screen.getByRole('button', { name: 'Edit or rewind to this message' }))
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Rewind' }))
    })
    expect(rewind).toHaveBeenCalledExactlyOnceWith(scope, session.id, { side_chat_id: 'side1', to_request_id: 'req1', expected_revision: 1 })
    expect(screen.queryByText('Old answer')).not.toBeInTheDocument()

    // Drag-and-drop image and send attachment-only message; MediaGrid renders the uploaded thumbnail in the sent turn.
    upload.mockResolvedValueOnce([uploaded])
    const section = screen.getByRole('region', { name: 'Side chat' })
    await act(async () => {
      fireEvent.drop(section, { dataTransfer: { files: [png], types: ['Files'] } })
    })
    await screen.findByText('pasted.png')
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Send side message' }))
    })
    expect(await screen.findByText('Saw your image.')).toBeVisible()
    expect(submit.mock.calls[0][2]).toMatchObject({ question: '', file_ids: ['file-1'] })
    expect(mediaURL).toHaveBeenCalledWith(scope.profileId, scope.profileGeneration, session.id, 'file-1')
  })

  it('attaches full side chat, single messages, and custom selected messages to the main chat composer', async () => {
    const shot = { id: 'f-shot', session_id: session.id, filename: 'shot.png', content_type: 'image/png', size: 128, created_at: 'now' }
    const synced = {
      session_id: session.id,
      side_chat_id: 'side1',
      revision: 2,
      last_request_id: 'req2',
      exchanges: [
        { request_id: 'req1', question: 'First prompt', file_ids: ['f-shot'], files: [shot], status: 'completed', answer: 'First answer', created_at: 't1', updated_at: 't1' },
        { request_id: 'req2', question: '', file_ids: ['f-shot'], files: [shot], status: 'completed', answer: 'Second answer', created_at: 't2', updated_at: 't2' }
      ]
    }
    const read = vi.fn().mockResolvedValue(synced)
    const stagedTexts: { content: string; name: string }[] = []
    const stageTextAttachment = vi.fn().mockImplementation(async (content: string, name: string) => {
      stagedTexts.push({ content, name })
      return { path: `/tmp/${name}`, name, size: content.length, type: 'text/markdown' }
    })
    const upload = vi.fn().mockImplementation(async (_sessionId: string, paths: string[]) => paths.map((path, idx) => ({
      id: `md-${stagedTexts.length}-${idx}`,
      session_id: session.id,
      filename: path.split('/').pop() || 'side-chat.md',
      content_type: 'text/markdown',
      size: 64,
      created_at: 'now'
    })))
    const mediaURL = vi.fn().mockResolvedValue('data:image/png;base64,iVBORw0KGgo=')

    Object.assign(window.agentsDock, {
      sideQuestions: { ask, cancel, close, read, submit: vi.fn(), stop: vi.fn(), clear: vi.fn(), rewind: vi.fn() },
      files: { stageTextAttachment, upload, mediaURL },
      events: { on: vi.fn(() => () => undefined) }
    })
    useAppStore.setState({
      health: { ok: true, capabilities: { side_questions: { ...capability, sync: true, rewind: true, attachments: true } } },
      uploadsBySession: {}
    })

    render(panel())
    await screen.findByText('Second answer')

    // 1. One-click attach full side chat -> uploads .md AND carries existing shot.png into main composer uploads.
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Attach full side chat to main chat' }))
    })
    expect(stageTextAttachment).toHaveBeenCalledTimes(1)
    expect(stagedTexts[0].name).toMatch(/^side-chat-\d{8}-\d{6}\.md$/)
    expect(stagedTexts[0].content).toContain('# Side chat')
    expect(stagedTexts[0].content).toContain('First prompt')
    expect(stagedTexts[0].content).toContain('Second answer')
    expect(useAppStore.getState().uploadsBySession[session.id]?.map(file => file.id)).toEqual(['md-1-0', 'f-shot'])

    // 2. One-click attach a single assistant message -> excerpt .md with only that answer.
    useAppStore.setState({ uploadsBySession: {} })
    const singleAttachButtons = screen.getAllByRole('button', { name: 'Attach message to main chat' })
    expect(singleAttachButtons.length).toBe(4)
    await act(async () => {
      fireEvent.click(singleAttachButtons[1]) // req1 assistant ("First answer")
    })
    expect(stageTextAttachment).toHaveBeenCalledTimes(2)
    expect(stagedTexts[1].name).toMatch(/^side-chat-excerpt-\d{8}-\d{6}\.md$/)
    expect(stagedTexts[1].content).toContain('First answer')
    expect(stagedTexts[1].content).not.toContain('Second answer')
    expect(useAppStore.getState().uploadsBySession[session.id]?.map(file => file.id)).toEqual(['md-2-0'])

    // 3. Selection mode: Escape exits selection mode and marks event defaultPrevented so SideChatPopover stays open.
    fireEvent.click(screen.getByRole('button', { name: 'Select side messages to attach to main chat' }))
    expect(screen.getByRole('region', { name: 'Select side messages to attach to main chat' })).toBeVisible()
    const escapeEvent = new KeyboardEvent('keydown', { key: 'Escape', cancelable: true, bubbles: true })
    act(() => { window.dispatchEvent(escapeEvent) })
    expect(escapeEvent.defaultPrevented).toBe(true)
    expect(screen.queryByRole('region', { name: 'Select side messages to attach to main chat' })).not.toBeInTheDocument()

    // 4. Selection mode: pick ONLY the attachment-only user message (req2:user) -> carries shot.png directly without uploading empty .md.
    useAppStore.setState({ uploadsBySession: {} })
    fireEvent.click(screen.getByRole('button', { name: 'Select side messages to attach to main chat' }))
    const checkboxes = screen.getAllByRole('checkbox')
    expect(checkboxes.length).toBe(4)
    fireEvent.click(checkboxes[2]) // req2:user (attachment-only)
    expect(screen.getByText('1 selected')).toBeVisible()
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Attach (1)' }))
    })
    expect(stageTextAttachment).toHaveBeenCalledTimes(2)
    expect(useAppStore.getState().uploadsBySession[session.id]?.map(file => file.id)).toEqual(['f-shot'])
    expect(screen.queryByRole('region', { name: 'Select side messages to attach to main chat' })).not.toBeInTheDocument()

    // 5. Selection mode: pick user 1 + assistant 2 -> attaches excerpt containing both + shot.png.
    useAppStore.setState({ uploadsBySession: {} })
    fireEvent.click(screen.getByRole('button', { name: 'Select side messages to attach to main chat' }))
    const boxes = screen.getAllByRole('checkbox')
    fireEvent.click(boxes[0]) // req1:user
    fireEvent.click(boxes[3]) // req2:assistant
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Attach (2)' }))
    })
    expect(stageTextAttachment).toHaveBeenCalledTimes(3)
    expect(stagedTexts[2].content).toContain('First prompt')
    expect(stagedTexts[2].content).toContain('Second answer')
    expect(stagedTexts[2].content).not.toContain('First answer')
    expect(useAppStore.getState().uploadsBySession[session.id]?.map(file => file.id)).toEqual(['md-3-0', 'f-shot'])
  })
})
