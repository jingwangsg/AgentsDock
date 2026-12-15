import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import type { ComponentProps } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { AgentsDockAPI } from '@shared/ipc'
import type { AgentFile, WorkspaceProfileScope } from '@shared/types'
import { closeTopTransient, resetTransientCloseStackForTests } from '../lib/transient-close'
import { useAppStore } from '../store/app-store'
import { MediaGrid as MediaGridImpl, MediaPreviewDialog } from './MediaGrid'

const TEST_PIN_PROFILE_SCOPE: WorkspaceProfileScope = {
  profileId: 'profile-a',
  profileGeneration: 0,
  serverIdentity: null
}

function MediaGrid(props: Omit<ComponentProps<typeof MediaGridImpl>, 'profileScope'> & { profileScope?: WorkspaceProfileScope | null }) {
  return <MediaGridImpl {...props} profileScope={props.profileScope ?? TEST_PIN_PROFILE_SCOPE} />
}

describe('MediaPreviewDialog', () => {
  beforeEach(() => useAppStore.setState({ activeProfileId: 'profile-a' }))
  afterEach(() => { cleanup(); resetTransientCloseStackForTests() })

  it('lets a click bypass the large thumbnail queue and resumes it after closing, failure or unmount', async () => {
    const mediaURL = (profile: string, generation: number, session: string, id: string) =>
      `agentsdock-media://file/${profile}/${generation}/${session}/${id}`
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { files: { mediaURL } } as unknown as AgentsDockAPI
    })
    const files = ['a', 'b', 'c', 'icon'].map(id => ({
      id, filename: `${id}.png`, content_type: 'image/png', size: id === 'icon' ? 1000 : 4_000_000
    }))
    const view = render(<MediaGrid files={files} sessionId="chat-1" />)
    const sources = () => [...view.container.querySelectorAll<HTMLImageElement>('.media-preview img[src]')].map(img => img.alt)
    fireEvent.click(view.container.querySelectorAll('.media-preview')[1])
    await act(() => new Promise<void>(resolve => requestAnimationFrame(() => resolve())))
    expect(sources()).toEqual(['icon.png'])
    expect(document.querySelector('.media-dialog img')).toHaveAttribute('src', mediaURL('profile-a', 0, 'chat-1', 'b'))
    fireEvent.click(screen.getByRole('button', { name: 'Close media preview' }))
    expect(sources()).toEqual(['a.png', 'icon.png'])
    fireEvent.click(view.container.querySelectorAll('.media-preview')[2])
    expect(document.querySelector('.media-dialog img')).toHaveAttribute('src', mediaURL('profile-a', 0, 'chat-1', 'c'))
    fireEvent.load(view.container.querySelector('.media-preview img[src]')!)
    expect(sources()).toEqual(['a.png', 'icon.png'])
    fireEvent.click(screen.getByRole('button', { name: 'Close media preview' }))
    expect(sources()).toContain('b.png')
    fireEvent.error(view.container.querySelector('img[alt="b.png"]')!)
    expect(sources()).toContain('c.png')
    view.rerender(<MediaGrid files={[files[0]]} sessionId="chat-2" />)
    await waitFor(() => expect(view.container.querySelector('img')).toHaveAttribute('src', mediaURL('profile-a', 0, 'chat-2', 'a')))
  })

  it('owns the top-level close command while the viewer is open', () => {
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { files: { mediaURL: vi.fn(() => 'agentsdock-media://file/profile-a/image-1') } } as unknown as AgentsDockAPI
    })
    const file: AgentFile = { id: 'image-1', filename: 'result.png', content_type: 'image/png' }
    const onClose = vi.fn()
    const view = render(<MediaPreviewDialog sessionId="chat-1" file={file} onClose={onClose} />)

    act(() => { expect(closeTopTransient()).toBe(true) })

    expect(onClose).toHaveBeenCalledOnce()
    view.unmount()
    expect(closeTopTransient()).toBe(false)
  })

  it('closes from the visible X button', () => {
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        files: {
          mediaURL: vi.fn(() => 'agentsdock-media://file/profile-a/image-1'),
          open: vi.fn(),
          save: vi.fn()
        }
      } as unknown as AgentsDockAPI
    })
    const file: AgentFile = { id: 'image-1', filename: 'result.png', content_type: 'image/png' }
    const onClose = vi.fn()
    render(<MediaPreviewDialog sessionId="chat-1" file={file} onClose={onClose} />)

    fireEvent.click(screen.getByRole('button', { name: 'Close media preview' }))

    expect(onClose).toHaveBeenCalledOnce()
  })

  it('navigates the media cluster with arrow keys and visible controls', () => {
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        files: {
          mediaURL: vi.fn((profileId: string, generation: number, sessionId: string, id: string) => `agentsdock-media://file/${profileId}/${generation}/${sessionId}/${id}`),
          open: vi.fn(),
          save: vi.fn()
        }
      } as unknown as AgentsDockAPI
    })
    const first: AgentFile = { id: 'video-1', filename: 'first.mp4', content_type: 'video/mp4' }
    const second: AgentFile = { id: 'video-2', filename: 'second.mp4', content_type: 'video/mp4' }
    const onSelect = vi.fn()
    const view = render(<MediaPreviewDialog sessionId="chat-1" file={first} files={[first, second]} onSelect={onSelect} onClose={vi.fn()} />)

    expect(screen.getByText(/1 of 2/)).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Previous media' })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Next media' })).toBeEnabled()

    fireEvent.keyDown(window, { key: 'ArrowRight' })
    expect(onSelect).toHaveBeenCalledWith(second)

    onSelect.mockClear()
    view.rerender(<MediaPreviewDialog sessionId="chat-1" file={second} files={[first, second]} onSelect={onSelect} onClose={vi.fn()} />)
    fireEvent.keyDown(window, { key: 'ArrowLeft' })
    expect(onSelect).toHaveBeenCalledWith(first)
  })

  it('changes the resource URL when profiles reuse the same file ID', () => {
    const mediaURL = vi.fn((profileId: string, generation: number, sessionId: string, id: string) => `agentsdock-media://file/${profileId}/${generation}/${sessionId}/${id}`)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: { files: { mediaURL, open: vi.fn(), save: vi.fn() } } as unknown as AgentsDockAPI
    })
    const file: AgentFile = { id: 'same-file', filename: 'result.png', content_type: 'image/png' }
    render(<MediaPreviewDialog sessionId="chat-1" file={file} onClose={vi.fn()} />)

    expect(screen.getByRole('img', { name: 'result.png' })).toHaveAttribute('src', 'agentsdock-media://file/profile-a/0/chat-1/same-file')
    act(() => useAppStore.setState({ activeProfileId: 'profile-b' }))

    expect(screen.getByRole('img', { name: 'result.png' })).toHaveAttribute('src', 'agentsdock-media://file/profile-b/0/chat-1/same-file')
    expect(mediaURL).toHaveBeenCalledWith('profile-a', 0, 'chat-1', 'same-file')
    expect(mediaURL).toHaveBeenCalledWith('profile-b', 0, 'chat-1', 'same-file')
  })
})

