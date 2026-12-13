import { FlashList } from '@shopify/flash-list'
import { Directory, File, Paths } from 'expo-file-system'
import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import {
  Modal,
  Platform,
  Pressable,
  StyleSheet,
  View,
  useWindowDimensions,
} from 'react-native'
import { ActivityIndicator } from '../material/ActivityIndicator'
import {
  ChevronLeft,
  ChevronRight,
  Download,
  File as FileIcon,
  FileImage,
  FileText,
  Film,
  MoreHorizontal,
  Pin,
  Share2,
} from 'lucide-react-native'
import type { AgentServerClient } from '../../api/AgentServerClient'
import {
  adaptiveViewerActionLayout,
  adaptiveViewerDismissAllowed,
  reconcileAdaptiveViewerNavigation,
} from '../../lib/adaptive-file-viewer-state'
import { dismissAppKeyboard } from '../../lib/app-keyboard'
import { createDownloadSpeedTracker, type DownloadProgress } from '../../lib/download-progress'
import { readFileWithRetry } from '../../lib/file-read-retry'
import { decodeUtf8, sliceUtf8Prefix } from '../../lib/utf8'
import { inferredMobileFileContentType, mobileFileViewerKind, mobileFileViewerLayout, PDF_PREVIEW_MAX_BYTES, workspaceRelativeSourcePath, type MobileFileViewerKind, type MobileFileViewerLayout } from '../../lib/file-viewer'
import { fullscreenModalPadding, type FullscreenSafeAreaInsets } from '../../lib/fullscreen-modal-layout'
import { filesNewestFirst, formatBytes } from '../../lib/format'
import { attachmentCacheKey, capturedConnectionIsCurrent, client, useAppStore } from '../../store/useAppStore'
import { usePalette } from '../../theme'
import type { AgentFile, WorkspaceInfo } from '../../types'
import { Text } from '../AppText'
import { EmptyState, IconButton, SheetCloseButton } from '../ui'
import { FilePreview, type FilePreviewLoadOptions, type LoadedFileText } from './FilePreview'
import type { ArtifactFileViewerRequest } from './FileViewerContext'
import { ArtifactVideoPlayer } from './ArtifactVideoPlayer'
import { artifactTransferRequest, type FileTransferAction } from '../../lib/file-transfer'
import { useFileTransfer } from './useFileTransfer'
import { FileTransferNotice } from './FileTransferNotice'

interface ArtifactConnectionScope {
  readonly client: AgentServerClient
  readonly key: string
  readonly cacheNamespace: string
  readonly sessionId: string
  readonly profileId: string | null
  readonly generation: number
}

export function ArtifactFileViewerModal({ request, modalInsets, onClose }: { request: ArtifactFileViewerRequest; modalInsets: FullscreenSafeAreaInsets; onClose: () => void }) {
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  // load-bearing: subscribe so validation revocation and primary/second-address client swaps re-render with the live client.
  useAppStore(state => state.validationRevision)
  const serverURL = useAppStore(state => state.serverURL)
  const serverIdentity = useAppStore(state => state.profiles.find(value => value.id === activeProfileId)?.serverIdentity ?? null)
  const selectedSessionId = useAppStore(state => state.selectedSessionId)
  const connected = useAppStore(state => state.connected)
  const connecting = useAppStore(state => state.connecting)
  const switchingProfileId = useAppStore(state => state.switchingProfileId)
  const connection = client
  const connectionKey = `${activeProfileId ?? 'none'}:${profileGeneration}`
  const scope = useMemo<ArtifactConnectionScope>(() => ({
    client: connection,
    key: connectionKey,
    cacheNamespace: serverIdentity || serverURL,
    sessionId: request.sessionId,
    profileId: activeProfileId,
    generation: profileGeneration,
  }), [activeProfileId, connection, connectionKey, profileGeneration, request.sessionId, serverIdentity, serverURL])
  const close = useCallback(() => {
    onClose()
    requestAnimationFrame(dismissAppKeyboard)
  }, [onClose])
  const sessionReady = Boolean(request.sessionId) && selectedSessionId === request.sessionId
  const connectionReady = sessionReady
    && connected
    && !connecting
    && !switchingProfileId
    && connection.isValidated
  const modalPadding = fullscreenModalPadding(modalInsets, Platform.OS)

  return <Modal
    visible
    animationType="slide"
    presentationStyle="fullScreen"
    statusBarTranslucent={Platform.OS === 'android'}
    onRequestClose={close}
  >
    {connectionReady
      ? <ScopedArtifactFileViewer
          key={`${connectionKey}:${request.sessionId}:${request.ownerKey}`}
          request={request}
          connection={scope}
          modalPadding={modalPadding}
          onClose={close}
        />
      : <UnavailableArtifactViewer
          reconnecting={connecting || Boolean(switchingProfileId)}
          sessionChanged={!sessionReady}
          modalPadding={modalPadding}
          onClose={close}
        />}
  </Modal>
}

