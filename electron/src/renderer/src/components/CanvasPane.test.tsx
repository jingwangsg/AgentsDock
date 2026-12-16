import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { setLocale } from '@shared/i18n'
import type { CanvasCommentThread, RuntimeCatalog, Session } from '@shared/types'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { CanvasPane } from './CanvasPane'

const fixture = vi.hoisted(() => ({ state: {
  activeProfileId: 'profile', profileGeneration: 1, drafts: {} as Record<string, string>, health: null as unknown,
  selectedSessionId: 'chat-1', runtimeCatalog: null as RuntimeCatalog | null,
  setDraftForSession: (() => {}) as (sessionId: string, text: string) => void,
  sendPromptForSession: (() => Promise.resolve(true)) as (...args: unknown[]) => Promise<boolean>
} }))
vi.mock('../store/app-store', () => ({
  useAppStore: Object.assign((selector: (state: typeof fixture.state) => unknown) => selector(fixture.state), { getState: () => fixture.state }),
  interactiveClientCapabilities: () => ['codex_interactive_v1']
}))
// CodeMirror needs a real layout; a textarea keeps the pane's value/onChange contract observable.
vi.mock('./CodeMirrorEditor', () => ({
  CodeMirrorEditor: ({ value, onChange, ariaLabel, readOnly }: { value: string; onChange: (value: string, lines: number) => void; ariaLabel: string; readOnly: boolean }) =>
    <textarea aria-label={ariaLabel} value={value} readOnly={readOnly} onChange={event => onChange(event.target.value, 1)} />
}))

const session = { id: 'chat-1' } as Session
const target = { sessionId: 'chat-1', name: 'report' }

function renderCanvas(parent = session) {
  const host = document.body.appendChild(document.createElement('section'))
  const view = render(<CanvasPane session={parent} target={target} onClose={() => {}} />, { container: host })
  const pane = screen.getByRole('region', { name: 'Canvas' })
  const userWidth = () => host.style.getPropertyValue('--canvas-pane-user-width')
  // jsdom has no layout: apply CanvasPane.css's clamp for a 1000px conversation pane (default 52% = 520px).
  vi.spyOn(pane, 'getBoundingClientRect').mockImplementation(() =>
    ({ width: Math.min(Math.max(Number.parseFloat(userWidth()) || 520, 280), 1000 - 360) }) as DOMRect)
  return { ...view, userWidth, handle: screen.getByRole('separator', { name: 'Resize Canvas' }) }
}

beforeEach(() => {
  // jsdom lacks pointer capture; Chromium provides it.
  Object.defineProperty(HTMLElement.prototype, 'setPointerCapture', { configurable: true, value: vi.fn() })
  const pending = () => new Promise(() => {})
  vi.stubGlobal('agentsDock', { canvas: { list: vi.fn(pending), get: vi.fn(pending), cached: vi.fn().mockResolvedValue(null), putState: vi.fn() } })
})
afterEach(() => {
  cleanup()
  document.body.innerHTML = ''
  localStorage.clear()
  vi.unstubAllGlobals()
})

describe('CanvasPane width', () => {
  it('restores the saved width and drops it, with any drag state, on close', () => {
    localStorage.setItem('agentsdock:canvas-width', '600')
    const { handle, userWidth, unmount } = renderCanvas()
    expect(userWidth()).toBe('600px')

    fireEvent.pointerDown(handle, { pointerId: 3, clientX: 900 })
    expect(document.body).toHaveClass('canvas-resizing')
    unmount()

    expect(userWidth()).toBe('')
    expect(document.body).not.toHaveClass('canvas-resizing')
  })

  it('widens when the left edge is dragged left and stores the width that rendered after the clamp', () => {
    const { handle, userWidth } = renderCanvas()

    fireEvent.pointerDown(handle, { pointerId: 3, clientX: 900 })
    fireEvent.pointerMove(handle, { pointerId: 3, clientX: 800 })
    expect(userWidth()).toBe('620px')
    fireEvent.pointerMove(handle, { pointerId: 3, clientX: 500 })
    expect(userWidth()).toBe('920px')

    fireEvent.pointerUp(handle, { pointerId: 3, clientX: 500 })
    expect(userWidth()).toBe('640px')
    expect(localStorage.getItem('agentsdock:canvas-width')).toBe('640')
    expect(document.body).not.toHaveClass('canvas-resizing')
  })

  it('resizes from the keyboard and resets to the default width on double-click', () => {
    const { handle, userWidth } = renderCanvas()

    fireEvent.keyDown(handle, { key: 'ArrowLeft' })
    expect(userWidth()).toBe('536px')
    fireEvent.keyDown(handle, { key: 'ArrowRight', shiftKey: true })
    expect(localStorage.getItem('agentsdock:canvas-width')).toBe('496')

    fireEvent.doubleClick(handle)
    expect(userWidth()).toBe('')
    expect(localStorage.getItem('agentsdock:canvas-width')).toBeNull()
  })
})

describe('CanvasPane view toggle', () => {
  it('switches between Preview and Source with labelled buttons that stay visible in both views', async () => {
    const record = { name: 'report', path: 'canvases/report.tsx', source: 'export const a = 1', javascript: '', diagnostics: null, state: {} }
    vi.stubGlobal('agentsDock', { canvas: {
      list: vi.fn().mockResolvedValue({ canvases: [{ name: 'report', path: record.path }] }),
      get: vi.fn().mockResolvedValue(record),
      cached: vi.fn().mockResolvedValue(null),
      putState: vi.fn()
    } })
    renderCanvas()
    await screen.findByText('Canvas did not compile', { exact: false }).catch(() => null)

    const source = screen.getByRole('button', { name: 'Source' })
    const preview = screen.getByRole('button', { name: 'Preview' })
    expect(preview).toHaveAttribute('aria-pressed', 'true')

    fireEvent.click(source)
    expect(await screen.findByText('export const a = 1')).toBeInTheDocument()
    expect(source).toHaveAttribute('aria-pressed', 'true')
    // The way back is the same labelled control, not a mode-dependent icon.
    expect(screen.getByRole('button', { name: 'Preview' })).toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: 'Preview' }))
    expect(screen.queryByText('export const a = 1')).toBeNull()
    expect(screen.getByRole('button', { name: 'Preview' })).toHaveAttribute('aria-pressed', 'true')
  })
})

