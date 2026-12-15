// Localized display strings use semantic catalog keys.
import { t } from '@shared/i18n'
import { useLocale } from '../lib/i18n'
import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import * as Dialog from '@radix-ui/react-dialog'
import { Check, ChevronLeft, ChevronRight, Copy, Download, ExternalLink, File, FileCode2, FolderOpen, Frame, Maximize2, Pin, Play, Search, X } from 'lucide-react'
import { agentFileCanvasName } from '@shared/canvas'
import { effectiveFileContentType, isInternalViewerFile, isNonEditorBinaryFile, isPreviewableFile } from '@shared/file-content-type'
import { agentFileBelongsToSession } from '@shared/session-files'
import type { AgentFile, PinnedItem, WorkspaceProfileScope } from '@shared/types'
import { trackEvent } from '../lib/analytics'
import { saveAgentFile } from '../lib/file-actions'
import { formatBytes } from '../lib/format'
import { requirePinnedItemsScope } from '../lib/pinned-items'
import { useTransientClose } from '../lib/transient-close'
import { requestOpenAgentFile, requestOpenCanvasFile, workspacePathForAgentFile } from '../lib/workspace-file-links'
import { useAppStore } from '../store/app-store'
import { DownloadProgressBar, usePreviewDownloadProgress } from './DownloadProgressBar'
import { NativeFileDragSurface } from './NativeFileDragSurface'

export const MediaGrid = memo(function MediaGrid({ files, sessionId, profileScope, onFind, compact = false, pinnedItemIds = EMPTY_PIN_IDS }: {
  files: AgentFile[]; sessionId: string; profileScope: WorkspaceProfileScope | null; onFind?: (file: AgentFile) => void; compact?: boolean; pinnedItemIds?: ReadonlySet<string>
}) {
  useLocale()
  const [preview, setPreview] = useState<AgentFile | null>(null)
  const [showAll, setShowAll] = useState(false)
  const workspaceRoot = useAppStore(state => state.sessions.find(session => session.id === sessionId)?.cwd ?? null)
  const visible = showAll ? files : files.slice(0, 4)
  const media = visible.filter(isPreviewableFile)
  const documents = visible.filter(file => !isPreviewableFile(file))
  if (!files.length) return null
  return (
    <div className={`media-section ${compact ? 'compact' : ''}`}>
      <div className="media-heading"><span>{t("ui.MediaGrid.MediaGrid.files_media_6864970")}</span><small>{files.length}</small></div>
      {media.length > 0 && <div className={`media-grid count-${Math.min(media.length, 4)}`}>
        {media.map(file => <MediaTile key={file.id} file={file} sessionId={sessionId} profileScope={profileScope} workspaceRoot={workspaceRoot} onPreview={() => { trackEvent('file_view_opened'); setPreview(file) }} onFind={onFind} pinned={pinnedItemIds.has(`file:${file.id}`)} />)}
      </div>}
      {documents.length > 0 && <div className="timeline-document-grid">
        {documents.map(file => <MediaTile key={file.id} file={file} sessionId={sessionId} profileScope={profileScope} workspaceRoot={workspaceRoot} onPreview={() => { trackEvent('file_view_opened'); setPreview(file) }} onFind={onFind} pinned={pinnedItemIds.has(`file:${file.id}`)} />)}
      </div>}
      {files.length > 4 && <button type="button" className="quiet-button media-more" onClick={() => setShowAll(value => !value)}>{showAll ? t("ui.MediaGrid.MediaGrid.show_less_94ea9b1") : t("ui.MediaGrid.MediaGrid.show_more_e372f20", { "count": String(files.length - 4) })}</button>}
      <MediaPreviewDialog sessionId={sessionId} file={preview} files={files} onSelect={setPreview} onClose={() => setPreview(null)} />
    </div>
  )
})

