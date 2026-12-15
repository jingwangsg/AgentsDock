import { lazy, Suspense, useCallback, useEffect, useId, useMemo, useRef, useState, useSyncExternalStore } from 'react'
import { AppState as NativeAppState, Platform, Pressable, StyleSheet, View, type LayoutChangeEvent } from 'react-native'
import { Image } from 'expo-image'
import type { VideoThumbnail } from 'expo-video'
import { Download, File, Frame, Images, Maximize2, Pin, Play } from 'lucide-react-native'
import type { AgentServerClient } from '../api/AgentServerClient'
import { attachmentImageSource, capturedConnectionIsCurrent, client, useAppStore } from '../store/useAppStore'
import { usePalette } from '../theme'
import { Text } from './AppText'
import { DeferredLoadBoundary } from './DeferredLoadBoundary'
import type { AgentFile } from '../types'
import { agentFileAbsolutePath, filesNewestFirst, formatBytes, isImage, isMedia, isVideo } from '../lib/format'
import { boundedMediaClaimsForOwner, nextBoundedVisibleCount, pendingImageThumbnails } from '../lib/media-viewer-state'
import { importWithDeadline } from '../lib/deferred-import'
import { SerialWorkQueue } from '../lib/serial-work-queue'
import { dismissAppKeyboard } from '../lib/app-keyboard'
import { IconButton } from './ui'
import { CopyTextButton } from './CopyTextButton'
import { mobileFileViewerKind } from '../lib/file-viewer'
import { agentFileCanvasName, openCanvas } from '../lib/canvas-links'
import { useFileViewer } from './file-viewer/FileViewerContext'
import { artifactTransferRequest } from '../lib/file-transfer'
import { useFileTransfer } from './file-viewer/useFileTransfer'
import { FileTransferNotice } from './file-viewer/FileTransferNotice'

// Importing expo-video registers and patches its native shared-object class at
// module scope. Defer that work until a visible video has won the bounded
// thumbnail queue rather than doing it during every app launch.
const VideoThumbnailLoader = lazy(() => importWithDeadline(
  () => import('./VideoThumbnailLoader'),
  'Video thumbnail loader',
  6_000,
).then(module => ({
  default: module.VideoThumbnailLoader,
})))

const TILE_GAP = 8
const TIMELINE_MEDIA_LIMIT = 4
const INSPECTOR_MEDIA_LIMIT = 8
const TIMELINE_FILE_LIMIT = 3
const INSPECTOR_FILE_LIMIT = 6
const AUTOMATIC_VIDEO_THUMBNAIL_LIMIT = 4
const videoThumbnailQueue = new SerialWorkQueue()
const imageThumbnailQueue = new SerialWorkQueue()
interface AutomaticVideoThumbnailScope {
  owners: Map<string, readonly string[]>
  listeners: Set<() => void>
}
const automaticVideoThumbnailScopes = new Map<string, AutomaticVideoThumbnailScope>()
// Android hands back expo-video's frame; iOS a data URI read without a player.
type VideoThumbnailImage = VideoThumbnail | { uri: string }
interface MediaConnectionScope {
  readonly client: AgentServerClient
  readonly key: string
  readonly sessionId: string
  readonly profileId: string | null
  readonly generation: number
}

interface MediaGridProps {
  files: AgentFile[]
  sessionId: string
  compact?: boolean
  ownerKey?: string
  onViewerRequested?: () => void
  onOpenCanvas?: (name: string) => void
}

