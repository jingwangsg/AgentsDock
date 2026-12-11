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

export async function nativeFileRefsFromPaste(files: FileList | File[]): Promise<NativeFileRef[]> {
  const selection = Array.from(files)
  const nativeFallback = !window.agentsDock?.sharedChat && typeof window.agentsDock?.files?.stageClipboardFiles === 'function'
    ? window.agentsDock.files.stageClipboardFiles
    : null
  if (selection.length) {
    try {
      const refs = await nativeFileRefsFromFiles(selection)
      if (refs.length || !nativeFallback) return refs
      return await nativeFallback()
    } catch (error) {
      if (nativeFallback) {
        try {
          const fallback = await nativeFallback()
          if (fallback.length) return fallback
        } catch {
          // Keep the original staging error if native clipboard fallback also fails.
        }
      }
      throw error
    }
  }
  return nativeFallback ? await nativeFallback() : []
}
