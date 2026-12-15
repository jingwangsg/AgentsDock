import assert from 'node:assert/strict'
import { act, create, type ReactTestInstance } from 'react-test-renderer'
import { MediaGrid } from '../src/components/MediaGrid'
import { ChatOutputsPanel } from '../src/components/ChatOutputsPanel'
import { DeferredLoadBoundary } from '../src/components/DeferredLoadBoundary'
import { AbsoluteFileViewerModal } from '../src/components/file-viewer/AbsoluteFileViewerModal'
import { ArtifactFileViewerModal } from '../src/components/file-viewer/ArtifactFileViewerModal'
import { WorkspaceFileViewerModal } from '../src/components/file-viewer/WorkspaceFileViewerModal'
import { FileViewerContext, useFileViewer } from '../src/components/file-viewer/FileViewerContext'
import { FileViewerProvider } from '../src/components/file-viewer/FileViewerHost'
import { useFileTransfer } from '../src/components/file-viewer/useFileTransfer'
import { FileTransferNotice } from '../src/components/file-viewer/FileTransferNotice'
import { Alert, AppState, DeviceEventEmitter, Directory, File, Platform, VideoThumbnailLoader, clipboardWrites, nativeTransfer, previewProps, setTestWidth } from './file-transfer-mocks'
import { OPEN_CANVAS_EVENT, type OpenCanvasRequest } from '../src/lib/canvas-links'
import { resetComponentStore, setTestClient, useAppStore } from './component-mocks/app-store'
import type { AgentFile, CanvasSummary, Event, WorkspaceInfo } from '../src/types'

function deferred<T>() {
  let resolve!: (value: T) => void
  let reject!: (cause: unknown) => void
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no })
  return { promise, resolve, reject }
}
const insets = { top: 30, bottom: 20, left: 0, right: 0 }
const viewerContext = { viewerActive: false, openArtifacts() {}, openWorkspace() {}, closeViewer() {}, setPresentationBlocked() {} }
const workspaceEntry = { name: 'report.txt', path: 'folder/report.txt', kind: 'file' as const, size: 100 }
const baseFile: AgentFile = { id: 'file/one', session_id: 'session-a', filename: 'report.txt', size: 100 }
const connection = () => setTestClient({
  fileURL: (session, id) => `https://synthetic.invalid/api/sessions/${encodeURIComponent(session)}/files/${encodeURIComponent(id)}`,
  workspaceDownloadURL: (session, path) => `https://synthetic.invalid/api/sessions/${encodeURIComponent(session)}/workspace/download?path=${encodeURIComponent(path)}`,
  workspacePreviewURL: () => 'https://synthetic.invalid/preview',
  authHeaders: () => ({ Authorization: 'Bearer synthetic-test-token' }),
  workspaceInfo: async () => ({ root: '/server/workspace', name: 'Workspace', read_only: true, capability_version: 2, max_text_file_bytes: 1000 } as WorkspaceInfo),
  workspaceEntries: async () => ({ entries: [workspaceEntry], total: 1, has_more: false, path: '', offset: 0, limit: 500 }),
})
function reset() {
  nativeTransfer.reset()
  setTestWidth(390)
  resetComponentStore({ selectedSessionId: 'session-a', pins: [], profiles: [], serverURL: 'https://synthetic.invalid' })
  connection()
}
let renderer!: ReturnType<typeof create>
const host = (predicate: (node: ReactTestInstance) => boolean) => renderer.root.findAll(node => node.type === 'Pressable' && predicate(node))[0]
const label = (value: string) => host(node => node.props.accessibilityLabel === value)
const id = (value: string) => host(node => node.props.testID === value)
const rendered = () => JSON.stringify(renderer.toJSON())
const flush = () => act(async () => { for (let i = 0; i < 10; i += 1) await Promise.resolve() })
const click = async (node: ReactTestInstance) => { assert(node, 'Expected a rendered tappable'); await act(async () => { node.props.onPress() }) }
const close = async () => { await act(async () => { renderer.unmount() }); await flush() }
type Variant = { name: string; family: 'media' | 'artifact' | 'workspace'; compact?: boolean; filename?: string; width?: number; fallback?: boolean; video?: boolean }
const variants: Variant[] = [
  { name: 'timeline image tile', family: 'media', filename: 'image.png' },
  { name: 'timeline file row', family: 'media' },
  { name: 'unsupported file identity', family: 'media', filename: 'archive.zip', fallback: true },
  { name: 'inspector media tile', family: 'media', compact: true, filename: 'clip.mp4' },
  { name: 'inspector file row', family: 'media', compact: true },
  { name: 'artifact phone overflow', family: 'artifact' },
  { name: 'artifact iPad header', family: 'artifact', width: 1024 },
  { name: 'artifact preview fallback', family: 'artifact', fallback: true },
  { name: 'artifact video fallback', family: 'artifact', fallback: true, video: true, filename: 'clip.mp4' },
  { name: 'workspace phone download', family: 'workspace' },
  { name: 'workspace iPad download', family: 'workspace', width: 1024 },
  { name: 'workspace preview fallback', family: 'workspace', fallback: true },
]
async function mount(variant: Variant) {
  setTestWidth(variant.width ?? 390)
  const file = { ...baseFile, filename: variant.filename ?? baseFile.filename }
  await act(async () => {
    renderer = create(variant.family === 'media'
      ? <FileViewerContext.Provider value={viewerContext}><MediaGrid files={[file]} sessionId="session-a" compact={variant.compact} /></FileViewerContext.Provider>
      : variant.family === 'artifact'
        ? <ArtifactFileViewerModal request={{ kind: 'artifacts', sessionId: 'session-a', files: [file], initialId: file.id, ownerKey: 'test' }} modalInsets={insets} onClose={() => {}} />
        : <WorkspaceFileViewerModal request={{ kind: 'workspace', sessionId: 'session-a' }} modalInsets={insets} onClose={() => {}} />)
  })
  if (variant.family === 'workspace') await click(label('Open file report.txt'))
  if (variant.family === 'artifact' && !variant.fallback && !variant.width) await click(label('More file actions'))
  return variant.fallback
    ? variant.family === 'media' ? label(`Download ${file.filename}`) : id(variant.video ? 'video-fallback-download' : 'preview-fallback-download')
    : label(variant.family === 'media' ? 'Download' : 'Download file')
}