describe('CanvasPane find', () => {
  const compiled = { name: 'report', path: 'canvases/report.tsx', source: 'source', javascript: 'var a = 1', diagnostics: null, state: {}, revision: 1 }

  async function renderCompiled() {
    vi.stubGlobal('agentsDock', { canvas: {
      list: vi.fn().mockResolvedValue({ canvases: [{ name: 'report', path: compiled.path }] }),
      get: vi.fn().mockResolvedValue(compiled),
      cached: vi.fn().mockResolvedValue(null),
      putState: vi.fn()
    } })
    renderCanvas()
    const iframe = (await screen.findByTitle('Canvas report')) as HTMLIFrameElement
    const post = vi.fn()
    Object.defineProperty(iframe, 'contentWindow', { configurable: true, value: { postMessage: post } })
    // The page reports back over the same channel the parent listens on; source must match the frame.
    const reply = (message: unknown) => {
      const event = new MessageEvent('message', { data: { source: 'agentsdock-canvas', message } })
      Object.defineProperty(event, 'source', { value: iframe.contentWindow })
      window.dispatchEvent(event)
    }
    return { iframe, post, reply }
  }

  it('opens from the header, posts the query, renders the count, steps and clears on Esc', async () => {
    const { post, reply } = await renderCompiled()

    fireEvent.click(screen.getByRole('button', { name: 'Find in Canvas' }))
    const input = screen.getByPlaceholderText('Search text…')
    fireEvent.change(input, { target: { value: 'hello' } })
    expect(post).toHaveBeenCalledWith(
      { source: 'agentsdock-canvas-host', call: 'find', args: ['hello', { forward: true, matchCase: false, findNext: false }] }, '*')

    reply({ type: 'find-result', total: 12, active: 3 })
    expect(await screen.findByText('3/12')).toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: 'Next match' }))
    expect(post).toHaveBeenLastCalledWith(
      { source: 'agentsdock-canvas-host', call: 'find', args: ['hello', { forward: true, matchCase: false, findNext: true }] }, '*')
    fireEvent.click(screen.getByRole('button', { name: 'Previous match' }))
    expect(post).toHaveBeenLastCalledWith(
      { source: 'agentsdock-canvas-host', call: 'find', args: ['hello', { forward: false, matchCase: false, findNext: true }] }, '*')

    fireEvent.keyDown(input, { key: 'Escape' })
    expect(post).toHaveBeenLastCalledWith({ source: 'agentsdock-canvas-host', call: 'clear-find', args: [] }, '*')
    expect(screen.queryByPlaceholderText('Search text…')).toBeNull()
  })

  it('opens with Cmd-F and steps backward with Shift-Enter', async () => {
    const { post, reply } = await renderCompiled()

    fireEvent.keyDown(screen.getByRole('region', { name: 'Canvas' }), { key: 'f', metaKey: true })
    const input = screen.getByPlaceholderText('Search text…')
    fireEvent.change(input, { target: { value: 'x' } })
    reply({ type: 'find-result', total: 2, active: 1 })
    expect(await screen.findByText('1/2')).toBeInTheDocument()

    fireEvent.keyDown(input, { key: 'Enter', shiftKey: true })
    expect(post).toHaveBeenLastCalledWith(
      { source: 'agentsdock-canvas-host', call: 'find', args: ['x', { forward: false, matchCase: false, findNext: true }] }, '*')
  })

  it('enables the table of contents toggle while the page has headings, shows it by default, toggles it and remembers the choice', async () => {
    const { post, reply } = await renderCompiled()
    const toggle = screen.getByRole('button', { name: 'Table of contents' })
    // Enabled only while the page on screen reports headings to list.
    expect(toggle).toBeDisabled()
    reply({ kind: 'ready' })
    expect(post).toHaveBeenCalledWith({ source: 'agentsdock-canvas-host', call: 'set-toc', args: [true] }, '*')
    reply({ kind: 'toc', available: true })
    await waitFor(() => expect(toggle).toBeEnabled())
    expect(toggle).toHaveAttribute('aria-pressed', 'true')
    reply({ kind: 'toc', available: false })
    await waitFor(() => expect(toggle).toBeDisabled())
    reply({ kind: 'toc', available: true })
    await waitFor(() => expect(toggle).toBeEnabled())

    fireEvent.click(toggle)
    expect(post).toHaveBeenLastCalledWith({ source: 'agentsdock-canvas-host', call: 'set-toc', args: [false] }, '*')
    expect(toggle).toHaveAttribute('aria-pressed', 'false')
    expect(localStorage.getItem('agentsdock:canvas-toc')).toBe('hidden')
    // A reloaded page gets the current choice.
    reply({ kind: 'ready' })
    expect(post).toHaveBeenLastCalledWith({ source: 'agentsdock-canvas-host', call: 'set-toc', args: [false] }, '*')
    // A new page has not reported its headings yet.
    fireEvent.click(screen.getByTitle('Reload'))
    await waitFor(() => expect(toggle).toBeDisabled())
  })

  it('disables the table of contents toggle again when the preview comes back from the source view', async () => {
    const { reply } = await renderCompiled()
    const toggle = screen.getByRole('button', { name: 'Table of contents' })
    reply({ kind: 'toc', available: true })
    await waitFor(() => expect(toggle).toBeEnabled())
    // The preview remounts its page, which has not reported its headings yet.
    fireEvent.click(screen.getByRole('button', { name: 'Source' }))
    fireEvent.click(screen.getByRole('button', { name: 'Preview' }))
    await waitFor(() => expect(toggle).toBeDisabled())
  })

  it('starts with the table of contents hidden after the user turned it off', async () => {
    localStorage.setItem('agentsdock:canvas-toc', 'hidden')
    const { post, reply } = await renderCompiled()
    reply({ kind: 'ready' })
    expect(post).toHaveBeenCalledWith({ source: 'agentsdock-canvas-host', call: 'set-toc', args: [false] }, '*')
    expect(screen.getByRole('button', { name: 'Table of contents' })).toHaveAttribute('aria-pressed', 'false')
  })

  it('sends a report link or openFile action as a code reference, and ignores a link that names no file', async () => {
    const { reply } = await renderCompiled()
    const open = vi.fn()
    window.addEventListener('agentsdock:open-code-reference', open)
    try {
      reply({ kind: 'workspace-link', href: 'src/app.ts:12' })
      reply({ kind: 'workspace-link', href: 'file:///srv/app%20one.py#L4' })
      // A link that names no code file is left alone, as before.
      reply({ kind: 'workspace-link', href: 'notes' })
      reply({ kind: 'action', action: { type: 'openFile', path: 'train.py', line: 30 } })
      expect(open.mock.calls.map(([event]) => (event as CustomEvent).detail)).toEqual([
        { sessionId: 'chat-1', path: 'src/app.ts', line: 12, column: undefined },
        { sessionId: 'chat-1', path: '/srv/app one.py', line: 4, column: undefined },
        { sessionId: 'chat-1', path: 'train.py', line: 30, column: undefined }
      ])
    } finally {
      window.removeEventListener('agentsdock:open-code-reference', open)
    }
  })
})