function ScopedArtifactFileViewer({ request, connection, modalPadding, onClose }: {
  request: ArtifactFileViewerRequest
  connection: ArtifactConnectionScope
  modalPadding: ReturnType<typeof fullscreenModalPadding>
  onClose: () => void
}) {
  const colors = usePalette()
  const { width, height } = useWindowDimensions()
  const layout = mobileFileViewerLayout(width, height)
  const pins = useAppStore(state => state.pins)
  const pinFile = useAppStore(state => state.pinFile)
  const removePin = useAppStore(state => state.removePin)
  const [currentId, setCurrentId] = useState<string | null>(request.initialId)
  const [overflowOpen, setOverflowOpen] = useState(false)
  const [pinBusy, setPinBusy] = useState(false)
  const [error, setError] = useState('')
  const [workspaceInfo, setWorkspaceInfo] = useState<WorkspaceInfo | null>(null)
  const [workspaceInfoResolved, setWorkspaceInfoResolved] = useState(false)
  const activeVideoPauseRef = useRef<(() => void) | null>(null)
  const navigationInFlightRef = useRef(false)
  const closeViewer = useCallback(() => {
    // Pause while the shared native object is still mounted. Letting the modal
    // unmount first queues AVPlayer teardown on the iOS main thread and can
    // make the otherwise app-owned Close control appear frozen.
    try {
      activeVideoPauseRef.current?.()
    } catch {
      activeVideoPauseRef.current = null
    }
    onClose()
  }, [onClose])

  const orderedFiles = useMemo(() => scopedArtifactFiles(request.files, request.sessionId), [request.files, request.sessionId])
  const hasWorkspaceBackedPreview = useMemo(() => orderedFiles.some(value => {
    const valueKind = mobileFileViewerKind(value.filename, value.content_type)
    return Boolean(value.source_path) && (valueKind === 'image' || valueKind === 'pdf')
  }), [orderedFiles])
  const filesById = useMemo(() => new Map(orderedFiles.map(file => [file.id, file])), [orderedFiles])
  const adaptiveFiles = useMemo(() => orderedFiles.map(file => ({
    id: file.id,
    kind: mobileFileViewerKind(file.filename, file.content_type),
  })), [orderedFiles])
  const navigation = useMemo(
    () => reconcileAdaptiveViewerNavigation(adaptiveFiles, currentId, request.initialId),
    [adaptiveFiles, currentId, request.initialId],
  )
  const actionLayout = useMemo(
    () => adaptiveViewerActionLayout(layout, navigation.fileIds.length),
    [layout, navigation.fileIds.length],
  )
  const file = navigation.currentId ? filesById.get(navigation.currentId) ?? null : null
  const fileTransfer = useFileTransfer(`${connection.key}:${request.sessionId}:${file?.id ?? ''}`)
  const kind = file ? mobileFileViewerKind(file.filename, file.content_type) : null
  const workspacePath = file && workspaceInfo ? workspaceRelativeSourcePath(file.source_path, workspaceInfo.root) : null
  const pinned = Boolean(file && pins.some(value => value.kind === 'file' && value.fileId === file.id))

  useEffect(() => {
    if (!hasWorkspaceBackedPreview) {
      setWorkspaceInfoResolved(true)
      return
    }
    let current = true
    void connection.client.workspaceInfo(request.sessionId).then(value => {
      if (current && artifactConnectionIsCurrent(connection)) setWorkspaceInfo(value)
    }).catch(() => undefined).finally(() => {
      if (current && artifactConnectionIsCurrent(connection)) setWorkspaceInfoResolved(true)
    })
    return () => { current = false }
  }, [connection, hasWorkspaceBackedPreview, request.sessionId])

  useEffect(() => {
    if (currentId !== navigation.currentId) setCurrentId(navigation.currentId)
  }, [currentId, navigation.currentId])
  useEffect(() => {
    setOverflowOpen(false)
    setError('')
    navigationInFlightRef.current = false
  }, [file?.id])

  const navigate = useCallback((nextId: string | null) => {
    if (!nextId || nextId === file?.id || navigationInFlightRef.current) return
    navigationInFlightRef.current = true
    // Pause while the outgoing player is still mounted. Both the Android Expo
    // player and the iOS AVPlayer view own their player lifetime and must finish
    // this synchronous navigation handoff before the next preview is selected.
    try {
      activeVideoPauseRef.current?.()
    } catch {
      // Navigation must remain available if the OS already invalidated the
      // outgoing player during a lifecycle transition.
      activeVideoPauseRef.current = null
    }
    setCurrentId(nextId)
    setOverflowOpen(false)
  }, [file?.id])
  const registerActiveVideoPause = useCallback((pause: () => void) => {
    activeVideoPauseRef.current = pause
    return () => {
      if (activeVideoPauseRef.current === pause) activeVideoPauseRef.current = null
    }
  }, [])
  const transfer = useCallback((action: FileTransferAction) => {
    if (!file || !artifactConnectionIsCurrent(connection)) return
    setOverflowOpen(false)
    setError('')
    dismissAppKeyboard()
    void fileTransfer.start(artifactTransferRequest(file, request.sessionId, connection.client, action, () => artifactConnectionIsCurrent(connection)))
  }, [connection, file, fileTransfer.start, request.sessionId])
  const togglePin = useCallback(async () => {
    if (!file || pinBusy || !artifactConnectionIsCurrent(connection)) return
    setPinBusy(true)
    setOverflowOpen(false)
    setError('')
    try {
      const saved = pinned
        ? await removePin(`file:${file.id}`, connection.generation)
        : await pinFile(request.sessionId, file, connection.generation)
      if (!saved && artifactConnectionIsCurrent(connection)) setError(`Could not ${pinned ? 'remove' : 'save'} this pin.`)
    } catch (cause) {
      if (artifactConnectionIsCurrent(connection)) setError(artifactViewerError(cause))
    } finally {
      if (artifactConnectionIsCurrent(connection)) setPinBusy(false)
    }
  }, [connection, file, pinBusy, pinFile, pinned, removePin, request.sessionId])

  const loadText = useCallback(async (limit: number, options?: FilePreviewLoadOptions): Promise<LoadedFileText> => {
    if (!file || (kind !== 'text' && kind !== 'markdown' && kind !== 'html')) throw new Error('No text file is selected.')
    return loadBoundedArtifactText(file, limit, connection, options)
  }, [connection, file, kind])
  const loadPDF = useCallback(async (options?: FilePreviewLoadOptions): Promise<string> => {
    if (!file || kind !== 'pdf') throw new Error('No PDF is selected.')
    if (workspacePath && workspaceMediaPreviewAllowed(workspaceInfo, file, kind)) {
      try {
        return await downloadWorkspaceArtifactPreview(file, workspacePath, connection, options)
      } catch (cause) {
        if (options?.signal?.aborted || !artifactConnectionIsCurrent(connection)) throw cause
      }
    }
    return downloadArtifactToCache(file, connection, 'pdf', options)
  }, [connection, file, kind, workspaceInfo, workspacePath])

  if (!file || !kind) {
    return <View onAccessibilityEscape={closeViewer} style={[styles.root, { backgroundColor: colors.background }, modalPadding]}>
      <ViewerHeader
        layout={layout}
        title="Files"
        subtitle="No supported preview"
        previousId={null}
        nextId={null}
        pinned={false}
        busy={false}
        pinBusy={false}
        fileActionsAvailable={false}
        overflowOpen={false}
        onClose={closeViewer}
        onPrevious={() => undefined}
        onNext={() => undefined}
        onShare={() => undefined}
        onDownload={() => undefined}
        onPin={() => undefined}
        onOverflow={() => undefined}
      />
      <EmptyState title="No supported files" body="Images, videos, PDFs, Markdown, and text files can be previewed here." />
    </View>
  }

  const preview = file.source_path && (kind === 'image' || kind === 'pdf') && !workspaceInfoResolved ? <View style={styles.previewLoading}><ActivityIndicator color={colors.blue} /><Text style={{ color: colors.muted }}>Resolving workspace file…</Text></View> : <ArtifactPreview
    key={`${connection.key}:${file.id}`}
    file={file}
    kind={kind}
    layout={layout}
    connection={connection}
    workspacePath={workspacePath}
    workspaceInfo={workspaceInfo}
    loadText={loadText}
    loadPDF={loadPDF}
    registerVideoPause={registerActiveVideoPause}
    onDownload={() => void transfer('download')}
    onClose={closeViewer}
  />

  return <View onAccessibilityEscape={closeViewer} style={[styles.root, { backgroundColor: colors.background }, modalPadding]}>
    <ViewerHeader
      layout={layout}
      title={artifactFileTitle(file)}
      subtitle={`${navigation.index + 1} of ${navigation.fileIds.length}${formatBytes(file.size) ? ` · ${formatBytes(file.size)}` : ''}`}
      previousId={navigation.previousId}
      nextId={navigation.nextId}
      pinned={pinned}
      busy={fileTransfer.busy}
      pinBusy={pinBusy}
      overflowOpen={overflowOpen}
      onClose={closeViewer}
      onPrevious={() => navigate(navigation.previousId)}
      onNext={() => navigate(navigation.nextId)}
      onShare={() => void transfer('share')}
      onDownload={() => void transfer('download')}
      onPin={() => void togglePin()}
      onOverflow={() => setOverflowOpen(value => !value)}
    />
    {layout === 'phone' && overflowOpen ? <PhoneOverflowActions
      actions={actionLayout.overflow}
      pinned={pinned}
      disabled={fileTransfer.busy || pinBusy}
      onDownload={() => void transfer('download')}
      onPin={() => void togglePin()}
    /> : null}
    <FileTransferNotice state={fileTransfer.state} onCancel={fileTransfer.cancel} onDismiss={fileTransfer.dismiss} />
    {error ? <View style={[styles.inlineError, { backgroundColor: `${colors.red}12`, borderColor: `${colors.red}38` }]}><Text style={[styles.inlineErrorText, { color: colors.red }]}>{error}</Text></View> : null}
    {layout === 'pad' && actionLayout.showFileRail
      ? <View style={styles.padBody}>
          <ArtifactSidebar
            files={navigation.fileIds.map(id => filesById.get(id)).filter((value): value is AgentFile => Boolean(value))}
            selectedId={file.id}
            onSelect={navigate}
          />
          <View style={styles.preview}>{preview}</View>
        </View>
      : <View style={styles.preview}>{preview}</View>}
    {layout === 'phone' ? <PhoneNavigation
      previousId={navigation.previousId}
      nextId={navigation.nextId}
      current={navigation.index + 1}
      total={navigation.fileIds.length}
      onPrevious={() => navigate(navigation.previousId)}
      onNext={() => navigate(navigation.nextId)}
    /> : null}
  </View>
}