for (const compact of [false, true]) {
  reset()
  Platform.OS = 'android'
  const files = ['a', 'b', 'c'].map(id => ({ ...baseFile, id, filename: `${id}.png`, size: id === 'c' ? 12_000_000 : 4_000_000 }))
  const grid = (viewerActive: boolean) => <FileViewerContext.Provider value={{ ...viewerContext, viewerActive }}>
    <MediaGrid sessionId="session-a" files={files} compact={compact} />
  </FileViewerContext.Provider>
  const tiles = () => renderer.root.findAll(node => node.type === 'Image' && node.props.source?.cacheKey)
  await act(async () => { renderer = create(grid(false)) })
  assert.equal(tiles().length, 1, 'only one large original loads for thumbnails at a time')
  const active = tiles()[0]
  for (const viewerActive of [true, false, true]) {
    await act(async () => { renderer.update(grid(viewerActive)) })
    assert.equal(tiles().length, 1, 'a bounded background image is not discarded on every open')
    assert.equal(tiles()[0], active)
  }
  await act(async () => { active.props.onLoad() })
  assert.equal(tiles().length, 1, 'the next thumbnail waits for the viewer to close')
  await act(async () => { renderer.update(grid(false)) })
  assert.equal(tiles().length, 2)
  await act(async () => { tiles()[1].props.onError() })
  assert.equal(tiles().length, 2, 'a failed tile releases its slot')
  await act(async () => { renderer.update(grid(true)) })
  assert.equal(tiles().length, 1, 'an oversized unfinished original yields to the viewer')
  assert.equal(tiles()[0], active, 'ready tiles stay mounted')
  await close()
}
{
  reset()
  Platform.OS = 'android'
  const files = ['a', 'b', 'c'].map(id => ({ ...baseFile, id, filename: `${id}.mp4`, size: 1_900_000 }))
  const grid = (viewerActive: boolean) => <FileViewerContext.Provider value={{ ...viewerContext, viewerActive }}>
    <MediaGrid sessionId="session-a" files={files} />
  </FileViewerContext.Provider>
  const loaders = () => renderer.root.findAllByType(VideoThumbnailLoader)
  await act(async () => { renderer = create(grid(true)) })
  assert.equal(loaders().length, 0, 'do not start thumbnails behind a viewer')
  await act(async () => { renderer.update(grid(false)) })
  assert.equal(loaders().length, 1)
  const first = loaders()[0]
  for (const viewerActive of [true, false, true]) {
    await act(async () => { renderer.update(grid(viewerActive)) })
    assert.equal(loaders().length, 1, 'keep the one in-flight clip instead of restarting its transfer')
    assert.equal(loaders()[0], first)
    assert.equal(first.props.paused, viewerActive)
  }
  await act(async () => { AppState.__emitAppState('background') })
  assert.equal(loaders().length, 0, 'backgrounding still cancels the transfer')
  await act(async () => { AppState.__emitAppState('active') })
  assert.equal(loaders().length, 0)
  await act(async () => { renderer.update(grid(false)) })
  assert.equal(loaders().length, 1)
  const next = loaders()[0]
  await act(async () => { next.props.onThumbnail({ uri: 'file:///thumbnail.jpg' }) })
  assert.equal(loaders().length, 1)
  assert.notEqual(loaders()[0], next, 'the next clip waits for the previous thumbnail to finish')
  await close()
}
Platform.OS = 'ios'

// Real controls, hooks, notices and adapter are exercised for every entry point.
// Each delayed picker must appear before the first authenticated request.
for (const variant of variants) {
  reset()
  const picker = deferred<Directory>()
  const download = deferred<File>()
  nativeTransfer.picker = () => picker.promise
  nativeTransfer.download = file => {
    const signal = nativeTransfer.downloads.at(-1)!.options.signal!
    signal.addEventListener('abort', () => download.reject(Object.assign(new Error('Cancelled'), { name: 'AbortError' })), { once: true })
    return download.promise
  }
  const button = await mount(variant)
  await act(async () => { button.props.onPress(); button.props.onPress() })
  assert.equal(nativeTransfer.pickerCalls, 1, `${variant.name}: rapid repeated taps cannot present two pickers`)
  assert.equal(nativeTransfer.downloads.length, 0, `${variant.name}: location must be chosen before network`)
  assert.match(rendered(), /Choose a folder/, `${variant.name}: immediate visible response`)
  await act(async () => picker.resolve(new Directory('file:///user-selected-folder')))
  assert.equal(nativeTransfer.downloads.length, 1, variant.name)
  const current = nativeTransfer.downloads[0]
  assert.equal(current.options.headers?.Authorization, 'Bearer synthetic-test-token')
  assert.match(current.url, variant.family === 'workspace' ? /\/workspace\/download\?path=folder%2Freport.txt$/ : /\/sessions\/session-a\/files\/file%2Fone$/)
  await act(async () => current.options.onProgress!({ bytesWritten: 25, totalBytes: 100 }))
  assert.match(rendered(), /25%/, `${variant.name}: real progress callback reaches the visible notice`)
  assert(id('file-transfer-cancel'), `${variant.name}: cancellable transfer`)
  await act(async () => { nativeTransfer.put(current.file.uri, 100); download.resolve(current.file) })
  await flush()
  assert.match(rendered(), /Saved .* to the selected folder/, `${variant.name}: completion stays visible`)
  assert.equal(nativeTransfer.shares.length, 0, `${variant.name}: Download never falls through to Share`)
  assert.equal(nativeTransfer.copies.length, 1)
  assert.equal(nativeTransfer.copies[0].overwrite, false)
  assert.equal(nativeTransfer.deleted.length, 1, `${variant.name}: owned cache is removed after saving`)
  await close()
  console.log(`PASS ${variant.name}: picker first, repeated taps, authenticated request, progress, save, cleanup`)
}