export function MediaGrid({ files, sessionId, compact = false, ownerKey = 'standalone', onViewerRequested, onOpenCanvas }: MediaGridProps) {
  const thumbnailOwnerInstanceId = useId()
  const colors = usePalette()
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const connected = useAppStore(state => state.connected)
  const connecting = useAppStore(state => state.connecting)
  const switchingProfileId = useAppStore(state => state.switchingProfileId)
  const connection = client
  const connectionKey = `${activeProfileId ?? 'none'}:${profileGeneration}`
  const connectionReady = connected && !connecting && !switchingProfileId && connection.isValidated
  const connectionScope = useMemo<MediaConnectionScope>(() => ({
    client: connection,
    key: connectionKey,
    sessionId,
    profileId: activeProfileId,
    generation: profileGeneration,
  }), [activeProfileId, connection, connectionKey, profileGeneration, sessionId])
  if (!files.length) return null
  if (!connectionReady) {
    return <View style={[styles.unavailable, { backgroundColor: colors.raised, borderColor: colors.border }]}>
      <Text style={[styles.unavailableText, { color: colors.muted }]}>{connecting || switchingProfileId ? 'Verifying media access…' : 'Media is available after this server reconnects.'}</Text>
    </View>
  }
  return <ScopedMediaGrid
    key={`${connectionKey}:${sessionId}:${ownerKey}:${compact ? 'compact' : 'timeline'}`}
    files={files}
    sessionId={sessionId}
    compact={compact}
    onViewerRequested={onViewerRequested}
    onOpenCanvas={onOpenCanvas}
    thumbnailOwnerKey={`${compact ? 'compact' : 'timeline'}:${ownerKey}:${thumbnailOwnerInstanceId}`}
    connectionScope={connectionScope}
  />
}

