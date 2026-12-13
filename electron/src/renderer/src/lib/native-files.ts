import type { NativeFileRef } from '@shared/types'

export function clipboardFiles(data: DataTransfer | null): File[] {
  if (!data) return []
  if (data.files?.length) return Array.from(data.files)
  const items = Array.from(data.items ?? [])
  const extracted: File[] = []
  for (const item of items) {
    if (item.kind !== 'file') continue
    const file = item.getAsFile()
    if (file) extracted.push(file)
  }
  return extracted
}

export function shouldFallbackToNativeClipboardFiles(data: DataTransfer | null, pastedText: string): boolean {
  if (window.agentsDock?.sharedChat || typeof window.agentsDock?.files?.stageClipboardFiles !== 'function') return false
  if (Array.from(data?.types ?? []).includes('Files')) return true
  return pastedText.length === 0
}

export async function nativeFileRefsFromFiles(files: FileList | File[]): Promise<NativeFileRef[]> {
  const selection = Array.from(files)
  // Shared-chat methods use an unsupported-action proxy for missing entries;
  // only the desktop preload can advertise native selection batches.
  const nativeSelections = !window.agentsDock.sharedChat && window.agentsDock.files.stageNativeFiles
    ? await window.agentsDock.files.stageNativeFiles(selection)
    : await Promise.all(selection.map(file => window.agentsDock.files.stageNativeFile(file)))
  const refs: NativeFileRef[] = []
  for (const [index, file] of selection.entries()) {
    const native = nativeSelections[index]
    if (native) refs.push({ ...native, type: native.type || file.type })
    else if (file.type.startsWith('image/')) refs.push(await window.agentsDock.files.stageClipboardImage(await file.arrayBuffer(), file.name, file.type))
  }
  return refs
}

const CLIPBOARD_CHANGED_ERROR = 'Clipboard changed while pasting. Please paste again.'

function validateNativeClipboardBatch(selection: File[], fallback: NativeFileRef[]): NativeFileRef[] {
  if (!fallback.length) {
    throw new Error(`Could not paste files (unhandled: ${selection.map(f => f.name || 'unnamed file').join(', ')})`)
  }
  const seenPaths = new Set<string>()
  for (const ref of fallback) {
    if (!ref.path || seenPaths.has(ref.path)) {
      throw new Error('Could not paste all files cleanly (duplicate staged file). Please paste again.')
    }
    seenPaths.add(ref.path)
  }
  const stagedCounts = new Map<string, number>()
  for (const ref of fallback) {
    const key = (ref.name || ref.path.split('/').at(-1) || '').toLowerCase()
    if (key) stagedCounts.set(key, (stagedCounts.get(key) ?? 0) + 1)
  }
  const missing: string[] = []
  for (const file of selection) {
    const key = (file.name || '').toLowerCase()
    const remaining = key ? (stagedCounts.get(key) ?? 0) : 0
    if (remaining > 0) stagedCounts.set(key, remaining - 1)
    else missing.push(file.name || 'unnamed file')
  }
  if (fallback.length < selection.length) {
    const failedNames = missing.length ? missing : selection.map(f => f.name || 'unnamed file')
    throw new Error(`Could not paste all files (unhandled: ${failedNames.join(', ')})`)
  }
  if (fallback.length > selection.length) {
    throw new Error('Could not paste all files cleanly (unexpected extra clipboard files). Please paste again.')
  }
  if (!missing.length) return fallback
  // WKWebView supplies placeholder names for raw images. Each native image is staged
  // under a distinct UUID before the desktop host canonicalizes the file path.
  const imageIds = new Set<string>()
  const syntheticImages = selection.every(file => file.type.startsWith('image/') || (selection.length === 1 && !file.type))
    && fallback.every(ref => {
      if (!ref.type?.startsWith('image/')) return false
      if (selection.length === 1) return true
      const id = /\/staged\/([0-9a-f]{32})_[^/]+$/.exec(ref.path)?.[1]
      if (!id || imageIds.has(id)) return false
      imageIds.add(id)
      return true
    })
  if (!syntheticImages) {
    throw new Error(`Could not paste all files (unhandled: ${missing.join(', ')})`)
  }
  return fallback
}

export async function nativeFileRefsFromPaste(files: FileList | File[]): Promise<NativeFileRef[]> {
  const selection = Array.from(files)
  const nativeFallback = !window.agentsDock?.sharedChat && typeof window.agentsDock?.files?.stageClipboardFiles === 'function'
    ? window.agentsDock.files.stageClipboardFiles
    : null
  const hasChangeCountBridge = Boolean(nativeFallback && typeof window.agentsDock?.files?.clipboardChangeCount === 'function')
  // Capture the paste-bound pasteboard changeCount synchronously at paste entry (before any
  // async file read). Never fall back to live clipboard if no valid snapshot token is returned.
  let changeCountPromise: Promise<number | null> | null = null
  if (hasChangeCountBridge) {
    try {
      changeCountPromise = Promise.resolve(window.agentsDock.files.clipboardChangeCount!())
        .then(value => (typeof value === 'number' && Number.isFinite(value) ? value : null))
        .catch(() => null)
    } catch {
      changeCountPromise = Promise.resolve(null)
    }
  }
  const requireExpectedChangeCount = async (): Promise<number | null> => {
    if (!changeCountPromise) return null
    return await changeCountPromise
  }

  if (!selection.length) {
    if (!nativeFallback) return []
    const expectedChangeCount = await requireExpectedChangeCount()
    if (expectedChangeCount == null) throw new Error(CLIPBOARD_CHANGED_ERROR)
    return await nativeFallback(expectedChangeCount)
  }

  const nativeSelections = !window.agentsDock.sharedChat && window.agentsDock.files.stageNativeFiles
    ? await window.agentsDock.files.stageNativeFiles(selection)
    : await Promise.all(selection.map(file => window.agentsDock.files.stageNativeFile(file)))

  const unresolvedNonImages: File[] = []
  for (const [index, file] of selection.entries()) {
    if (!nativeSelections[index] && !file.type.startsWith('image/')) {
      unresolvedNonImages.push(file)
    }
  }

  if (unresolvedNonImages.length > 0) {
    if (nativeFallback) {
      const expectedChangeCount = await requireExpectedChangeCount()
      if (expectedChangeCount == null) throw new Error(CLIPBOARD_CHANGED_ERROR)
      const fallback = await nativeFallback(expectedChangeCount)
      return validateNativeClipboardBatch(selection, fallback)
    }
    throw new Error(`Could not paste unsupported files: ${unresolvedNonImages.map(f => f.name || 'unnamed file').join(', ')}`)
  }

  try {
    const refs: NativeFileRef[] = []
    for (const [index, file] of selection.entries()) {
      const native = nativeSelections[index]
      if (native) refs.push({ ...native, type: native.type || file.type })
      else refs.push(await window.agentsDock.files.stageClipboardImage(await file.arrayBuffer(), file.name, file.type))
    }
    return refs
  } catch (error) {
    // Only fall back to native clipboard after an async read failure when we hold a
    // valid paste-bound changeCount token; otherwise never read the live clipboard.
    const expectedChangeCount = await requireExpectedChangeCount()
    if (nativeFallback && expectedChangeCount != null) {
      const fallback = await nativeFallback(expectedChangeCount)
      return validateNativeClipboardBatch(selection, fallback)
    }
    if (nativeFallback && hasChangeCountBridge) {
      throw new Error(CLIPBOARD_CHANGED_ERROR)
    }
    throw error
  }
}
