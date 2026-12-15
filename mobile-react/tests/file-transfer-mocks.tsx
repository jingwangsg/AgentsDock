import { createElement } from 'react'
export * from './component-mocks/react-native'
export const KeyboardAvoidingView = 'KeyboardAvoidingView'
export const AccessibilityInfo = { announceForAccessibility(_message: string) {} }
export let testWidth = 390
export function setTestWidth(width: number) { testWidth = width }
export const useWindowDimensions = () => ({ width: testWidth, height: 1024, scale: 2, fontScale: 1 })
export const Paths = { cache: 'file:///synthetic-cache' }
export const cacheDirectory = 'file:///synthetic-cache/'
const data = new Map<string, number>()
const contents = new Map<string, string>()
const directories = new Set<string>()
const encodeExpoJoinSegment = (segment: string) => segment.replace(/%/g, '%25').replace(/ /g, '%20').replace(/\?/g, '%3F').replace(/#/g, '%23')
const pathFor = (parts: Array<string | { uri: string }>) => {
  const raw = parts.map((part, index) => (typeof part === 'string' ? part : part.uri).replace(index ? /^\/+|\/+$/g : /\/+$/g, ''))
  if (raw.length > 1 && raw[0].startsWith('file://')) return [raw[0], ...raw.slice(1).map(encodeExpoJoinSegment)].join('/')
  return raw.join('/')
}
// Mirrors Android java.net.URI.create() in expo-file-system JavaFile.kt.
function assertValidAndroidFileUri(uri: string) {
  if (!uri.startsWith('file://')) return
  const path = uri.slice('file://'.length)
  for (let i = 0; i < path.length; i += 1) {
    const ch = path[i]
    if (ch === '%') {
      if (!/^[0-9A-Fa-f]{2}$/.test(path.slice(i + 1, i + 3))) {
        throw new Error(`Malformed escape pair at index ${'file://'.length + i}: ${uri}`)
      }
      i += 2
      continue
    }
    if (!/^[A-Za-z0-9\-_.!~*'():@&=+$,;/]$/.test(ch)) {
      throw new Error(`Illegal character in path at index ${'file://'.length + i}: ${uri}`)
    }
  }
}
export const nativeTransfer = {
  pickerCalls: 0,
  downloads: [] as Array<{ url: string; file: File; options: { headers?: Record<string, string>; signal?: AbortSignal; idempotent?: boolean; onProgress?: (progress: { bytesWritten: number; totalBytes: number }) => void } }>,
  shares: [] as string[],
  moves: [] as Array<{ from: string; to: string }>,
  copies: [] as Array<{ from: string; to: string; overwrite?: boolean; directoryTarget: boolean }>,
  deleted: [] as string[],
  picker: async () => new Directory('file:///user-selected-folder'),
  download: async (file: File, _url?: string, _options?: { headers?: Record<string, string>; signal?: AbortSignal; idempotent?: boolean; onProgress?: (progress: { bytesWritten: number; totalBytes: number }) => void }) => { data.set(file.uri, 100); return file },
  copy: async (_source: File, _destination: File) => {},
  sharingAvailable: true,
  share: async () => {},
  reset() {
    this.pickerCalls = 0; this.downloads = []; this.shares = []; this.moves = []; this.copies = []; this.deleted = []
    data.clear(); contents.clear(); directories.clear()
    this.picker = async () => new Directory('file:///user-selected-folder')
    this.download = async file => { data.set(file.uri, 100); return file }
    this.copy = async () => {}
    this.sharingAvailable = true; this.share = async () => {}
  },
  put(uri: string, bytes: number) { data.set(uri, bytes) },
  putText(uri: string, text: string) { contents.set(uri, text); data.set(uri, new TextEncoder().encode(text).byteLength) },
  files() { return new Map(data) },
}
export class Directory {
  uri: string
  constructor(...parts: Array<string | { uri: string }>) { this.uri = pathFor(parts) }
  static async pickDirectoryAsync() { nativeTransfer.pickerCalls += 1; return nativeTransfer.picker() }
  get name() {
    const raw = this.uri.split('/').at(-1)!
    if (!this.uri.startsWith('file://')) return raw
    try { return decodeURIComponent(raw) } catch { return raw }
  }
  create() { directories.add(this.uri) }
  list(): Array<Directory | File> {
    const child = (uri: string) => uri.slice(0, uri.lastIndexOf('/')) === this.uri
    return [...[...directories].filter(child).map(uri => new Directory(uri)), ...[...data.keys()].filter(child).map(uri => new File(uri))]
  }
  delete() {
    nativeTransfer.deleted.push(this.uri)
    directories.delete(this.uri)
    for (const uri of data.keys()) if (uri.startsWith(`${this.uri}/`)) { data.delete(uri); contents.delete(uri) }
  }
}
export class File {
  uri: string
  constructor(...parts: Array<string | { uri: string }>) { this.uri = pathFor(parts) }
  get name() {
    const raw = this.uri.split('/').at(-1)!
    if (!this.uri.startsWith('file://')) return raw
    try { return decodeURIComponent(raw) } catch { return raw }
  }
  get parentDirectory() { return new Directory(this.uri.slice(0, this.uri.lastIndexOf('/'))) }
  get exists() { return data.has(this.uri) }
  get size() { return data.get(this.uri) ?? null }
  async text() { return contents.get(this.uri) ?? '' }
  delete() {
    nativeTransfer.deleted.push(this.uri)
    data.delete(this.uri)
    contents.delete(this.uri)
  }
  rename(name: string) {
    // Mirrors Expo Android FileSystemPath.kt: Uri.withAppendedPath leaves spaces unencoded.
    const old = this.uri
    this.uri = `${this.parentDirectory.uri.replace(/\/+$/, '')}/${name.replace(/^\/+|\/+$/g, '')}`
    const size = data.get(old)
    const text = contents.get(old)
    data.delete(old)
    contents.delete(old)
    if (size != null) data.set(this.uri, size)
    if (text != null) contents.set(this.uri, text)
  }
  async move(target: File) {
    assertValidAndroidFileUri(this.uri)
    assertValidAndroidFileUri(target.uri)
    const old = this.uri
    nativeTransfer.moves.push({ from: old, to: target.uri })
    const size = data.get(old)
    const text = contents.get(old)
    data.delete(old)
    contents.delete(old)
    this.uri = target.uri
    if (size != null) data.set(this.uri, size)
    if (text != null) contents.set(this.uri, text)
  }
  static async downloadFileAsync(url: string, file: File, options: { headers?: Record<string, string>; signal?: AbortSignal; idempotent?: boolean; onProgress?: (progress: { bytesWritten: number; totalBytes: number }) => void }) {
    assertValidAndroidFileUri(file.uri)
    nativeTransfer.downloads.push({ url, file, options })
    return nativeTransfer.download(file, url, options)
  }
  async copy(target: File | Directory, options: { overwrite?: boolean } = {}) {
    assertValidAndroidFileUri(this.uri)
    const destination = target instanceof Directory
      ? new File(`${target.uri.replace(/\/+$/, '')}/${target.uri.startsWith('file://') ? encodeURIComponent(this.name) : this.name}`)
      : target
    assertValidAndroidFileUri(destination.uri)
    nativeTransfer.copies.push({ from: this.uri, to: destination.uri, overwrite: options.overwrite, directoryTarget: target instanceof Directory })
    await nativeTransfer.copy(this, destination)
    if (destination.exists && !options.overwrite) throw new Error('File already exists')
    data.set(destination.uri, this.size ?? 0)
  }
}
export async function isAvailableAsync() { return nativeTransfer.sharingAvailable }
export async function shareAsync(uri: string) { assertValidAndroidFileUri(uri); nativeTransfer.shares.push(uri); await nativeTransfer.share() }
export async function deleteAsync() {}
export async function getInfoAsync() { return { exists: false } }
export async function downloadAsync() { throw new Error('Legacy transfer must not run in these tests') }
export const clipboardWrites: string[] = []
export async function setStringAsync(value: string) { clipboardWrites.push(value) }
export const NotificationFeedbackType = { Success: 'success', Error: 'error' }
export async function notificationAsync() {}
export function FlashList({ data: items = [], renderItem, ListEmptyComponent }: any) { return createElement('List', {}, items.length ? items.map((item: any, index: number) => createElement('Row', { key: index }, renderItem({ item, index }))) : ListEmptyComponent) }
// Preview engines and native pixels are outside this transfer test. Keep their
// public fallback Download callback so that production viewer routing runs.
export const previewProps: {
  loadText?: (limit: number, options?: { signal?: AbortSignal; onProgress?: (progress: { loadedBytes: number; totalBytes: number | null; bytesPerSecond: number | null; label?: string }) => void }) => Promise<{ content: string; truncated: boolean }>
  loadLocalPreview?: () => Promise<string>
  previewURL?: string
  headers?: Record<string, string>
} = {}
export function FilePreview({ onDownload, loadText, loadLocalPreview, previewURL, headers }: any) {
  previewProps.loadText = loadText
  previewProps.loadLocalPreview = loadLocalPreview
  previewProps.previewURL = previewURL
  previewProps.headers = headers
  return createElement('Pressable', { testID: 'preview-fallback-download', onPress: onDownload })
}
export function ArtifactVideoPlayer({ onDownload }: any) { return createElement('Pressable', { testID: 'video-fallback-download', onPress: onDownload }) }
export function VideoThumbnailLoader() { return null }
export function useTextPrompt() { return { promptText: async () => null, textPromptDialog: null } }