function ScopedMediaGrid({ files, sessionId, compact, onViewerRequested, onOpenCanvas, thumbnailOwnerKey, connectionScope }: MediaGridProps & { thumbnailOwnerKey: string; connectionScope: MediaConnectionScope }) {
  const colors = usePalette()
  const { openArtifacts, viewerActive } = useFileViewer()
  const connectionKey = connectionScope.key
  const transfer = useFileTransfer(`${connectionKey}:${sessionId}`)
  const download = (file: AgentFile) => void transfer.start(artifactTransferRequest(file, sessionId, connectionScope.client, 'download', () => connectionIsCurrent(connectionScope)))
  const pinFile = useAppStore(state => state.pinFile)
  const removePin = useAppStore(state => state.removePin)
  const pins = useAppStore(state => state.pins)
  const pinnedIds = useMemo(() => new Set(pins.filter(value => value.kind === 'file').map(value => value.fileId)), [pins])
  const [containerWidth, setContainerWidth] = useState(0)
  const mediaLimit = compact ? INSPECTOR_MEDIA_LIMIT : TIMELINE_MEDIA_LIMIT
  const fileLimit = compact ? INSPECTOR_FILE_LIMIT : TIMELINE_FILE_LIMIT
  const [visibleMediaCount, setVisibleMediaCount] = useState(mediaLimit)
  const [visibleFileCount, setVisibleFileCount] = useState(fileLimit)
  const scopeKeyRef = useRef(connectionKey)
  scopeKeyRef.current = connectionKey
  useEffect(() => {
    setVisibleMediaCount(mediaLimit)
    setVisibleFileCount(fileLimit)
  }, [connectionKey, fileLimit, mediaLimit, sessionId])
  const orderedFiles = useMemo(() => filesNewestFirst(files), [files])
  const viewerFiles = useMemo(() => orderedFiles.filter(file => !agentFileCanvasName(file, sessionId) && mobileFileViewerKind(file.filename, file.content_type) !== 'unsupported'), [orderedFiles, sessionId])
  const openViewer = useCallback((fileId: string) => {
    if (!viewerFiles.some(file => file.id === fileId)) return
    onViewerRequested?.()
    openArtifacts({ sessionId, files: viewerFiles, initialId: fileId, ownerKey: thumbnailOwnerKey })
    requestAnimationFrame(dismissAppKeyboard)
  }, [onViewerRequested, openArtifacts, sessionId, thumbnailOwnerKey, viewerFiles])
  const openCanvasFile = useCallback((name: string) => {
    if (onOpenCanvas) {
      onOpenCanvas(name)
    } else {
      onViewerRequested?.()
      openCanvas(name, sessionId)
    }
    requestAnimationFrame(dismissAppKeyboard)
  }, [onOpenCanvas, onViewerRequested, sessionId])
  const media = useMemo(() => orderedFiles.filter(isMedia), [orderedFiles])
  const documents = useMemo(() => orderedFiles.filter(file => !isMedia(file)), [orderedFiles])
  const automaticVideoThumbnailIds = useAutomaticVideoThumbnailClaims(
    `${connectionKey}:${sessionId}`,
    thumbnailOwnerKey,
    Platform.OS !== 'android' && viewerActive ? [] : media.filter(isVideo).map(file => file.id),
  )
  const visibleMedia = media.slice(0, visibleMediaCount)
  const visibleDocuments = documents.slice(0, visibleFileCount)
  const compactFileIds = new Set([...visibleMedia, ...visibleDocuments].map(file => file.id))
  const compactFiles = compact ? orderedFiles.filter(file => compactFileIds.has(file.id)) : []
  const columns = mediaColumns(containerWidth, visibleMedia.length)
  const measuredWidth = containerWidth || 320
  const tileWidth = Math.max(118, Math.floor((measuredWidth - TILE_GAP * (columns - 1)) / columns))

  if (!files.length) return null
  const handleLayout = (event: LayoutChangeEvent) => {
    const width = Math.round(event.nativeEvent.layout.width)
    setContainerWidth(current => Math.abs(current - width) < 2 ? current : width)
  }
  const togglePin = (file: AgentFile) => {
    if (scopeKeyRef.current !== connectionKey || !connectionIsCurrent(connectionScope)) return
    void (pinnedIds.has(file.id)
      ? removePin(`file:${file.id}`, connectionScope.generation)
      : pinFile(sessionId, file, connectionScope.generation))
  }

  return (
    <View style={styles.wrap} onLayout={handleLayout}>
      <FileTransferNotice state={transfer.state} onCancel={transfer.cancel} onDismiss={transfer.dismiss} />
      {compactFiles.length ? (
        <View style={styles.compactMediaList}>
          {compactFiles.map(file => {
            if (!isMedia(file)) {
              const canvasName = agentFileCanvasName(file, sessionId)
              const onPreview = canvasName
                ? () => openCanvasFile(canvasName)
                : mobileFileViewerKind(file.filename, file.content_type) !== 'unsupported'
                  ? () => openViewer(file.id)
                  : undefined
              return <FileRow
                key={`${connectionKey}:${file.id}`}
                file={file}
                isCanvas={Boolean(canvasName)}
                pinned={pinnedIds.has(file.id)}
                downloadBusy={transfer.busy}
                onDownload={() => download(file)}
                onPreview={onPreview}
                onPin={() => togglePin(file)}
              />
            }
            return <CompactMediaTile
                key={`${connectionKey}:${file.id}`}
                file={file}
                connection={connectionScope}
                generateVideoThumbnail={automaticVideoThumbnailIds.has(file.id)}
                pinned={pinnedIds.has(file.id)}
                onPreview={() => openViewer(file.id)}
                downloadBusy={transfer.busy}
                onDownload={() => download(file)}
                onPin={() => togglePin(file)}
              />
          })}
        </View>
      ) : null}

      {!compact && visibleMedia.length ? (
        <View style={styles.grid}>
          {visibleMedia.map(file => <MediaTile
              key={`${connectionKey}:${file.id}`}
              file={file}
              connection={connectionScope}
              generateVideoThumbnail={automaticVideoThumbnailIds.has(file.id)}
              width={tileWidth}
              pinned={pinnedIds.has(file.id)}
              onPreview={() => openViewer(file.id)}
              downloadBusy={transfer.busy}
              onDownload={() => download(file)}
              onPin={() => togglePin(file)}
            />)}
        </View>
      ) : null}

      {!compact && visibleDocuments.length ? (
        <View style={styles.fileList}>
          {visibleDocuments.map(file => {
            const canvasName = agentFileCanvasName(file, sessionId)
            const onPreview = canvasName
              ? () => openCanvasFile(canvasName)
              : mobileFileViewerKind(file.filename, file.content_type) !== 'unsupported'
                ? () => openViewer(file.id)
                : undefined
            return <FileRow
              key={`${connectionKey}:${file.id}`}
              file={file}
              isCanvas={Boolean(canvasName)}
              pinned={pinnedIds.has(file.id)}
              downloadBusy={transfer.busy}
              onDownload={() => download(file)}
              onPreview={onPreview}
              onPin={() => togglePin(file)}
            />
          })}
        </View>
      ) : null}

      <View style={styles.moreRow}>
        {media.length > mediaLimit ? (
          <Pressable accessibilityRole="button" accessibilityLabel={visibleMedia.length >= media.length ? 'Show fewer media' : 'Show more media'} onPress={() => setVisibleMediaCount(value => nextBoundedVisibleCount(value, media.length, mediaLimit))} style={[styles.moreButton, { backgroundColor: colors.raised, borderColor: colors.border }]}>
            <Images size={14} color={colors.blue} />
            <Text style={[styles.moreText, { color: colors.blue }]}>{visibleMedia.length >= media.length ? 'Show fewer media' : `Show ${Math.min(mediaLimit, media.length - visibleMedia.length)} more media · ${visibleMedia.length}/${media.length}`}</Text>
          </Pressable>
        ) : null}
        {documents.length > fileLimit ? (
          <Pressable accessibilityRole="button" accessibilityLabel={visibleDocuments.length >= documents.length ? 'Show fewer files' : 'Show more files'} onPress={() => setVisibleFileCount(value => nextBoundedVisibleCount(value, documents.length, fileLimit))} style={[styles.moreButton, { backgroundColor: colors.raised, borderColor: colors.border }]}>
            <File size={14} color={colors.muted} />
            <Text style={[styles.moreText, { color: colors.muted }]}>{visibleDocuments.length >= documents.length ? 'Show fewer files' : `Show ${Math.min(fileLimit, documents.length - visibleDocuments.length)} more files · ${visibleDocuments.length}/${documents.length}`}</Text>
          </Pressable>
        ) : null}
      </View>

    </View>
  )
}