for (const variant of [variants[0], variants[6], variants[9]]) {
  reset()
  const button = await mount(variant)
  nativeTransfer.download = () => Promise.reject(new Error('HTTP 403: access expired'))
  await click(button)
  await flush()
  assert.match(rendered(), /Could not download .*HTTP 403/, `${variant.family}: failure visible in current view`)
  assert.equal(nativeTransfer.copies.length, 0)
  assert.equal(nativeTransfer.shares.length, 0)
  assert.equal(nativeTransfer.deleted.length, 1)
  nativeTransfer.download = async file => { nativeTransfer.put(file.uri, 100); return file }
  await click(label(variant.family === 'media' ? 'Download' : 'Download file'))
  await flush()
  assert.match(rendered(), /Saved /, `${variant.family}: failure releases the action for retry`)
  await close()

  reset()
  const cancelButton = await mount(variant)
  nativeTransfer.download = file => new Promise((_resolve, reject) => {
    nativeTransfer.put(file.uri, 10)
    nativeTransfer.downloads.at(-1)!.options.signal!.addEventListener('abort', () => reject(Object.assign(new Error('Cancelled'), { name: 'AbortError' })), { once: true })
  })
  await click(cancelButton)
  await click(id('file-transfer-cancel'))
  await flush()
  assert(nativeTransfer.downloads[0].options.signal!.aborted)
  assert.match(rendered(), /Download cancelled/)
  assert.equal(nativeTransfer.copies.length, 0)
  assert.equal(nativeTransfer.files().size, 0, `${variant.family}: partial download removed on Cancel`)
  await close()

  reset()
  const picker = deferred<Directory>()
  nativeTransfer.picker = () => picker.promise
  await click(await mount(variant))
  await act(async () => useAppStore.setState({ selectedSessionId: 'session-b' }))
  await act(async () => picker.resolve(new Directory('file:///user-selected-folder')))
  await flush()
  assert.equal(nativeTransfer.downloads.length, 0, `${variant.family}: a stale chooser cannot download another chat's file`)
  assert.equal(nativeTransfer.copies.length, 0)
  await close()

  reset()
  nativeTransfer.download = file => new Promise((_resolve, reject) => {
    nativeTransfer.put(file.uri, 12)
    nativeTransfer.downloads.at(-1)!.options.signal!.addEventListener('abort', () => reject(Object.assign(new Error('Cancelled'), { name: 'AbortError' })), { once: true })
  })
  await click(await mount(variant))
  const previous = nativeTransfer.downloads[0]
  await act(async () => { connection(); useAppStore.setState({ profileGeneration: 2 }) })
  await flush()
  assert(previous.options.signal!.aborted, `${variant.family}: replacing the server cancels native work`)
  assert.equal(nativeTransfer.copies.length, 0)
  assert.equal(nativeTransfer.files().size, 0)
  assert.doesNotMatch(rendered(), /Could not download|Download cancelled|Downloading/, `${variant.family}: old connection cannot publish status into the replacement`)
  await close()
  console.log(`PASS ${variant.family}: visible error, retry, cancel, partial cleanup, stale chat and replaced client`)
}

reset()
nativeTransfer.picker = () => Promise.reject(Object.assign(new Error('File picking was cancelled by the user'), { code: 'ERR_FILE_PICKING_CANCELLED' }))
await click(await mount(variants[0]))
await flush()
assert.match(rendered(), /Download cancelled/)
assert.doesNotMatch(rendered(), /Could not download/)
assert.equal(nativeTransfer.downloads.length, 0)
await close()

// An unavailable native picker must fail visibly without consuming bandwidth.
reset()
const pickDirectory = Directory.pickDirectoryAsync
;(Directory as any).pickDirectoryAsync = undefined
await click(await mount(variants[0]))
await flush()
assert.match(rendered(), /Choosing a download folder is unavailable/)
assert.equal(nativeTransfer.downloads.length, 0)
Directory.pickDirectoryAsync = pickDirectory
await close()

// Collision copies retain the exact user-selected folder object, which matters
// for Android provider tree URIs and iOS security-scoped access.
reset()
nativeTransfer.picker = async () => new Directory('content://synthetic.provider/tree/picked-folder')
nativeTransfer.put('content://synthetic.provider/tree/picked-folder/report.txt', 37)
let copyAttempt = 0
nativeTransfer.copy = async (_source, destination) => {
  copyAttempt += 1
  if (copyAttempt === 2) {
    nativeTransfer.put(destination.uri, 42)
    throw Object.assign(new Error('NSCocoaErrorDomain Code=516 "localized collision"'), { code: 'ERR_UNEXPECTED' })
  }
}
await click(await mount(variants[1]))
await flush()
assert.match(rendered(), /Saved report.txt \(2\)|Saved report \(2\).txt/)
const saved = nativeTransfer.files()
assert.equal(saved.get('content://synthetic.provider/tree/picked-folder/report.txt'), 37)
assert.equal(saved.get('content://synthetic.provider/tree/picked-folder/report (1).txt'), 42)
assert.equal(saved.get('content://synthetic.provider/tree/picked-folder/report (2).txt'), 100)
assert(nativeTransfer.copies.every(copy => copy.overwrite === false && copy.directoryTarget), 'Native copies must target the picked Directory, never append names to provider tree URIs')
assert.equal(nativeTransfer.moves.length, 2, 'Collision renames must use File.move with encoded URIs instead of unencoded File.rename')
assert(nativeTransfer.copies.every(copy => !/\s/.test(copy.from)), 'Native copy source file:// URIs must percent-encode spaces')
await close()