function ViewerHeader({
  layout,
  title,
  subtitle,
  previousId,
  nextId,
  pinned,
  busy,
  pinBusy,
  fileActionsAvailable = true,
  overflowOpen,
  onClose,
  onPrevious,
  onNext,
  onShare,
  onDownload,
  onPin,
  onOverflow,
}: {
  layout: MobileFileViewerLayout
  title: string
  subtitle: string
  previousId: string | null
  nextId: string | null
  pinned: boolean
  busy: boolean
  pinBusy: boolean
  fileActionsAvailable?: boolean
  overflowOpen: boolean
  onClose: () => void
  onPrevious: () => void
  onNext: () => void
  onShare: () => void
  onDownload: () => void
  onPin: () => void
  onOverflow: () => void
}) {
  const colors = usePalette()
  const actions = adaptiveViewerActionLayout(layout, previousId || nextId ? 2 : 1)
  return <View collapsable={false} pointerEvents="auto" style={[styles.header, { borderColor: colors.border, backgroundColor: colors.background }]}>
    <SheetCloseButton onPress={onClose} label="Close file viewer" testID="artifact-file-viewer-close" activateOnPressIn />
    {actions.header.includes('previous') ? <IconButton icon={ChevronLeft} disabled={!previousId} onPress={onPrevious} label="Previous file" /> : null}
    {actions.header.includes('next') ? <IconButton icon={ChevronRight} disabled={!nextId} onPress={onNext} label="Next file" /> : null}
    <View style={styles.headerIdentity}>
      <Text style={[styles.headerTitle, { color: colors.text }]} numberOfLines={1}>{title}</Text>
      <Text style={[styles.headerSubtitle, { color: colors.muted }]} numberOfLines={1}>{subtitle}</Text>
    </View>
    {busy ? <View style={styles.headerBusy}><ActivityIndicator size="small" color={colors.blue} /></View> : null}
    {fileActionsAvailable && actions.header.includes('share') ? <IconButton icon={Share2} disabled={busy} onPress={onShare} label="Share file" /> : null}
    {fileActionsAvailable && actions.header.includes('download') ? <IconButton icon={Download} disabled={busy} onPress={onDownload} label="Download file" /> : null}
    {fileActionsAvailable && actions.header.includes('pin') ? <IconButton icon={Pin} selected={pinned} disabled={pinBusy} onPress={onPin} label={pinned ? 'Unpin file' : 'Pin file'} /> : null}
    {fileActionsAvailable && actions.header.includes('overflow') ? <IconButton icon={MoreHorizontal} selected={overflowOpen} disabled={busy || pinBusy} onPress={onOverflow} label="More file actions" /> : null}
  </View>
}