function CompactMediaTile({ file, connection, generateVideoThumbnail, pinned, downloadBusy, onPreview, onDownload, onPin }: { file: AgentFile; connection: MediaConnectionScope; generateVideoThumbnail: boolean; pinned: boolean; downloadBusy: boolean; onPreview: () => void; onDownload: () => void; onPin: () => void }) {
  const colors = usePalette()
  const path = agentFileAbsolutePath(file)
  return <View testID={`compact-media-tile-${file.id}`} style={[styles.compactTile, { borderColor: colors.border, backgroundColor: colors.surface }]}>
    <Pressable accessibilityRole="button" accessibilityLabel={`Preview ${file.title || file.filename}`} onPress={onPreview} style={styles.compactPreviewButton}>
      <View style={[styles.compactPreview, { backgroundColor: colors.surface }]}>
        {isImage(file) ? <RemoteImagePreview file={file} connection={connection} /> : <VideoThumbnailPreview file={file} connection={connection} enabled={generateVideoThumbnail} />}
        {isVideo(file) ? <View pointerEvents="none" style={styles.playBadge}><Play size={18} color="white" fill="white" /></View> : null}
      </View>
    </Pressable>
    <View style={styles.compactDetails}>
      <Pressable accessibilityRole="button" accessibilityLabel={`Preview ${file.title || file.filename}`} onPress={onPreview} style={styles.compactIdentity}>
        <Text style={[styles.compactTitle, { color: colors.text }]} numberOfLines={2}>{file.title || file.filename}</Text>
        <Text style={[styles.fileMeta, { color: colors.muted }]}>{formatBytes(file.size)}</Text>
      </Pressable>
      <View style={styles.compactActions}>
        <IconButton icon={Download} size={14} label="Download" disabled={downloadBusy} onPress={onDownload} />
        {path ? <CopyTextButton text={path} label="Copy path" touchSize={44} /> : null}
        <IconButton icon={Pin} size={14} selected={pinned} label={pinned ? 'Unpin' : 'Pin'} onPress={onPin} />
      </View>
    </View>
  </View>
}

