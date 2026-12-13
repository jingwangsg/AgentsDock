import { afterEach, describe, expect, it, vi } from 'vitest'
import type { AgentsDockAPI } from '@shared/ipc'
import type { NativeFileRef } from '@shared/types'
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
  it('falls back to stageClipboardFiles when paste files are empty, non-image under stubbed stageNativeFiles, or fail arrayBuffer read with matching changeCount', async () => {
    const staged: NativeFileRef[] = [{ path: '/tmp/native-shot.png', name: 'native-shot.png', size: 12, type: 'image/png' }]
    let currentChangeCount = 10
    const clipboardChangeCount = vi.fn(async () => currentChangeCount)
    const stageClipboardFiles = vi.fn(async (expected?: number | null) => {
      if (expected != null && expected !== currentChangeCount) {
        throw new Error('Clipboard changed while pasting. Please paste again.')
      }
      return staged
    })
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: false,
      files: {
        stageNativeFiles: vi.fn(async (files: File[]) => files.map(() => null)),
        stageNativeFile: vi.fn().mockResolvedValue(null),
        stageClipboardImage: vi.fn(),
        clipboardChangeCount,
        stageClipboardFiles
      }
    } as unknown as AgentsDockAPI })

    await expect(nativeFileRefsFromPaste([])).resolves.toEqual(staged)

    const noExt = new File(['png'], 'shot_no_ext', { type: '' })
    await expect(nativeFileRefsFromPaste([noExt])).resolves.toEqual(staged)

    const stale = new File([], 'missing.png', { type: 'image/png' })
    vi.spyOn(stale, 'arrayBuffer').mockRejectedValue(new Error('NotFoundError'))
    await expect(nativeFileRefsFromPaste([stale])).resolves.toEqual(staged)

    const untyped = [{ path: '/tmp/missing.png', name: 'missing.png', size: 12 }]
    stageClipboardFiles.mockResolvedValueOnce(untyped)
    await expect(nativeFileRefsFromPaste([stale])).resolves.toEqual(untyped)

    stageClipboardFiles.mockResolvedValueOnce([])
    await expect(nativeFileRefsFromPaste([stale])).rejects.toThrow(/Could not paste files|unhandled/i)
  })

  it('rejects native fallback and never returns B.pdf when clipboardChangeCount fails or returns null (R2-01)', async () => {
    const fileA = new File(['a'], 'A.pdf', { type: 'application/pdf' })
    const fileBRef = { path: '/tmp/B.pdf', name: 'B.pdf', size: 20, type: 'application/pdf' }
    const stageClipboardFiles = vi.fn(async () => [fileBRef])

    // Case 1: clipboardChangeCount rejects -> must never invoke stageClipboardFiles(null).
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: false,
      files: {
        stageNativeFiles: vi.fn(async (files: File[]) => files.map(() => null)),
        stageNativeFile: vi.fn().mockResolvedValue(null),
        stageClipboardImage: vi.fn(),
        clipboardChangeCount: vi.fn().mockRejectedValue(new Error('bridge timeout')),
        stageClipboardFiles
      }
    } as unknown as AgentsDockAPI })
    await expect(nativeFileRefsFromPaste([fileA])).rejects.toThrow(/Clipboard changed while pasting/i)
    await expect(nativeFileRefsFromPaste([])).rejects.toThrow(/Clipboard changed while pasting/i)
    expect(stageClipboardFiles).not.toHaveBeenCalled()

    // Case 2: clipboardChangeCount resolves to null (no paste-bound native snapshot) -> never read live clipboard.
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: false,
      files: {
        stageNativeFiles: vi.fn(async (files: File[]) => files.map(() => null)),
        stageNativeFile: vi.fn().mockResolvedValue(null),
        stageClipboardImage: vi.fn(),
        clipboardChangeCount: vi.fn().mockResolvedValue(null),
        stageClipboardFiles
      }
    } as unknown as AgentsDockAPI })
    await expect(nativeFileRefsFromPaste([fileA])).rejects.toThrow(/Clipboard changed while pasting/i)
    expect(stageClipboardFiles).not.toHaveBeenCalled()

    // Case 3: clipboardChangeCount returns count 1 while clipboard already changed to B.pdf (count 2)
    // OR even if fallback somehow returned B.pdf for A.pdf, filename validation also rejects B.pdf.
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: false,
      files: {
        stageNativeFiles: vi.fn(async (files: File[]) => files.map(() => null)),
        stageNativeFile: vi.fn().mockResolvedValue(null),
        stageClipboardImage: vi.fn(),
        clipboardChangeCount: vi.fn().mockResolvedValue(1),
        stageClipboardFiles: vi.fn(async () => [fileBRef])
      }
    } as unknown as AgentsDockAPI })
    await expect(nativeFileRefsFromPaste([fileA])).rejects.toThrow(/A\.pdf/)
  })

  it('rejects partial, duplicate, or extra native fallback results across pure-image and mixed batches (R2-15)', async () => {
    const makeFailingImg = (name: string) => {
      const f = new File([], name, { type: 'image/png' })
      vi.spyOn(f, 'arrayBuffer').mockRejectedValue(new Error('NotFoundError'))
      return f
    }
    const stageClipboardFiles = vi.fn()
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: false,
      files: {
        stageNativeFiles: vi.fn(async (files: File[]) => files.map(() => null)),
        stageNativeFile: vi.fn().mockResolvedValue(null),
        stageClipboardImage: vi.fn(async (_buf: ArrayBuffer, name: string, type: string) => ({
          path: `/tmp/${name}`, name, size: 5, type
        })),
        clipboardChangeCount: vi.fn().mockResolvedValue(12),
        stageClipboardFiles
      }
    } as unknown as AgentsDockAPI })

    // Pure-image batch [A.png, B.png] where B.png fails arrayBuffer and native returns only [A.png].
    const imgA = new File(['a'], 'A.png', { type: 'image/png' })
    const imgBFail = makeFailingImg('B.png')
    const generated = ['a', 'b'].map(prefix => {
      const name = prefix.repeat(32) + '_image.png'
      return { path: '/tmp/staged/' + name, name, size: 5, type: 'image/png' }
    })
    stageClipboardFiles.mockResolvedValueOnce(generated)
    await expect(nativeFileRefsFromPaste([makeFailingImg('A.png'), imgBFail])).resolves.toEqual(generated)
    stageClipboardFiles.mockResolvedValueOnce([generated[0], { ...generated[0], path: '/other/' + generated[0].name }])
    await expect(nativeFileRefsFromPaste([imgA, imgBFail])).rejects.toThrow(/duplicate|unhandled/i)
    stageClipboardFiles.mockResolvedValueOnce([generated[0], { ...generated[1], type: 'application/pdf' }])
    await expect(nativeFileRefsFromPaste([imgA, imgBFail])).rejects.toThrow(/unhandled/i)
    stageClipboardFiles.mockResolvedValueOnce([
      { path: '/tmp/A.png', name: 'A.png', size: 5, type: 'image/png' }
    ])
    await expect(nativeFileRefsFromPaste([imgA, imgBFail])).rejects.toThrow(/B\.png/)

    // Duplicate staged path [A.png, A.png] must reject.
    stageClipboardFiles.mockResolvedValueOnce([
      { path: '/tmp/A.png', name: 'A.png', size: 5, type: 'image/png' },
      { path: '/tmp/A.png', name: 'A.png', size: 5, type: 'image/png' }
    ])
    await expect(nativeFileRefsFromPaste([imgA, makeFailingImg('B.png')])).rejects.toThrow(/duplicate/i)

    // Extra unexpected file [A.png, B.png, C.png] must reject.
    stageClipboardFiles.mockResolvedValueOnce([
      { path: '/tmp/A.png', name: 'A.png', size: 5, type: 'image/png' },
      { path: '/tmp/B.png', name: 'B.png', size: 5, type: 'image/png' },
      { path: '/tmp/C.png', name: 'C.png', size: 5, type: 'image/png' }
    ])
    await expect(nativeFileRefsFromPaste([imgA, makeFailingImg('B.png')])).rejects.toThrow(/extra/i)
  })

  it('never returns a newly copied clipboard file B when delayed paste A fails arrayBuffer read (R1-01)', async () => {
    let clipboardItems = [{ path: '/tmp/A.png', name: 'A.png', size: 10, type: 'image/png' }]
    let changeCount = 1
    let rejectRead!: (err: Error) => void
    const delayedFile = new File([], 'A.png', { type: 'image/png' })
    vi.spyOn(delayedFile, 'arrayBuffer').mockImplementation(() => new Promise((_, reject) => { rejectRead = reject }))

    const stageClipboardFiles = vi.fn(async (expected?: number | null) => {
      if (expected != null && expected !== changeCount) {
        throw new Error('Clipboard changed while pasting. Please paste again.')
      }
      return clipboardItems
    })
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: false,
      files: {
        stageNativeFiles: vi.fn(async (files: File[]) => files.map(() => null)),
        stageNativeFile: vi.fn().mockResolvedValue(null),
        stageClipboardImage: vi.fn(),
        clipboardChangeCount: vi.fn(async () => changeCount),
        stageClipboardFiles
      }
    } as unknown as AgentsDockAPI })

    const pastePromise = nativeFileRefsFromPaste([delayedFile])
    await Promise.resolve()
    await Promise.resolve()
    // User copies file B before delayed read of A fails.
    clipboardItems = [{ path: '/tmp/B.pdf', name: 'B.pdf', size: 20, type: 'application/pdf' }]
    changeCount = 2
    rejectRead(new Error('NotFoundError'))

    await expect(pastePromise).rejects.toThrow(/Clipboard changed while pasting/i)
    expect(stageClipboardFiles).toHaveBeenCalledWith(1)

    // Even when a bridge lacks clipboardChangeCount, never call unguarded stageClipboardFiles after async failure.
    const unguardedFallback = vi.fn(async () => clipboardItems)
    let rejectUnguarded!: (err: Error) => void
    const delayedUnguarded = new File([], 'A.png', { type: 'image/png' })
    vi.spyOn(delayedUnguarded, 'arrayBuffer').mockImplementation(() => new Promise((_, reject) => { rejectUnguarded = reject }))
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: false,
      files: {
        stageNativeFiles: vi.fn(async (files: File[]) => files.map(() => null)),
        stageNativeFile: vi.fn().mockResolvedValue(null),
        stageClipboardImage: vi.fn(),
        stageClipboardFiles: unguardedFallback
      }
    } as unknown as AgentsDockAPI })
    const unguardedPromise = nativeFileRefsFromPaste([delayedUnguarded])
    await Promise.resolve()
    await Promise.resolve()
    rejectUnguarded(new Error('NotFoundError'))
    await expect(unguardedPromise).rejects.toThrow('NotFoundError')
    expect(unguardedFallback).not.toHaveBeenCalled()
  })

  it('preserves full mixed PNG+PDF paste batch without duplicates and reports missing items on partial fallback (R1-15)', async () => {
    const stageClipboardImage = vi.fn()
    const stageClipboardFiles = vi.fn().mockResolvedValue([
      { path: '/tmp/A.png', name: 'A.png', size: 10, type: 'image/png' },
      { path: '/tmp/B.pdf', name: 'B.pdf', size: 20, type: 'application/pdf' }
    ])
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: {
      sharedChat: false,
      files: {
        stageNativeFiles: vi.fn(async (files: File[]) => files.map(() => null)),
        stageNativeFile: vi.fn().mockResolvedValue(null),
        stageClipboardImage,
        clipboardChangeCount: vi.fn(async () => 42),
        stageClipboardFiles
      }
    } as unknown as AgentsDockAPI })
    const batch = [
      new File(['png'], 'A.png', { type: 'image/png' }),
      new File(['pdf'], 'B.pdf', { type: 'application/pdf' })
    ]

    await expect(nativeFileRefsFromPaste(batch)).resolves.toEqual([
      expect.objectContaining({ path: '/tmp/A.png', type: 'image/png' }),
      expect.objectContaining({ path: '/tmp/B.pdf', type: 'application/pdf' })
    ])
    expect(stageClipboardImage).not.toHaveBeenCalled()
    expect(stageClipboardFiles).toHaveBeenCalledWith(42)

    stageClipboardFiles.mockResolvedValueOnce([
      { path: '/tmp/A.png', name: 'A.png', size: 10, type: 'image/png' }
    ])
    await expect(nativeFileRefsFromPaste(batch)).rejects.toThrow(/B\.pdf/)
  })
})