function PhoneOverflowActions({ actions, pinned, disabled, onDownload, onPin }: {
  actions: ReturnType<typeof adaptiveViewerActionLayout>['overflow']
  pinned: boolean
  disabled: boolean
  onDownload: () => void
  onPin: () => void
}) {
  const colors = usePalette()
  return <View style={[styles.phoneOverflow, { borderColor: colors.border, backgroundColor: colors.surface }]}>
    {actions.includes('download') ? <Pressable accessibilityRole="button" accessibilityLabel="Download file" disabled={disabled} onPress={onDownload} style={({ pressed }) => [styles.phoneAction, { opacity: disabled ? 0.35 : pressed ? 0.65 : 1 }]}><Download size={17} color={colors.blue} /><Text style={{ color: colors.text, fontWeight: '700' }}>Download</Text></Pressable> : null}
    {actions.includes('pin') ? <Pressable accessibilityRole="button" accessibilityLabel={pinned ? 'Unpin file' : 'Pin file'} disabled={disabled} onPress={onPin} style={({ pressed }) => [styles.phoneAction, { opacity: disabled ? 0.35 : pressed ? 0.65 : 1 }]}><Pin size={17} color={pinned ? colors.blue : colors.muted} /><Text style={{ color: colors.text, fontWeight: '700' }}>{pinned ? 'Unpin' : 'Pin'}</Text></Pressable> : null}
  </View>
}

function PhoneNavigation({ previousId, nextId, current, total, onPrevious, onNext }: {
  previousId: string | null
  nextId: string | null
  current: number
  total: number
  onPrevious: () => void
  onNext: () => void
}) {
  const colors = usePalette()
  return <View style={[styles.phoneNavigation, { borderColor: colors.border, backgroundColor: colors.background }]}>
    <IconButton icon={ChevronLeft} touchSize={48} disabled={!previousId} onPress={onPrevious} label="Previous file" />
    <Text style={[styles.phoneNavigationCount, { color: colors.muted }]}>{current} / {total}</Text>
    <IconButton icon={ChevronRight} touchSize={48} disabled={!nextId} onPress={onNext} label="Next file" />
  </View>
}

function ArtifactSidebar({ files, selectedId, onSelect }: { files: AgentFile[]; selectedId: string; onSelect: (id: string) => void }) {
  const colors = usePalette()
  return <View style={[styles.sidebar, { borderColor: colors.border, backgroundColor: colors.surface }]}>
    <View style={styles.sidebarHeading}><Text style={[styles.sidebarTitle, { color: colors.muted }]}>FILES</Text><Text style={[styles.sidebarCount, { color: colors.muted }]}>{files.length}</Text></View>
    <FlashList
      data={files}
      keyExtractor={file => file.id}
      contentContainerStyle={styles.sidebarList}
      showsVerticalScrollIndicator={false}
      renderItem={({ item: file }) => {
        const kind = mobileFileViewerKind(file.filename, file.content_type)
        const ItemIcon = artifactKindIcon(kind)
        const selected = file.id === selectedId
        return <Pressable
          key={file.id}
          accessibilityRole="button"
          accessibilityLabel={`Open ${artifactFileTitle(file)}`}
          accessibilityState={{ selected }}
          onPress={() => onSelect(file.id)}
          style={({ pressed }) => [styles.sidebarItem, { backgroundColor: selected ? colors.raised : 'transparent', opacity: pressed ? 0.65 : 1 }]}
        >
          <ItemIcon size={18} color={selected ? colors.blue : colors.muted} />
          <View style={styles.sidebarIdentity}><Text style={[styles.sidebarName, { color: colors.text }]} numberOfLines={2}>{artifactFileTitle(file)}</Text><Text style={[styles.sidebarMeta, { color: colors.muted }]} numberOfLines={1}>{artifactKindLabel(kind)}{formatBytes(file.size) ? ` · ${formatBytes(file.size)}` : ''}</Text></View>
        </Pressable>
      }}
    />
  </View>
}