function MediaTile({ file, connection, generateVideoThumbnail, width, pinned, downloadBusy, onPreview, onDownload, onPin }: { file: AgentFile; connection: MediaConnectionScope; generateVideoThumbnail: boolean; width: number; pinned: boolean; downloadBusy: boolean; onPreview: () => void; onDownload: () => void; onPin: () => void }) {
  const colors = usePalette()
  const path = agentFileAbsolutePath(file)
  return <View style={[styles.tile, { width, borderColor: colors.border, backgroundColor: colors.surface }]}>
    <Pressable accessibilityRole="button" accessibilityLabel={`Preview ${file.title || file.filename}`} onPress={onPreview}>
      <View style={[styles.preview, { backgroundColor: colors.surface }]}>
        {isImage(file) ? <RemoteImagePreview file={file} connection={connection} /> : <VideoThumbnailPreview file={file} connection={connection} enabled={generateVideoThumbnail} />}
        {isVideo(file) ? <View pointerEvents="none" style={styles.playBadge}><Play size={18} color="white" fill="white" /></View> : null}
      </View>
      <View style={styles.caption}>
        <Text style={[styles.fileTitle, { color: colors.text }]} numberOfLines={2}>{file.title || file.filename}</Text>
        <Text style={[styles.fileMeta, { color: colors.muted }]}>{formatBytes(file.size)}</Text>
      </View>
    </Pressable>
    <View style={styles.tileActions}>
      <IconButton icon={Download} size={14} label="Download" disabled={downloadBusy} onPress={onDownload} />
      {path ? <CopyTextButton text={path} label="Copy path" touchSize={44} /> : null}
      <IconButton icon={Pin} size={14} selected={pinned} label={pinned ? 'Unpin' : 'Pin'} onPress={onPin} />
    </View>
  </View>
}

function FileRow({ file, isCanvas = false, pinned, downloadBusy, onPreview, onDownload, onPin }: { file: AgentFile; isCanvas?: boolean; pinned: boolean; downloadBusy: boolean; onPreview?: () => void; onDownload: () => void; onPin: () => void }) {
  const colors = usePalette()
  const path = agentFileAbsolutePath(file)
  const title = file.title?.trim() || file.filename
  const meta = fileRowMeta(file, isCanvas)
  return <View style={[styles.fileRow, { borderColor: colors.border, backgroundColor: colors.surface }]}>
    <View style={[styles.fileIcon, { backgroundColor: colors.raised }]}>{isCanvas ? <Frame size={18} color={colors.blue} /> : <File size={18} color={colors.muted} />}</View>
    <Pressable accessibilityRole="button" accessibilityLabel={isCanvas ? `Open Canvas ${title}` : `${onPreview ? 'Preview' : 'Download'} ${title}`} disabled={!onPreview && downloadBusy} onPress={onPreview ?? onDownload} style={styles.fileIdentity}>
      <Text style={[styles.fileRowTitle, { color: colors.text }]} numberOfLines={1}>{title}</Text>
      <Text style={[styles.fileMeta, { color: colors.muted }]} numberOfLines={1}>{meta}</Text>
    </Pressable>
    <IconButton icon={Download} size={14} label="Download" disabled={downloadBusy} onPress={onDownload} />
    {path ? <CopyTextButton text={path} label="Copy path" touchSize={44} /> : null}
    <IconButton icon={Pin} size={14} selected={pinned} label={pinned ? 'Unpin' : 'Pin'} onPress={onPin} />
    {onPreview ? <IconButton icon={Maximize2} size={14} label={isCanvas ? 'Open Canvas' : 'Preview'} onPress={onPreview} /> : null}
  </View>
}

