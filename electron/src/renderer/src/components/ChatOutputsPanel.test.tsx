import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { AgentsDockAPI } from '@shared/ipc'
import type { ChatOutputsSummary, ChatSourceItem } from '@shared/chat-outputs'
import type { AgentFile, Event, SessionSnapshot } from '@shared/types'
import { useAppStore } from '../store/app-store'
import { ChatOutputsPanel } from './ChatOutputsPanel'

const outputs = vi.fn()
const openExternal = vi.fn()
const writeClipboard = vi.fn()
const save = vi.fn()
const reveal = vi.fn()

const chart = { id: 'art_1', filename: 'chart.png', content_type: 'image/png', title: 'Sales chart', source_path: '/work/out/chart.png', path: '/srv/files/art_1.png' } as AgentFile
const summary: ChatOutputsSummary = {
  outputs: [
    { kind: 'canvas', label: 'Budget board', path: 'canvases/budget.canvas.tsx' },
    { kind: 'artifact', label: 'Sales chart', eventId: 'art-ev', filename: 'chart.png', contentType: 'image/png', file: chart },
    { kind: 'artifact', label: 'report.pdf', eventId: 'pdf-ev', filename: 'report.pdf', contentType: 'application/pdf', file: { ...chart, id: 'art_2', filename: 'report.pdf', content_type: 'application/pdf', title: undefined } },
    { kind: 'local_preview', url: 'http://localhost:5173/app', host: 'localhost:5173' },
    { kind: 'code_changes', filesChanged: 3, additions: 12, deletions: 4, review: { runId: 'run-2', files: null, additions: 5, deletions: 1, repositoryRoot: '/repo' } }
  ],
  sources: [
    { kind: 'mcp', label: 'Agentsdock Internal Provider 9f3a2c71', count: 2, eventId: 'mcp-ev' },
    { kind: 'web_search', count: 1, eventId: 'search-ev' },
    { kind: 'web_fetch', count: 3, eventId: 'fetch-ev' },
    { kind: 'skill', label: 'review-pr', eventId: 'skill-ev' },
    { kind: 'chat_reference', sessionId: 'planning', label: 'Planning chat', eventId: 'ref-ev' },
    { kind: 'attached_file', label: 'spec.md', eventId: 'file-ev' }
  ]
}

const snapshot = (events: Event[]): SessionSnapshot => ({
  session: { id: 'chat', title: 'Chat', backend: 'codex' },
  events, queuedTurns: [], files: [], hasMoreEvents: false, filesTotal: 0, cachedAt: 0
})

async function renderPanel(onClose = vi.fn(), value: ChatOutputsSummary = summary) {
  outputs.mockResolvedValue(value)
  const view = render(<ChatOutputsPanel sessionId="chat" onClose={onClose} />)
  await screen.findByRole('heading', { name: 'Outputs' })
  return { view, onClose }
}

beforeEach(() => {
  outputs.mockReset()
  openExternal.mockReset()
  writeClipboard.mockReset().mockResolvedValue(undefined)
  save.mockReset().mockResolvedValue('/Users/me/Downloads/chart.png')
  reveal.mockReset().mockResolvedValue(undefined)
  Object.defineProperty(window, 'agentsDock', {
    configurable: true,
    value: { chat: { outputs }, native: { openExternal, writeClipboard }, files: { save, reveal } } as unknown as AgentsDockAPI
  })
  useAppStore.setState({ snapshots: { chat: snapshot([]) }, profiles: [{ id: 'local', name: 'local', serverUrl: 'http://127.0.0.1:7850', hasAccessToken: true, serverSetupComplete: true, connectionState: 'online', cachedUnreadCount: 0 }], activeProfileId: 'local' })
})

afterEach(() => {
  cleanup()
  vi.useRealTimers()
})

