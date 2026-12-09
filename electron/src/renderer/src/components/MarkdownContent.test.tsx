import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import type { ComponentProps } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { AgentsDockAPI } from '@shared/ipc'
import { DEFAULT_SERVER_URL } from '@shared/server-url'
import type { PublicServerProfile, Session } from '@shared/types'
import { useAppStore } from '../store/app-store'
import { MarkdownContent } from './MarkdownContent'
import SafeHtmlMarkdownContent from './SafeHtmlMarkdownContent'

function activateProfile(serverUrl: string): void {
  useAppStore.setState({
    profiles: [{ id: 'profile-a', name: 'Server', serverUrl } as PublicServerProfile],
    activeProfileId: 'profile-a'
  })
}

describe('MarkdownContent', () => {
  const openLinked = vi.fn().mockResolvedValue(undefined)
  const openLocalPath = vi.fn().mockResolvedValue(undefined)
  const openExternal = vi.fn().mockResolvedValue(undefined)
  const writeClipboard = vi.fn().mockResolvedValue(undefined)
  const openInZed = vi.fn().mockResolvedValue(undefined)

  beforeEach(() => {
    openLinked.mockReset().mockResolvedValue(undefined)
    openLocalPath.mockReset().mockResolvedValue(undefined)
    openExternal.mockClear()
    writeClipboard.mockClear()
    openInZed.mockReset().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        files: { open: vi.fn(), openLinked, openLocalPath },
        native: { openExternal, writeClipboard, openInZed }
      } as unknown as AgentsDockAPI
    })
  })

  afterEach(() => {
    cleanup()
    useAppStore.setState({ profiles: [], activeProfileId: null, error: null, sessions: [] })
  })

  it('renders bold whose closing ** sits between CJK punctuation and a letter', () => {
    const { container } = render(<MarkdownContent text="**04:12，训练配置：**Ruijie 说 job 已启动。" sessionId="chat-7" />)
    expect(container.querySelector('strong')?.textContent).toBe('04:12，训练配置：')
    expect(container.textContent).not.toContain('**')
  })

  it('opens an exact Team Message hyperlink locally without file or external dispatch', () => {
    const href = 'agentsdock://team-message?section=mail&teamId=team-1&messageId=message-7&mailboxBox=inbox'
    const open = vi.fn()
    window.addEventListener('agentsdock:open-teamspace', open, { once: true })
    render(<MarkdownContent text={`Read [the source message](${href})`} sessionId="chat-7" />)
    const link = screen.getByRole('link', { name: 'the source message' })
    expect(link).toHaveAttribute('href', href)
    fireEvent.click(link)
    expect((open.mock.calls[0][0] as CustomEvent).detail).toEqual({ section: 'mail', teamId: 'team-1', messageId: 'message-7', mailboxBox: 'inbox' })
    expect(openLinked).not.toHaveBeenCalled()
    expect(openExternal).not.toHaveBeenCalled()
  })

  it('opens unregistered path links on the local hub through the local-path IPC', async () => {
    activateProfile(DEFAULT_SERVER_URL)
    openLinked.mockRejectedValue(new Error("Error invoking remote method 'files:open-linked': Error: Linked file failed: 404"))
    const folder = '/Users/dev/Library/CloudStorage/OneDrive-NVIDIA/Legal/O-1 refs'
    render(<MarkdownContent
      text={`已存入 [O-1 引用材料目录](<${folder}>)，[report](out/run/report.csv)，[notes](~/notes)，[log](file:///tmp/run%20log.pdf)`}
      sessionId="chat-7"
    />)
    const report = screen.getByRole('link', { name: 'report' })
    expect(report).toHaveAttribute('href', 'agentsdock-workspace:out%2Frun%2Freport.csv')

    fireEvent.click(screen.getByRole('link', { name: 'O-1 引用材料目录' }))
    fireEvent.click(report)
    fireEvent.click(screen.getByRole('link', { name: 'notes' }))
    fireEvent.click(screen.getByRole('link', { name: 'log' }))

    // Each link first asks the server whether it is a published file; a 404 makes it a plain path.
    await waitFor(() => expect(openLocalPath.mock.calls).toEqual([
      ['chat-7', folder],
      ['chat-7', 'out/run/report.csv'],
      ['chat-7', '~/notes'],
      ['chat-7', '/tmp/run log.pdf']
    ]))
    expect(openLinked).toHaveBeenCalledTimes(4)
  })

  it('shows a local-path failure in the app error surface', async () => {
    activateProfile(DEFAULT_SERVER_URL)
    openLinked.mockRejectedValue(new Error("Error invoking remote method 'files:open-linked': Error: Linked file failed: 404"))
    openLocalPath.mockRejectedValue(new Error("Error invoking remote method 'files:open-local-path': Error: Not found on this computer: /missing"))
    render(<MarkdownContent text="[missing](/missing)" sessionId="chat-7" />)

    fireEvent.click(screen.getByRole('link', { name: 'missing' }))

    await waitFor(() => expect(useAppStore.getState().error).toBe('Not found on this computer: /missing'))
  })

  it('opens a remote chat path link in the workspace editor, never as a local path', async () => {
    activateProfile(`${DEFAULT_SERVER_URL}/api/remote/osmo`)
    openLinked.mockRejectedValue(new Error("Error invoking remote method 'files:open-linked': Error: Linked file failed: 404"))
    const open = vi.fn()
    window.addEventListener('agentsdock:open-workspace-path', open)
    try {
      render(<MarkdownContent text="[results](/lustre/runs/080126/results) and [report](out/run/report.csv)" sessionId="chat-7" />)
      fireEvent.click(screen.getByRole('link', { name: 'results' }))
      fireEvent.click(screen.getByRole('link', { name: 'report' }))

      await waitFor(() => expect(open.mock.calls.map(([event]) => (event as CustomEvent).detail)).toEqual([
        { sessionId: 'chat-7', path: '/lustre/runs/080126/results', mayBeDirectory: true },
        { sessionId: 'chat-7', path: 'out/run/report.csv', mayBeDirectory: true }
      ]))
      expect(openLocalPath).not.toHaveBeenCalled()
      expect(openLinked).toHaveBeenCalledTimes(2)
    } finally {
      window.removeEventListener('agentsdock:open-workspace-path', open)
    }
  })

  it('opens a file published elsewhere in the chat through the artifact lookup, not as a path', async () => {
    activateProfile(DEFAULT_SERVER_URL)
    render(<MarkdownContent text="[chart](out/chart.png)" sessionId="chat-7" />)

    fireEvent.click(screen.getByRole('link', { name: 'chart' }))

    await waitFor(() => expect(openLinked).toHaveBeenCalledOnce())
    await Promise.resolve()
    expect(openLocalPath).not.toHaveBeenCalled()
  })

  it('surfaces a non-404 artifact lookup failure instead of guessing a path', async () => {
    activateProfile(DEFAULT_SERVER_URL)
    openLinked.mockRejectedValue(new Error("Error invoking remote method 'files:open-linked': Error: Linked file failed: 409"))
    render(<MarkdownContent text="[dup](out/dup.csv)" sessionId="chat-7" />)

    fireEvent.click(screen.getByRole('link', { name: 'dup' }))

    await waitFor(() => expect(useAppStore.getState().error).toBe('Linked file failed: 409'))
    expect(openLocalPath).not.toHaveBeenCalled()
  })

  describe('the right-click menu of an absolute path link', () => {
    const remote = { sshHost: 'oci@jing-debug', hostAlias: 'oci_dev', sessionId: 'chat-7', profileId: 'profile-a', profileGeneration: 3 }
    const pick = async (link: string, item: string) => {
      fireEvent.contextMenu(screen.getByRole('link', { name: link }))
      await userEvent.click(await screen.findByRole('menuitem', { name: item }))
    }

    beforeEach(() => {
      useAppStore.setState({
        profiles: [{ id: 'profile-a', name: 'oci_dev', serverUrl: `${DEFAULT_SERVER_URL}/api/remote/oci`, sshHost: 'oci@jing-debug' } as PublicServerProfile],
        activeProfileId: 'profile-a',
        profileGeneration: 3
      })
    })

    it('opens the path in Zed on the chat server or copies it', async () => {
      render(<MarkdownContent text="Worktree: [/home/dev/repo-wt](/home/dev/repo-wt)" sessionId="chat-7" />)

      fireEvent.contextMenu(screen.getByRole('link', { name: '/home/dev/repo-wt' }))
      expect((await screen.findAllByRole('menuitem')).map(item => item.textContent)).toEqual(['Open in Zed', 'Copy path'])
      await userEvent.keyboard('{Escape}')
      await pick('/home/dev/repo-wt', 'Open in Zed')
      await pick('/home/dev/repo-wt', 'Copy path')

      // The ssh host and alias the header's Open in Zed builds for this profile.
      expect(openInZed).toHaveBeenCalledExactlyOnceWith({ ...remote, path: '/home/dev/repo-wt', line: undefined, column: undefined })
      expect(writeClipboard).toHaveBeenCalledExactlyOnceWith('/home/dev/repo-wt')
    })

    it('gives Zed a code reference line and copies the path without it', async () => {
      render(<MarkdownContent text="Entry [main.ts](</home/dev/repo wt/src/main.ts#L42>)" sessionId="chat-7" />)

      await pick('main.ts', 'Open in Zed')
      await pick('main.ts', 'Copy path')

      expect(openInZed).toHaveBeenCalledExactlyOnceWith({ ...remote, path: '/home/dev/repo wt/src/main.ts', line: 42, column: undefined })
      expect(writeClipboard).toHaveBeenCalledExactlyOnceWith('/home/dev/repo wt/src/main.ts')
    })

    it('leaves relative links to the native menu and keeps left click', async () => {
      render(<MarkdownContent text="[/home/dev/repo-wt](/home/dev/repo-wt) and [notes](docs/notes.md)" sessionId="chat-7" />)

      fireEvent.contextMenu(screen.getByRole('link', { name: 'notes' }))
      expect(screen.queryByRole('menu')).toBeNull()
      fireEvent.click(screen.getByRole('link', { name: '/home/dev/repo-wt' }))

      await waitFor(() => expect(openLinked).toHaveBeenCalledExactlyOnceWith('chat-7', '/home/dev/repo-wt'))
      expect(openInZed).not.toHaveBeenCalled()
    })
  })

  it('shows an Open in Zed failure from a path link in the app error surface', async () => {
    activateProfile(DEFAULT_SERVER_URL)
    openInZed.mockRejectedValue(new Error('Zed CLI not found. Install Zed and run "Install CLI" from its Zed menu.'))
    render(<MarkdownContent text="[/tmp/wt](/tmp/wt)" sessionId="chat-7" />)

    fireEvent.contextMenu(screen.getByRole('link', { name: '/tmp/wt' }))
    await userEvent.click(await screen.findByRole('menuitem', { name: 'Open in Zed' }))

    await waitFor(() => expect(useAppStore.getState().error).toBe('Zed CLI not found. Install Zed and run "Install CLI" from its Zed menu.'))
  })

  it('keeps registered artifacts and web links ahead of local path handling', () => {
    activateProfile(DEFAULT_SERVER_URL)
    const openLinkInBrowser = vi.fn().mockResolvedValue(undefined)
    const original = useAppStore.getState().openLinkInBrowser
    useAppStore.setState({ openLinkInBrowser })
    const file = { id: 'artifact-2', filename: 'summary.pdf', source_path: '/Users/dev/project/out/summary.pdf', content_type: 'application/pdf' }
    render(<MarkdownContent
      text="[summary](/Users/dev/project/out/summary.pdf) and [site](https://example.com/docs)"
      files={[file]}
      sessionId="chat-7"
    />)

    fireEvent.click(screen.getByRole('link', { name: 'summary' }))
    fireEvent.click(screen.getByRole('link', { name: 'site' }))

    expect(window.agentsDock.files.open).toHaveBeenCalledExactlyOnceWith('chat-7', file)
    // A web link opens in the app's browser tab, not the system browser.
    expect(openLinkInBrowser).toHaveBeenCalledExactlyOnceWith('https://example.com/docs', 'chat-7')
    expect(openExternal).not.toHaveBeenCalled()
    expect(openLocalPath).not.toHaveBeenCalled()
    useAppStore.setState({ openLinkInBrowser: original })
  })

  it('never loads a file:// image even though file:// links are accepted', () => {
    const { container } = render(<MarkdownContent text="![secret](file:///etc/secret.png)" sessionId="chat-7" />)
    expect(container.querySelector('img')).toBeNull()
  })

  it('does not resolve workspace links against Electron’s packaged renderer URL', () => {
    const open = vi.fn()
    window.addEventListener('agentsdock:open-code-reference', open)
    render(<MarkdownContent
      text="[Run summary](runs/080126/run016/summary.json)"
      sessionId="chat-7"
    />)

    const link = screen.getByRole('link', { name: 'Run summary' })
    expect(link.tagName).toBe('A')
    expect(link).toHaveAttribute(
      'href',
      'agentsdock-workspace:runs%2F080126%2Frun016%2Fsummary.json'
    )
    expect(link.getAttribute('href')).not.toContain('app.asar')
    fireEvent.click(link)

    expect((open.mock.calls[0][0] as CustomEvent).detail).toEqual({
      sessionId: 'chat-7',
      path: 'runs/080126/run016/summary.json',
      line: undefined,
      column: undefined
    })
    window.removeEventListener('agentsdock:open-code-reference', open)
  })

  it('keeps web links as real anchors', () => {
    render(<MarkdownContent text="[OpenAI](https://openai.com)" sessionId="chat-7" />)
    const link = screen.getByRole('link', { name: 'OpenAI' })
    expect(link.tagName).toBe('A')
    expect(link).toHaveAttribute('href', 'https://openai.com')
  })

  it('opens a workspace .canvas.tsx link in the Canvas pane', () => {
    const open = vi.fn()
    window.addEventListener('agentsdock:open-canvas', open, { once: true })
    render(<MarkdownContent text="[report](canvases/report.canvas.tsx)" sessionId="chat-7" />)
    fireEvent.click(screen.getByRole('link', { name: 'report' }))
    expect((open.mock.calls[0][0] as CustomEvent).detail).toEqual({ sessionId: 'chat-7', path: 'canvases/report.canvas.tsx' })
    expect(openLinked).not.toHaveBeenCalled()
  })

  it('renders Codex citations as file links and follow-ups as draft suggestions', () => {
    useAppStore.setState({ drafts: { 'chat-7': 'first' } })
    render(<MarkdownContent
      text={'See :codex-file-citation{path="/w/brief.pdf" purpose="output" page_number="2"}\n\n- :codex-followup[Summarize]{prompt="Summarize brief.pdf"}'}
      sessionId="chat-7"
    />)
    expect(screen.getByRole('link', { name: 'brief.pdf (p. 2)' })).toHaveClass('workspace-reference-link')
    const followup = screen.getByRole('link', { name: 'Summarize' })
    expect(followup).not.toHaveClass('workspace-reference-link')
    expect(followup.getAttribute('href')).toMatch(/^agentsdock-followup:/)
    fireEvent.click(followup)
    expect(useAppStore.getState().drafts['chat-7']).toBe('first\n\nSummarize brief.pdf')
    expect(openLinked).not.toHaveBeenCalled()
    useAppStore.setState({ drafts: {} })
  })

  it('opens a web link that merely ends in .canvas.tsx in the app browser, not as a Canvas', () => {
    const open = vi.fn()
    const openLinkInBrowser = vi.fn().mockResolvedValue(undefined)
    const original = useAppStore.getState().openLinkInBrowser
    useAppStore.setState({ openLinkInBrowser })
    window.addEventListener('agentsdock:open-canvas', open)
    render(<MarkdownContent text="[demo](https://github.com/x/y/blob/main/demo.canvas.tsx)" sessionId="chat-7" />)
    fireEvent.click(screen.getByRole('link', { name: 'demo' }))
    expect(openLinkInBrowser).toHaveBeenCalledWith('https://github.com/x/y/blob/main/demo.canvas.tsx', 'chat-7')
    expect(open).not.toHaveBeenCalled()
    window.removeEventListener('agentsdock:open-canvas', open)
    useAppStore.setState({ openLinkInBrowser: original })
  })

  it('renders only a validated structured chat reference as an inline route chip', () => {
    const onChatReferenceClick = vi.fn()
    const text = ':wave: Ask @Training for **input**.'
    const start = text.indexOf('@Training')
    const reference = {
      session_id: 'chat-8', display_title_snapshot: 'Training',
      source_text_start: start, source_text_end: start + '@Training'.length,
      action: 'route' as const
    }

    render(<MarkdownContent
      text={text}
      sessionId="chat-7"
      inlineChatReferences={[reference]}
      onChatReferenceClick={onChatReferenceClick}
    />)

    const chip = screen.getByRole('link', { name: 'Route hint for Training' })
    expect(chip).toHaveTextContent('@Training')
    expect(screen.getByText('input').closest('strong')).not.toBeNull()
    fireEvent.click(chip)
    expect(onChatReferenceClick).toHaveBeenCalledWith(expect.objectContaining({ session_id: 'chat-8' }))
  })

  it('names an inline route chip by the chat\'s current title', () => {
    useAppStore.setState({ sessions: [
      { id: 'chat-7', title: 'Source', backend: 'claude' },
      { id: 'chat-8', title: 'Training plan', backend: 'claude' }
    ] as Session[] })
    const text = 'Ask @Training for input.'
    const start = text.indexOf('@Training')
    render(<MarkdownContent
      text={text}
      sessionId="chat-7"
      inlineChatReferences={[{
        session_id: 'chat-8', display_title_snapshot: 'Training',
        source_text_start: start, source_text_end: start + '@Training'.length,
        action: 'route'
      }]}
      onChatReferenceClick={vi.fn()}
    />)

    const chip = screen.getByRole('link', { name: 'Route hint for Training plan' })
    expect(chip).toHaveTextContent('@Training plan')
    expect(chip.closest('p')).toHaveTextContent('Ask @Training plan for input.')
  })

  it('keeps an invalid structured span and an @Chat inside code non-interactive', () => {
    const text = 'Use ` @Training ` literally.'
    const start = text.indexOf('@Training')
    const { container } = render(<MarkdownContent
      text={text}
      sessionId="chat-7"
      inlineChatReferences={[{
        session_id: 'chat-8', display_title_snapshot: 'Training',
        source_text_start: start, source_text_end: start + '@Training'.length,
        action: 'route'
      }]}
      onChatReferenceClick={vi.fn()}
    />)

    expect(screen.getByText('@Training').tagName).toBe('CODE')
    expect(container.querySelector('.timeline-inline-chat-reference')).not.toBeInTheDocument()
    expect(container.textContent).not.toMatch(/[\uE000-\uF8FF]/u)
  })

  it('keeps a structured route inside Markdown link text non-nested and noninteractive', () => {
    const text = 'Read [about @Training ](https://example.com/training).'
    const start = text.indexOf('@Training')
    const onChatReferenceClick = vi.fn()
    const { container } = render(<MarkdownContent
      text={text}
      sessionId="chat-7"
      inlineChatReferences={[{
        session_id: 'chat-8', display_title_snapshot: 'Training',
        source_text_start: start, source_text_end: start + '@Training'.length,
        action: 'route'
      }]}
      onChatReferenceClick={onChatReferenceClick}
    />)

    const outerLink = screen.getByRole('link', { name: 'about @Training' })
    expect(outerLink.querySelector('.timeline-inline-chat-reference.inside-markdown-link')).not.toBeNull()
    expect(outerLink.querySelector('[role="link"]')).toBeNull()
    expect(container.querySelectorAll('a')).toHaveLength(1)
    fireEvent.click(screen.getByTitle('@Training · Route hint inside link text'))
    expect(onChatReferenceClick).not.toHaveBeenCalled()
  })

  it('does not memoize a stale structured route object', () => {
    const text = 'Ask @Training for input.'
    const start = text.indexOf('@Training')
    const onChatReferenceClick = vi.fn()
    const baseReference = {
      session_id: 'chat-8', display_title_snapshot: 'Training',
      source_text_start: start, source_text_end: start + '@Training'.length,
      action: 'route' as const
    }
    const { rerender } = render(<MarkdownContent
      text={text}
      sessionId="chat-7"
      inlineChatReferences={[baseReference]}
      onChatReferenceClick={onChatReferenceClick}
    />)
    rerender(<MarkdownContent
      text={text}
      sessionId="chat-7"
      inlineChatReferences={[{ ...baseReference, grant_intent: true, route_action: 'request_reply' }]}
      onChatReferenceClick={onChatReferenceClick}
    />)

    fireEvent.click(screen.getByRole('link', { name: 'Route hint for Training' }))
    expect(onChatReferenceClick).toHaveBeenCalledWith(expect.objectContaining({
      grant_intent: true,
      route_action: 'request_reply'
    }))
  })

  it('never exposes a partial route marker at the folded-message boundary', () => {
    const prefix = 'a'.repeat(6298) + ' '
    const text = `${prefix}@X trailing`
    const start = prefix.length
    const { container } = render(<MarkdownContent
      text={text}
      sessionId="chat-7"
      inlineChatReferences={[{
        session_id: 'chat-8', display_title_snapshot: 'X',
        source_text_start: start, source_text_end: start + 2,
        action: 'route'
      }]}
      onChatReferenceClick={vi.fn()}
    />)

    expect(container.textContent).not.toMatch(/[\uE000-\uF8FF]/u)
    expect(screen.queryByRole('link', { name: 'Route hint for X' })).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: /characters hidden/i }))
    expect(screen.getByRole('link', { name: 'Route hint for X' })).toBeInTheDocument()
  })

  it('opens only a canonical secure-peer invite through the local Team Network handoff', () => {
    const invite = `agentsdock://secure-peer/join?host=100.64.0.1&port=7851&fingerprint=sha256%3A${'a'.repeat(64)}`
    const open = vi.fn()
    window.addEventListener('agentsdock:open-secure-peer-invite', open)
    try {
      render(<MarkdownContent text={`[Connect server](${invite})`} sessionId="chat-7" />)
      const link = screen.getByRole('link', { name: 'Connect server' })
      expect(link).toHaveAttribute('href', invite)

      fireEvent.click(link)

      expect(open).toHaveBeenCalledOnce()
      expect((open.mock.calls[0][0] as CustomEvent).detail).toEqual({ invite })
      expect(openExternal).not.toHaveBeenCalled()
      expect(openLinked).not.toHaveBeenCalled()
    } finally {
      window.removeEventListener('agentsdock:open-secure-peer-invite', open)
    }
  })

  it('keeps a noncanonical secure-peer Markdown URL inert', () => {
    const open = vi.fn()
    window.addEventListener('agentsdock:open-secure-peer-invite', open)
    try {
      render(<MarkdownContent text={`[Blocked](agentsdock://secure-peer/join?host=100.64.0.1&port=7851&fingerprint=sha256%3A${'a'.repeat(64)}&secret=x)`} sessionId="chat-7" />)
      const anchor = screen.getByText('Blocked').closest('a')
      expect(anchor).toHaveAttribute('href', '')
      fireEvent.click(anchor!)
      expect(open).not.toHaveBeenCalled()
      expect(openExternal).not.toHaveBeenCalled()
    } finally {
      window.removeEventListener('agentsdock:open-secure-peer-invite', open)
    }
  })

  it('makes inline workspace file references clickable without an agent-authored link', () => {
    const open = vi.fn()
    window.addEventListener('agentsdock:open-code-reference', open)
    render(<MarkdownContent text={'`launcher.py:72` defines `TrainCommand`.'} sessionId="chat-7" />)

    fireEvent.click(screen.getByRole('button', { name: 'launcher.py:72' }))

    expect((open.mock.calls[0][0] as CustomEvent).detail).toEqual({
      sessionId: 'chat-7',
      path: 'launcher.py',
      line: 72,
      column: undefined
    })
    expect(screen.queryByRole('button', { name: 'TrainCommand' })).not.toBeInTheDocument()
    window.removeEventListener('agentsdock:open-code-reference', open)
  })

  it('sends an explicit workspace file link as a code reference with its line', () => {
    const open = vi.fn()
    window.addEventListener('agentsdock:open-code-reference', open)
    render(<MarkdownContent
      text="[policy runner](robot/control/atlas_vla/policy_runner.py#L167)"
      sessionId="chat-7"
    />)

    fireEvent.click(screen.getByRole('link', { name: 'policy runner' }))

    expect((open.mock.calls[0][0] as CustomEvent).detail).toEqual({
      sessionId: 'chat-7',
      path: 'robot/control/atlas_vla/policy_runner.py',
      line: 167,
      column: undefined
    })
    expect(openLinked).not.toHaveBeenCalled()
    window.removeEventListener('agentsdock:open-code-reference', open)
  })

  it('sends an explicit absolute Markdown file link as a code reference', () => {
    const open = vi.fn()
    window.addEventListener('agentsdock:open-code-reference', open)
    render(<MarkdownContent
      text="[project notes](/home/dev/project/README.md#L12)"
      sessionId="chat-7"
    />)

    fireEvent.click(screen.getByRole('link', { name: 'project notes' }))

    expect((open.mock.calls[0][0] as CustomEvent).detail).toEqual({
      sessionId: 'chat-7',
      path: '/home/dev/project/README.md',
      line: 12,
      column: undefined
    })
    expect(openLinked).not.toHaveBeenCalled()
    window.removeEventListener('agentsdock:open-code-reference', open)
  })

  it('sends a server-home Markdown file link as a code reference', () => {
    const open = vi.fn()
    window.addEventListener('agentsdock:open-code-reference', open)
    render(<MarkdownContent
      text="[Claude settings](~/.claude/settings.local.json#L4)"
      sessionId="chat-7"
    />)

    fireEvent.click(screen.getByRole('link', { name: 'Claude settings' }))

    expect((open.mock.calls[0][0] as CustomEvent).detail).toEqual({
      sessionId: 'chat-7',
      path: '~/.claude/settings.local.json',
      line: 4,
      column: undefined
    })
    expect(openLinked).not.toHaveBeenCalled()
    window.removeEventListener('agentsdock:open-code-reference', open)
  })

  it('keeps an inline-code link label inert and opens the reference exactly once', () => {
    const open = vi.fn()
    window.addEventListener('agentsdock:open-code-reference', open)
    render(<MarkdownContent text={'[`file.py:10`](file.py#L10)'} sessionId="chat-7" />)

    expect(screen.queryByRole('button', { name: 'file.py:10' })).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('link', { name: 'file.py:10' }))

    expect(open).toHaveBeenCalledOnce()
    expect((open.mock.calls[0][0] as CustomEvent).detail).toEqual({
      sessionId: 'chat-7',
      path: 'file.py',
      line: 10,
      column: undefined
    })
    window.removeEventListener('agentsdock:open-code-reference', open)
  })

  it('keeps a reference-style inline-code link label inert and opens exactly once', () => {
    const open = vi.fn()
    window.addEventListener('agentsdock:open-code-reference', open)
    render(<MarkdownContent
      text={'[`file.py:10`][source]\n\n[source]: file.py#L10'}
      sessionId="chat-7"
    />)

    expect(screen.queryByRole('button', { name: 'file.py:10' })).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('link', { name: 'file.py:10' }))

    expect(open).toHaveBeenCalledOnce()
    expect((open.mock.calls[0][0] as CustomEvent).detail).toEqual({
      sessionId: 'chat-7',
      path: 'file.py',
      line: 10,
      column: undefined
    })
    window.removeEventListener('agentsdock:open-code-reference', open)
  })

  it('does not make fenced code file references clickable', () => {
    render(<MarkdownContent text={'```\nlauncher.py:72\n```'} sessionId="chat-7" />)
    expect(screen.queryByRole('button', { name: 'launcher.py:72' })).not.toBeInTheDocument()
    expect(screen.getByText('launcher.py:72')).toBeInTheDocument()
  })

  it('does not make a one-line indented code block clickable', () => {
    render(<MarkdownContent text={'    launcher.py:72'} sessionId="chat-7" />)
    expect(screen.queryByRole('button', { name: 'launcher.py:72' })).not.toBeInTheDocument()
    expect(screen.getByText('launcher.py:72')).toBeInTheDocument()
  })

  it('opens a matched text artifact in the internal file viewer', () => {
    const file = {
      id: 'artifact-1',
      filename: 'migration-audit.md',
      path: 'migration-audit.md',
      source_path: '/Users/dev/.agentsdock/files/artifact-1/migration-audit.md',
      content_type: 'text/markdown'
    }
    const open = vi.fn()
    window.addEventListener('agentsdock:open-agent-file', open)

    render(<MarkdownContent
      text="[Migration audit](/Users/dev/.agentsdock/files/artifact-1/migration-audit.md)"
      files={[file]}
      sessionId="chat-7"
    />)
    fireEvent.click(screen.getByRole('link', { name: 'Migration audit' }))

    expect(open).toHaveBeenCalledOnce()
    expect((open.mock.calls[0][0] as CustomEvent).detail).toEqual({
      sessionId: 'chat-7',
      file
    })
    expect(window.agentsDock.files.open).not.toHaveBeenCalled()
    expect(openLinked).not.toHaveBeenCalled()
    window.removeEventListener('agentsdock:open-agent-file', open)
  })

  it('downloads a matched shared-chat attachment link instead of requesting a native editor', () => {
    const save = vi.fn().mockResolvedValue('/scoped/download')
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      ...window.agentsDock, sharedChat: true, files: { ...window.agentsDock.files, save }
    } })
    const file = { id: 'shared-file', session_id: 'chat-7', filename: 'report.md', content_type: 'text/markdown' }
    const open = vi.fn()
    window.addEventListener('agentsdock:open-agent-file', open)
    render(<MarkdownContent text="[Report](report.md)" files={[file]} sessionId="chat-7" />)
    fireEvent.click(screen.getByRole('link', { name: 'Report' }))
    expect(save).toHaveBeenCalledExactlyOnceWith('chat-7', file)
    expect(open).not.toHaveBeenCalled()
    expect(openLinked).not.toHaveBeenCalled()
    window.removeEventListener('agentsdock:open-agent-file', open)
  })

  it('shows a chat image as a link that opens it, since chat cannot load it as an image', () => {
    const { container } = render(<MarkdownContent text={'![Loss chart](../../../tmp/loss.png)'} sessionId="chat-7" />)

    expect(container.querySelector('img')).toBeNull()
    expect(screen.getByRole('link', { name: 'Loss chart' })).toBeInTheDocument()
  })

  it('shows a chat image inside a link as that link\'s text, not a nested link', () => {
    const { container } = render(<MarkdownContent text={'[![Build](../ci/badge.svg)](https://ci.example.com/run/1)'} sessionId="chat-7" />)

    expect(container.querySelectorAll('a')).toHaveLength(1)
    expect(screen.getByRole('link', { name: 'Build' })).toHaveAttribute('href', 'https://ci.example.com/run/1')
  })

  it('keeps raw HTML inert unless a trusted preview explicitly enables it', () => {
    const resolveImageSource = vi.fn((source: string) => `agentsdock-media:${source}`)
    const { container } = render(<MarkdownContent
      text={'<div align="center"><img src="media/header.png" alt="Header"></div>'}
      resolveImageSource={resolveImageSource}
    />)

    expect(container.querySelector('img')).toBeNull()
    expect(container).toHaveTextContent('<div align="center">')
    expect(resolveImageSource).not.toHaveBeenCalled()
  })

  it('renders sanitized GitHub-style HTML and resolves its relative images', () => {
    const resolveImageSource = vi.fn((source: string) => (
      `agentsdock-media://workspace/profile-a/1/chat-7/${encodeURIComponent(source)}`
    ))
    const { container } = render(<SafeHtmlMarkdownContent
      text={'<div align="center"><img src="media/robot_wbc.png" width="800" alt="DEMO ATLAS Header"><!-- hidden marker --></div>'}
      sessionId="chat-7"
      fold={false}
      resolveImageSource={resolveImageSource}
    />)

    const image = screen.getByRole('img', { name: 'DEMO ATLAS Header' })
    expect(resolveImageSource).toHaveBeenCalledWith('media/robot_wbc.png')
    expect(image).toHaveAttribute(
      'src',
      'agentsdock-media://workspace/profile-a/1/chat-7/media%2Frobot_wbc.png'
    )
    expect(image).toHaveAttribute('width', '800')
    expect(image.closest('div')).toHaveAttribute('align', 'center')
    expect(container.innerHTML).not.toContain('hidden marker')
  })

  it('removes executable HTML and unsafe attributes from trusted previews', () => {
    const resolveImageSource = vi.fn((source: string) => `agentsdock-media:${source}`)
    const { container } = render(<SafeHtmlMarkdownContent
      text={'<script>window.pwned = true</script><iframe src="https://example.com"></iframe><img src="media/safe.png" alt="Safe" onerror="window.pwned = true"><a href="javascript:window.pwned = true">unsafe</a>'}
      resolveImageSource={resolveImageSource}
    />)

    expect(container.querySelector('script')).toBeNull()
    expect(container.querySelector('iframe')).toBeNull()
    expect(screen.getByRole('img', { name: 'Safe' })).not.toHaveAttribute('onerror')
    expect(container.querySelector('a')).not.toHaveAttribute('href')
    expect(resolveImageSource).toHaveBeenCalledWith('media/safe.png')
  })

  it('copies the complete fenced block when its rendered message is folded', async () => {
    const code = `echo start\n${'x'.repeat(7000)}\necho done`
    render(<MarkdownContent text={`\`\`\`bash\n${code}\n\`\`\``} />)
    fireEvent.click(screen.getByTitle('Copy full code'))
    expect(writeClipboard).toHaveBeenCalledWith(code)
  })

  it('renders inline LaTeX with standard dollar delimiters', () => {
    const { container } = render(<MarkdownContent text={'Energy is $E = mc^2$.'} />)
    expect(container.querySelector('.katex')).not.toBeNull()
    expect(container.textContent).toContain('Energy is')
  })

  it('renders legacy display LaTeX delimiters used by existing agent messages', () => {
    const { container } = render(<MarkdownContent text={'\\[ h_t = \\mathrm{Fuse}(E_t) \\]'} />)
    expect(container.querySelector('.katex-display')).not.toBeNull()
    expect(container.textContent).toContain('Fuse')
  })

  it('renders multiline matrix equations from agent messages', () => {
    const equation = String.raw`$$v_{\text{G1}}=\frac{s}{100}
\begin{bmatrix}
1&0&0\\
0&0&-1\\
0&1&0
\end{bmatrix}
v_{\text{OBJ}}$$`
    const { container } = render(<MarkdownContent text={equation} />)
    expect(container.querySelector('.katex-display')).not.toBeNull()
    expect(container.querySelector('.katex-error')).toBeNull()
    expect(container.textContent).toContain('OBJ')
  })

  it('shows malformed equations as a quiet readable fallback', () => {
    const { container } = render(<MarkdownContent text={String.raw`$$\frac{1}{$$`} />)
    const fallback = container.querySelector('.math-fallback')
    expect(fallback).not.toBeNull()
    expect(fallback?.getAttribute('style')).toBeNull()
    expect(fallback?.textContent).toContain('\\frac')
  })

  it('keeps LaTeX delimiters literal inside fenced code', () => {
    const { container } = render(<MarkdownContent text={'```tex\n\\[ h_t = 1 \\]\n```'} />)
    expect(container.querySelector('.katex')).toBeNull()
    expect(container.querySelector('code')?.textContent).toContain('\\[ h_t = 1 \\]')
  })

  const twoTables = '| Name | Score |\n| --- | --- |\n| Alpha | 1 |\n\nBetween\n\n| City | Temp |\n| --- | --- |\n| Oslo | 3 |'

  it('renders one expand button per table and no lightbox until asked', () => {
    const { container } = render(<MarkdownContent text={twoTables} />)
    expect(container.querySelectorAll('.table-scroll table')).toHaveLength(2)
    expect(screen.getAllByRole('button', { name: 'Expand table' })).toHaveLength(2)
    expect(screen.queryByRole('dialog')).toBeNull()
  })

  it('opens the clicked table in a lightbox and closes it on Escape', () => {
    const { container } = render(<MarkdownContent text={twoTables} />)
    fireEvent.click(screen.getAllByRole('button', { name: 'Expand table' })[1])
    const dialog = screen.getByRole('dialog')
    expect(within(dialog).getByText('City')).toBeInTheDocument()
    expect(within(dialog).getByText('Oslo')).toBeInTheDocument()
    expect(within(dialog).queryByText('Alpha')).toBeNull()
    expect(within(dialog).getByRole('button', { name: 'Close table' })).toBeInTheDocument()
    // The inline table stays mounted underneath the overlay.
    expect(container.querySelectorAll('.table-scroll table')).toHaveLength(2)

    fireEvent.keyDown(document, { key: 'Escape' })
    expect(screen.queryByRole('dialog')).toBeNull()
  })

  const copyExpandedTable = async (text: string, props: Partial<ComponentProps<typeof MarkdownContent>> = {}) => {
    render(<MarkdownContent text={text} {...props} />)
    fireEvent.click(screen.getByRole('button', { name: 'Expand table' }))
    const copy = within(screen.getByRole('dialog')).getByRole('button', { name: 'Copy as Markdown' })
    await act(async () => { fireEvent.click(copy) })
    return copy
  }

  it('copies the expanded table as its own Markdown source', async () => {
    const table = '| Name | Note |\n|:-----|-----:|\n| **Alpha** | `a \\| b` and [docs](https://example.com) |\n| Beta | 2 |'
    const copy = await copyExpandedTable(`Intro\n\n${table}\n\nAfter`)
    expect(writeClipboard).toHaveBeenCalledWith(table)
    expect(copy.querySelector('.lucide-check')).not.toBeNull()
  })

  it.each([
    ['indented in a list', '1. Results:\n\n    | a | b |\n    |---|---|\n    | 1 | 2 |\n\n2. Next'],
    ['on a list marker line', '- | a | b |\n  |---|---|\n  | 1 | 2 |'],
    ['in a quote', '> | a | b |\n> |---|---|\n> | 1 | 2 |\n>\n> After']
  ])('copies a table %s as a bare table', async (_container, text) => {
    await copyExpandedTable(text)
    expect(writeClipboard).toHaveBeenCalledWith('| a | b |\n|---|---|\n| 1 | 2 |')
  })

  it.each(['\n', '\r\n'])('copies the whole table when the folded message cuts it short (line break %j)', async lineBreak => {
    const table = ['| n | label |', '| --- | --- |', ...Array.from({ length: 90 }, (_, index) => `| ${index} | row ${index} |`)]
    // A heading right below a table ends it without a blank line.
    await copyExpandedTable([...table, '## Next', 'Para', '', 'Done.'].join(lineBreak))
    expect(within(screen.getByRole('dialog')).queryByText('row 89')).toBeNull()
    expect(writeClipboard).toHaveBeenCalledWith(table.join('\n'))
  })

  it('copies an inline chat reference in a cell as its @mention', async () => {
    const text = '| Owner |\n|---|\n| @Training |'
    const start = text.indexOf('@Training')
    await copyExpandedTable(text, {
      sessionId: 'chat-7',
      inlineChatReferences: [{
        session_id: 'chat-8', display_title_snapshot: 'Training',
        source_text_start: start, source_text_end: start + '@Training'.length,
        action: 'route'
      }]
    })
    expect(writeClipboard).toHaveBeenCalledWith(text)
  })

  it('opens case-insensitive FILE:// links and strips line-range fragments on non-code files', async () => {
    activateProfile(DEFAULT_SERVER_URL)
    openLinked.mockRejectedValue(new Error("Error invoking remote method 'files:open-linked': Error: Linked file failed: 404"))
    render(<MarkdownContent
      text="[trace log](FILE:///tmp/run%20output.log#L10-L20)"
      sessionId="chat-7"
    />)
    fireEvent.click(screen.getByRole('link', { name: 'trace log' }))
    await waitFor(() => expect(openLocalPath).toHaveBeenCalledWith('chat-7', '/tmp/run output.log'))
  })

  it('renders safe zero-attribute inline HTML formatting (<br>, <small>, etc.) in tables and prose while keeping unsafe HTML literal', () => {
    const table = [
      '| 岗位 | 常见月薪（SGD） |',
      '|---|---|',
      '| NUS 博士后 (RF) | 6,000 – 8,000<br><small>（冷门/紧经费可低至5,500；AI/CS可至8,000–9,000+）</small> |',
      '| A*STAR Scientist I<br><small>（应届博士主力岗）</small> | 6,000 – 7,500<br/><small>（AI/工程/有经验可至7,500–8,500）</small> |',
      '| A*STAR Senior Scientist I / II | SS I: 7,500 – 10,000<br />SS II: 9,000 – 12,000+<br><small>（跨度大，<b>2026</b> 报数）</small> |',
      '',
      'Inline `<br><small>code</small>` stays literal, and <small onclick="alert(1)">attributed</small> <script>alert(1)</script> stay literal.'
    ].join('\n')

    const { container } = render(<MarkdownContent text={table} sessionId="chat-7" />)

    expect(container.querySelectorAll('table br')).toHaveLength(5)
    const smalls = Array.from(container.querySelectorAll('table small'))
    expect(smalls).toHaveLength(4)
    expect(smalls[0].textContent).toContain('冷门/紧经费')
    expect(smalls[1].textContent).toBe('（应届博士主力岗）')
    expect(smalls[3].querySelector('strong')?.textContent).toBe('2026')
    expect(container.querySelector('table')?.textContent).not.toContain('<br')
    expect(container.querySelector('table')?.textContent).not.toContain('<small')
    expect(container.querySelector('table')?.textContent).not.toContain('</small>')
    expect(container.querySelector('code')?.textContent).toBe('<br><small>code</small>')
    expect(container.querySelector('script')).toBeNull()
    expect(container.textContent).toContain('<small onclick="alert(1)">')
  })
})