// Filenames with RFC-2396 reserved/excluded characters (brackets, caret, hash, percent, spaces, CJK)
// must stay percent-encoded in temporary file:// URIs across initial download, collision move/copy, and share.
{
  const specialName = 'GenRec 研究脉络 [v2] ^1 #2 %20.pdf'
  const collidedName = 'GenRec 研究脉络 [v2] ^1 #2 %20 (1).pdf'
  reset()
  nativeTransfer.picker = async () => new Directory('content://synthetic.provider/tree/picked-folder')
  nativeTransfer.put(`content://synthetic.provider/tree/picked-folder/${specialName}`, 55)
  await click(await mount({ name: 'special filename download', family: 'media', filename: specialName }))
  await flush()
  assert.match(rendered(), /Saved GenRec 研究脉络 \[v2\] \^1 #2 %20 \(1\)\.pdf to the selected folder/)
  assert.equal(nativeTransfer.files().get(`content://synthetic.provider/tree/picked-folder/${specialName}`), 55)
  assert.equal(nativeTransfer.files().get(`content://synthetic.provider/tree/picked-folder/${collidedName}`), 100)
  assert.equal(nativeTransfer.moves.length, 1)
  assert.match(nativeTransfer.moves[0].from, /%5Bv2%5D%20%5E1%20%232%20%2520\.pdf$/)
  assert.match(nativeTransfer.moves[0].to, /%5Bv2%5D%20%5E1%20%232%20%2520%20\(1\)\.pdf$/)
  await close()

  reset()
  setTestWidth(1024)
  await act(async () => {
    renderer = create(<ArtifactFileViewerModal request={{ kind: 'artifacts', sessionId: 'session-a', files: [{ ...baseFile, filename: specialName, content_type: 'application/pdf' }], initialId: baseFile.id, ownerKey: 'test' }} modalInsets={insets} onClose={() => {}} />)
  })
  await click(label('Share file'))
  await flush()
  assert.equal(nativeTransfer.shares.length, 1)
  assert.match(nativeTransfer.shares[0], /%5Bv2%5D%20%5E1%20%232%20%2520\.pdf$/)
  await close()
}

reset()
nativeTransfer.copy = async () => { throw new Error('Cloud folder access was revoked') }
await click(await mount(variants[1]))
await flush()
assert.match(rendered(), /Cloud folder access was revoked/)
assert.equal(nativeTransfer.copies.length, 1, 'Provider failures must not be treated as filename collisions')
assert.equal(nativeTransfer.deleted.length, 1)
await close()

reset()
const unknownDownload = deferred<File>()
nativeTransfer.download = () => unknownDownload.promise
await click(await mount(variants[9]))
const unknownRequest = nativeTransfer.downloads[0]
await act(async () => unknownRequest.options.onProgress!({ bytesWritten: 50, totalBytes: -1 }))
assert.match(rendered(), /50 B downloaded/)
assert.equal(renderer.root.findAll(node => node.props.accessibilityRole === 'progressbar').length, 0, 'Unknown content length must not invent a percentage')
await act(async () => { nativeTransfer.put(unknownRequest.file.uri, 100); unknownDownload.resolve(unknownRequest.file) })
await flush()
await close()

// Share remains a distinct action and waits until the local file is ready.
for (const variant of [variants[6], variants[9]]) {
  reset()
  await mount(variant)
  const transfer = deferred<File>()
  nativeTransfer.download = () => transfer.promise
  await click(label('Share file'))
  assert.equal(nativeTransfer.pickerCalls, 0)
  assert.equal(nativeTransfer.shares.length, 0)
  assert.match(rendered(), /Downloading/)
  const current = nativeTransfer.downloads[0]
  await act(async () => { nativeTransfer.put(current.file.uri, 100); transfer.resolve(current.file) })
  await flush()
  assert.equal(nativeTransfer.shares.length, 1)
  assert.equal(nativeTransfer.copies.length, 0)
  assert.equal(nativeTransfer.deleted.length, 0, 'Recipient may still read a shared file after chooser dismissal')
  await close()

  reset()
  nativeTransfer.sharingAvailable = false
  await mount(variant)
  await click(label('Share file'))
  await flush()
  assert.match(rendered(), /File sharing is unavailable/)
  assert.equal(nativeTransfer.downloads.length, 0)
  await close()
}

// A chat path link opens the viewer at the link's parent; that listing decides
// whether to enter the folder or select the file.
for (const [initialPath, folder] of [['folder', true], ['folder/report.txt', false]] as const) {
  reset()
  const listed: string[] = []
  setTestClient({ ...connection(), workspaceEntries: async (_session: string, path = '') => {
    listed.push(path)
    const entries = path === 'folder' ? [workspaceEntry] : [{ name: 'folder', path: 'folder', kind: 'directory' as const }]
    return { entries, total: 1, has_more: false, path, root: '/server/workspace', offset: 0, limit: 500 }
  } })
  await act(async () => { renderer = create(<WorkspaceFileViewerModal request={{ kind: 'workspace', sessionId: 'session-a', initialPath }} modalInsets={insets} onClose={() => {}} />) })
  await flush()
  assert.deepEqual(listed, folder ? ['', 'folder'] : ['folder'], `${initialPath}: lists the parent first`)
  assert.equal(Boolean(label('Open file report.txt')), folder, `${initialPath}: a folder link shows the folder's entries`)
  assert.equal(Boolean(id('preview-fallback-download')), !folder, `${initialPath}: a file link selects the file for preview`)
  await close()
}
console.log('PASS chat path links open the workspace viewer at the linked folder or file')

// Exercise a mounted hook across A -> B -> A while its first picker is still
// open. The old cancellation must not replace the newest action's visible error.
function TransferProbe({ scope }: { scope: string }) {
  const transfer = useFileTransfer(scope)
  return <><button onClick={() => void transfer.start({ action: 'download', filename: 'test.txt', title: 'test.txt', contentType: 'text/plain', source: () => ({ url: 'https://synthetic.invalid/test', headers: {} }), isCurrent: () => true })} /><FileTransferNotice state={transfer.state} onCancel={transfer.cancel} onDismiss={transfer.dismiss} /></>
}
reset()
const stalePicker = deferred<Directory>()
nativeTransfer.picker = () => stalePicker.promise
await act(async () => { renderer = create(<TransferProbe scope="a" />) })
await act(async () => renderer.root.findByType('button').props.onClick())
await act(async () => renderer.update(<TransferProbe scope="b" />))
await act(async () => renderer.update(<TransferProbe scope="a" />))
await act(async () => renderer.root.findByType('button').props.onClick())
assert.match(rendered(), /Another file is being saved/)
await act(async () => stalePicker.resolve(new Directory('file:///user-selected-folder')))
await flush()
assert.match(rendered(), /Another file is being saved/)
assert.doesNotMatch(rendered(), /Download cancelled/)
assert.equal(nativeTransfer.downloads.length, 0)
await close()

console.log('PASS picker cancellation, missing capability, provider collisions, cloud error, separate Share, A→B→A stale guard')

// Outputs & sources: a long-press copies the server path or downloads the artifact without leaving the
// sheet, through an alert (MenuView cannot open inside its Modal on Android; iOS draws the same dialog).
// The runner does not resolve .ios files, so both passes get lib/alert.ts (React Native's Alert, mocked):
// the 'ios' pass covers the shared code's Platform.OS branches, not the iOS dialog (alert.ios.ts).
for (const os of ['ios', 'android'] as const) {
  reset()
  Platform.OS = os
  clipboardWrites.length = 0
  ;(Alert as any).__reset()
  const menu = () => {
    const alert = (Alert as any).__calls.at(-1) as { title: string; buttons: Array<{ text: string; onPress?: () => void }> }
    return { title: alert.title, choices: alert.buttons.map(button => button.text), choose: (text: string) => alert.buttons.find(button => button.text === text)!.onPress!() }
  }
  const artifact: AgentFile = { ...baseFile, source_path: '/server/workspace/out/report.txt', path: '/server/files/file-one.txt' }
  const event = { id: 'event-1', seq: 1, session_id: 'session-a', type: 'artifact_created', ts: 't', artifact } as Event
  useAppStore.setState({ snapshots: { 'session-a': { events: [event] } } } as any)
  setTestClient({ ...connection(), listCanvases: async () => ({ canvases: [{ name: 'board', path: '/server/canvases/board.canvas.tsx' } as CanvasSummary] }) })
  let closed = 0
  await act(async () => {
    renderer = create(<FileViewerContext.Provider value={viewerContext}><ChatOutputsPanel sessionId="session-a" visible onClose={() => { closed += 1 }} onReview={() => {}} onChanges={() => {}} onOpenCanvas={() => {}} /></FileViewerContext.Provider>)
  })
  // Canvases arrive after the first aggregation; the panel folds them in after its 1 s debounce.
  await act(async () => { await new Promise(resolve => setTimeout(resolve, 1_100)) })
  const longPress = async (row: string) => { const node = label(row); assert(node, `Expected the ${row} row`); await act(async () => { node.props.onLongPress() }) }

  await longPress('report.txt. TXT file')
  assert.equal(menu().title, 'report.txt')
  assert.deepEqual(menu().choices, ['Cancel', 'Copy path', 'Download'], `${os}: artifact actions`)
  await act(async () => menu().choose('Copy path'))
  await longPress('board. Canvas')
  assert.deepEqual(menu().choices, ['Cancel', 'Copy path'], `${os}: canvas actions`)
  await act(async () => menu().choose('Copy path'))
  assert.deepEqual(clipboardWrites, ['/server/workspace/out/report.txt', '/server/canvases/board.canvas.tsx'], `${os}: the agent's server path, then the canvas file path`)

  await longPress('report.txt. TXT file')
  await act(async () => menu().choose('Download'))
  await flush()
  assert.equal(nativeTransfer.pickerCalls, 1)
  assert.equal(nativeTransfer.downloads.length, 1)
  assert.equal(nativeTransfer.downloads[0].options.headers?.Authorization, 'Bearer synthetic-test-token')
  assert.match(nativeTransfer.downloads[0].url, /\/sessions\/session-a\/files\/file%2Fone$/)
  assert.match(rendered(), /Saved .* to the selected folder/, `${os}: the transfer notice renders inside the sheet`)
  assert.equal(closed, 0, `${os}: long-press actions keep the sheet open`)
  await close()
  console.log(`PASS ${os} Outputs & sources long-press: copy artifact and canvas paths, authenticated download in place`)
}
// The text preview of a chat file uses native File.downloadFileAsync (same transport as direct download),
// retries through a hub tunnel 502 restart, reports download progress, skips Range on small files so
// gzip runs, and reuses the disk cache on subsequent opens.
{
  reset()
  const interrupted = 'file:///synthetic-cache/agentsdock-preview-cache/pending-123-1.part'
  nativeTransfer.put(interrupted, 1_000_000)
  await mount({ name: 'artifact text preview', family: 'artifact' })
  const fullPayload = 'line 1\nline 2\n'.padEnd(100, ' ')
  const progressEvents: Array<{ loadedBytes: number; totalBytes: number | null; label?: string }> = []
  let attempt = 0
  const realSetTimeout = globalThis.setTimeout
  nativeTransfer.download = async (file, _url, options) => {
    attempt += 1
    if (options?.signal?.aborted) throw Object.assign(new Error('Aborted'), { name: 'AbortError' })
    if (attempt === 1) throw new Error('Unable to download file: response has status: 502')
    options?.onProgress?.({ bytesWritten: 50, totalBytes: 100 })
    options?.onProgress?.({ bytesWritten: 100, totalBytes: 100 })
    nativeTransfer.putText(file.uri, fullPayload)
    return file
  }
  globalThis.setTimeout = ((callback: () => void) => { queueMicrotask(callback); return 0 }) as unknown as typeof setTimeout
  try {
    const loaded = await previewProps.loadText!(1000, {
      onProgress: progress => progressEvents.push({ loadedBytes: progress.loadedBytes, totalBytes: progress.totalBytes, label: progress.label }),
    })
    assert.deepEqual(loaded, { content: fullPayload, truncated: false })
    assert.equal(nativeTransfer.files().has(interrupted), false, 'discard partial downloads left when a previous process stopped')
    assert.equal(nativeTransfer.downloads.length, 2)
    assert.equal(nativeTransfer.downloads[0].url, 'https://synthetic.invalid/api/sessions/session-a/files/file%2Fone')
    assert.equal(nativeTransfer.downloads[0].options.headers?.Range, undefined, 'files <= 8 MiB omit Range so gzip runs')
    assert.ok(progressEvents.some(event => event.loadedBytes === 50 && event.totalBytes === 100))
    assert.ok(progressEvents.some(event => event.label?.includes('Retrying')))
    // Reopening the same immutable artifact reads directly from the preview disk cache without downloading again.
    const cached = await previewProps.loadText!(1000)
    assert.deepEqual(cached, { content: fullPayload, truncated: false })
    assert.equal(nativeTransfer.downloads.length, 2)
  } finally {
    globalThis.setTimeout = realSetTimeout
  }
  await close()
  console.log('PASS the artifact text preview uses native download, retries 502, reports progress, and caches to disk')
}
{
  reset()
  Platform.OS = 'android'
  const file = { ...baseFile, size: 12 * 1024 * 1024 }
  const request = { kind: 'artifacts' as const, sessionId: 'session-a', files: [file], initialId: file.id, ownerKey: 'test' }
  nativeTransfer.download = async (destination, _url, options) => {
    const end = Number(options?.headers?.Range?.split('-')[1])
    nativeTransfer.putText(destination.uri, 'x'.repeat(end + 1))
    return destination
  }
  for (const limit of [12, 12, 16, 16]) {
    await act(async () => {
      renderer = create(<ArtifactFileViewerModal request={request} modalInsets={insets} onClose={() => {}} />)
    })
    assert.deepEqual(await previewProps.loadText!(limit), { content: 'x'.repeat(limit), truncated: true })
    await close()
  }
  assert.deepEqual(nativeTransfer.downloads.map(row => row.options.headers?.Range), ['bytes=0-11', 'bytes=0-15'])
  console.log('PASS a remounted large-text preview reuses only a complete matching prefix')
}
{
  reset()
  const oversized = 'file:///synthetic-cache/agentsdock-preview-cache/artifact-old.pdf'
  nativeTransfer.put(oversized, 256 * 1024 * 1024)
  let saved = ''
  for (const attempt of [0, 1]) {
    await mount({ name: 'cached PDF', family: 'artifact', filename: 'guide.pdf' })
    const uri = await previewProps.loadLocalPreview!()
    if (attempt) assert.equal(uri, saved)
    saved = uri
    assert.equal(nativeTransfer.files().get(uri), baseFile.size)
    await close()
  }
  assert.equal(nativeTransfer.downloads.length, 1)
  assert.equal(nativeTransfer.files().has(oversized), false, 'trim old files without removing the just-opened PDF')
  nativeTransfer.put(saved, 3)
  await mount({ name: 'incomplete PDF', family: 'artifact', filename: 'guide.pdf' })
  assert.equal(await previewProps.loadLocalPreview!(), saved)
  assert.equal(nativeTransfer.downloads.length, 2)
  await close()
  console.log('PASS PDF cache reuse, budget and incomplete local file recovery')
}
Platform.OS = 'ios'

// Published .canvas.tsx artifacts open Canvas rendering instead of raw text or download, while
// titled archives surface their extension in Files & media so they are not mistaken for a Canvas.
{
  reset()
  const openedArtifacts: string[] = []
  const openedCanvasEvents: OpenCanvasRequest[] = []
  const subscription = DeviceEventEmitter.addListener(OPEN_CANVAS_EVENT, payload => {
    openedCanvasEvents.push(payload as OpenCanvasRequest)
  })
  const canvasFile: AgentFile = {
    id: 'art_canvas',
    session_id: 'session-a',
    filename: 'sim-scaling-handover.canvas.tsx',
    title: 'Sim Scaling Handover',
    size: 156_427,
    content_type: 'application/octet-stream',
    source_path: '/Users/me/.agentsdock/canvases/session-a/sim-scaling-handover.canvas.tsx',
  }
  const zipFile: AgentFile = {
    id: 'art_zip',
    session_id: 'session-a',
    filename: 'sim-scaling-evidence.zip',
    title: 'Sim Scaling Evidence Pack',
    size: 15_147_203,
    content_type: 'application/octet-stream',
  }
  const foreignCanvas: AgentFile = {
    id: 'art_foreign',
    session_id: 'session-b',
    filename: 'other.canvas.tsx',
    title: 'Other chat canvas',
    size: 2048,
    content_type: 'application/octet-stream',
  }
  try {
    await act(async () => {
      renderer = create(<FileViewerContext.Provider value={{ ...viewerContext, openArtifacts: req => { openedArtifacts.push(req.initialId) } }}>
        <MediaGrid files={[canvasFile, zipFile, foreignCanvas]} sessionId="session-a" />
      </FileViewerContext.Provider>)
    })
    assert.match(rendered(), /Canvas · 153 KB/, 'Canvas row labels itself as Canvas with size')
    assert.match(rendered(), /ZIP · 14 MB/, 'Titled archive row surfaces its extension alongside size')
    await click(label('Open Canvas Sim Scaling Handover'))
    await click(label('Open Canvas'))
    assert.deepEqual(openedCanvasEvents, [
      { sessionId: 'session-a', name: 'sim-scaling-handover' },
      { sessionId: 'session-a', name: 'sim-scaling-handover' },
    ], 'tapping a published Canvas row or its Open Canvas button opens Canvas rendering')
    assert.deepEqual(openedArtifacts, [], 'Canvas artifact does not fall into the raw text artifact viewer')
    assert.equal(nativeTransfer.pickerCalls, 0, 'opening a Canvas does not start a download')
    assert.equal(label('Open Canvas Other chat canvas'), undefined, 'foreign-session .canvas.tsx is not opened as this chat\'s Canvas')
    await close()

    // Inspector modal hands Canvas opening through onOpenCanvas so modal dismissal runs first.
    const modalCanvases: string[] = []
    await act(async () => {
      renderer = create(<FileViewerContext.Provider value={viewerContext}>
        <MediaGrid files={[canvasFile]} sessionId="session-a" compact onOpenCanvas={name => modalCanvases.push(name)} />
      </FileViewerContext.Provider>)
    })
    await click(label('Open Canvas Sim Scaling Handover'))
    assert.deepEqual(modalCanvases, ['sim-scaling-handover'])
    assert.equal(openedCanvasEvents.length, 2, 'modal callback intercepts direct event emission')
    await close()

    // Outputs & sources routes a published .canvas.tsx artifact straight to Canvas rendering
    // even before listCanvases arrives, and avoids duplicating it once listCanvases resolves.
    const outputsCanvases: string[] = []
    const canvasEvent = { id: 'ev-canvas', seq: 1, session_id: 'session-a', type: 'artifact_created', ts: 't', artifact: canvasFile } as Event
    useAppStore.setState({ snapshots: { 'session-a': { events: [canvasEvent] } } } as any)
    setTestClient({ ...connection(), listCanvases: async () => ({ canvases: [{ name: 'sim-scaling-handover', path: canvasFile.source_path! } as CanvasSummary] }) })
    await act(async () => {
      renderer = create(<FileViewerContext.Provider value={{ ...viewerContext, openArtifacts: req => { openedArtifacts.push(req.initialId) } }}>
        <ChatOutputsPanel sessionId="session-a" visible onClose={() => {}} onReview={() => {}} onChanges={() => {}} onOpenCanvas={name => outputsCanvases.push(name)} />
      </FileViewerContext.Provider>)
    })
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 1_100)) })
    const canvasRows = renderer.root.findAll(node => node.type === 'Pressable' && node.props.accessibilityLabel === 'Sim Scaling Handover. Canvas')
    assert.equal(canvasRows.length, 1, 'published Canvas artifact is not duplicated beside the listed Canvas')
    await click(canvasRows[0])
    await act(async () => { renderer.root.findByType('Modal').props.onDismiss() })
    await flush()
    assert.deepEqual(outputsCanvases, ['sim-scaling-handover'])
    assert.deepEqual(openedArtifacts, [])
    await close()
  } finally {
    subscription.remove()
  }
  console.log('PASS published .canvas.tsx artifacts open Canvas rendering and titled archives surface their extension')
}