describe('CanvasPane comments and source editing', () => {
  const compiled = { name: 'report', path: '/c/report.canvas.tsx', source: 'old', javascript: 'var a = 1', diagnostics: null, state: {}, revision: 1 }
  const element = { id: 'summary', tag: 'td', text: 'loss 2.41', html: '<td>loss 2.41</td>' }
  const thread = (status: CanvasCommentThread['status'] = 'open'): CanvasCommentThread => ({
    id: 'cmt_1', anchor: { canvas_id: 'summary', tag: 'td', text: 'loss 2.41', html: '<td>loss 2.41</td>' }, status, created_at: 't', updated_at: 't',
    messages: [{ id: 'msg_1', mode: 'ask', body: 'why so high?', revision: 1, created_at: 't', turn: { run_id: null, queued_id: 'q1' }, reply: { status: 'queued' } }]
  })

  beforeEach(() => {
    fixture.state.health = { capabilities: { canvas_v1: { available: true, version: 1, comments: true, source_edit: true } } }
  })
  afterEach(() => {
    fixture.state.health = null
    fixture.state.runtimeCatalog = null
    fixture.state.drafts = {}
    fixture.state.profileGeneration = 1
  })

  async function renderWith(canvas: Record<string, ReturnType<typeof vi.fn>>, parent = session, files?: Record<string, ReturnType<typeof vi.fn>>) {
    const api: Record<string, ReturnType<typeof vi.fn>> = {
      list: vi.fn().mockResolvedValue({ canvases: [{ name: 'report', path: compiled.path, revision: 1 }] }),
      get: vi.fn().mockResolvedValue(compiled),
      cached: vi.fn().mockResolvedValue(null),
      putState: vi.fn(),
      comments: vi.fn().mockResolvedValue({ threads: [] }),
      ...canvas
    }
    vi.stubGlobal('agentsDock', { canvas: api, files })
    const { rerender } = renderCanvas(parent)
    const iframe = (await screen.findByTitle('Canvas report')) as HTMLIFrameElement
    const post = vi.fn()
    Object.defineProperty(iframe, 'contentWindow', { configurable: true, value: { postMessage: post } })
    const reply = (message: unknown) => {
      const event = new MessageEvent('message', { data: { source: 'agentsdock-canvas', message } })
      Object.defineProperty(event, 'source', { value: iframe.contentWindow })
      window.dispatchEvent(event)
    }
    return { api, post, reply, rerender }
  }

  it('asks about a picked element as a stored thread, pins it, and drops the pin once resolved', async () => {
    const created = thread()
    const { api, post, reply } = await renderWith({
      comment: vi.fn().mockResolvedValue({ thread: created }),
      setCommentStatus: vi.fn().mockResolvedValue({ thread: thread('resolved') })
    })

    reply({ kind: 'selection', elements: [element], complete: true })
    fireEvent.change(await screen.findByPlaceholderText('Ask about this element, or describe a change…'), { target: { value: ' why so high? ' } })
    expect(screen.getByText(/Update AgentsServer/)).toBeInTheDocument()
    expect(screen.queryByRole('combobox', { name: 'Model' })).toBeNull()
    expect(screen.queryByRole('button', { name: 'Attach files' })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Ask' }))

    await waitFor(() => expect(api.comment).toHaveBeenCalledWith('chat-1', 'report',
      { canvas_id: 'summary', tag: 'td', text: 'loss 2.41', html: '<td>loss 2.41</td>' },
      { mode: 'ask', body: 'why so high?', revision: 1, client_capabilities: ['codex_interactive_v1'], side_chat: true }))
    expect(await screen.findByText('Waiting for the agent…')).toBeInTheDocument()
    expect(post).toHaveBeenLastCalledWith({ source: 'agentsdock-canvas-host', call: 'set-comments', args: [
      [{ id: 'cmt_1', number: 1, canvasId: 'summary', tag: 'td', text: 'loss 2.41', label: 'summary · loss 2.41' }], 'cmt_1'] }, '*')
    // Nothing went to the composer: the thread is the record now.
    expect(fixture.state.drafts).toEqual({})

    reply({ kind: 'comment-anchors', located: [] })
    expect(await screen.findByText('Not in this revision')).toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: 'Resolve' }))
    await waitFor(() => expect(post).toHaveBeenLastCalledWith({ source: 'agentsdock-canvas-host', call: 'set-comments', args: [[], 'cmt_1'] }, '*'))
    expect(api.setCommentStatus).toHaveBeenCalledWith('chat-1', 'report', 'cmt_1', 'resolved')
  })

  describe('Canvas Ask/Edit options', () => {
    const parent: Session = Object.freeze({ id: 'chat-1', title: 'Parent', backend: 'codex', model: 'retained', effort: 'high' })
    const ref = { name: 'chart.csv', path: '/picked/chart.csv' }
    const file = { id: 'file_1', session_id: parent.id, filename: ref.name, size: 12 }
    const baseInput = { revision: 1, client_capabilities: ['codex_interactive_v1'], side_chat: true }
    const selectElement = { kind: 'selection', elements: [element], complete: true }
    const openThread = { kind: 'comment-open', id: 'cmt_1' }
    beforeEach(() => {
      fixture.state.health = { capabilities: {
        canvas_v1: { available: true, version: 1, comments: true, comment_options: true },
        codex_provider_v1: { per_chat: true, per_chat_models: true }, cursor_backend: { version: 2, available: true }
      } }
      fixture.state.runtimeCatalog = { backends: {
        codex: { default_model: 'plain', models: [
          { value: 'plain', label: 'Plain' }, { value: 'fast', label: 'Fast' },
          { value: 'locked', label: 'Locked', locked: true, locked_reason: 'Upgrade to use this model' }
        ], model_efforts: { plain: [], fast: [{ value: 'low', label: 'Low' }] }, efforts: [] },
        cursor: { available: true, models: [
          { value: '', label: 'Default (Astra)' }, { value: 'gpt-6.3-astra-max', label: 'Astra' }
        ], efforts: [] }
      } }
    })

    it('asks with just a session upload, then edits with explicit server defaults; shows both choices in history', async () => {
      let finish!: (files: unknown) => void
      const upload = vi.fn(() => new Promise(resolve => { finish = resolve }))
      const first = { ...thread().messages[0], body: '', model: 'fast', effort: 'low', file_ids: [file.id], files: [file] }
      const second = { ...thread().messages[0], id: 'msg_2', mode: 'edit', body: 'redraw', model: null, effort: null }
      const { api, reply } = await renderWith({
        comment: vi.fn().mockResolvedValue({ thread: { ...thread(), messages: [first] } }),
        reply: vi.fn().mockResolvedValue({ thread: { ...thread(), messages: [first, second] } })
      }, parent, { choose: vi.fn().mockResolvedValue([ref]), upload })
      reply(selectElement)
      const model = await screen.findByRole('combobox', { name: 'Model' })
      expect(model).toHaveValue('retained')
      expect(within(model).getAllByRole('option').map(option => (option as HTMLOptionElement).value)).toEqual(['', 'plain', 'fast', 'locked', 'retained'])
      expect(within(model).getByRole('option', { name: 'Server default (plain)' })).toHaveValue('')
      expect(within(model).getByRole('option', { name: /Locked/ })).toBeDisabled()
      fireEvent.change(model, { target: { value: 'fast' } })
      fireEvent.click(screen.getByRole('button', { name: 'Attach files' }))
      expect(await screen.findByRole('status', { name: 'Uploading chart.csv' })).toBeInTheDocument()
      expect(upload).toHaveBeenCalledWith('chat-1', [ref.path])
      expect(screen.getByRole('button', { name: 'Ask' })).toBeDisabled()
      await act(async () => finish([file]))
      fireEvent.click(screen.getByRole('button', { name: 'Ask' }))
      const input = await screen.findByPlaceholderText('Reply…')
      expect(api.comment).toHaveBeenCalledWith('chat-1', 'report', thread().anchor, {
        ...baseInput, mode: 'ask', body: '', model: 'fast', effort: 'low', file_ids: [file.id]
      })
      const history = document.querySelector('.canvas-comment-exchange')!
      expect(history).toHaveTextContent('chart.csv')
      expect(history).toHaveTextContent(/fast/i)
      expect(history).not.toHaveTextContent(ref.path)
      const modelAfter = screen.getByRole('combobox', { name: 'Model' })
      expect(modelAfter).toHaveValue('retained')
      fireEvent.change(modelAfter, { target: { value: '' } })
      fireEvent.change(input, { target: { value: ' redraw ' } })
      fireEvent.click(screen.getByRole('button', { name: 'Edit' }))
      await screen.findByText('redraw')
      expect(api.reply).toHaveBeenCalledWith('chat-1', 'report', 'cmt_1', { ...baseInput, body: 'redraw', mode: 'edit', model: null, effort: null })
      expect(document.querySelectorAll('.canvas-comment-exchange')[1]).toHaveTextContent('Server default')
      expect(fixture.state.drafts).toEqual({})
    })

    it('follows parent model changes until overridden, and uses the retained endpoint catalog including manual models', async () => {
      const custom: Session = { ...parent, codex_provider: 'custom', codex_provider_catalog: {
        configured: true, available: true, model: 'own', base_url: null,
        models: [{ value: 'own', label: 'Own' }, { value: 'bad', label: 'Bad' }],
        model_capabilities: { bad: { kind: 'chat', compatibility: 'unsupported', reasoning_efforts: [], reasoning_supported: false } }
      } }
      const { api, reply, rerender } = await renderWith({ comment: vi.fn().mockResolvedValue({ thread: thread() }) }, custom)
      reply(selectElement)
      const model = await screen.findByRole('combobox', { name: 'Model' })
      expect(model).not.toHaveTextContent('Fast')
      expect(within(model).getByRole('option', { name: /Bad/ })).toBeDisabled()
      rerender(<CanvasPane session={{ ...custom, model: 'own' }} target={target} onClose={() => {}} />)
      expect(model).toHaveValue('own')
      fireEvent.click(screen.getByRole('button', { name: 'Enter model ID…' }))
      fireEvent.change(screen.getByLabelText('Model ID'), { target: { value: 'vendor/manual' } })
      fireEvent.change(screen.getByPlaceholderText('Ask about this element, or describe a change…'), { target: { value: 'change it' } })
      fireEvent.click(screen.getByRole('button', { name: 'Edit' }))
      await screen.findByPlaceholderText('Reply…')
      expect(api.comment).toHaveBeenCalledWith('chat-1', 'report', thread().anchor, {
        ...baseInput, mode: 'edit', body: 'change it', model: 'vendor/manual', effort: null
      })
    })

    it('keeps follow-up text, model and uploads local through live steps, thread switches, retry and failed admission', async () => {
      const step = { id: 'tool', kind: 'tool', title: 'Read chart', status: 'running' }
      const live = { ...thread(), messages: [{ ...thread().messages[0], reply: { status: 'running', steps: [step] } }] }
      const other = { ...thread(), id: 'cmt_2' }
      const comments = vi.fn().mockResolvedValue({ threads: [live, other] })
      const upload = vi.fn().mockRejectedValueOnce(new Error('offline')).mockResolvedValue([file])
      const { api, reply } = await renderWith({
        comments, reply: vi.fn().mockRejectedValueOnce(new Error('Not accepted')).mockResolvedValue({ thread: live })
      }, parent, { choose: vi.fn().mockResolvedValue([ref]), upload })
      reply(openThread)
      fireEvent.change(await screen.findByPlaceholderText('Reply…'), { target: { value: 'compare' } })
      fireEvent.change(screen.getByLabelText('Model'), { target: { value: 'fast' } })
      fireEvent.click(screen.getByRole('button', { name: 'Attach files' }))
      expect(await screen.findByRole('alert')).toHaveTextContent(/attach/i)
      expect(screen.getByRole('button', { name: 'Edit' })).toBeDisabled()
      fireEvent.click(screen.getByRole('button', { name: /Retry/ }))
      await waitFor(() => expect(screen.getByRole('button', { name: 'Edit' })).toBeEnabled())
      const steps = screen.getByText('Steps (1)').closest('details')!
      fireEvent.click(steps.querySelector('summary')!)
      comments.mockResolvedValue({ threads: [{ ...live, messages: [{ ...live.messages[0], reply: {
        status: 'running', steps: [step, { ...step, id: 'next', title: 'Compare rows' }]
      } }] }, other] })
      window.dispatchEvent(new CustomEvent('agentsdock:canvases-changed', { detail: { sessionId: 'chat-1', commentsOnly: true } }))
      await screen.findByText('Steps (2)')
      expect(steps.open).toBe(true)
      fireEvent.click(screen.getAllByTitle('Show the element')[1])
      expect(screen.getByPlaceholderText('Reply…')).toHaveValue('')
      expect(screen.getByLabelText('Model')).toHaveValue('retained')
      expect(screen.queryByText(ref.name)).toBeNull()
      fireEvent.click(screen.getAllByTitle('Show the element')[0])
      fireEvent.click(screen.getByRole('button', { name: 'Edit' }))
      expect(await screen.findByRole('alert')).toHaveTextContent('Not accepted')
      expect(screen.getByPlaceholderText('Reply…')).toHaveValue('compare')
      expect(screen.getByLabelText('Model')).toHaveValue('fast')
      expect(screen.getByRole('button', { name: 'Remove chart.csv' })).toBeEnabled()
      expect(api.reply).toHaveBeenCalledWith('chat-1', 'report', 'cmt_1', {
        ...baseInput, mode: 'edit', body: 'compare', model: 'fast', effort: 'low', file_ids: [file.id]
      })
      fireEvent.change(screen.getByPlaceholderText('Reply…'), { target: { value: ' ' } })
      fireEvent.change(screen.getByLabelText('Model'), { target: { value: 'retained' } })
      fireEvent.click(screen.getByRole('button', { name: 'Ask' }))
      await waitFor(() => expect(screen.queryByRole('button', { name: 'Remove chart.csv' })).toBeNull())
      expect(api.reply).toHaveBeenLastCalledWith('chat-1', 'report', 'cmt_1', { ...baseInput, mode: 'ask', body: '', file_ids: [file.id] })
      expect(upload).toHaveBeenCalledTimes(2)
    })

    it('keeps a late rejection with the original element, and blocks a choice removed by a catalog update', async () => {
      let reject!: (error: Error) => void
      const comment = vi.fn(() => new Promise((_, fail) => { reject = fail }))
      const { reply, rerender } = await renderWith({ comment }, parent)
      reply(selectElement)
      fireEvent.change(await screen.findByLabelText('Model'), { target: { value: 'fast' } })
      fireEvent.change(screen.getByRole('textbox'), { target: { value: 'first' } })
      fireEvent.click(screen.getByRole('button', { name: 'Edit' }))
      expect(screen.getByRole('button', { name: 'Ask' })).toBeDisabled()
      act(() => reply({ ...selectElement, elements: [{ ...element, id: 'other' }] }))
      expect(screen.getByRole('textbox')).toHaveValue('')
      fireEvent.change(screen.getByRole('textbox'), { target: { value: 'second' } })
      await act(async () => reject(new Error('Rejected first')))
      expect(screen.queryByRole('alert')).toBeNull()
      expect(screen.getByRole('textbox')).toHaveValue('second')
      act(() => reply(selectElement))
      expect(screen.getByRole('alert')).toHaveTextContent('Rejected first')
      expect(screen.getByRole('textbox')).toHaveValue('first')
      expect(screen.getByRole('button', { name: 'Edit' })).toBeEnabled()
      fixture.state.runtimeCatalog = { backends: { codex: { models: [], efforts: [] } } }
      rerender(<CanvasPane session={parent} target={target} onClose={() => {}} />)
      expect(screen.getByLabelText('Model')).toHaveValue('fast')
      expect(screen.getByRole('button', { name: 'Edit' })).toBeDisabled()
      fireEvent.change(screen.getByLabelText('Model'), { target: { value: 'retained' } })
      expect(screen.getByRole('button', { name: 'Ask' })).toBeEnabled()
    })

    it('enforces the attachment limit and ignores a removed upload even after reselecting the same file', async () => {
      let finish!: (files: unknown) => void
      const upload = vi.fn().mockImplementationOnce(() => new Promise(resolve => { finish = resolve })).mockResolvedValue([file])
      const choose = vi.fn().mockResolvedValueOnce(Array.from({ length: 21 }, (_, i) => ({ name: `${i}`, path: `/picked/${i}` }))).mockResolvedValue([ref])
      const { api, reply } = await renderWith({ comment: vi.fn().mockResolvedValue({ thread: thread() }) }, parent, { choose, upload })
      reply(selectElement)
      const attach = await screen.findByRole('button', { name: 'Attach files' })
      fireEvent.click(attach)
      expect(await screen.findByRole('alert')).toHaveTextContent('20')
      expect(upload).not.toHaveBeenCalled()
      fireEvent.click(attach)
      fireEvent.click(await screen.findByRole('button', { name: 'Remove chart.csv' }))
      fireEvent.click(attach)
      await waitFor(() => expect(screen.getByRole('button', { name: 'Ask' })).toBeEnabled())
      await act(async () => finish([{ ...file, id: 'removed' }]))
      fireEvent.click(screen.getByRole('button', { name: 'Ask' }))
      await screen.findByPlaceholderText('Reply…')
      expect(api.comment).toHaveBeenCalledWith('chat-1', 'report', thread().anchor, { ...baseInput, body: '', mode: 'ask', file_ids: [file.id] })
    })

    it('uploads each chosen path once, and only sends files belonging to this session', async () => {
      const other = { path: '/picked/notes.txt', name: 'notes.txt' }
      const choose = vi.fn().mockResolvedValueOnce([ref]).mockResolvedValueOnce([ref, other])
      const upload = vi.fn().mockResolvedValueOnce([file]).mockResolvedValueOnce([{ ...file, id: 'foreign', session_id: 'other' }])
      const { api, reply } = await renderWith({ comment: vi.fn().mockResolvedValue({ thread: thread() }) }, parent, { choose, upload })
      reply(selectElement)
      const attach = await screen.findByRole('button', { name: 'Attach files' })
      fireEvent.click(attach)
      await waitFor(() => expect(screen.getByRole('button', { name: 'Edit' })).toBeEnabled())
      fireEvent.click(attach)
      await screen.findByRole('alert')
      expect(upload).toHaveBeenLastCalledWith('chat-1', [other.path])
      expect(screen.getByRole('button', { name: 'Edit' })).toBeDisabled()
      fireEvent.click(screen.getByRole('button', { name: 'Remove notes.txt' }))
      fireEvent.click(screen.getByRole('button', { name: 'Edit' }))
      await screen.findByPlaceholderText('Reply…')
      expect(api.comment).toHaveBeenCalledWith('chat-1', 'report', thread().anchor, { ...baseInput, body: '', mode: 'edit', file_ids: [file.id] })
    })

    it('does not route a late picker or upload into another profile with the same thread and session IDs', async () => {
      let picked!: (refs: unknown) => void
      let uploaded!: (files: unknown) => void
      const choose = vi.fn().mockResolvedValueOnce([ref]).mockImplementationOnce(() => new Promise(resolve => { picked = resolve }))
      const upload = vi.fn(() => new Promise(resolve => { uploaded = resolve }))
      const { reply, rerender } = await renderWith({ comments: vi.fn().mockResolvedValue({ threads: [thread()] }) }, parent, { choose, upload })
      reply(openThread)
      fireEvent.click(await screen.findByRole('button', { name: 'Attach files' }))
      await screen.findByRole('status', { name: 'Uploading chart.csv' })
      reply(selectElement)
      const footer = (await screen.findByPlaceholderText('Ask about this element, or describe a change…')).closest('footer')!
      fireEvent.change(within(footer).getByLabelText('Model'), { target: { value: 'fast' } })
      fireEvent.click(within(footer).getByRole('button', { name: 'Attach files' }))
      fixture.state.profileGeneration++
      rerender(<CanvasPane session={parent} target={target} onClose={() => {}} />)
      await act(async () => { picked([ref]); uploaded([file]) })
      expect(upload).toHaveBeenCalledTimes(1)
      expect(screen.queryByPlaceholderText('Ask about this element, or describe a change…')).toBeNull()
      fireEvent.click(await screen.findByTitle('Show the element'))
      expect(screen.queryByText(ref.name)).toBeNull()
      expect(screen.getByRole('button', { name: 'Ask' })).toBeDisabled()
    })

    it('uses Cursor defaults, localizes controls, and never sends options after a server downgrade', async () => {
      const cursor: Session = { ...parent, backend: 'cursor', model: null }
      const { api, reply, rerender } = await renderWith({ comment: vi.fn().mockResolvedValue({ thread: thread() }) }, cursor)
      reply(selectElement)
      const model = await screen.findByLabelText('Model')
      expect(model).toHaveValue('')
      expect(model).toHaveTextContent('Default (Astra)')
      fireEvent.change(model, { target: { value: 'gpt-6.3-astra-max' } })
      fireEvent.change(screen.getByPlaceholderText('Ask about this element, or describe a change…'), { target: { value: 'why?' } })
      try {
        act(() => setLocale('zh-CN'))
        expect(screen.getByLabelText('模型')).toHaveValue('gpt-6.3-astra-max')
        expect(screen.getByRole('button', { name: '添加附件' })).toBeInTheDocument()
      } finally { act(() => setLocale('en')) }
      fixture.state.health = { capabilities: { canvas_v1: { comments: true } } }
      rerender(<CanvasPane session={cursor} target={target} onClose={() => {}} />)
      expect(screen.getByText(/Update AgentsServer/)).toBeInTheDocument()
      expect(screen.getByRole('button', { name: 'Ask' })).toBeDisabled()
      expect(api.comment).not.toHaveBeenCalled()
      fireEvent.click(screen.getByRole('button', { name: 'Remove model override and attachments' }))
      fireEvent.click(screen.getByRole('button', { name: 'Ask' }))
      await screen.findByPlaceholderText('Reply…')
      expect(api.comment).toHaveBeenCalledWith('chat-1', 'report', thread().anchor, { ...baseInput, mode: 'ask', body: 'why?' })
    })
  })

  it('opens the thread a pin was clicked for and focuses its element from the list', async () => {
    const { post, reply } = await renderWith({ comments: vi.fn().mockResolvedValue({ threads: [thread()] }) })
    reply({ kind: 'comment-open', id: 'cmt_1' })
    fireEvent.click(await screen.findByTitle('Show the element'))
    expect(post).toHaveBeenLastCalledWith({ source: 'agentsdock-canvas-host', call: 'focus-comment', args: ['cmt_1'] }, '*')
  })

  it('shows the heading as text in the selection, pin and thread without changing the h2 anchor', async () => {
    const anchor = { canvas_id: null, tag: 'h2', text: 'Measurements', html: '<h2>Measurements</h2>' }
    const { api, post, reply } = await renderWith({ comment: vi.fn().mockResolvedValue({ thread: { ...thread(), anchor } }) })
    reply({ kind: 'selection', elements: [{ ...anchor, id: null }], complete: true })
    const input = await screen.findByPlaceholderText('Ask about this element, or describe a change…')
    expect(input.closest('.canvas-pane-feedback')).not.toHaveTextContent('<h2>')
    expect(screen.getByText('Measurements')).toBeInTheDocument()
    fireEvent.change(input, { target: { value: 'Change this heading' } })
    fireEvent.click(screen.getByRole('button', { name: 'Edit' }))
    const header = await screen.findByTitle('Show the element')
    expect(header).toHaveTextContent('Measurements')
    expect(header).not.toHaveTextContent('<h2>')
    expect(api.comment).toHaveBeenCalledWith('chat-1', 'report', anchor, expect.objectContaining({ mode: 'edit', side_chat: true }))
    expect(post).toHaveBeenLastCalledWith(expect.objectContaining({ call: 'set-comments', args: [
      [expect.objectContaining({ label: 'Measurements', tag: 'h2', text: 'Measurements' })], 'cmt_1'] }), '*')
  })

  it('shows the latest action, expands earlier steps and tool output, and retains them with the answer', async () => {
    const step = { id: 'tool-1', kind: 'tool', title: 'Read /folder/with spaces/report/sample.txt', status: 'running' }
    const earlier = { id: 'text-1', kind: 'message', title: 'Checking the report', status: 'completed' }
    const current = (status: string, steps: object[]) => ({ ...thread(), messages: [
      { ...thread().messages[0], turn: null, reply: { status, steps, text: status === 'done' ? 'Sample **verified**.' : undefined } }
    ] })
    const other = { ...current('running', [{ ...step, title: 'Unrelated tool' }]), id: 'cmt_other' }
    const comments = vi.fn().mockResolvedValue({ threads: [current('running', [earlier, step]), other] })
    const { api, reply } = await renderWith({ comments })
    reply({ kind: 'comment-open', id: 'cmt_1' })
    const summary = await screen.findByText('Steps (2)')
    const steps = summary.closest('details')!
    expect(steps.open).toBe(false)
    expect(steps.querySelector('summary')).toHaveTextContent('Read sample.txt')
    expect(screen.queryByText('Unrelated tool')).toBeNull()
    fireEvent.click(summary)
    expect(steps.open).toBe(true)
    expect(steps.querySelector('ol')).toHaveTextContent('Checking the report')
    expect(steps.querySelector('ol')).toHaveTextContent(step.title)
    const input = screen.getByPlaceholderText('Reply…')
    fireEvent.change(input, { target: { value: 'my draft' } })
    const changed = () => window.dispatchEvent(new CustomEvent('agentsdock:canvases-changed', { detail: { sessionId: 'chat-1', commentsOnly: true } }))
    const finished = { ...step, status: 'completed', output: 'Output from the tool' }
    const next = { ...step, id: 'tool-2', title: 'Check result' }
    comments.mockResolvedValue({ threads: [current('running', [earlier, finished, next]), other] })
    changed()
    await waitFor(() => expect(steps.querySelector('summary')).toHaveTextContent('Check result'))
    expect(steps.open).toBe(true)
    expect(steps.querySelectorAll('li')).toHaveLength(3)
    const output = steps.querySelector<HTMLDetailsElement>('li details')!
    expect(output.open).toBe(false)
    fireEvent.click(output.querySelector('summary')!)
    expect(output).toHaveTextContent('Output from the tool')
    expect(input).toHaveValue('my draft')
    expect(api.list).toHaveBeenCalledTimes(1)
    fireEvent.click(steps.querySelector('summary')!)
    comments.mockResolvedValue({ threads: [current('done', [earlier, finished, { ...next, status: 'completed' }]), other] })
    changed()
    expect(await screen.findByText('verified')).toBeInTheDocument()
    expect(steps.open).toBe(false)
    expect(steps.querySelector('summary')).toHaveTextContent('Steps (3)')
    expect(steps.querySelector('summary')).not.toHaveTextContent('Check result')
    fireEvent.click(steps.querySelector('summary')!)
    expect(steps.querySelector('ol')).toHaveTextContent('Output from the tool')
    expect(steps.querySelector('.spin')).toBeNull()
  })

  it('keeps the newer pushed answer when an earlier create acknowledgement arrives last', async () => {
    let acknowledge!: (value: unknown) => void
    const created = new Promise(resolve => { acknowledge = resolve })
    const { api, reply } = await renderWith({ comment: vi.fn(() => created) })
    reply({ kind: 'selection', elements: [element], complete: true })
    fireEvent.change(await screen.findByPlaceholderText('Ask about this element, or describe a change…'), { target: { value: 'why so high?' } })
    fireEvent.click(screen.getByRole('button', { name: 'Ask' }))
    const done = { ...thread(), messages: [{ ...thread().messages[0], reply: { status: 'done', text: 'Fast answer' } }] }
    api.comments.mockResolvedValue({ threads: [done] })
    window.dispatchEvent(new CustomEvent('agentsdock:canvases-changed', { detail: { sessionId: 'chat-1', commentsOnly: true } }))
    await waitFor(() => expect(document.querySelector('.canvas-pane-comment-count')).toHaveTextContent('1'))
    acknowledge({ thread: thread() })
    expect(await screen.findByText('Fast answer')).toBeInTheDocument()
    expect(screen.getAllByRole('article')).toHaveLength(1)
    expect(screen.queryByText('Waiting for the agent…')).toBeNull()
  })

  it('checks an Edit that finished before the first read returned', async () => {
    let sendOld!: (snapshot: unknown) => void
    const edit = { ...thread().messages[0], mode: 'edit', turn: null, created_at: new Date(Date.now() - 5000).toISOString() }
    const done = { ...thread(), messages: [{ ...edit, reply: { status: 'done', text: 'Changed' } }] }
    const comments = vi.fn().mockImplementationOnce(() => new Promise(resolve => { sendOld = resolve })).mockResolvedValue({ threads: [done] })
    const { api, reply } = await renderWith({ comments, comment: vi.fn().mockResolvedValue({
      thread: { ...thread(), messages: [{ ...edit, reply: { status: 'running' } }] }
    }) })
    reply({ kind: 'selection', elements: [element], complete: true })
    fireEvent.change(await screen.findByPlaceholderText('Ask about this element, or describe a change…'), { target: { value: 'Edit' } })
    fireEvent.click(screen.getByRole('button', { name: 'Edit' }))
    expect((await screen.findByText(/^Working for \d+s$/)).querySelector('.spin')).toBeInTheDocument()
    api.list.mockResolvedValue({ canvases: [{ name: 'report', revision: 2 }] })
    await act(async () => sendOld({ threads: [] }))
    expect(await screen.findByText('Changed')).toBeInTheDocument()
    await waitFor(() => expect(api.get).toHaveBeenCalledTimes(2))
  })

  it('drops late comment activity after reconnecting to another profile with the same chat and Canvas names', async () => {
    let sendOld!: (snapshot: unknown) => void
    const comments = vi.fn().mockResolvedValueOnce({ threads: [thread()] })
      .mockImplementationOnce(() => new Promise(resolve => { sendOld = resolve })).mockResolvedValue({ threads: [] })
    const { reply, rerender } = await renderWith({ comments })
    reply({ kind: 'comment-open', id: 'cmt_1' })
    await screen.findByTitle('Show the element')
    window.dispatchEvent(new CustomEvent('agentsdock:canvases-changed', { detail: { sessionId: 'chat-1', commentsOnly: true } }))
    await waitFor(() => expect(comments).toHaveBeenCalledTimes(2))
    fixture.state.profileGeneration++
    rerender(<CanvasPane session={session} target={target} onClose={() => {}} />)
    await waitFor(() => expect(comments).toHaveBeenCalledTimes(3))
    await act(async () => sendOld({ threads: [thread()] }))
    expect(screen.queryByTitle('Show the element')).toBeNull()
  })

  it('coalesces comment notices and checks the revision when an Edit ends, even on interruption', async () => {
    const job = (status: string) => ({ ...thread(), messages: [{
      ...thread().messages[0], mode: 'edit', turn: null,
      reply: { status, steps: [{ id: 'tool', kind: 'file_change', title: 'report.canvas.tsx', status: 'running' }] }
    }] })
    const comments = vi.fn().mockResolvedValue({ threads: [job('running')] })
    const { api, reply } = await renderWith({ comments })
    reply({ kind: 'comment-open', id: 'cmt_1' })
    await screen.findByText('Steps (1)')
    comments.mockResolvedValue({ threads: [job('stopped')] })
    api.list.mockResolvedValue({ canvases: [{ name: 'report', revision: 2 }] })
    for (let i = 0; i < 5; i++) {
      window.dispatchEvent(new CustomEvent('agentsdock:canvases-changed', { detail: { sessionId: 'chat-1', commentsOnly: true } }))
    }
    expect(await screen.findByText('Stopped')).toBeInTheDocument()
    expect(comments).toHaveBeenCalledTimes(2)
    await waitFor(() => expect(api.get).toHaveBeenCalledTimes(2))
    const steps = screen.getByText('Steps (1)').closest('details')!
    expect(steps.querySelector('.spin')).toBeNull()
    fireEvent.click(steps.querySelector('summary')!)
    expect(steps).toHaveTextContent('report.canvas.tsx')
  })

  it('reveals a follow-up at the bottom of a long thread once, not on every tool update', async () => {
    const prior = { ...thread().messages[0], reply: { status: 'done', text: 'First answer. '.repeat(80) } }
    const latest = { ...prior, id: 'msg_2', body: 'What next?', created_at: new Date().toISOString(), reply: { status: 'running' } }
    const comments = vi.fn().mockResolvedValue({ threads: [{ ...thread(), messages: [prior] }] })
    const { reply } = await renderWith({ comments, reply: vi.fn().mockResolvedValue({ thread: { ...thread(), messages: [prior, latest] } }) })
    reply({ kind: 'comment-open', id: 'cmt_1' })
    const input = await screen.findByPlaceholderText('Reply…')
    const reveal = vi.fn()
    Object.defineProperty(input.closest('.canvas-comment-reply-box')!, 'scrollIntoView', { value: reveal })
    fireEvent.change(input, { target: { value: latest.body } })
    fireEvent.click(screen.getByRole('button', { name: 'Ask' }))
    await screen.findByText(latest.body)
    expect(reveal).toHaveBeenCalledTimes(1)
    const steps = [{ id: 'tool', kind: 'tool', title: 'Read data', status: 'running' }]
    comments.mockResolvedValue({ threads: [{ ...thread(), messages: [prior, { ...latest, reply: { status: 'running', steps } }] }] })
    window.dispatchEvent(new CustomEvent('agentsdock:canvases-changed', { detail: { sessionId: 'chat-1', commentsOnly: true } }))
    await screen.findByText('Steps (1)')
    expect(reveal).toHaveBeenCalledTimes(1)
  })

  it('shows the messages of the active thread only: another thread is its header line, which says that a reply is pending', async () => {
    const answered: CanvasCommentThread = { ...thread(), id: 'cmt_2', messages: [{ ...thread().messages[0], id: 'msg_2', body: 'and at step 2000?', reply: { status: 'done', text: 'lower' } }] }
    await renderWith({ comments: vi.fn().mockResolvedValue({ threads: [thread(), answered] }) })
    fireEvent.click(screen.getByRole('button', { name: 'Comments' }))
    const [pending, done] = await screen.findAllByRole('article')
    expect(pending.querySelector('header')).toHaveTextContent('Waiting for the agent…')
    expect(done).not.toHaveTextContent('Waiting for the agent…')
    for (const text of ['why so high?', 'and at step 2000?', 'lower']) expect(screen.queryByText(text)).toBeNull()
    expect(screen.queryByPlaceholderText('Reply…')).toBeNull()
    const activate = done.querySelector('button')!
    expect(activate).toHaveAttribute('aria-expanded', 'false')

    // jsdom has no scrollIntoView; Chromium provides it.
    const scrollIntoView = vi.fn()
    Object.defineProperty(HTMLElement.prototype, 'scrollIntoView', { configurable: true, value: scrollIntoView })
    try {
      fireEvent.click(activate)
      // The list shows the activated thread from its header, also when the thread is taller than the list.
      expect(scrollIntoView.mock.contexts).toContain(done.querySelector('header'))
    } finally {
      Reflect.deleteProperty(HTMLElement.prototype, 'scrollIntoView')
    }
    expect(activate).toHaveAttribute('aria-expanded', 'true')
    expect(screen.getByText('and at step 2000?')).toBeInTheDocument()
    expect(await screen.findByText('lower')).toBeInTheDocument()
    expect(screen.queryByText('why so high?')).toBeNull()
  })

  it('says in the header of a thread that is not active how its latest reply ended, unless that is an answer', async () => {
    const ended = (status: 'done' | 'failed' | 'stopped' | 'cancelled'): CanvasCommentThread => ({ ...thread(), id: `cmt_${status}`, messages: [
      { ...thread().messages[0], id: `first_${status}`, reply: { status: 'failed', text: 'an earlier failure' } },
      { ...thread().messages[0], id: `latest_${status}`, reply: { status, text: 'the details' } }
    ] })
    await renderWith({ comments: vi.fn().mockResolvedValue({ threads: [ended('done'), ended('failed'), ended('stopped'), ended('cancelled')] }) })
    fireEvent.click(screen.getByRole('button', { name: 'Comments' }))
    const headers = (await screen.findAllByRole('article')).map(article => article.querySelector('header')!)
    expect(headers.map(header => header.querySelector('.canvas-comment-status')?.textContent))
      .toEqual([undefined, 'The reply failed', 'Stopped', 'Removed from the queue'])
    expect(screen.queryByText('the details')).toBeNull()
  })

  it('collapses the active thread from its header, leaving it unresolved with its reply draft', async () => {
    const { api, post, reply } = await renderWith({
      comments: vi.fn().mockResolvedValue({ threads: [thread()] }), setCommentStatus: vi.fn(), deleteComment: vi.fn()
    })
    reply({ kind: 'comment-open', id: 'cmt_1' })
    fireEvent.change(await screen.findByPlaceholderText('Reply…'), { target: { value: 'half a reply' } })
    expect(screen.getByText('why so high?')).toBeInTheDocument()
    const collapse = screen.getByRole('button', { name: 'Collapse thread' })
    const header = collapse.parentElement!
    expect(Array.from(header.querySelectorAll('button'), button => button.title)).toEqual(['Show the element', 'Resolve', 'Delete thread', 'Collapse thread'])
    // Active, the thread says under the question that its reply is pending.
    expect(header).not.toHaveTextContent('Waiting for the agent…')

    fireEvent.click(collapse)
    expect(screen.queryByPlaceholderText('Reply…')).toBeNull()
    expect(screen.queryByText('why so high?')).toBeNull()
    expect(header).toHaveTextContent('Waiting for the agent…')
    expect(screen.queryByRole('button', { name: 'Collapse thread' })).toBeNull()
    expect(screen.getByTitle('Show the element')).toHaveAttribute('aria-expanded', 'false')
    await waitFor(() => expect(post).toHaveBeenLastCalledWith({ source: 'agentsdock-canvas-host', call: 'set-comments', args: [
      [{ id: 'cmt_1', number: 1, canvasId: 'summary', tag: 'td', text: 'loss 2.41', label: 'summary · loss 2.41' }], null] }, '*'))
    expect(api.setCommentStatus).not.toHaveBeenCalled()
    expect(api.deleteComment).not.toHaveBeenCalled()

    fireEvent.click(screen.getByTitle('Show the element'))
    expect(screen.getByPlaceholderText('Reply…')).toHaveValue('half a reply')
  })

  it('refreshes threads after a turn and reloads the canvas only when its revision changed', async () => {
    const { api } = await renderWith({})
    const turnEvent = () => window.dispatchEvent(new CustomEvent('agentsdock:canvases-changed', { detail: { sessionId: 'chat-1' } }))
    await waitFor(() => expect(api.comments).toHaveBeenCalledTimes(1))
    turnEvent()
    await waitFor(() => expect(api.comments).toHaveBeenCalledTimes(2))
    await waitFor(() => expect(api.list).toHaveBeenCalledTimes(2))
    expect(api.get).toHaveBeenCalledTimes(1)

    api.list.mockResolvedValue({ canvases: [{ name: 'report', path: compiled.path, revision: 2 }] })
    turnEvent()
    await waitFor(() => expect(api.get).toHaveBeenCalledTimes(2))
  })

  it('saves edited source against the revision it started from and overwrites a concurrent edit only when confirmed', async () => {
    const putSource = vi.fn()
      .mockRejectedValueOnce(new Error('The canvas changed since it was opened (now revision 5).'))
      .mockResolvedValueOnce({ ...compiled, source: 'mine', revision: 6 })
    const { api } = await renderWith({ putSource })
    const confirm = vi.spyOn(window, 'confirm').mockReturnValue(true)
    fireEvent.click(screen.getByRole('button', { name: 'Source' }))
    fireEvent.change(await screen.findByLabelText('Canvas source'), { target: { value: 'mine' } })
    expect(screen.getByText('Unsaved changes')).toBeInTheDocument()
    api.get.mockResolvedValue({ ...compiled, revision: 5 })

    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(putSource).toHaveBeenCalledTimes(2))
    expect(putSource.mock.calls[0]).toEqual(['chat-1', 'report', 'mine', 1])
    expect(confirm).toHaveBeenCalledWith('The Canvas changed after you started editing (usually the agent). Replace it with your version?')
    expect(putSource.mock.calls[1]).toEqual(['chat-1', 'report', 'mine', 5])
    expect(await screen.findByText('Saved')).toBeInTheDocument()
  })

  it('drops the notice of a failed check once a source save brought the current record', async () => {
    const putSource = vi.fn().mockResolvedValue({ ...compiled, source: 'mine', revision: 3 })
    const { api } = await renderWith({ putSource })
    api.list.mockResolvedValue({ canvases: [{ name: 'report', path: compiled.path, revision: 2 }] })
    api.get.mockRejectedValue(new Error('fetch failed'))
    window.dispatchEvent(new CustomEvent('agentsdock:canvases-changed', { detail: { sessionId: 'chat-1' } }))
    expect(await screen.findByRole('alert')).toHaveTextContent('fetch failed')

    fireEvent.click(screen.getByRole('button', { name: 'Source' }))
    fireEvent.change(await screen.findByLabelText('Canvas source'), { target: { value: 'mine' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))

    expect(await screen.findByText('Saved')).toBeInTheDocument()
    expect(screen.queryByRole('alert')).toBeNull()
  })

  it('reads the source when the source view opens, and checks again when the source is of a newer revision', async () => {
    const { source: _source, ...withoutSource } = compiled
    const source = vi.fn().mockResolvedValue({ source: 'edited since', revision: 2 })
    const { api } = await renderWith({ get: vi.fn().mockResolvedValue(withoutSource), source })
    expect(source).not.toHaveBeenCalled()
    // The source belongs to revision 2: the pane checks again and shows the source with that record.
    api.get.mockResolvedValue({ ...withoutSource, revision: 2, javascript: 'var a = 2' })

    fireEvent.click(screen.getByRole('button', { name: 'Source' }))

    expect(screen.getByText('Loading Canvas source…')).toBeInTheDocument()
    expect(await screen.findByLabelText('Canvas source')).toHaveValue('edited since')
    expect(source.mock.calls).toEqual([['chat-1', 'report'], ['chat-1', 'report']])
    expect(api.get).toHaveBeenCalledTimes(2)
  })

  it('waits for a running check before it reads the source, and reads it for the record the check brings', async () => {
    const { source: _source, ...withoutSource } = compiled
    const source = vi.fn().mockResolvedValue({ source: 'edited since', revision: 2 })
    const { api } = await renderWith({ get: vi.fn().mockResolvedValue(withoutSource), source })
    let answer = (_value: unknown) => {}
    api.list.mockResolvedValue({ canvases: [{ name: 'report', path: compiled.path, revision: 2 }] })
    api.get.mockImplementation(() => new Promise(resolve => { answer = resolve }))
    window.dispatchEvent(new CustomEvent('agentsdock:canvases-changed', { detail: { sessionId: 'chat-1' } }))
    await waitFor(() => expect(api.get).toHaveBeenCalledTimes(2))

    fireEvent.click(screen.getByRole('button', { name: 'Source' }))
    await new Promise(resolve => setTimeout(resolve, 0))
    expect(source).not.toHaveBeenCalled()

    answer({ ...withoutSource, revision: 2, javascript: 'var a = 2' })
    expect(await screen.findByLabelText('Canvas source')).toHaveValue('edited since')
    expect(source).toHaveBeenCalledTimes(1)
  })

  it('shows why the source could not be read where the source would be, and reads it again at Reload', async () => {
    const { source: _source, ...withoutSource } = compiled
    const source = vi.fn().mockRejectedValueOnce(new Error('fetch failed')).mockResolvedValue({ source: 'old', revision: 1 })
    await renderWith({ get: vi.fn().mockResolvedValue(withoutSource), source })

    fireEvent.click(screen.getByRole('button', { name: 'Source' }))

    expect(await screen.findByText('fetch failed')).toBeInTheDocument()
    expect(screen.queryByLabelText('Canvas source')).toBeNull()

    fireEvent.click(screen.getByTitle('Reload'))

    expect(await screen.findByLabelText('Canvas source')).toHaveValue('old')
  })

  it('keeps the editor and its draft when a check brings a record whose source is still to be read', async () => {
    const { source: _source, ...withoutSource } = compiled
    let answer = (_value: unknown) => {}
    const source = vi.fn(() => new Promise(resolve => { answer = resolve }))
    const { api } = await renderWith({ source })
    fireEvent.click(screen.getByRole('button', { name: 'Source' }))
    fireEvent.change(await screen.findByLabelText('Canvas source'), { target: { value: 'mine' } })
    api.list.mockResolvedValue({ canvases: [{ name: 'report', path: compiled.path, revision: 2 }] })
    api.get.mockResolvedValue({ ...withoutSource, revision: 2, javascript: 'var a = 2' })

    window.dispatchEvent(new CustomEvent('agentsdock:canvases-changed', { detail: { sessionId: 'chat-1' } }))

    // The record of revision 2 is on screen, without its source: the editor stays, with the typing.
    expect(await screen.findByText('The Canvas changed after you started editing')).toBeInTheDocument()
    await waitFor(() => expect(source).toHaveBeenCalledTimes(1))
    expect(screen.getByLabelText('Canvas source')).toHaveValue('mine')
    expect(screen.queryByText('Loading Canvas source…')).toBeNull()

    answer({ source: 'theirs', revision: 2 })
    await new Promise(resolve => setTimeout(resolve, 0))
    expect(screen.getByLabelText('Canvas source')).toHaveValue('mine')
  })

  it('asks the agent to fix a canvas that does not compile', async () => {
    const send = vi.fn().mockResolvedValue(true)
    fixture.state.sendPromptForSession = send
    vi.stubGlobal('agentsDock', { canvas: {
      list: vi.fn().mockResolvedValue({ canvases: [] }),
      get: vi.fn().mockResolvedValue({ ...compiled, javascript: '', diagnostics: 'report.tsx(3,1): error TS1005' }),
      cached: vi.fn().mockResolvedValue(null),
      putState: vi.fn(),
      comments: vi.fn().mockResolvedValue({ threads: [] })
    } })
    renderCanvas()
    fireEvent.click(await screen.findByRole('button', { name: 'Fix with agent' }))
    expect(send).toHaveBeenCalledWith('chat-1', expect.stringContaining('report.tsx(3,1): error TS1005'), false, { consumeComposer: false })
  })

  it('falls back to a composer draft that keeps a question a question on servers without threads', async () => {
    fixture.state.health = null
    const drafts: Record<string, string> = {}
    fixture.state.setDraftForSession = (sessionId, text) => { drafts[sessionId] = text }
    const { reply } = await renderWith({})
    reply({ kind: 'selection', elements: [element], complete: true })
    fireEvent.change(await screen.findByPlaceholderText('Ask about this element, or describe a change…'), { target: { value: 'why?' } })
    fireEvent.click(screen.getByRole('button', { name: 'Ask' }))
    expect(drafts['chat-1']).toContain('question about the selected elements')
    expect(drafts['chat-1']).toContain('Question (answer it without modifying the canvas): why?')
    expect(drafts['chat-1']).not.toContain('Requested change')
  })
})