function ArtifactPreview({ file, kind, layout, connection, workspacePath, workspaceInfo, loadText, loadPDF, registerVideoPause, onDownload, onClose }: {
  file: AgentFile
  kind: MobileFileViewerKind
  layout: MobileFileViewerLayout
  connection: ArtifactConnectionScope
  workspacePath: string | null
  workspaceInfo: WorkspaceInfo | null
  loadText: (limit: number, options?: FilePreviewLoadOptions) => Promise<LoadedFileText>
  loadPDF: (options?: FilePreviewLoadOptions) => Promise<string>
  registerVideoPause: (pause: () => void) => () => void
  onDownload: () => void
  onClose: () => void
}) {
  const connectionReady = connection.client.isValidated
  const automaticPreviewAllowed = artifactAutomaticPreviewAllowed(file, kind, layout)
  const artifactURL = connectionReady ? connection.client.fileURL(connection.sessionId, file.id) : null
  const liveImageURL = useMemo(() => connectionReady && automaticPreviewAllowed && workspacePath && kind === 'image' && workspaceMediaPreviewAllowed(workspaceInfo, file, kind)
    ? `${connection.client.workspacePreviewURL(connection.sessionId, workspacePath)}&opened=${Date.now()}`
    : null, [automaticPreviewAllowed, connection, connectionReady, file, kind, workspaceInfo, workspacePath])
  if (!connectionReady || !artifactURL) {
    return <EmptyState title="Server unavailable" body="Reconnect this server to preview chat files." />
  }
  if (kind === 'video') {
    return <ArtifactVideoPlayer
      file={file}
      layout={layout}
      connection={connection}
      registerPause={registerVideoPause}
      onDownload={onDownload}
      onClose={onClose}
    />
  }
  const preview = <FilePreview
    name={file.filename}
    contentType={file.content_type}
    size={kind === 'text' || kind === 'markdown' || kind === 'html' ? undefined : file.size}
    layout={layout}
    previewURL={kind === 'image' && automaticPreviewAllowed ? liveImageURL ?? artifactURL : undefined}
    fallbackPreviewURL={kind === 'image' && automaticPreviewAllowed && liveImageURL ? artifactURL : undefined}
    imageCacheKeys={kind === 'image' ? { [artifactURL]: attachmentCacheKey(connection.sessionId, file.id) } : undefined}
    headers={connection.client.authHeaders()}
    loadText={kind === 'text' || kind === 'markdown' || kind === 'html' ? loadText : undefined}
    loadLocalPreview={kind === 'pdf' && automaticPreviewAllowed ? loadPDF : undefined}
    imageViewer={kind === 'image' ? {
      onDismiss: adaptiveViewerDismissAllowed(layout, { source: 'content', kind: 'image', zoomScale: 1 }) ? onClose : undefined,
      testID: 'artifact-image-dismiss-surface',
      gestureTestID: 'artifact-image-dismiss-gesture',
    } : undefined}
    onDownload={onDownload}
  />
  return preview
}

function UnavailableArtifactViewer({ reconnecting, sessionChanged, modalPadding, onClose }: { reconnecting: boolean; sessionChanged: boolean; modalPadding: ReturnType<typeof fullscreenModalPadding>; onClose: () => void }) {
  const colors = usePalette()
  return <View onAccessibilityEscape={onClose} style={[styles.root, { backgroundColor: colors.background }, modalPadding]}>
    <View collapsable={false} pointerEvents="auto" style={[styles.header, { borderColor: colors.border, backgroundColor: colors.background }]}>
      <SheetCloseButton onPress={onClose} label="Close file viewer" testID="artifact-file-viewer-close" />
      <Text style={[styles.headerTitle, { color: colors.text }]}>File viewer</Text>
    </View>
    <EmptyState
      title={sessionChanged ? 'Chat changed' : reconnecting ? 'Verifying file access…' : 'Server unavailable'}
      body={sessionChanged ? 'Close this viewer and open the file from the active chat.' : 'Reconnect this server to preview chat files.'}
    />
  </View>
}

function scopedArtifactFiles(files: readonly AgentFile[], sessionId: string): AgentFile[] {
  const seen = new Set<string>()
  return filesNewestFirst(files).filter(file => {
    const id = file.id.trim()
    if (!id || id !== file.id || seen.has(id)) return false
    if (file.session_id && file.session_id !== sessionId) return false
    seen.add(id)
    return true
  })
}

const FULL_GZIP_TEXT_DOWNLOAD_MAX_BYTES = 8 * 1024 * 1024
let previewDownloadSequence = 0

async function loadBoundedArtifactText(
  file: AgentFile,
  requestedLimit: number,
  connection: ArtifactConnectionScope,
  options?: FilePreviewLoadOptions,
): Promise<LoadedFileText> {
  assertArtifactFileScope(file, connection)
  if (file.size === 0) return { content: '', truncated: false }
  const limit = Math.max(1, Math.min(Math.floor(requestedLimit), 8 * 1024 * 1024))
  const knownSize = typeof file.size === 'number' && Number.isSafeInteger(file.size) && file.size > 0 ? file.size : null
  // Files up to 8 MiB skip Range so the server can gzip-compress HTML/text (5-10x faster over
  // slow links) and the full immutable file is cached on disk for instant reopens. Larger or
  // unknown-size files stay range-bounded via the same native File.downloadFileAsync transport.
  const downloadFull = knownSize != null && knownSize <= Math.max(limit, FULL_GZIP_TEXT_DOWNLOAD_MAX_BYTES)

  if (downloadFull) {
    const cached = artifactCacheFile(file, connection)
    if (cached.exists && cached.size === knownSize) {
      if (!artifactConnectionIsCurrent(connection)) throw new Error('The active server or chat changed while opening this file.')
      return readBoundedCachedText(cached, limit, knownSize)
    }
    const downloaded = await downloadWithNativeProgress({
      url: () => connection.client.fileURL(connection.sessionId, file.id),
      headers: () => connection.client.authHeaders(),
      destination: cached,
      expectedBytes: knownSize,
      signal: options?.signal,
      onProgress: options?.onProgress,
      isCurrent: () => artifactConnectionIsCurrent(connection),
      assertScope: () => assertArtifactFileScope(file, connection),
      label: `Opening ${file.filename}…`,
    })
    if (!downloaded.exists || downloaded.size == null) throw new Error('The downloaded file is unavailable.')
    if (downloaded.size !== knownSize) {
      safeDeleteFile(downloaded)
      throw new Error('The downloaded file did not match the server metadata.')
    }
    return readBoundedCachedText(downloaded, limit, knownSize)
  }

  const tempDir = previewTempDirectory()
  const tempFile = new File(tempDir, `text-${Date.now()}-${++previewDownloadSequence}.part`)
  const boundedTotal = knownSize != null ? Math.min(knownSize, limit) : limit
  try {
    const downloaded = await downloadWithNativeProgress({
      url: () => connection.client.fileURL(connection.sessionId, file.id),
      headers: () => ({ ...connection.client.authHeaders(), Range: `bytes=0-${limit - 1}` }),
      destination: tempFile,
      expectedBytes: boundedTotal,
      maxBytes: limit,
      signal: options?.signal,
      onProgress: options?.onProgress,
      isCurrent: () => artifactConnectionIsCurrent(connection),
      assertScope: () => assertArtifactFileScope(file, connection),
      label: `Opening ${file.filename}…`,
    })
    const actualSize = downloaded.size ?? 0
    if (actualSize > limit) throw new Error('The text preview response exceeded its memory limit.')
    const content = (await downloaded.text()).replace(/^\uFEFF/, '')
    return {
      content,
      truncated: knownSize != null ? knownSize > actualSize : actualSize >= limit,
    }
  } finally {
    safeDeleteFile(tempFile)
  }
}

