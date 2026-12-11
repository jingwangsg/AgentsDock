import { afterEach, describe, expect, it, vi } from 'vitest'
import type { AgentsDockAPI } from '@shared/ipc'
import {
  clipboardFiles,
  nativeFileRefsFromFiles,
  nativeFileRefsFromPaste,
  shouldFallbackToNativeClipboardFiles
} from './native-files'

const previousAPI = window.agentsDock
afterEach(() => { Object.defineProperty(window, 'agentsDock', { configurable: true, value: previousAPI }) })

function bridge(sharedChat: boolean) {
  const stageNativeFile = vi.fn(async (file: File) => ({ path: `synthetic:${file.name}`, name: file.name, size: file.size, type: file.type }))
  Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
    sharedChat, files: { stageNativeFile, stageClipboardImage: vi.fn() }
  } as unknown as AgentsDockAPI })
  return stageNativeFile
}

describe('native file selection', () => {
  it('stages every File from a shared drop without a separate attachment count limit', async () => {
    const stage = bridge(true)
    const files = Array.from({ length: 5 }, (_, index) => new File(['synthetic'], `file-${index}.txt`))
    await expect(nativeFileRefsFromFiles(files)).resolves.toHaveLength(5)
    expect(stage).toHaveBeenCalledTimes(5)
    for (const file of files) expect(stage).toHaveBeenCalledWith(file)
  })
  it('passes shared dropped files larger than 8 MiB into the normal upload path', async () => {
    const stage = bridge(true)
    const oversized = new File(['synthetic'], 'large.txt')
    Object.defineProperty(oversized, 'size', { value: 8 * 1024 * 1024 + 1 })
    await expect(nativeFileRefsFromFiles([new File(['synthetic'], 'small.txt'), oversized])).resolves.toHaveLength(2)
    expect(stage).toHaveBeenCalledWith(oversized)
  })
  it('preserves the desktop staging path without the shared-browser count limit', async () => {
    const stage = bridge(false)
    const files = Array.from({ length: 5 }, (_, index) => new File(['synthetic'], `native-${index}.txt`))
    expect(await nativeFileRefsFromFiles(files)).toHaveLength(5)
    expect(stage).toHaveBeenCalledTimes(5)
  })
  it('uses one atomic native batch when the desktop preload provides it', async () => {
    const stageNativeFiles = vi.fn(async (files: File[]) => files.map(file => ({
      path: `/tmp/${file.name}`, name: file.name, size: file.size, type: file.type
    })))
    const stageClipboardImage = vi.fn()
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: false,
      files: { stageNativeFiles, stageNativeFile: vi.fn(), stageClipboardImage }
    } as unknown as AgentsDockAPI })
    const files = [
      new File(['image'], 'photo.png', { type: 'image/png' }),
      new File(['video'], 'movie.mp4', { type: 'video/mp4' })
    ]

    await expect(nativeFileRefsFromFiles(files)).resolves.toEqual([
      expect.objectContaining({ path: '/tmp/photo.png', type: 'image/png' }),
      expect.objectContaining({ path: '/tmp/movie.mp4', type: 'video/mp4' })
    ])
    expect(stageNativeFiles).toHaveBeenCalledExactlyOnceWith(files)
    expect(stageClipboardImage).not.toHaveBeenCalled()
  })
  it('extracts clipboard files from DataTransfer.items when DataTransfer.files is empty', () => {
    const file = new File(['png'], 'from-items.png', { type: 'image/png' })
    const data = {
      files: [],
      items: [
        { kind: 'string', getAsFile: () => null },
        { kind: 'file', getAsFile: () => file }
      ]
    } as unknown as DataTransfer
    expect(clipboardFiles(data)).toEqual([file])
  })
  it('triggers native clipboard fallback only when bridge exposes stageClipboardFiles and paste is non-text or carries Files', () => {
    const stageClipboardFiles = vi.fn().mockResolvedValue([])
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: false,
      files: { stageNativeFile: vi.fn(), stageClipboardImage: vi.fn(), stageClipboardFiles }
    } as unknown as AgentsDockAPI })

    expect(shouldFallbackToNativeClipboardFiles({ types: ['text/plain'] } as unknown as DataTransfer, 'hello')).toBe(false)
    expect(shouldFallbackToNativeClipboardFiles({ types: ['text/html'] } as unknown as DataTransfer, '')).toBe(true)
    expect(shouldFallbackToNativeClipboardFiles({ types: ['Files'] } as unknown as DataTransfer, 'shot.png')).toBe(true)

    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: true,
      files: { stageNativeFile: vi.fn(), stageClipboardImage: vi.fn(), stageClipboardFiles }
    } as unknown as AgentsDockAPI })
    expect(shouldFallbackToNativeClipboardFiles({ types: ['Files'] } as unknown as DataTransfer, '')).toBe(false)
  })
  it('falls back to stageClipboardFiles when paste files are empty, non-image under stubbed stageNativeFiles, or fail arrayBuffer read', async () => {
    const staged = [{ path: '/tmp/native-shot.png', name: 'native-shot.png', size: 12, type: 'image/png' }]
    const stageClipboardFiles = vi.fn().mockResolvedValue(staged)
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: false,
      files: {
        stageNativeFiles: vi.fn(async (files: File[]) => files.map(() => null)),
        stageNativeFile: vi.fn().mockResolvedValue(null),
        stageClipboardImage: vi.fn(),
        stageClipboardFiles
      }
    } as unknown as AgentsDockAPI })

    await expect(nativeFileRefsFromPaste([])).resolves.toEqual(staged)

    const noExt = new File(['png'], 'shot_no_ext', { type: '' })
    await expect(nativeFileRefsFromPaste([noExt])).resolves.toEqual(staged)

    const stale = new File([], 'missing.png', { type: 'image/png' })
    vi.spyOn(stale, 'arrayBuffer').mockRejectedValue(new Error('NotFoundError'))
    await expect(nativeFileRefsFromPaste([stale])).resolves.toEqual(staged)

    stageClipboardFiles.mockResolvedValueOnce([])
    await expect(nativeFileRefsFromPaste([stale])).rejects.toThrow('NotFoundError')
  })
})