describe('CanvasPane cached copy', () => {
  const kept = { name: 'report', path: '/c/report.canvas.tsx', source: 'src', javascript: 'var a = 1', diagnostics: null, runtime_version: 'v1', state: { filter: 'all', range: { from: 1, to: 9 } }, revision: 1 }

  function renderKept(checked: Promise<unknown>) {
    vi.stubGlobal('agentsDock', { canvas: {
      list: vi.fn().mockResolvedValue({ canvases: [{ name: 'report', path: kept.path, revision: 1 }] }),
      get: vi.fn(() => checked),
      cached: vi.fn().mockResolvedValue(kept),
      putState: vi.fn()
    } })
    renderCanvas()
  }

  const pageAddress = async () => (await screen.findByTitle('Canvas report')).getAttribute('src')

  it('shows the copy from the last open before the server answers, and keeps that page when the server has the same canvas', async () => {
    let answer = (_value: unknown) => {}
    renderKept(new Promise(resolve => { answer = resolve }))
    const shown = await pageAddress()
    expect(shown).toMatch(/^agentsdock-canvas:\/\/canvas\/profile\/1\/chat-1\/report\/index\.html/)

    // The server answers with its keys sorted.
    answer({ ...kept, state: { range: { to: 9, from: 1 }, filter: 'all' } })
    await new Promise(resolve => setTimeout(resolve, 0))
    expect(await pageAddress()).toBe(shown)
  })

  it('loads a new page for a newer revision', async () => {
    let answer = (_value: unknown) => {}
    renderKept(new Promise(resolve => { answer = resolve }))
    const shown = await pageAddress()

    answer({ ...kept, revision: 2, javascript: 'var a = 2' })

    await waitFor(async () => expect(await pageAddress()).not.toBe(shown))
  })

  it('keeps the page when the server answers with the choice the page made while the check ran', async () => {
    let answer = (_value: unknown) => {}
    renderKept(new Promise(resolve => { answer = resolve }))
    const shown = await pageAddress()
    const iframe = screen.getByTitle('Canvas report') as HTMLIFrameElement
    Object.defineProperty(iframe, 'contentWindow', { configurable: true, value: { postMessage: vi.fn() } })
    const event = new MessageEvent('message', { data: { source: 'agentsdock-canvas', message: { kind: 'state', key: 'filter', value: 'mine' } } })
    Object.defineProperty(event, 'source', { value: iframe.contentWindow })
    window.dispatchEvent(event)

    // The page saved its choice before the server answered: the same page stays.
    answer({ ...kept, state: { ...kept.state, filter: 'mine' } })
    await new Promise(resolve => setTimeout(resolve, 0))
    expect(await pageAddress()).toBe(shown)
  })

  it('replaces the page once, with the new revision, when a turn changed the canvas', async () => {
    renderKept(Promise.resolve(kept))
    const shown = await pageAddress()
    await waitFor(() => expect(window.agentsDock.canvas.get).toHaveBeenCalledTimes(1))
    let answer = (_value: unknown) => {}
    vi.mocked(window.agentsDock.canvas.list).mockResolvedValue({ canvases: [{ name: 'report', path: kept.path, revision: 2 }] } as never)
    vi.mocked(window.agentsDock.canvas.get).mockImplementation(() => new Promise(resolve => { answer = resolve }) as never)

    window.dispatchEvent(new CustomEvent('agentsdock:canvases-changed', { detail: { sessionId: 'chat-1' } }))
    await waitFor(() => expect(window.agentsDock.canvas.get).toHaveBeenCalledTimes(2))
    // The kept page stays until the new record is here, instead of reloading it as it was.
    expect(await pageAddress()).toBe(shown)

    answer({ ...kept, revision: 2, javascript: 'var a = 2' })
    await waitFor(async () => expect(await pageAddress()).not.toBe(shown))
  })

  it('keeps the canvas on screen, with the reason below it, when a check fails, and checks again at the next turn', async () => {
    let fail = (_reason: Error) => {}
    renderKept(new Promise((_resolve, reject) => { fail = reject }))
    const shown = await pageAddress()
    const checkEnds = () => waitFor(() => expect(screen.getByTitle('Reload').querySelector('.spin')).toBeNull())
    expect(screen.getByTitle('Reload').querySelector('.spin')).not.toBeNull()

    fail(new Error('The operation was aborted due to timeout'))

    const notice = await screen.findByRole('alert')
    expect(notice).toHaveTextContent('Could not check the Canvas for a newer version; the one shown may be out of date')
    expect(notice).toHaveTextContent('The operation was aborted due to timeout')
    expect(await pageAddress()).toBe(shown)
    await checkEnds()

    // The list names the revision on screen: without the failed check this event would not ask for the canvas.
    vi.mocked(window.agentsDock.canvas.get).mockResolvedValue(kept as never)
    window.dispatchEvent(new CustomEvent('agentsdock:canvases-changed', { detail: { sessionId: 'chat-1' } }))

    await waitFor(() => expect(window.agentsDock.canvas.get).toHaveBeenCalledTimes(2))
    await checkEnds()
    expect(screen.queryByRole('alert')).toBeNull()
    expect(await pageAddress()).toBe(shown)
  })

  it('drops the copy of a canvas the server no longer lists', async () => {
    vi.stubGlobal('agentsDock', { canvas: {
      list: vi.fn().mockResolvedValue({ canvases: [] }),
      get: vi.fn().mockRejectedValue(new Error('canvas not found')),
      cached: vi.fn().mockResolvedValue(kept),
      putState: vi.fn()
    } })
    renderCanvas()

    expect(await screen.findByText('canvas not found')).toBeInTheDocument()
    expect(screen.queryByTitle('Canvas report')).toBeNull()
    expect(screen.queryByRole('alert')).toBeNull()
  })

  it('replaces a failed compile with a successful compile of the same revision', async () => {
    renderKept(Promise.resolve({ ...kept, javascript: '', diagnostics: 'Canvas compiler timed out after 180s.' }))
    expect(await screen.findByText('Canvas compiler timed out after 180s.')).toBeInTheDocument()
    vi.mocked(window.agentsDock.canvas.get).mockResolvedValue(kept as never)

    fireEvent.click(screen.getByTitle('Reload'))

    expect(await screen.findByTitle('Canvas report')).toBeInTheDocument()
  })

  it('ignores the answer for a canvas the user has left', async () => {
    let answer = (_value: unknown) => {}
    vi.stubGlobal('agentsDock', { canvas: {
      list: vi.fn().mockResolvedValue({ canvases: [{ name: 'report', path: kept.path, revision: 1 }, { name: 'other', path: '/c/other.canvas.tsx', revision: 1 }] }),
      get: vi.fn((_sessionId: string, name: string) => name === 'report' ? new Promise(resolve => { answer = resolve }) : Promise.resolve({ ...kept, name: 'other' })),
      cached: vi.fn().mockResolvedValue(null),
      putState: vi.fn()
    } })
    const { rerender } = renderCanvas()
    await waitFor(() => expect(window.agentsDock.canvas.get).toHaveBeenCalledWith('chat-1', 'report'))
    rerender(<CanvasPane session={session} target={{ sessionId: 'chat-1', name: 'other' }} onClose={() => {}} />)
    await waitFor(() => expect(screen.getByTitle('Canvas other').getAttribute('src')).toContain('/other/index.html'))

    answer(kept)
    await new Promise(resolve => setTimeout(resolve, 0))

    expect(screen.getByTitle('Canvas other').getAttribute('src')).toContain('/other/index.html')
  })

  it('loads a new page when the server holds a state neither the page started from nor chose', async () => {
    let answer = (_value: unknown) => {}
    renderKept(new Promise(resolve => { answer = resolve }))
    const shown = await pageAddress()

    answer({ ...kept, state: { filter: 'failed runs' } })

    await waitFor(async () => expect(await pageAddress()).not.toBe(shown))
  })
})