describe('shared browser video controls', () => {
  afterEach(() => { cleanup(); resetTransientCloseStackForTests() })
  it('reuses playback, download and gallery controls without native workspace actions or dragging', () => {
    const blocked = vi.fn().mockRejectedValue(new Error('Native operation must not run'))
    const save = vi.fn().mockResolvedValue('browser-download')
    const mediaURL = vi.fn((_profile: string, _generation: number, _session: string, id: string) => `/interactive-chat/interactive_${'a'.repeat(32)}/media/${id}`)
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: true, native: { analyticsDisabled: true },
      files: { mediaURL, beginDrag: blocked, open: blocked, reveal: blocked, save },
      pins: { put: blocked, remove: blocked }
    } as unknown as AgentsDockAPI })
    useAppStore.setState({ activeProfileId: 'shared-chat', profileGeneration: 1, sessions: [{ id: 'shared-one', title: 'Synthetic shared chat', backend: 'codex' }] })
    const files = [1, 2].map(index => ({ id: `video_${index}.${'a'.repeat(64)}`, session_id: 'shared-one', filename: `clip-${index}.mp4`, content_type: 'video/mp4', size: 4096 }))
    const view = render(<MediaGrid files={files} sessionId="shared-one" onFind={blocked} profileScope={{ profileId: 'shared-chat', profileGeneration: 1, serverIdentity: 'synthetic-share' }} />)
    expect(view.container.querySelector('.media-tile')).toHaveAttribute('draggable', 'false')
    expect(view.container.querySelector('[data-native-file-drag]')).toBeNull()
    fireEvent.dragStart(view.container.querySelector('.media-tile')!)
    for (const name of ['Open in Editor', 'Show in Folder', 'Open', 'Pin file', 'Find in Chat']) expect(screen.queryByTitle(name)).toBeNull()
    fireEvent.click(screen.getAllByTitle('Download')[0])
    expect(save).toHaveBeenLastCalledWith('shared-one', files[0])
    fireEvent.click(view.container.querySelector('.media-preview')!)
    const player = document.querySelector('.media-dialog video')!
    expect(player).toHaveAttribute('src', `/interactive-chat/interactive_${'a'.repeat(32)}/media/${files[0].id}`)
    expect(player).toHaveAttribute('controls'); expect(player).toHaveAttribute('playsinline')
    expect(player).not.toHaveAttribute('controlslist', 'nodownload')
    fireEvent.click(screen.getByRole('button', { name: 'Download' }))
    expect(save).toHaveBeenCalledTimes(2)
    expect(screen.queryByRole('button', { name: 'Open' })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Next media' }))
    expect(document.querySelector('.media-dialog video')).toHaveAttribute('src', expect.stringContaining(files[1].id))
    fireEvent.keyDown(window, { key: 'ArrowLeft' })
    expect(document.querySelector('.media-dialog video')).toHaveAttribute('src', expect.stringContaining(files[0].id))
    fireEvent.click(screen.getByRole('button', { name: 'Close media preview' }))
    expect(document.querySelector('.media-dialog')).toBeNull()
    expect(blocked).not.toHaveBeenCalled()
  })
  it('downloads documents from their title or button instead of opening a native editor', () => {
    const save = vi.fn().mockResolvedValue('browser-download')
    const blocked = vi.fn().mockRejectedValue(new Error('Native operation must not run'))
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: true, files: { mediaURL: vi.fn(() => ''), save, open: blocked }
    } as unknown as AgentsDockAPI })
    const file = { id: `shared_file_YXR0YWNobWVudA.${'a'.repeat(64)}`, session_id: 'shared-one', filename: 'report.md', content_type: 'text/markdown', size: 12 }
    useAppStore.setState({ activeProfileId: 'shared-chat', profileGeneration: 1, sessions: [{ id: 'shared-one', title: 'Synthetic shared chat', backend: 'codex' }] })
    render(<MediaGrid files={[file]} sessionId="shared-one" profileScope={{ profileId: 'shared-chat', profileGeneration: 1, serverIdentity: 'synthetic-share' }} />)
    fireEvent.click(screen.getByRole('button', { name: /report\.md/ }))
    fireEvent.click(screen.getByTitle('Download'))
    expect(save).toHaveBeenCalledTimes(2)
    expect(save).toHaveBeenLastCalledWith('shared-one', file)
    expect(blocked).not.toHaveBeenCalled()
    expect(screen.queryByTitle('Open in Editor')).toBeNull()
  })
  it('keeps download-only image formats out of the shared preview gallery', () => {
    const files = [
      { id: 'previewable', filename: 'image.png', content_type: 'image/png', size: 12 },
      { id: 'download-only', filename: 'vector.svg', content_type: 'image/svg+xml', size: 20 }
    ]
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: true, files: { mediaURL: vi.fn((_profile, _generation, _session, id) => id === 'previewable' ? '/scoped/image' : ''), save: vi.fn() }
    } as unknown as AgentsDockAPI })
    useAppStore.setState({ activeProfileId: 'shared-chat', profileGeneration: 1 })
    render(<MediaPreviewDialog sessionId="shared-one" file={files[0]} files={files} onSelect={vi.fn()} onClose={vi.fn()} />)
    expect(screen.getByRole('img', { name: 'image.png' })).toHaveAttribute('src', '/scoped/image')
    expect(screen.queryByRole('button', { name: 'Next media' })).toBeNull()
    expect(screen.getByRole('button', { name: 'Download' })).toBeInTheDocument()
  })
})