function fileRowMeta(file: AgentFile, isCanvas: boolean): string {
  const size = formatBytes(file.size)
  if (isCanvas) return size ? `Canvas · ${size}` : 'Canvas'
  const title = file.title?.trim()
  if (title && title !== file.filename) {
    const extension = /\.([a-z0-9]+)$/i.exec(file.filename)?.[1]?.toUpperCase()
    if (extension) return size ? `${extension} · ${size}` : extension
  }
  return size
}

function RemoteImagePreview({ file, connection }: { file: AgentFile; connection: MediaConnectionScope }) {
  const colors = usePalette()
  const { viewerActive } = useFileViewer()
  const android = Platform.OS === 'android'
  const source = attachmentImageSource(connection.client, connection.sessionId, file.id)
  const queued = android && (file.size == null || file.size >= 512 * 1024)
  const sharedKey = queued && file.size != null && file.size <= 8 * 1024 * 1024 ? source.cacheKey : null
  const [granted, setGranted] = useState(false)
  const [result, setResult] = useState<'loaded' | 'failed' | null>(null)
  const waitingForViewer = viewerActive && !(sharedKey && granted)

  // Let at most one bounded read finish across viewer opens. Larger and
  // unknown originals must still yield the link to the selected file.
  useEffect(() => {
    if (!queued || result) return
    if (waitingForViewer) { setGranted(false); return }
    let finish: (() => void) | undefined
    const cancel = imageThumbnailQueue.enqueue(() => {
      if (sharedKey) pendingImageThumbnails.set(sharedKey, new Promise<void>(resolve => { finish = resolve }))
      setGranted(true)
    })
    return () => {
      if (sharedKey && finish) {
        pendingImageThumbnails.delete(sharedKey)
        finish()
      }
      cancel()
    }
  }, [queued, result, sharedKey, waitingForViewer])

  if (result === 'failed') return <View style={[styles.center, { backgroundColor: colors.raised }]}><Images size={22} color={colors.muted} /></View>
  if (android && !result && (waitingForViewer || (queued && !granted))) return null
  return <Image source={source} contentFit="contain" style={StyleSheet.absoluteFill}
    priority={android ? 'low' : 'normal'} transition={android ? 0 : 120}
    onLoad={() => setResult('loaded')} onError={() => setResult('failed')} />
}

function VideoThumbnailPreview({ file, connection, enabled }: { file: AgentFile; connection: MediaConnectionScope; enabled: boolean }) {
  const colors = usePalette()
  const [thumbnail, setThumbnail] = useState<VideoThumbnailImage | null>(null)
  const [failed, setFailed] = useState(false)
  const acceptThumbnail = useCallback((value: VideoThumbnailImage) => setThumbnail(value), [])
  const rejectThumbnail = useCallback(() => setFailed(true), [])

  if (thumbnail) return <Image source={thumbnail} contentFit="contain" style={StyleSheet.absoluteFill} transition={100} />
  if (!enabled || failed) return <View style={[styles.center, { backgroundColor: colors.surface }]}><File size={22} color={colors.muted} /></View>
  return <QueuedVideoThumbnailLoader file={file} connection={connection} onThumbnail={acceptThumbnail} onFailure={rejectThumbnail} />
}