const EMPTY_PIN_IDS: ReadonlySet<string> = new Set()
const EMPTY_MEDIA_FILES: AgentFile[] = []

const MediaTile = memo(function MediaTile({ file, sessionId, profileScope, workspaceRoot, onPreview, onFind, pinned }: { file: AgentFile; sessionId: string; profileScope: WorkspaceProfileScope | null; workspaceRoot: string | null; onPreview: () => void; onFind?: (file: AgentFile) => void; pinned: boolean }) {
  useLocale()
  const shared = window.agentsDock.sharedChat === true
  const type = effectiveFileContentType(file)
  const source = profileScope
    ? window.agentsDock.files.mediaURL(profileScope.profileId, profileScope.profileGeneration, sessionId, file.id)
    : undefined
  const media = (type.startsWith('image/') || type.startsWith('video/')) && (!shared || Boolean(source))
  const workspacePath = workspacePathForAgentFile(file, workspaceRoot)
  const canvasName = !shared ? agentFileCanvasName(file, sessionId) : null
  const canOpenInEditor = !shared && ((Boolean(workspacePath) && !isNonEditorBinaryFile(file)) || isInternalViewerFile(file))
  const openInEditor = () => requestOpenAgentFile(sessionId, file)
  const openCanvas = () => void requestOpenCanvasFile(sessionId, file)
  // Its absolute path on the server: where the agent wrote it, else the server's stored copy (uploads).
  const absolutePath = file.source_path || file.path || null
  const [pathCopied, setPathCopied] = useState(false)
  const copyTimerRef = useRef<number | null>(null)
  useEffect(() => () => {
    if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current)
  }, [])
  const copyPath = async () => {
    await window.agentsDock.native.writeClipboard(absolutePath!)
    if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current)
    setPathCopied(true)
    copyTimerRef.current = window.setTimeout(() => {
      copyTimerRef.current = null
      setPathCopied(false)
    }, 1500)
  }
  const pinId = `file:${file.id}`
  const togglePin = async () => {
    if (pinned) {
      await window.agentsDock.pins.remove(requirePinnedItemsScope(profileScope), sessionId, pinId)
      window.dispatchEvent(new CustomEvent('agentsdock:pins-changed', { detail: sessionId }))
      return
    }
    if (!agentFileBelongsToSession(file, sessionId)) return
    const item: PinnedItem = {
      id: `file:${file.id}`,
      sessionId,
      kind: 'file',
      fileId: file.id,
      fileSessionId: sessionId,
      filename: file.filename,
      content_type: file.content_type,
      path: file.path,
      source_path: file.source_path,
      title: file.title || file.filename,
      createdAt: Date.now()
    }
    await window.agentsDock.pins.put(requirePinnedItemsScope(profileScope), item)
    window.dispatchEvent(new CustomEvent('agentsdock:pins-changed', { detail: sessionId }))
  }
  const actions = <div className="media-actions" data-native-drag-ignore>
    {media && <button type="button" title={t("ui.MediaGrid.MediaTile.preview_324b134")} onClick={onPreview}><Maximize2 size={12} /></button>}
    {!shared && onFind && <button type="button" title={t("ui.MediaGrid.MediaTile.find_in_chat_df9554c")} onClick={() => onFind(file)}><Search size={12} /></button>}
    {canOpenInEditor && <button type="button" title={t("ui.MediaGrid.MediaTile.open_in_editor_f395ae5")} onClick={openInEditor}><FileCode2 size={12} /></button>}
    {!shared && absolutePath && <button type="button" title={t(pathCopied ? 'media.pathCopied' : 'media.copyPath')} onClick={() => runMediaAction(copyPath())}>{pathCopied ? <Check size={12} /> : <Copy size={12} />}</button>}
    <button type="button" title={t("ui.MediaGrid.MediaTile.download_d6eafe8")} onClick={() => void saveAgentFile(sessionId, file)}><Download size={12} /></button>
    {!shared && <><button type="button" title={t("ui.MediaGrid.MediaTile.show_in_folder_3c4d9b8")} onClick={() => runMediaAction(window.agentsDock.files.reveal(sessionId, file))}><FolderOpen size={12} /></button>
    <button type="button" title={t("ui.MediaGrid.MediaTile.open_ed077f3")} onClick={() => runMediaAction(window.agentsDock.files.open(sessionId, file))}><ExternalLink size={12} /></button>
    <button type="button" className={`pin-button ${pinned ? 'active' : ''}`} aria-pressed={pinned} title={pinned ? t("ui.MediaGrid.MediaTile.unpin_file_1cf0044") : t("ui.MediaGrid.MediaTile.pin_file_59902fc")} onClick={() => runMediaAction(togglePin())}><Pin size={12} fill={pinned ? 'currentColor' : 'none'} /></button></>}
  </div>
  if (!media) return (
    <NativeFileDragSurface sessionId={sessionId} file={file} className="media-file-row">
      <span className="compact-file-glyph">{canvasName ? <Frame size={17} /> : <File size={17} />}</span>
      <button type="button" className="media-file-copy" data-native-drag-ignore onClick={() => shared ? void saveAgentFile(sessionId, file) : canvasName ? openCanvas() : canOpenInEditor ? openInEditor() : runMediaAction(window.agentsDock.files.open(sessionId, file))}>
        <strong title={file.title || file.filename}>{file.title || file.filename}</strong>
        <small>{fileRowMeta(file, Boolean(canvasName))}</small>
      </button>
      {actions}
    </NativeFileDragSurface>
  )
  return (
    <NativeFileDragSurface
      sessionId={sessionId}
      file={file}
      className={`media-tile ${media ? 'has-preview' : 'file-only'}`}
    >
      <button type="button" className="media-preview" onClick={media ? onPreview : () => runMediaAction(window.agentsDock.files.open(sessionId, file))}>
        {type.startsWith('image/') ? <LazyImageThumbnail source={source} size={file.size} alt={file.title || file.filename} />
          : type.startsWith('video/') && source ? <><LazyVideoThumbnail source={source} /><span className="play-badge"><Play size={16} fill="currentColor" /></span></>
          : <span className="file-glyph"><File size={22} /></span>}
      </button>
      <div className="media-meta"><strong title={file.title || file.filename}>{file.title || file.filename}</strong><small>{formatBytes(file.size)}</small></div>
      {actions}
    </NativeFileDragSurface>
  )
})