describe('MediaGrid documents', () => {
  beforeEach(() => useAppStore.setState({
    activeProfileId: 'profile-a',
    sessions: [{
      id: 'chat-1',
      title: 'Chat',
      cwd: '/work/project',
      backend: 'codex'
    }]
  }))
  afterEach(() => {
    cleanup()
    useAppStore.setState({ sessions: [] })
  })

  it('uses a compact file row instead of an empty media canvas and exposes pinned state', () => {
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        files: {
          mediaURL: vi.fn(() => 'agentsdock-media://file/profile-a/report-1'),
          open: vi.fn(),
          save: vi.fn(),
          reveal: vi.fn()
        },
        pins: { put: vi.fn(), remove: vi.fn() }
      } as unknown as AgentsDockAPI
    })
    const file: AgentFile = { id: 'report-1', filename: 'status-report.md', content_type: 'text/markdown', size: 8192 }
    const view = render(<MediaGrid files={[file]} sessionId="chat-1" pinnedItemIds={new Set(['file:report-1'])} />)

    expect(view.container.querySelector('.media-file-row')).toBeInTheDocument()
    expect(view.container.querySelector('.media-preview')).not.toBeInTheDocument()
    expect(screen.getByTitle('Unpin file')).toHaveAttribute('aria-pressed', 'true')
    expect(screen.getByText('status-report.md')).toBeInTheDocument()
  })

  it('copies a file\'s absolute path on its server: where the agent wrote it, else the stored copy', async () => {
    const writeClipboard = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        files: { mediaURL: vi.fn(), open: vi.fn(), save: vi.fn(), reveal: vi.fn() },
        pins: { put: vi.fn(), remove: vi.fn() },
        native: { writeClipboard }
      } as unknown as AgentsDockAPI
    })
    const published: AgentFile = { id: 'published', filename: 'report.md', content_type: 'text/markdown', path: '/srv/state/files/published/report.md', source_path: '/work/project/report.md' }
    const uploaded: AgentFile = { id: 'uploaded', filename: 'notes.txt', content_type: 'text/plain', path: '/srv/state/files/uploaded/notes.txt' }
    render(<MediaGrid files={[published, uploaded]} sessionId="chat-1" />)

    const [first, second] = screen.getAllByRole('button', { name: 'Copy path' })
    fireEvent.click(first)
    await waitFor(() => expect(writeClipboard).toHaveBeenCalledWith('/work/project/report.md'))
    fireEvent.click(second)
    await waitFor(() => expect(writeClipboard).toHaveBeenLastCalledWith('/srv/state/files/uploaded/notes.txt'))
    expect(await screen.findAllByRole('button', { name: 'Path copied' })).not.toHaveLength(0)
  })

  it('keeps file metadata when pinning a document for later editor access', async () => {
    const put = vi.fn().mockResolvedValue([])
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        files: {
          mediaURL: vi.fn(),
          open: vi.fn(),
          save: vi.fn(),
          reveal: vi.fn()
        },
        pins: { put, remove: vi.fn() }
      } as unknown as AgentsDockAPI
    })
    const file: AgentFile = {
      id: 'source-pin',
      filename: 'policy_runner.py',
      title: 'Policy runner',
      content_type: 'text/x-python',
      path: '/server/files/source-pin/policy_runner.py',
      source_path: '/work/project/robot/control/policy_runner.py'
    }
    render(<MediaGrid files={[file]} sessionId="chat-1" />)

    fireEvent.click(screen.getByTitle('Pin file'))

    await waitFor(() => expect(put).toHaveBeenCalledWith(
      TEST_PIN_PROFILE_SCOPE,
      expect.objectContaining({
        fileId: file.id,
        fileSessionId: 'chat-1',
        filename: file.filename,
        content_type: file.content_type,
        path: file.path,
        source_path: file.source_path
      })
    ))
  })

  it('does not persist a file pin owned by another chat', async () => {
    const put = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        files: {
          mediaURL: vi.fn(),
          open: vi.fn(),
          save: vi.fn(),
          reveal: vi.fn()
        },
        pins: { put, remove: vi.fn() }
      } as unknown as AgentsDockAPI
    })
    const file: AgentFile = {
      id: 'foreign-source',
      session_id: 'chat-2',
      filename: 'foreign.py',
      content_type: 'text/x-python'
    }
    render(<MediaGrid files={[file]} sessionId="chat-1" />)

    fireEvent.click(screen.getByTitle('Pin file'))

    await waitFor(() => expect(put).not.toHaveBeenCalled())
  })

  it('previews an image whose upload metadata used the generic binary MIME type', async () => {
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        files: {
          mediaURL: vi.fn(() => 'agentsdock-media://file/profile-a/image-1'),
          open: vi.fn(),
          save: vi.fn(),
          reveal: vi.fn()
        },
        pins: { put: vi.fn(), remove: vi.fn() }
      } as unknown as AgentsDockAPI
    })
    const file: AgentFile = { id: 'image-1', filename: 'screen.png', content_type: 'application/octet-stream' }
    const view = render(<MediaGrid files={[file]} sessionId="chat-1" />)

    const tile = screen.getByRole('img', { name: 'screen.png' })
    await waitFor(() => expect(tile).toHaveAttribute('src', 'agentsdock-media://file/profile-a/image-1'))
    expect(view.container.querySelector('.media-preview')).toBeInTheDocument()
    expect(view.container.querySelector('.media-file-row')).not.toBeInTheDocument()
  })

  it('offers agent-generated workspace files directly to the editor', () => {
    const openExternally = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        files: {
          mediaURL: vi.fn(() => 'agentsdock-media://file/profile-a/source-1'),
          open: openExternally,
          save: vi.fn(),
          reveal: vi.fn()
        },
        pins: { put: vi.fn(), remove: vi.fn() }
      } as unknown as AgentsDockAPI
    })
    const file: AgentFile = {
      id: 'source-1',
      filename: 'policy_runner.py',
      source_path: '/work/project/robot/control/atlas_vla/policy_runner.py',
      content_type: 'application/octet-stream'
    }
    const open = vi.fn()
    window.addEventListener('agentsdock:open-agent-file', open)
    render(<MediaGrid files={[file]} sessionId="chat-1" />)

    expect(screen.getByTitle('Open in Editor')).toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: /policy_runner\.py/i }))

    expect(open).toHaveBeenCalledOnce()
    expect((open.mock.calls[0][0] as CustomEvent).detail).toEqual({
      sessionId: 'chat-1',
      file
    })
    expect(openExternally).not.toHaveBeenCalled()
    window.removeEventListener('agentsdock:open-agent-file', open)
  })

  it('offers text artifacts outside the workspace to the internal artifact viewer', () => {
    const openExternally = vi.fn()
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        files: {
          mediaURL: vi.fn(() => 'agentsdock-media://file/profile-a/source-2'),
          open: openExternally,
          save: vi.fn(),
          reveal: vi.fn()
        },
        pins: { put: vi.fn(), remove: vi.fn() }
      } as unknown as AgentsDockAPI
    })
    const file: AgentFile = {
      id: 'source-2',
      filename: 'notes.md',
      source_path: '/tmp/notes.md',
      content_type: 'text/markdown'
    }
    const open = vi.fn()
    window.addEventListener('agentsdock:open-agent-file', open)
    render(<MediaGrid files={[file]} sessionId="chat-1" />)

    expect(screen.getByTitle('Open in Editor')).toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: /notes\.md/i }))

    expect(open).toHaveBeenCalledOnce()
    expect((open.mock.calls[0][0] as CustomEvent).detail).toEqual({
      sessionId: 'chat-1',
      file
    })
    expect(openExternally).not.toHaveBeenCalled()
    window.removeEventListener('agentsdock:open-agent-file', open)
  })

  it('opens published .canvas.tsx artifacts in the Canvas pane and shows file extensions for titled archives', () => {
    const openExternally = vi.fn()
    const save = vi.fn().mockResolvedValue('/Users/me/Downloads/file')
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        files: {
          mediaURL: vi.fn(),
          open: openExternally,
          save,
          reveal: vi.fn()
        },
        pins: { put: vi.fn(), remove: vi.fn() }
      } as unknown as AgentsDockAPI
    })
    const canvasFile: AgentFile = {
      id: 'canvas-1',
      session_id: 'chat-1',
      filename: 'sim-scaling-handover.canvas.tsx',
      title: 'Sim Scaling Handover',
      size: 156_427,
      source_path: '/Users/me/.agentsdock/canvases/chat-1/sim-scaling-handover.canvas.tsx',
      content_type: 'application/octet-stream'
    }
    const zipFile: AgentFile = {
      id: 'zip-1',
      session_id: 'chat-1',
      filename: 'sim-scaling-evidence.zip',
      title: 'Sim Scaling Evidence',
      size: 15_147_203,
      content_type: 'application/octet-stream'
    }
    const openCanvas = vi.fn()
    const openEditor = vi.fn()
    window.addEventListener('agentsdock:open-canvas', openCanvas)
    window.addEventListener('agentsdock:open-agent-file', openEditor)
    render(<MediaGrid files={[canvasFile, zipFile]} sessionId="chat-1" />)

    expect(screen.getByText('Canvas · 152.8 KB')).toBeInTheDocument()
    expect(screen.getByText('ZIP · 14.4 MB')).toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: /Sim Scaling Handover/i }))

    expect(openCanvas).toHaveBeenCalledOnce()
    expect((openCanvas.mock.calls[0][0] as CustomEvent).detail).toEqual({
      sessionId: 'chat-1',
      path: canvasFile.source_path
    })
    expect(openEditor).not.toHaveBeenCalled()
    expect(openExternally).not.toHaveBeenCalled()
    window.removeEventListener('agentsdock:open-canvas', openCanvas)
    window.removeEventListener('agentsdock:open-agent-file', openEditor)
  })

  it('opens binary workspace artifacts like .pptx natively instead of routing them to the text editor', () => {
    const openExternally = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        files: {
          mediaURL: vi.fn(),
          open: openExternally,
          save: vi.fn(),
          reveal: vi.fn()
        },
        pins: { put: vi.fn(), remove: vi.fn() }
      } as unknown as AgentsDockAPI
    })
    const deckFile: AgentFile = {
      id: 'pptx-1',
      session_id: 'chat-1',
      filename: 'talk_v5.pptx',
      title: 'Keynote Deck',
      size: 35_127_296,
      source_path: '/work/project/talk_v5.pptx',
      content_type: 'application/vnd.openxmlformats-officedocument.presentationml.presentation'
    }
    const openEditor = vi.fn()
    window.addEventListener('agentsdock:open-agent-file', openEditor)
    render(<MediaGrid files={[deckFile]} sessionId="chat-1" />)

    expect(screen.queryByTitle('Open in Editor')).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: /Keynote Deck/i }))

    expect(openEditor).not.toHaveBeenCalled()
    expect(openExternally).toHaveBeenCalledWith('chat-1', deckFile)
    window.removeEventListener('agentsdock:open-agent-file', openEditor)
  })
})