function QueuedVideoThumbnailLoader({ file, connection, onThumbnail, onFailure }: { file: AgentFile; connection: MediaConnectionScope; onThumbnail: (value: VideoThumbnailImage) => void; onFailure: () => void }) {
  const colors = usePalette()
  const { viewerActive } = useFileViewer()
  const [granted, setGranted] = useState(false)
  const [appActive, setAppActive] = useState(NativeAppState.currentState === 'active')
  const finishRef = useRef<(() => void) | null>(null)
  // Revoking the active Android slot discards a partial clip on every open.
  // Keep its download mounted, but pause decoding and all other thumbnails.
  const waitingForViewer = viewerActive && !granted

  useEffect(() => {
    const subscription = NativeAppState.addEventListener('change', state => setAppActive(state === 'active'))
    return () => subscription.remove()
  }, [])
  useEffect(() => {
    if (!appActive) {
      setGranted(false)
      return
    }
    if (waitingForViewer) return
    const cancel = videoThumbnailQueue.enqueue(finish => {
      finishRef.current = finish
      setGranted(true)
    })
    return () => {
      finishRef.current = null
      cancel()
    }
  }, [appActive, file.id, waitingForViewer])

  const finish = useCallback(() => {
    const complete = finishRef.current
    finishRef.current = null
    complete?.()
    setGranted(false)
  }, [])
  const acceptThumbnail = useCallback((value: VideoThumbnailImage) => {
    finish()
    onThumbnail(value)
  }, [finish, onThumbnail])
  const rejectThumbnail = useCallback(() => {
    finish()
    onFailure()
  }, [finish, onFailure])

  if (!appActive || !granted) return <View style={[styles.center, { backgroundColor: colors.surface }]}><File size={22} color={colors.muted} /></View>
  const placeholder = <View style={[styles.center, { backgroundColor: colors.surface }]}><File size={22} color={colors.muted} /></View>
  return <DeferredLoadBoundary resetKey={file.id} fallback={placeholder} onError={rejectThumbnail}>
    <Suspense fallback={placeholder}>
      <VideoThumbnailLoader file={file} connection={connection} paused={viewerActive} onThumbnail={acceptThumbnail} onFailure={rejectThumbnail} />
    </Suspense>
  </DeferredLoadBoundary>
}

function mediaColumns(width: number, count: number): number {
  if (count <= 1) return 1
  if (width >= 760) return Math.min(4, count)
  if (width >= 500) return Math.min(3, count)
  if (width >= 270) return Math.min(2, count)
  return 1
}

function useAutomaticVideoThumbnailClaims(scopeKey: string, ownerKey: string, candidates: readonly string[]): Set<string> {
  const candidateSignature = candidates.join('\u0000')
  useEffect(() => {
    const scope = automaticVideoThumbnailScope(scopeKey)
    scope.owners.set(ownerKey, candidateSignature ? candidateSignature.split('\u0000') : [])
    notifyAutomaticVideoThumbnailScope(scope)
    return () => {
      const current = automaticVideoThumbnailScopes.get(scopeKey)
      if (!current) return
      current.owners.delete(ownerKey)
      notifyAutomaticVideoThumbnailScope(current)
      if (!current.owners.size && !current.listeners.size) automaticVideoThumbnailScopes.delete(scopeKey)
    }
  }, [candidateSignature, ownerKey, scopeKey])
  const subscribe = useCallback(
    (listener: () => void) => subscribeAutomaticVideoThumbnailScope(scopeKey, listener),
    [scopeKey],
  )
  const getSnapshot = useCallback(
    () => automaticVideoThumbnailClaimSnapshot(scopeKey, ownerKey),
    [ownerKey, scopeKey],
  )
  const claimSignature = useSyncExternalStore(
    subscribe,
    getSnapshot,
    () => '',
  )
  return useMemo(() => new Set(claimSignature ? claimSignature.split('\u0000') : []), [claimSignature])
}

function automaticVideoThumbnailScope(scopeKey: string): AutomaticVideoThumbnailScope {
  const existing = automaticVideoThumbnailScopes.get(scopeKey)
  if (existing) return existing
  const created: AutomaticVideoThumbnailScope = { owners: new Map(), listeners: new Set() }
  automaticVideoThumbnailScopes.set(scopeKey, created)
  return created
}