// The server supplies originals, even for tiles. WebKit keeps fetching an image
// after its src is removed, so bound starts across the timeline and inspector.
const pendingImages = new Map<HTMLImageElement, () => void>()
let activeImage: HTMLImageElement | null = null
let openViewers = 0

function startNextImage() {
  if (activeImage || openViewers) return
  for (const [image, start] of pendingImages) {
    pendingImages.delete(image)
    if (!image.isConnected) continue
    activeImage = image
    start()
    return
  }
}

export function LazyImageThumbnail({ source, size, alt }: { source?: string; size?: AgentFile['size']; alt: string }) {
  const queued = source?.startsWith('agentsdock-media://file/') && (size == null || size >= 512 * 1024)
  const [requested, setRequested] = useState<string>()
  const observe = useCallback((image: HTMLImageElement | null) => {
    if (!image || !source || !queued || image.hasAttribute('src')) return
    const finish = () => {
      observer?.disconnect()
      pendingImages.delete(image)
      if (activeImage !== image) return
      activeImage = null
      startNextImage()
    }
    const enqueue = (visible: boolean) => {
      if (!image.isConnected || image.hasAttribute('src')) return
      if (!visible) { pendingImages.delete(image); return }
      pendingImages.set(image, () => setRequested(source))
      // Let a foreground selection in the same paint take precedence.
      if (pendingImages.size === 1) requestAnimationFrame(startNextImage)
    }
    image.addEventListener('load', finish)
    image.addEventListener('error', finish)
    const observer = 'IntersectionObserver' in window
      ? new IntersectionObserver(entries => enqueue(entries.some(entry => entry.isIntersecting)), { rootMargin: '240px' })
      : null
    if (observer) observer.observe(image)
    else enqueue(true)
    return () => {
      image.removeEventListener('load', finish)
      image.removeEventListener('error', finish)
      finish()
    }
  }, [source, queued])
  const waiting = queued && requested !== source
  return <img key={source} ref={observe} src={waiting ? undefined : source} style={waiting ? { opacity: 0 } : undefined}
    alt={alt} loading={queued ? 'eager' : 'lazy'} draggable={false} />
}