describe('ChatOutputsPanel', () => {
  it('renders both sections with the localized secondary labels', async () => {
    await renderPanel()

    expect(outputs).toHaveBeenCalledWith('chat')
    const rows = screen.getAllByRole('button').filter(button => button.classList.contains('chat-outputs-row'))
    expect(rows.map(row => row.textContent)).toEqual([
      'Budget boardCanvas',
      'Sales chartGenerated image',
      'report.pdfPDF file',
      'Local previewlocalhost:5173',
      'Edited 3 files+12 −4',
      'Agentsdock Internal Provider 9f3a2c712 uses',
      'Web searchSearched once',
      'Web pagesOpened 3 pages',
      'review-prSkill',
      'Planning chatReferenced chat',
      'spec.mdAttached to this chat'
    ])
  })

  it('dispatches the right window events and IPC for each output kind', async () => {
    await renderPanel()
    const dispatched: CustomEvent[] = []
    const record = (event: globalThis.Event) => dispatched.push(event as CustomEvent)
    for (const name of ['agentsdock:open-canvas', 'agentsdock:open-agent-file', 'agentsdock:find-event', 'agentsdock:review-diff']) window.addEventListener(name, record)
    const user = userEvent.setup()

    // A row's accessible name is its label followed by the secondary text.
    await user.click(screen.getByRole('button', { name: /^Budget board/ }))
    await user.click(screen.getByRole('button', { name: /^Sales chart/ }))
    await user.click(screen.getByRole('button', { name: /^Local preview/ }))
    await user.click(screen.getByRole('button', { name: /^Edited 3 files/ }))
    await user.click(screen.getByRole('button', { name: /^Planning chat/ }))

    expect(dispatched.map(event => [event.type, event.detail])).toEqual([
      ['agentsdock:open-canvas', { sessionId: 'chat', path: 'canvases/budget.canvas.tsx' }],
      // Generated files open in the editor like the timeline card does; only sources jump to their event.
      ['agentsdock:open-agent-file', { sessionId: 'chat', file: chart }],
      ['agentsdock:review-diff', { sessionId: 'chat', runId: 'run-2', files: null, additions: 5, deletions: 1, repositoryRoot: '/repo' }],
      ['agentsdock:find-event', { sessionId: 'chat', eventId: 'ref-ev' }]
    ])
    expect(openExternal).toHaveBeenCalledExactlyOnceWith('http://localhost:5173/app')
    for (const name of ['agentsdock:open-canvas', 'agentsdock:open-agent-file', 'agentsdock:find-event', 'agentsdock:review-diff']) window.removeEventListener(name, record)
  })

  it('opens a local preview of another server\'s chat in the in-app browser, which reaches that server\'s localhost', async () => {
    const original = useAppStore.getState().openLinkInBrowser
    const openLinkInBrowser = vi.fn().mockResolvedValue(undefined)
    useAppStore.setState({
      profiles: [{ id: 'mac-a', name: 'local', serverUrl: 'http://mac-a.tailnet.ts.net:7850', hasAccessToken: true, serverSetupComplete: true, connectionState: 'online', cachedUnreadCount: 0 }],
      activeProfileId: 'mac-a',
      openLinkInBrowser
    })
    try {
      await renderPanel()
      await userEvent.setup().click(screen.getByRole('button', { name: /^Local preview/ }))
      expect(openLinkInBrowser).toHaveBeenCalledExactlyOnceWith('http://localhost:5173/app', 'chat')
      expect(openExternal).not.toHaveBeenCalled()
    } finally {
      useAppStore.setState({ openLinkInBrowser: original })
    }
  })

  it('right-clicking an output offers copy path, download and show in folder without closing the card', async () => {
    const { onClose } = await renderPanel()
    const user = userEvent.setup()
    const pick = async (row: RegExp, item: string) => {
      fireEvent.contextMenu(screen.getByRole('button', { name: row }))
      await user.click(await screen.findByRole('menuitem', { name: item }))
    }

    fireEvent.contextMenu(screen.getByRole('button', { name: /^Sales chart/ }))
    expect((await screen.findAllByRole('menuitem')).map(item => item.textContent)).toEqual(['Copy path', 'Download', 'Show in Folder'])
    await user.keyboard('{Escape}')
    await pick(/^Sales chart/, 'Copy path')
    await pick(/^Sales chart/, 'Download')
    await pick(/^Sales chart/, 'Show in Folder')
    await pick(/^Budget board/, 'Copy path')

    // The server-side path the agent wrote, not the stored copy; canvases copy their own file path.
    expect(writeClipboard.mock.calls).toEqual([['/work/out/chart.png'], ['canvases/budget.canvas.tsx']])
    expect(save).toHaveBeenCalledExactlyOnceWith('chat', chart)
    expect(reveal).toHaveBeenCalledExactlyOnceWith('chat', chart)
    expect(onClose).not.toHaveBeenCalled()
  })

  it('a pointer-down or Escape that dismisses a row menu leaves the card open', async () => {
    const { onClose } = await renderPanel()
    const user = userEvent.setup()

    fireEvent.contextMenu(screen.getByRole('button', { name: /^Budget board/ }))
    await screen.findByRole('menu')
    await user.keyboard('{Escape}')
    await waitFor(() => expect(screen.queryByRole('menu')).not.toBeInTheDocument())
    fireEvent.contextMenu(screen.getByRole('button', { name: /^Budget board/ }))
    await screen.findByRole('menu')
    fireEvent.pointerDown(document.documentElement)
    await waitFor(() => expect(screen.queryByRole('menu')).not.toBeInTheDocument())
    expect(onClose).not.toHaveBeenCalled()

    fireEvent.pointerDown(document.body)
    expect(onClose).toHaveBeenCalledTimes(1)
  })

  it('collapses sources to six rows behind a view-all toggle', async () => {
    const sources: ChatSourceItem[] = Array.from({ length: 8 }, (_, index) => ({ kind: 'skill', label: `skill-${index}`, eventId: `s${index}` }))
    await renderPanel(vi.fn(), { outputs: [], sources })
    const user = userEvent.setup()

    expect(screen.getAllByRole('button', { name: /^skill-/ })).toHaveLength(6)
    await user.click(screen.getByRole('button', { name: 'View all (8)' }))
    expect(screen.getAllByRole('button', { name: /^skill-/ })).toHaveLength(8)
    await user.click(screen.getByRole('button', { name: 'Show less' }))
    expect(screen.getAllByRole('button', { name: /^skill-/ })).toHaveLength(6)
  })

  it('shows empty states for a chat without outputs or sources', async () => {
    await renderPanel(vi.fn(), { outputs: [], sources: [] })

    expect(screen.getByText('No outputs yet')).toBeInTheDocument()
    expect(screen.getByText('No sources yet')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: /View all/ })).not.toBeInTheDocument()
  })

  it('closes on Escape and on pointer-down outside, but not inside or on the header toggle', async () => {
    const toggle = document.createElement('button')
    toggle.setAttribute('data-chat-outputs-toggle', '')
    document.body.append(toggle)
    const { onClose } = await renderPanel()

    fireEvent.pointerDown(screen.getByRole('heading', { name: 'Sources' }))
    fireEvent.pointerDown(toggle)
    expect(onClose).not.toHaveBeenCalled()
    fireEvent.pointerDown(document.body)
    expect(onClose).toHaveBeenCalledTimes(1)
    fireEvent.keyDown(document, { key: 'Escape' })
    expect(onClose).toHaveBeenCalledTimes(2)
    toggle.remove()
  })

  it('refetches once, about a second after new events land for the session', async () => {
    vi.useFakeTimers()
    outputs.mockResolvedValue(summary)
    render(<ChatOutputsPanel sessionId="chat" onClose={vi.fn()} />)
    await act(async () => { await vi.advanceTimersByTimeAsync(0) })
    expect(outputs).toHaveBeenCalledTimes(1)

    const event = (seq: number): Event => ({ id: `e${seq}`, seq, session_id: 'chat', type: 'assistant_text', ts: 't', text: 'x' })
    act(() => useAppStore.setState({ snapshots: { chat: snapshot([event(1)]) } }))
    await act(async () => { await vi.advanceTimersByTimeAsync(600) })
    act(() => useAppStore.setState({ snapshots: { chat: snapshot([event(1), event(2)]) } }))
    await act(async () => { await vi.advanceTimersByTimeAsync(600) })
    expect(outputs).toHaveBeenCalledTimes(1)
    await act(async () => { await vi.advanceTimersByTimeAsync(400) })
    expect(outputs).toHaveBeenCalledTimes(2)
  })

  it('opens a published .canvas.tsx artifact row in the Canvas pane', async () => {
    const canvasArtifact: AgentFile = {
      id: 'art_canvas',
      session_id: 'chat',
      filename: 'handover.canvas.tsx',
      title: 'Handover Guide',
      content_type: 'application/octet-stream',
      source_path: '/srv/canvases/chat/handover.canvas.tsx'
    }
    await renderPanel(vi.fn(), {
      outputs: [{ kind: 'artifact', label: 'Handover Guide', eventId: 'e-canvas', filename: canvasArtifact.filename, contentType: canvasArtifact.content_type ?? null, file: canvasArtifact }],
      sources: []
    })
    const openCanvas = vi.fn()
    const openEditor = vi.fn()
    window.addEventListener('agentsdock:open-canvas', openCanvas)
    window.addEventListener('agentsdock:open-agent-file', openEditor)

    await userEvent.setup().click(screen.getByRole('button', { name: /^Handover GuideCanvas$/ }))

    expect(openCanvas).toHaveBeenCalledOnce()
    expect((openCanvas.mock.calls[0][0] as CustomEvent).detail).toEqual({
      sessionId: 'chat',
      path: canvasArtifact.source_path
    })
    expect(openEditor).not.toHaveBeenCalled()
    window.removeEventListener('agentsdock:open-canvas', openCanvas)
    window.removeEventListener('agentsdock:open-agent-file', openEditor)
  })
})