async function readBoundedCachedText(file: File, limit: number, totalSize: number): Promise<LoadedFileText> {
  const truncated = totalSize > limit
  if (!truncated) {
    return { content: (await file.text()).replace(/^\uFEFF/, ''), truncated: false }
  }
  // Yield a turn before synchronous FileHandle.readBytes so the loading view paints first on cache hits.
  await new Promise<void>(resolve => setTimeout(resolve, 0))
  const openable = file as unknown as { open?: () => { readBytes: (length: number) => Uint8Array; close: () => void } }
  if (typeof openable.open === 'function') {
    const handle = openable.open()
    try {
      const bytes = handle.readBytes(limit)
      return { content: decodeUtf8(bytes).replace(/^\uFEFF/, ''), truncated: true }
    } finally {
      try { handle.close() } catch { /* ignore */ }
    }
  }
  const full = (await file.text()).replace(/^\uFEFF/, '')
  return { content: sliceUtf8Prefix(full, limit), truncated: true }
}

function workspaceMediaPreviewAllowed(info: WorkspaceInfo | null, file: AgentFile, kind: MobileFileViewerKind): boolean {
  if (!info || (kind !== 'image' && kind !== 'pdf')) return false
  if (typeof file.size === 'number' && typeof info.max_preview_file_bytes === 'number' && file.size > info.max_preview_file_bytes) return false
  const recordedType = file.content_type?.split(';', 1)[0].trim().toLocaleLowerCase()
  const contentType = kind === 'pdf'
    ? 'application/pdf'
    : recordedType && recordedType !== 'application/octet-stream' && recordedType !== 'binary/octet-stream'
      ? recordedType
      : inferredMobileFileContentType(file.filename).toLocaleLowerCase()
  const advertised = info.preview_media_types
  if (!advertised?.length) return contentType.startsWith('image/') || contentType === 'application/pdf'
  return advertised.some(value => {
    const pattern = value.trim().toLocaleLowerCase()
    return pattern.endsWith('/*') ? contentType.startsWith(pattern.slice(0, -1)) : pattern === contentType
  })
}

const PDF_PREVIEW_LIMIT_ERROR = `This PDF is larger than the ${PDF_PREVIEW_MAX_BYTES / (1024 * 1024)} MiB in-app preview limit.`

function artifactAutomaticPreviewAllowed(file: AgentFile, kind: MobileFileViewerKind, layout: MobileFileViewerLayout): boolean {
  if (kind !== 'image' && kind !== 'pdf') return true
  if (kind === 'pdf') {
    // Unknown-size PDFs are still safe to preview because downloadWithNativeProgress bounds them at PDF_PREVIEW_MAX_BYTES.
    if (typeof file.size !== 'number' || !Number.isFinite(file.size) || file.size < 0) return true
    return file.size <= PDF_PREVIEW_MAX_BYTES
  }
  if (typeof file.size !== 'number' || !Number.isFinite(file.size) || file.size < 0) return false
  const limit = layout === 'phone' ? 40 * 1024 * 1024 : 100 * 1024 * 1024
  return file.size <= limit
}

async function downloadWorkspaceArtifactPreview(
  file: AgentFile,
  path: string,
  connection: ArtifactConnectionScope,
  options?: FilePreviewLoadOptions,
): Promise<string> {
  assertArtifactFileScope(file, connection)
  const scopeHash = artifactCacheScopeHash(connection.cacheNamespace, connection.sessionId, `workspace:${path}:${file.id}`)
  const destination = new File(previewCacheDirectory(), `workspace-artifact-${scopeHash}.pdf`)
  safeDeleteFile(destination)
  const downloaded = await downloadWithNativeProgress({
    url: () => connection.client.workspacePreviewURL(connection.sessionId, path),
    headers: () => connection.client.authHeaders(),
    destination,
    expectedBytes: typeof file.size === 'number' && file.size > 0 ? file.size : null,
    maxBytes: PDF_PREVIEW_MAX_BYTES,
    limitError: PDF_PREVIEW_LIMIT_ERROR,
    signal: options?.signal,
    onProgress: options?.onProgress,
    isCurrent: () => artifactConnectionIsCurrent(connection),
    assertScope: () => assertArtifactFileScope(file, connection),
    label: `Opening ${file.filename}…`,
  })
  if (downloaded.size != null && downloaded.size > PDF_PREVIEW_MAX_BYTES) {
    safeDeleteFile(downloaded)
    throw new Error(PDF_PREVIEW_LIMIT_ERROR)
  }
  return downloaded.uri
}