export function LazyVideoThumbnail({ source }: { source: string }) {
  useLocale()
  const ref = useRef<HTMLSpanElement>(null)
  const [active, setActive] = useState(false)
  useEffect(() => {
    const node = ref.current
    if (!node || active) return
    if (!('IntersectionObserver' in window)) { setActive(true); return }
    const observer = new IntersectionObserver(entries => {
      if (!entries.some(entry => entry.isIntersecting)) return
      setActive(true)
      observer.disconnect()
    }, { rootMargin: '240px' })
    observer.observe(node)
    return () => observer.disconnect()
  }, [active])
  return <span ref={ref} className="lazy-video-thumb">{active && <video src={source} preload="metadata" muted draggable={false} />}</span>
}

export function MediaPreviewDialog({ sessionId, file, files = EMPTY_MEDIA_FILES, onSelect, onClose }: {
  sessionId: string
  file: AgentFile | null
  files?: AgentFile[]
  onSelect?: (file: AgentFile) => void
  onClose: () => void
}) {
  useLocale()
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const shared = window.agentsDock.sharedChat === true
  const open = Boolean(file)
  useTransientClose(open, onClose)
  useLayoutEffect(() => {
    if (!open) return
    openViewers++
    return () => {
      openViewers--
      startNextImage()
    }
  }, [open])
  const gallery = useMemo(() => {
    const media = files.filter(candidate => isPreviewableFile(candidate) && (!shared || Boolean(activeProfileId
      && window.agentsDock.files.mediaURL(activeProfileId, profileGeneration, sessionId, candidate.id))))
    if (!file || media.some(candidate => candidate.id === file.id)) return media
    return [file, ...media]
  }, [file, files, shared, activeProfileId, profileGeneration, sessionId])
  const index = file ? gallery.findIndex(candidate => candidate.id === file.id) : -1
  const navigate = useCallback((offset: -1 | 1) => {
    if (!onSelect) return false
    const next = gallery[index + offset]
    if (!next) return false
    onSelect(next)
    return true
  }, [gallery, index, onSelect])

  useEffect(() => {
    if (!file || !onSelect || gallery.length < 2) return
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey || event.shiftKey || isEditableTarget(event.target)) return
      const offset = event.key === 'ArrowLeft' ? -1 : event.key === 'ArrowRight' ? 1 : null
      if (!offset || !navigate(offset)) return
      event.preventDefault()
      event.stopPropagation()
    }
    window.addEventListener('keydown', handleKeyDown, true)
    return () => window.removeEventListener('keydown', handleKeyDown, true)
  }, [file, gallery.length, navigate, onSelect])

  const source = file && activeProfileId
    ? window.agentsDock.files.mediaURL(activeProfileId, profileGeneration, sessionId, file.id)
    : undefined
  const [mediaLoaded, setMediaLoaded] = useState(false)
  useEffect(() => { setMediaLoaded(false) }, [source])
  const mediaProgress = usePreviewDownloadProgress(file && source && !mediaLoaded ? `media:${source}` : null)

  if (!file) return null
  const video = effectiveFileContentType(file).startsWith('video/')
  const canGoPrevious = Boolean(onSelect && index > 0)
  const canGoNext = Boolean(onSelect && index >= 0 && index < gallery.length - 1)
  const showNavigation = Boolean(onSelect && gallery.length > 1)
  return (
    <Dialog.Root open onOpenChange={open => { if (!open) onClose() }}>
      <Dialog.Portal>
        <Dialog.Overlay className="dialog-overlay" />
        <Dialog.Content className="media-dialog">
          <div className="media-dialog-head"><Dialog.Title>{file.title || file.filename}</Dialog.Title><Dialog.Close asChild><button type="button" className="icon-button" aria-label={t("ui.MediaGrid.MediaPreviewDialog.close_media_preview_cf8d4bc")}><X size={16} /></button></Dialog.Close></div>
          <div className="media-dialog-body">
            {showNavigation && <button className="media-dialog-nav previous" type="button" aria-label={t("ui.MediaGrid.MediaPreviewDialog.previous_media_26b519b")} title={t("ui.MediaGrid.MediaPreviewDialog.previous_media_left_arrow_c5a64a9")} disabled={!canGoPrevious} onClick={() => void navigate(-1)}><ChevronLeft size={22} /></button>}
            {video
              ? <video key={`${activeProfileId ?? 'none'}:${profileGeneration}:${file.id}`} src={source} controls autoPlay playsInline onLoadedData={() => setMediaLoaded(true)} onCanPlay={() => setMediaLoaded(true)} onError={() => setMediaLoaded(true)} />
              : <img key={`${activeProfileId ?? 'none'}:${profileGeneration}:${file.id}`} src={source} alt={file.title || file.filename} onLoad={() => setMediaLoaded(true)} onError={() => setMediaLoaded(true)} />}
            {!mediaLoaded && mediaProgress && <div className="download-progress-overlay"><DownloadProgressBar label={file.title || file.filename} progress={mediaProgress} compact /></div>}
            {showNavigation && <button className="media-dialog-nav next" type="button" aria-label={t("ui.MediaGrid.MediaPreviewDialog.next_media_e752122")} title={t("ui.MediaGrid.MediaPreviewDialog.next_media_right_arrow_fbf2490")} disabled={!canGoNext} onClick={() => void navigate(1)}><ChevronRight size={22} /></button>}
          </div>
          <div className="media-dialog-foot"><span>{formatBytes(file.size)}{showNavigation ? t("ui.MediaGrid.MediaPreviewDialog.of_951f776", { "current": String(index + 1), "total": String(gallery.length) }) : ''}</span><button type="button" className="quiet-button" onClick={() => void saveAgentFile(sessionId, file)}><Download size={14} />{" "}{t("ui.MediaGrid.MediaPreviewDialog.download_d6eafe8")}</button>{!shared && <button type="button" className="quiet-button" onClick={() => runMediaAction(window.agentsDock.files.open(sessionId, file))}><ExternalLink size={14} />{" "}{t("ui.MediaGrid.MediaPreviewDialog.open_ed077f3")}</button>}</div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  )
}

function fileRowMeta(file: AgentFile, isCanvas: boolean): string {
  const size = formatBytes(file.size)
  if (isCanvas) return size ? `${t('chatOutputs.canvas')} · ${size}` : t('chatOutputs.canvas')
  const title = file.title?.trim()
  if (title && title !== file.filename) {
    const extension = /\.([a-z0-9]+)$/i.exec(file.filename)?.[1]?.toUpperCase()
    if (extension) return size ? `${extension} · ${size}` : extension
  }
  return size
}

function isEditableTarget(target: EventTarget | null): boolean {
  return target instanceof HTMLElement && (target.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(target.tagName))
}

function runMediaAction(operation: Promise<unknown>): void {
  void operation.catch(error => {
    useAppStore.getState().setError(error instanceof Error ? error.message : String(error))
  })
}