function subscribeAutomaticVideoThumbnailScope(scopeKey: string, listener: () => void): () => void {
  const scope = automaticVideoThumbnailScope(scopeKey)
  scope.listeners.add(listener)
  return () => {
    scope.listeners.delete(listener)
    if (!scope.owners.size && !scope.listeners.size) automaticVideoThumbnailScopes.delete(scopeKey)
  }
}

function automaticVideoThumbnailClaimSnapshot(scopeKey: string, ownerKey: string): string {
  const scope = automaticVideoThumbnailScopes.get(scopeKey)
  if (!scope) return ''
  return boundedMediaClaimsForOwner(
    [...scope.owners].map(([key, ownerCandidates]) => ({ ownerKey: key, candidates: ownerCandidates })),
    ownerKey,
    AUTOMATIC_VIDEO_THUMBNAIL_LIMIT,
  ).join('\u0000')
}

function notifyAutomaticVideoThumbnailScope(scope: AutomaticVideoThumbnailScope): void {
  for (const listener of scope.listeners) listener()
}

function connectionIsCurrent(connection: MediaConnectionScope): boolean {
  return capturedConnectionIsCurrent(connection.client, connection.profileId, connection.generation)
    && useAppStore.getState().selectedSessionId === connection.sessionId
}

const styles = StyleSheet.create({
  wrap: { width: '100%', gap: 8 },
  unavailable: { width: '100%', minHeight: 52, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 12, alignItems: 'center', justifyContent: 'center' },
  unavailableText: { fontSize: 11, textAlign: 'center' },
  grid: { flexDirection: 'row', flexWrap: 'wrap', gap: TILE_GAP },
  compactMediaList: { width: '100%', gap: TILE_GAP },
  compactTile: { width: '100%', minHeight: 112, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, padding: 8, flexDirection: 'row', alignItems: 'stretch', gap: 10 },
  compactPreviewButton: { width: '38%', minWidth: 96, maxWidth: 148, alignSelf: 'center' },
  compactPreview: { width: '100%', aspectRatio: 16 / 9, position: 'relative', overflow: 'hidden', borderRadius: 5 },
  compactDetails: { flex: 1, minWidth: 0, justifyContent: 'space-between' },
  compactIdentity: { flex: 1, minHeight: 50, paddingTop: 2 },
  compactTitle: { fontSize: 12, lineHeight: 16, fontWeight: '800' },
  compactActions: { minHeight: 44, flexDirection: 'row', alignItems: 'center' },
  tile: { borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, overflow: 'hidden' },
  preview: { width: '100%', aspectRatio: 16 / 9, position: 'relative' },
  center: { flex: 1, alignItems: 'center', justifyContent: 'center' },
  playBadge: { position: 'absolute', left: '50%', top: '50%', marginLeft: -19, marginTop: -19, width: 38, height: 38, borderRadius: 19, backgroundColor: '#00000099', alignItems: 'center', justifyContent: 'center' },
  caption: { paddingHorizontal: 9, paddingTop: 7, minHeight: 48 },
  fileTitle: { fontSize: 12, fontWeight: '700' },
  fileMeta: { fontSize: 10, marginTop: 2 },
  tileActions: { minHeight: 44, flexDirection: 'row', alignItems: 'center', paddingHorizontal: 2 },
  fileList: { gap: 6 },
  fileRow: { minHeight: 48, borderRadius: 6, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 7, flexDirection: 'row', alignItems: 'center', gap: 5 },
  fileIcon: { width: 32, height: 32, borderRadius: 5, alignItems: 'center', justifyContent: 'center' },
  fileIdentity: { flex: 1, minWidth: 0, minHeight: 44, justifyContent: 'center', paddingVertical: 7 },
  fileRowTitle: { fontSize: 11.5, fontWeight: '700' },
  moreRow: { flexDirection: 'row', flexWrap: 'wrap', gap: 6 },
  moreButton: { minHeight: 44, borderRadius: 6, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 10, flexDirection: 'row', alignItems: 'center', justifyContent: 'center', gap: 6 },
  moreText: { fontSize: 11, fontWeight: '700' },
})