async function downloadArtifactToCache(
  file: AgentFile,
  connection: ArtifactConnectionScope,
  forcedExtension = '',
  options?: FilePreviewLoadOptions,
): Promise<string> {
  assertArtifactFileScope(file, connection)
  const isPdf = forcedExtension.replace(/^\.+/, '').toLocaleLowerCase() === 'pdf'
  const destination = artifactCacheFile(file, connection, forcedExtension)
  const expected = typeof file.size === 'number' && Number.isSafeInteger(file.size) && file.size >= 0 ? file.size : null
  if (destination.exists && (expected == null || destination.size === expected)) {
    if (isPdf && destination.size != null && destination.size > PDF_PREVIEW_MAX_BYTES) {
      safeDeleteFile(destination)
      throw new Error(PDF_PREVIEW_LIMIT_ERROR)
    }
    if (!artifactConnectionIsCurrent(connection)) throw new Error('The active server or chat changed while opening this file.')
    return destination.uri
  }
  safeDeleteFile(destination)
  const downloaded = await downloadWithNativeProgress({
    url: () => connection.client.fileURL(connection.sessionId, file.id),
    headers: () => connection.client.authHeaders(),
    destination,
    expectedBytes: expected,
    maxBytes: isPdf ? PDF_PREVIEW_MAX_BYTES : undefined,
    limitError: isPdf ? PDF_PREVIEW_LIMIT_ERROR : undefined,
    signal: options?.signal,
    onProgress: options?.onProgress,
    isCurrent: () => artifactConnectionIsCurrent(connection),
    assertScope: () => assertArtifactFileScope(file, connection),
    label: `Opening ${file.filename}…`,
  })
  if (!downloaded.exists || downloaded.size == null) throw new Error('The downloaded file is unavailable.')
  if (expected != null && downloaded.size !== expected) {
    safeDeleteFile(downloaded)
    throw new Error('The downloaded file did not match the server metadata.')
  }
  if (isPdf && downloaded.size > PDF_PREVIEW_MAX_BYTES) {
    safeDeleteFile(downloaded)
    throw new Error(PDF_PREVIEW_LIMIT_ERROR)
  }
  return downloaded.uri
}

async function downloadWithNativeProgress(config: {
  url: () => string
  headers: () => Record<string, string>
  destination: File
  expectedBytes: number | null
  maxBytes?: number
  limitError?: string
  signal?: AbortSignal
  onProgress?: (progress: DownloadProgress) => void
  isCurrent: () => boolean
  assertScope: () => void
  label: string
}): Promise<File> {
  const speed = createDownloadSpeedTracker()
  speed.reset(0)
  let exceededLimit = false
  config.onProgress?.({ loadedBytes: 0, totalBytes: config.expectedBytes, bytesPerSecond: null, label: config.label })
  const downloaded = await readFileWithRetry(async () => {
    config.assertScope()
    const attemptController = new AbortController()
    const abortAttempt = () => attemptController.abort()
    if (config.signal?.aborted) abortAttempt()
    else config.signal?.addEventListener('abort', abortAttempt, { once: true })
    try {
      return await File.downloadFileAsync(config.url(), config.destination, {
        headers: config.headers(),
        signal: attemptController.signal,
        idempotent: true,
        onProgress: progress => {
          if (attemptController.signal.aborted || !config.isCurrent()) return
          const bytesWritten = Math.max(0, Number.isFinite(progress.bytesWritten) ? progress.bytesWritten : 0)
          if (config.maxBytes != null && bytesWritten > config.maxBytes + 64 * 1024) {
            exceededLimit = true
            attemptController.abort()
            return
          }
          const reportedTotal = typeof progress.totalBytes === 'number' && Number.isFinite(progress.totalBytes) && progress.totalBytes > 0
            ? progress.totalBytes
            : null
          const totalBytes = reportedTotal ?? config.expectedBytes
          config.onProgress?.({
            loadedBytes: bytesWritten,
            totalBytes,
            bytesPerSecond: speed.sample(bytesWritten),
            label: config.label,
          })
        },
      })
    } catch (cause) {
      safeDeleteFile(config.destination)
      if (exceededLimit) throw new Error(config.limitError ?? 'The text preview response exceeded its memory limit.')
      throw cause
    } finally {
      config.signal?.removeEventListener('abort', abortAttempt)
    }
  }, {
    signal: config.signal,
    onRetry: () => {
      speed.reset(0)
      config.onProgress?.({
        loadedBytes: 0,
        totalBytes: config.expectedBytes,
        bytesPerSecond: null,
        label: 'The connection dropped. Retrying…',
      })
    },
  })
  if (!config.isCurrent()) {
    safeDeleteFile(downloaded)
    throw new Error('The active server or chat changed while opening this file.')
  }
  return downloaded
}

function previewCacheDirectory(): Directory {
  const dir = new Directory(Paths.cache, 'agentsdock-preview-cache')
  dir.create({ idempotent: true, intermediates: true })
  return dir
}

function previewTempDirectory(): Directory {
  const dir = new Directory(Paths.cache, 'agentsdock-preview-temp')
  dir.create({ idempotent: true, intermediates: true })
  return dir
}

function artifactCacheFile(file: AgentFile, connection: ArtifactConnectionScope, forcedExtension = ''): File {
  const extension = forcedExtension.replace(/^\.+/, '').toLocaleLowerCase()
  const shortName = shortCacheFilename(file.filename, extension)
  const scopeHash = artifactCacheScopeHash(connection.cacheNamespace, connection.sessionId, file.id)
  return new File(previewCacheDirectory(), `artifact-${scopeHash}-${shortName}`)
}

function safeDeleteFile(file: File): void {
  try {
    if (file.exists) file.delete()
  } catch { /* Cache eviction is harmless. */ }
}