// Validation revocation and primary/second-address client replacement must never throw
// AgentServerClientUnvalidatedError or AgentServerClientDisposedError synchronously in render
// (which previously tripped DeferredLoadBoundary -> "File viewer unavailable").
{
  const makeGuardedClient = (baseURL: string, entries = [workspaceEntry]) => {
    const state = { validated: true, disposed: false }
    const assertValid = () => {
      if (state.disposed) throw new Error('Agent server client has been disposed')
      if (!state.validated) throw new Error('Agent server client has not passed server identity validation')
    }
    const clientStub = setTestClient({
      fileURL: (session: string, id: string) => { assertValid(); return `${baseURL}/api/sessions/${encodeURIComponent(session)}/files/${encodeURIComponent(id)}` },
      workspaceDownloadURL: (session: string, path: string) => { assertValid(); return `${baseURL}/api/sessions/${encodeURIComponent(session)}/workspace/download?path=${encodeURIComponent(path)}` },
      workspacePreviewURL: (session: string, path: string) => { assertValid(); return `${baseURL}/api/sessions/${encodeURIComponent(session)}/workspace/preview?path=${encodeURIComponent(path)}` },
      workspaceAbsolutePreviewURL: (session: string, path: string) => { assertValid(); return `${baseURL}/api/sessions/${encodeURIComponent(session)}/workspace/absolute-preview?path=${encodeURIComponent(path)}` },
      workspaceAbsoluteDownloadURL: (session: string, path: string) => { assertValid(); return `${baseURL}/api/sessions/${encodeURIComponent(session)}/workspace/absolute-download?path=${encodeURIComponent(path)}` },
      authHeaders: () => { assertValid(); return { Authorization: 'Bearer synthetic-test-token' } },
      workspaceInfo: async () => { assertValid(); return { root: '/server/workspace', name: 'Workspace', read_only: false, capability_version: 5, absolute_file_transfers: true, max_text_file_bytes: 1000, max_preview_file_bytes: 10_000_000, preview_media_types: ['image/*', 'application/pdf'] } as WorkspaceInfo },
      workspaceEntries: async () => { assertValid(); return { entries, total: entries.length, has_more: false, path: '', offset: 0, limit: 500 } },
    })
    Object.defineProperties(clientStub, {
      isValidated: { configurable: true, get: () => !state.disposed && state.validated },
      isDisposed: { configurable: true, get: () => state.disposed },
    })
    return { state, clientStub }
  }
  const fallbackNode = <text>File viewer unavailable</text>

  // 1. WorkspaceFileViewerModal: open text file stays preserved when validation is revoked,
  // and keeps stable loadText identity across a primary/second-address client swap.
  reset()
  const wsPrimary = makeGuardedClient('https://primary.invalid')
  await act(async () => {
    renderer = create(
      <DeferredLoadBoundary resetKey="ws-text" fallback={fallbackNode}>
        <WorkspaceFileViewerModal request={{ kind: 'workspace', sessionId: 'session-a' }} modalInsets={insets} onClose={() => {}} />
      </DeferredLoadBoundary>,
    )
  })
  await flush()
  await click(label('Open file report.txt'))
  await flush()
  const initialLoadText = previewProps.loadText
  const initialSaveText = previewProps.saveText
  assert.equal(previewProps.headers?.Authorization, 'Bearer synthetic-test-token')

  // Revoke validation (401 / offline / backgrounding a second address): must NOT crash into boundary.
  wsPrimary.state.validated = false
  await act(async () => {
    useAppStore.setState(state => ({ connected: false, validationRevision: state.validationRevision + 1 }))
  })
  await flush()
  assert.doesNotMatch(rendered(), /File viewer unavailable/, 'WorkspaceFileViewerModal text view must not trip DeferredLoadBoundary when unvalidated')
  assert.match(rendered(), /Server offline\. Your open file and unsaved edits are preserved\./)
  assert.equal(previewProps.headers, undefined)
  await assert.rejects(() => previewProps.loadText!(1000), /Reconnect this server/)

  // Real moveActiveConnection address move: increments profileGeneration AND sets addressMoveGeneration
  // to the new generation, disposes the old client, and activates the new address client.
  wsPrimary.state.disposed = true
  makeGuardedClient('https://secondary.invalid')
  await act(async () => {
    useAppStore.setState(state => {
      const nextGen = state.profileGeneration + 1
      return {
        connected: true,
        profileGeneration: nextGen,
        addressMoveGeneration: nextGen,
        validationRevision: state.validationRevision + 1,
      }
    })
  })
  await flush()
  assert.doesNotMatch(rendered(), /File viewer unavailable/, 'WorkspaceFileViewerModal must survive real address move without crashing')
  assert.equal(previewProps.loadText, initialLoadText, 'loadText stays referentially stable across address move so FilePreview does not wipe unsaved edits')
  assert.equal(previewProps.saveText, initialSaveText, 'saveText stays referentially stable across address move so FilePreview does not reload or wipe drafts')
  assert.equal(previewProps.headers?.Authorization, 'Bearer synthetic-test-token')
  await close()

  // 1b (R2-02): Real FileViewerProvider keeps workspace modal open on same-server address move
  // (profileGeneration === addressMoveGeneration) and closes it on an actual profile switch.
  reset()
  makeGuardedClient('https://primary.invalid')
  let hostApi: ReturnType<typeof useFileViewer> | null = null
  function HostProbe() {
    hostApi = useFileViewer()
    return null
  }
  await act(async () => {
    renderer = create(
      <FileViewerProvider>
        <HostProbe />
      </FileViewerProvider>,
    )
  })
  await flush()
  await act(async () => { hostApi!.openWorkspace('session-a') })
  await flush()
  assert.equal(hostApi!.viewerActive, true, 'FileViewerProvider should open workspace modal')
  assert.equal(renderer.root.findAll(node => node.type === 'Modal').length, 1)

  makeGuardedClient('https://secondary.invalid')
  await act(async () => {
    useAppStore.setState(state => {
      const nextGen = state.profileGeneration + 1
      return {
        connected: true,
        profileGeneration: nextGen,
        addressMoveGeneration: nextGen,
        validationRevision: state.validationRevision + 1,
      }
    })
  })
  await flush()
  assert.equal(hostApi!.viewerActive, true, 'same-server address move must keep FileViewerProvider open')
  assert.equal(renderer.root.findAll(node => node.type === 'Modal').length, 1, 'same-server address move must keep Modal mounted')

  await act(async () => {
    useAppStore.setState(state => ({
      activeProfileId: 'other-profile',
      profileGeneration: state.profileGeneration + 1,
    }))
  })
  await flush()
  assert.equal(hostApi!.viewerActive, false, 'switching server profile must close FileViewerProvider')
  assert.equal(renderer.root.findAll(node => node.type === 'Modal').length, 0)
  await close()

  // 2. WorkspaceFileViewerModal: open image degrades cleanly instead of crashing when unvalidated.
  reset()
  const imageEntry = { name: 'photo.png', path: 'folder/photo.png', kind: 'file' as const, size: 100 }
  const wsImg = makeGuardedClient('https://primary.invalid', [imageEntry])
  await act(async () => {
    renderer = create(
      <DeferredLoadBoundary resetKey="ws-img" fallback={fallbackNode}>
        <WorkspaceFileViewerModal request={{ kind: 'workspace', sessionId: 'session-a' }} modalInsets={insets} onClose={() => {}} />
      </DeferredLoadBoundary>,
    )
  })
  await flush()
  await click(label('Open file photo.png'))
  await flush()
  assert.match(previewProps.previewURL ?? '', /\/workspace\/preview\?path=folder%2Fphoto\.png/)
  wsImg.state.validated = false
  await act(async () => {
    useAppStore.setState(state => ({ connected: false, validationRevision: state.validationRevision + 1 }))
  })
  await flush()
  assert.doesNotMatch(rendered(), /File viewer unavailable/, 'WorkspaceFileViewerModal image view must not trip DeferredLoadBoundary when unvalidated')
  assert.match(rendered(), /Server unavailable/)
  await close()

  // 3. AbsoluteFileViewerModal: loaded text & image files survive validation revocation without crashing.
  for (const path of ['/outside/notes.md', '/outside/photo.png']) {
    reset()
    const absClient = makeGuardedClient('https://primary.invalid')
    await act(async () => {
      renderer = create(
        <DeferredLoadBoundary resetKey={`abs-${path}`} fallback={fallbackNode}>
          <AbsoluteFileViewerModal request={{ kind: 'absolute', sessionId: 'session-a', path }} modalInsets={insets} onClose={() => {}} />
        </DeferredLoadBoundary>,
      )
    })
    await flush()
    absClient.state.validated = false
    await act(async () => {
      useAppStore.setState(state => ({ connected: false, validationRevision: state.validationRevision + 1 }))
    })
    await flush()
    assert.doesNotMatch(rendered(), /File viewer unavailable/, `AbsoluteFileViewerModal (${path}) must not trip DeferredLoadBoundary when unvalidated`)
    if (path.endsWith('.png')) assert.match(rendered(), /Server unavailable/)
    else assert.equal(previewProps.headers, undefined)
    await close()
  }

  // 4. ArtifactFileViewerModal: reacts immediately to validationRevision bumps (even while connected=true)
  // and picks up a replacement client without calling the disposed client.
  reset()
  const artPrimary = makeGuardedClient('https://primary.invalid')
  const artImage: AgentFile = { id: 'art_img', session_id: 'session-a', filename: 'chart.png', content_type: 'image/png', size: 100 }
  await act(async () => {
    renderer = create(
      <DeferredLoadBoundary resetKey="art-img" fallback={fallbackNode}>
        <ArtifactFileViewerModal request={{ kind: 'artifacts', sessionId: 'session-a', files: [artImage], initialId: artImage.id, ownerKey: 'test' }} modalInsets={insets} onClose={() => {}} />
      </DeferredLoadBoundary>,
    )
  })
  await flush()
  assert.match(previewProps.previewURL ?? '', /^https:\/\/primary\.invalid\//)
  // Revoke validation while connected remains true (e.g. addressOpen flipped false): must degrade cleanly.
  artPrimary.state.validated = false
  await act(async () => {
    useAppStore.setState(state => ({ validationRevision: state.validationRevision + 1 }))
  })
  await flush()
  assert.doesNotMatch(rendered(), /File viewer unavailable/, 'ArtifactFileViewerModal must not trip DeferredLoadBoundary on validation revocation')
  assert.match(rendered(), /Server unavailable/)
  // Replace client (moveActiveConnection) while disposing the old client: must render from the new client.
  artPrimary.state.disposed = true
  makeGuardedClient('https://secondary.invalid')
  await act(async () => {
    useAppStore.setState(state => ({ validationRevision: state.validationRevision + 1 }))
  })
  await flush()
  assert.doesNotMatch(rendered(), /File viewer unavailable/, 'ArtifactFileViewerModal must recover cleanly on client swap')
  assert.match(previewProps.previewURL ?? '', /^https:\/\/secondary\.invalid\//)
  await close()

  console.log('PASS file viewers handle validation revocation and client replacement without tripping DeferredLoadBoundary')
}

console.log('All rendered file transfer behavioral tests passed')