function artifactConnectionIsCurrent(connection: ArtifactConnectionScope): boolean {
  return capturedConnectionIsCurrent(connection.client, connection.profileId, connection.generation)
    && useAppStore.getState().selectedSessionId === connection.sessionId
}

function assertArtifactFileScope(file: AgentFile, connection: ArtifactConnectionScope): void {
  if (!artifactConnectionIsCurrent(connection)) throw new Error('The active server or chat changed while opening this file.')
  if (!file.id.trim() || file.id !== file.id.trim()) throw new Error('The file identity is invalid.')
  if (file.session_id && file.session_id !== connection.sessionId) throw new Error('This file belongs to another chat.')
}

function artifactFileTitle(file: AgentFile): string { return file.title?.trim() || file.filename }
function shortCacheFilename(value: string, forcedExtension: string): string {
  const safe = value.replace(/[^a-zA-Z0-9._-]+/g, '_').slice(-72) || 'file'
  return forcedExtension && !safe.toLocaleLowerCase().endsWith(`.${forcedExtension}`)
    ? `${safe}.${forcedExtension}`
    : safe
}
function artifactCacheScopeHash(cacheNamespace: string, sessionId: string, fileId: string): string {
  const scope = `${cacheNamespace}\u0000${sessionId}\u0000${fileId}`
  let first = 0x811c9dc5
  let second = 0x9e3779b9
  for (let index = 0; index < scope.length; index += 1) {
    const code = scope.charCodeAt(index)
    first = Math.imul(first ^ code, 0x01000193)
    second = Math.imul(second ^ code, 0x85ebca6b)
  }
  return `${(first >>> 0).toString(16).padStart(8, '0')}${(second >>> 0).toString(16).padStart(8, '0')}`
}
function artifactViewerError(cause: unknown): string { return (cause instanceof Error ? cause.message : String(cause)).replace(/^Error:\s*/i, '').trim() || 'The file operation failed.' }
function artifactKindLabel(kind: MobileFileViewerKind): string {
  if (kind === 'image') return 'Image'
  if (kind === 'video') return 'Video'
  if (kind === 'pdf') return 'PDF'
  if (kind === 'markdown') return 'Markdown'
  if (kind === 'html') return 'HTML'
  if (kind === 'text') return 'Text'
  return 'File'
}
function artifactKindIcon(kind: MobileFileViewerKind) {
  if (kind === 'image') return FileImage
  if (kind === 'video') return Film
  if (kind === 'pdf' || kind === 'markdown' || kind === 'html' || kind === 'text') return FileText
  return FileIcon
}

const styles = StyleSheet.create({
  root: { flex: 1 },
  // shadow*: iOS draws the shadow Android casts for elevation 20 (measured on Android build 78).
  header: { minHeight: 64, flexShrink: 0, position: 'relative', zIndex: 20, elevation: 20, shadowOffset: { width: 0, height: 4 }, shadowOpacity: 0.13, shadowRadius: 14, flexDirection: 'row', alignItems: 'center', gap: 4, borderBottomWidth: StyleSheet.hairlineWidth, paddingHorizontal: 8, paddingVertical: 8 },
  headerIdentity: { flex: 1, minWidth: 0, paddingHorizontal: 3 },
  headerTitle: { fontSize: 14, lineHeight: 18, fontWeight: '800' },
  headerSubtitle: { fontSize: 10, lineHeight: 14, marginTop: 1 },
  headerBusy: { width: 24, alignItems: 'center', justifyContent: 'center' },
  inlineError: { minHeight: 36, borderBottomWidth: StyleSheet.hairlineWidth, paddingHorizontal: 14, paddingVertical: 8, justifyContent: 'center' },
  inlineErrorText: { fontSize: 11, lineHeight: 16 },
  preview: { flex: 1, minWidth: 0, minHeight: 0, overflow: 'hidden' },
  previewLoading: { flex: 1, minHeight: 0, alignItems: 'center', justifyContent: 'center', gap: 9 },
  padBody: { flex: 1, minHeight: 0, flexDirection: 'row' },
  sidebar: { width: 286, minWidth: 230, maxWidth: 340, borderRightWidth: StyleSheet.hairlineWidth },
  sidebarHeading: { minHeight: 38, paddingHorizontal: 12, flexDirection: 'row', alignItems: 'center', justifyContent: 'space-between' },
  sidebarTitle: { fontSize: 10, fontWeight: '800', letterSpacing: 0.6 },
  sidebarCount: { fontSize: 10, fontVariant: ['tabular-nums'] },
  sidebarList: { paddingHorizontal: 7, paddingBottom: 16 },
  sidebarItem: { minHeight: 58, borderRadius: 7, paddingHorizontal: 9, paddingVertical: 7, flexDirection: 'row', alignItems: 'center', gap: 9 },
  sidebarIdentity: { flex: 1, minWidth: 0 },
  sidebarName: { fontSize: 12, lineHeight: 16, fontWeight: '700' },
  sidebarMeta: { fontSize: 10, lineHeight: 14, marginTop: 2 },
  phoneOverflow: { minHeight: 52, borderBottomWidth: StyleSheet.hairlineWidth, paddingHorizontal: 10, flexDirection: 'row', alignItems: 'center', justifyContent: 'flex-end', gap: 4 },
  phoneAction: { minWidth: 116, minHeight: 44, borderRadius: 7, paddingHorizontal: 13, flexDirection: 'row', alignItems: 'center', justifyContent: 'center', gap: 7 },
  phoneNavigation: { minHeight: 58, borderTopWidth: StyleSheet.hairlineWidth, paddingHorizontal: 10, flexDirection: 'row', alignItems: 'center', justifyContent: 'space-between' },
  phoneNavigationCount: { minWidth: 72, fontSize: 11, fontWeight: '700', fontVariant: ['tabular-nums'], textAlign: 'center' },
})
