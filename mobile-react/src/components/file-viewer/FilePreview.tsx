import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { UITextView as SelectableText } from '@bsky.app/react-native-uitextview'
import { Image } from 'expo-image'
import { Linking, Platform, Pressable, ScrollView, StyleSheet, View } from 'react-native'
import WebView from 'react-native-webview'
import { ActivityIndicator } from '../material/ActivityIndicator'
import { Alert } from '../../lib/alert'
import { AlertCircle, Code2, Download, Eye, FileQuestion, RefreshCw, RotateCcw, Save, Columns2 } from 'lucide-react-native'
import { MobileCodeEditor, type MobileCodeEditorController, type MobileCodeEditorSnapshot } from '../../editor/MobileCodeEditor'
import {
  defaultWorkspaceMarkdownMode,
  MARKDOWN_LIVE_PREVIEW_MAX_BYTES,
  workspaceMarkdownModeForLayout,
  workspaceMarkdownPaneVisibility,
  type WorkspaceMarkdownMode,
} from '../../editor/workspaceEditorLayout'
import { createDownloadSpeedTracker, type DownloadProgress } from '../../lib/download-progress'
import { mobileFileViewerKind, mobilePreviewByteLimit, mobileTextPreviewLimit, PDF_PREVIEW_MAX_BYTES, type MobileFileViewerLayout } from '../../lib/file-viewer'
import { formatJsonPreview } from '../../lib/json-preview'
import { HTML_PAGE_BASE_URL, buildHtmlPage, htmlPageNamesExternalResources } from '../../lib/html-page'
import { pendingImageThumbnails } from '../../lib/media-viewer-state'
import { dismissAppKeyboard } from '../../lib/app-keyboard'
import { utf8ByteLength, workspaceTextIsDirectlyEditable } from '../../lib/workspace-file-editing'
import { usePalette } from '../../theme'
import { fonts } from '../../lib/typography'
import { Text, TextInput } from '../AppText'
import { SwipeDismissImage } from '../FullscreenImageViewer'
import { MarkdownContent } from '../MarkdownContent'
import { CsvTable } from './CsvTable'
import { DownloadProgressView } from './DownloadProgressView'
import { PdfDocumentView } from './PdfDocumentView'

export interface FilePreviewLoadOptions {
  signal?: AbortSignal
  onProgress?: (progress: DownloadProgress) => void
}

export interface LoadedFileText {
  content: string
  truncated?: boolean
  revision?: string
  writable?: boolean
  size?: number
  mtime_ns?: number
}

export interface FilePreviewEditController {
  dirty: boolean
  saving: boolean
  save: () => Promise<boolean>
  blur: () => void
  prepareForDeparture: () => Promise<boolean>
  hasUnsavedChanges: () => boolean
  hasNewerDraftSinceSave: () => boolean
  isSaving: () => boolean
  canSave: () => boolean
}

export interface FilePreviewProps {
  name: string
  path?: string
  contentType?: string | null
  size?: number | null
  layout: MobileFileViewerLayout
  previewURL?: string
  fallbackPreviewURL?: string
  /** expo-image disk cache keys for preview URLs whose bytes never change (a chat attachment's file id). */
  imageCacheKeys?: Record<string, string>
  headers?: Record<string, string>
  loadText?: (limit: number, options?: FilePreviewLoadOptions) => Promise<LoadedFileText>
  saveText?: (content: string, expectedRevision: string) => Promise<LoadedFileText>
  maxEditableBytes?: number
  maxPreviewBytes?: number
  loadLocalPreview?: (options?: FilePreviewLoadOptions) => Promise<string>
  onDirtyChange?: (dirty: boolean) => void
  onEditControllerChange?: (controller: FilePreviewEditController | null) => void
  onTextSaved?: (saved: LoadedFileText, hasNewerDraft: boolean) => void
  imageViewer?: {
    onDismiss?: () => void
    testID: string
    gestureTestID: string
  }
  onDownload: () => void
}

export function FilePreview({ name, path, contentType, size, layout, previewURL, fallbackPreviewURL, imageCacheKeys, headers, loadText, saveText, maxEditableBytes, maxPreviewBytes, loadLocalPreview, onDirtyChange, onEditControllerChange, onTextSaved, imageViewer, onDownload }: FilePreviewProps) {
  const colors = usePalette()
  const kind = mobileFileViewerKind(name, contentType)
  const filename = name.split(/[?#]/, 1)[0]
  const mime = contentType?.split(';', 1)[0].trim().toLowerCase()
  const csv = kind === 'text' && (/\.csv$/i.test(filename) || mime === 'text/csv')
  const json = kind === 'text' && !csv && (/\.json$/i.test(filename) || /(?:\/|\+)json$/.test(mime ?? ''))
  const editorPath = json && !/\.json$/i.test(path ?? name) ? 'preview.json' : path ?? name
  const textual = kind === 'text' || kind === 'markdown' || kind === 'html'
  const textLimit = mobileTextPreviewLimit(layout)
  const serverTextLimit = typeof maxEditableBytes === 'number' && Number.isFinite(maxEditableBytes) && maxEditableBytes > 0 ? maxEditableBytes : textLimit
  // A mounted file keeps one limit. Responsive layout or late capability
  // updates must never reload and replace a draft that the user is editing.
  const effectiveTextLimit = useRef(Math.min(textLimit, serverTextLimit)).current
  const previewLimit = mobilePreviewByteLimit(layout, kind)
  const serverPreviewLimit = typeof maxPreviewBytes === 'number' && Number.isFinite(maxPreviewBytes) && maxPreviewBytes > 0 ? maxPreviewBytes : previewLimit
  const effectivePreviewLimit = useRef(Math.min(previewLimit, serverPreviewLimit)).current
  const [text, setText] = useState<LoadedFileText | null>(null)
  // The size limit gates new reads. A directory refresh cannot discard a loaded
  // document or replace its base revision while the editor holds unsaved input.
  const exceedsTextLimit = textual && typeof size === 'number' && size > effectivePreviewLimit
  const tooLargeForText = exceedsTextLimit && !text
  const tooLargeForPdf = kind === 'pdf' && typeof size === 'number' && size > PDF_PREVIEW_MAX_BYTES
  const [revision, setRevision] = useState(0)
  const [localPreview, setLocalPreview] = useState<string | null>(null)
  const [activePreviewURL, setActivePreviewURL] = useState(previewURL)
  const imageKey = previewURL && imageCacheKeys?.[previewURL]
  const thumbnailRead = useMemo(() => imageKey ? pendingImageThumbnails.get(imageKey) : undefined, [imageKey])
  const [loading, setLoading] = useState(() => Boolean(thumbnailRead || (textual && !tooLargeForText && loadText) || (kind === 'pdf' && !tooLargeForPdf && loadLocalPreview)))
  const [downloadProgress, setDownloadProgress] = useState<DownloadProgress | null>(null)
  const [imageLoading, setImageLoading] = useState(kind === 'image' && Boolean(previewURL))
  const [imageProgress, setImageProgress] = useState<DownloadProgress | null>(null)
  const imageSpeedRef = useRef(createDownloadSpeedTracker())
  const [error, setError] = useState('')
  const [editing, setEditing] = useState(false)
  const [draftState, setDraftState] = useState({ dirty: false, utf8Bytes: 0, lines: 1, hasNull: false })
  const [markdownMode, setMarkdownMode] = useState<WorkspaceMarkdownMode>('source')
  const [markdownPreview, setMarkdownPreview] = useState('')
  const [saving, setSaving] = useState(false)
  const [saveError, setSaveError] = useState('')
  const [saveRequiresReload, setSaveRequiresReload] = useState(false)
  const [editorFallback, setEditorFallback] = useState(false)
  const [fallbackRevision, setFallbackRevision] = useState(0)
  const mounted = useRef(true)
  const saveInFlight = useRef(false)
  const saveRequiresReloadRef = useRef(saveRequiresReload)
  const editorRef = useRef<MobileCodeEditorController>(null)
  const editorReadyRef = useRef(false)
  const fallbackEditorRef = useRef<TextInput>(null)
  // The editor's document prop is an initialization/replacement input, not the
  // server's latest clean baseline. Keep it stable while a save acknowledges
  // an older snapshot so a React render cannot replace newer in-flight typing.
  const editorDocumentValueRef = useRef('')
  const draftRef = useRef('')
  const textRef = useRef(text)
  const submittedDraftRef = useRef<string | null>(null)
  const markdownPreviewTimer = useRef<ReturnType<typeof setTimeout> | null>(null)
  const markdownModeRef = useRef(markdownMode)
  const layoutRef = useRef(layout)
  markdownModeRef.current = markdownMode
  layoutRef.current = layout
  const sizeRef = useRef(size)
  sizeRef.current = size
  const saveTextRef = useRef(saveText)
  saveTextRef.current = saveText
  const onDirtyChangeRef = useRef(onDirtyChange)
  onDirtyChangeRef.current = onDirtyChange
  const updateSaveRequiresReload = useCallback((value: boolean) => {
    saveRequiresReloadRef.current = value
    setSaveRequiresReload(value)
  }, [])
  const updateSaveRequiresReloadRef = useRef(updateSaveRequiresReload)
  updateSaveRequiresReloadRef.current = updateSaveRequiresReload
  const dirty = draftState.dirty
  const draftValidationError = dirty && draftState.hasNull
    ? 'Remove the null character before saving.'
    : dirty && draftState.utf8Bytes > effectiveTextLimit
      ? `Draft exceeds the ${formatLimit(effectiveTextLimit)} editing limit.`
      : ''
  const updateDraft = useCallback((value: string, metadata?: { utf8Bytes?: number; lines?: number }) => {
    draftRef.current = value
    const authoritative = textRef.current
    const nextDirty = Boolean(authoritative && value !== authoritative.content)
    const canSave = Boolean(saveTextRef.current)
    const next = {
      dirty: nextDirty,
      utf8Bytes: metadata?.utf8Bytes ?? (nextDirty || canSave ? utf8ByteLength(value) : 0),
      lines: metadata?.lines ?? (nextDirty || canSave ? countLines(value) : 1),
      hasNull: nextDirty ? value.includes('\0') : false,
    }
    setDraftState(current => current.dirty === next.dirty
      && current.utf8Bytes === next.utf8Bytes
      && current.lines === next.lines
      && current.hasNull === next.hasNull ? current : next)
    onDirtyChangeRef.current?.(nextDirty)
    if (kind === 'markdown' && markdownModeRef.current === 'split' && next.utf8Bytes <= MARKDOWN_LIVE_PREVIEW_MAX_BYTES) {
      if (markdownPreviewTimer.current) clearTimeout(markdownPreviewTimer.current)
      markdownPreviewTimer.current = setTimeout(() => setMarkdownPreview(value), 220)
    }
  }, [kind])
  const updateDraftRef = useRef(updateDraft)
  updateDraftRef.current = updateDraft
  const hasUnsavedChanges = useCallback(() => Boolean(
    textRef.current && draftRef.current !== textRef.current.content,
  ), [])
  const hasNewerDraftSinceSave = useCallback(() => Boolean(
    submittedDraftRef.current != null && draftRef.current !== submittedDraftRef.current,
  ), [])
  const isSaving = useCallback(() => saveInFlight.current, [])

  useEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
      if (markdownPreviewTimer.current) clearTimeout(markdownPreviewTimer.current)
    }
  }, [])
  useEffect(() => { onDirtyChange?.(dirty) }, [dirty, onDirtyChange])

  useEffect(() => {
    let current = true
    const controller = new AbortController()
    textRef.current = null
    editorDocumentValueRef.current = ''
    setText(null)
    setLocalPreview(null)
    setActivePreviewURL(previewURL)
    setDownloadProgress(null)
    const currentSize = sizeRef.current
    setImageLoading(kind === 'image' && Boolean(previewURL))
    setImageProgress(kind === 'image' && previewURL ? { loadedBytes: 0, totalBytes: typeof currentSize === 'number' && currentSize > 0 ? currentSize : null, bytesPerSecond: null } : null)
    imageSpeedRef.current.reset(0)
    setError('')
    setEditing(false)
    setMarkdownMode('source')
    setMarkdownPreview('')
    setSaving(false)
    setSaveError('')
    setEditorFallback(false)
    editorReadyRef.current = false
    updateSaveRequiresReloadRef.current(false)
    const initialTotal = typeof currentSize === 'number' && Number.isFinite(currentSize) && currentSize > 0 ? currentSize : null
    const reportProgress = (next: DownloadProgress) => {
      if (current) setDownloadProgress(next)
    }
    if (thumbnailRead) {
      setLoading(true)
      void thumbnailRead.then(() => { if (current) setLoading(false) })
    } else if (textual && !tooLargeForText && loadText) {
      setLoading(true)
      setDownloadProgress({ loadedBytes: 0, totalBytes: initialTotal, bytesPerSecond: null })
      void loadText(effectivePreviewLimit, { signal: controller.signal, onProgress: reportProgress }).then(value => {
        if (current) {
          textRef.current = value
          editorDocumentValueRef.current = value.content
          setText(value)
          updateDraftRef.current(value.content)
          // Enter edit mode in the same render that installs workspace text.
          // Rendering a large Markdown preview for one frame can block the JS
          // thread before the user can reach the editor or dismiss the modal.
          setEditing(workspaceTextIsDirectlyEditable(value, Boolean(saveTextRef.current), effectiveTextLimit))
          if (kind === 'markdown') {
            const bytes = utf8ByteLength(value.content)
            setMarkdownPreview(value.content)
            setMarkdownMode(defaultWorkspaceMarkdownMode(layoutRef.current, bytes))
          }
          // An HTML file opens as its page, through the Markdown source/preview switch. A cut-off file would
          // be a broken page, so it stays in the source view.
          if ((kind === 'html' || csv) && !value.truncated) {
            setMarkdownPreview(value.content)
            setMarkdownMode('preview')
          }
        }
      }).catch(cause => {
        if (current && !controller.signal.aborted) setError(viewerErrorMessage(cause))
      }).finally(() => {
        if (current) {
          setLoading(false)
          setDownloadProgress(null)
        }
      })
    } else if (kind === 'pdf' && !tooLargeForPdf && loadLocalPreview) {
      setLoading(true)
      setDownloadProgress({ loadedBytes: 0, totalBytes: initialTotal, bytesPerSecond: null })
      void loadLocalPreview({ signal: controller.signal, onProgress: reportProgress }).then(value => {
        if (current) setLocalPreview(value)
      }).catch(cause => {
        if (current && !controller.signal.aborted) setError(viewerErrorMessage(cause))
      }).finally(() => {
        if (current) {
          setLoading(false)
          setDownloadProgress(null)
        }
      })
    } else {
      setLoading(false)
    }
    return () => {
      current = false
      controller.abort()
    }
  }, [csv, effectivePreviewLimit, effectiveTextLimit, kind, loadLocalPreview, loadText, previewURL, revision, thumbnailRead, tooLargeForPdf, tooLargeForText])

  useEffect(() => {
    setMarkdownMode(current => workspaceMarkdownModeForLayout(current, layout))
  }, [layout])

  const canSaveCurrentDraft = useCallback(() => {
    const authoritative = textRef.current
    const currentDraft = draftRef.current
    return Boolean(
      authoritative?.revision
        && saveText
        && workspaceTextIsDirectlyEditable(authoritative, true, effectiveTextLimit)
        && !saveRequiresReloadRef.current
        && !saveInFlight.current
        && currentDraft !== authoritative.content
        && !currentDraft.includes('\0')
        && utf8ByteLength(currentDraft) <= effectiveTextLimit,
    )
  }, [effectiveTextLimit, saveText])
  const workspaceDocument = Boolean(text && (saveText || typeof text.writable === 'boolean'))
  const blurEditor = useCallback(() => {
    editorRef.current?.blur()
    fallbackEditorRef.current?.blur()
    dismissAppKeyboard()
  }, [])
  const acceptEditorSnapshot = useCallback((snapshot: MobileCodeEditorSnapshot) => {
    updateDraft(snapshot.value, { utf8Bytes: snapshot.utf8Bytes, lines: snapshot.lines })
    return snapshot
  }, [updateDraft])
  const prepareForDeparture = useCallback(async () => {
    const controller = editorRef.current
    if (!controller || editorFallback) {
      fallbackEditorRef.current?.blur()
      dismissAppKeyboard()
      return true
    }
    // Publish the native mirror first. Even if WebKit cannot acknowledge the
    // final blur, close/back still sees every sequenced edit already received.
    acceptEditorSnapshot(controller.getSnapshot())
    try {
      acceptEditorSnapshot(await withEditorCheckpointTimeout(controller.flushAndBlur()))
      dismissAppKeyboard()
      return true
    } catch (cause) {
      const latestSnapshot = acceptEditorSnapshot(controller.getSnapshot())
      controller.blur()
      dismissAppKeyboard()
      // A viewer must remain immediately dismissible while WebKit is still
      // starting. If the native mirror is clean, a missed checkpoint cannot
      // represent unsaved input, so do not invent a dirty draft or confirmation.
      if (!editorReadyRef.current && !latestSnapshot.dirty && !hasUnsavedChanges()) return true
      setSaveError(`Could not confirm the latest editor input: ${viewerErrorMessage(cause)}`)
      onDirtyChange?.(true)
      return false
    }
  }, [acceptEditorSnapshot, editorFallback, hasUnsavedChanges, onDirtyChange])
  const afterEditorBlur = useCallback((action: () => void) => {
    void prepareForDeparture().finally(() => requestAnimationFrame(action))
  }, [prepareForDeparture])
  const revertDraft = useCallback(() => {
    if (!text || saving) return
    editorDocumentValueRef.current = text.content
    updateDraft(text.content)
    editorRef.current?.replaceDocument(text.content, { clean: true })
    setFallbackRevision(value => value + 1)
    setMarkdownPreview(text.content)
    if (!saveRequiresReload) setSaveError('')
    setEditing(workspaceTextIsDirectlyEditable(text, Boolean(saveText), effectiveTextLimit))
  }, [effectiveTextLimit, saveRequiresReload, saveText, saving, text, updateDraft])
  const confirmRevertDraft = useCallback(() => {
    if (!dirty || saving) return
    afterEditorBlur(() => Alert.alert('Discard unsaved changes?', 'Your edits have not been saved.', [
      { text: 'Keep Editing', style: 'cancel' },
      { text: 'Revert', style: 'destructive', onPress: revertDraft },
    ]))
  }, [afterEditorBlur, dirty, revertDraft, saving])
  const reloadText = useCallback(() => {
    const reload = () => {
      textRef.current = null
      setText(null)
      onDirtyChange?.(false)
      setLoading(true)
      setEditing(false)
      setSaveError('')
      updateSaveRequiresReload(false)
      setRevision(value => value + 1)
    }
    if (!dirty) {
      blurEditor()
      reload()
      return
    }
    afterEditorBlur(() => Alert.alert('Reload file from disk?', 'This will discard your unsaved edits.', [
      { text: 'Keep Editing', style: 'cancel' },
      { text: 'Reload', style: 'destructive', onPress: reload },
    ]))
  }, [afterEditorBlur, blurEditor, dirty, onDirtyChange, updateSaveRequiresReload])
  const saveEditing = useCallback(async () => {
    const authoritative = textRef.current
    if (!authoritative?.revision || !saveText || saveInFlight.current) return false
    const controller = editorRef.current
    if (controller && !editorFallback) {
      try {
        acceptEditorSnapshot(await controller.flushAndBlur())
        dismissAppKeyboard()
      } catch (cause) {
        acceptEditorSnapshot(controller.getSnapshot())
        setSaveError(`Could not confirm the latest editor input: ${viewerErrorMessage(cause)}`)
        return false
      }
    }
    if (!canSaveCurrentDraft()) return false
    const submittedDraft = draftRef.current
    const submittedBytes = utf8ByteLength(submittedDraft)
    if (submittedDraft.includes('\0')) {
      setSaveError('Workspace text files cannot contain null bytes.')
      return false
    }
    if (submittedBytes > effectiveTextLimit) {
      setSaveError(`Your edit is ${formatLimit(submittedBytes)} and exceeds the ${formatLimit(effectiveTextLimit)} mobile editing limit.`)
      return false
    }
    saveInFlight.current = true
    submittedDraftRef.current = submittedDraft
    setSaving(true)
    setSaveError('')
    try {
      const saved = await saveText(submittedDraft, authoritative.revision)
      if (!mounted.current) return false
      const hasNewerDraft = draftRef.current !== submittedDraft
      textRef.current = saved
      setText(saved)
      updateSaveRequiresReload(false)
      onTextSaved?.(saved, hasNewerDraft)
      if (!hasNewerDraft) {
        editorDocumentValueRef.current = saved.content
        updateDraft(saved.content)
        editorRef.current?.replaceDocument(saved.content, { clean: true })
        setMarkdownPreview(saved.content)
        setEditing(workspaceTextIsDirectlyEditable(saved, Boolean(saveText), effectiveTextLimit))
        return true
      }
      editorRef.current?.markClean(saved.content)
      return false
    } catch (cause) {
      if (!mounted.current) return false
      updateSaveRequiresReload(workspaceSaveRequiresReload(cause))
      setSaveError(workspaceSaveErrorMessage(cause))
      return false
    } finally {
      saveInFlight.current = false
      submittedDraftRef.current = null
      if (mounted.current) setSaving(false)
    }
  }, [acceptEditorSnapshot, canSaveCurrentDraft, editorFallback, effectiveTextLimit, onTextSaved, saveText, updateDraft, updateSaveRequiresReload])
  const editController = useMemo<FilePreviewEditController | null>(() => editing || dirty ? {
    dirty,
    saving,
    save: saveEditing,
    blur: blurEditor,
    prepareForDeparture,
    hasUnsavedChanges,
    hasNewerDraftSinceSave,
    isSaving,
    canSave: canSaveCurrentDraft,
  } : null, [blurEditor, canSaveCurrentDraft, dirty, editing, hasNewerDraftSinceSave, hasUnsavedChanges, isSaving, prepareForDeparture, saveEditing, saving])
  useEffect(() => {
    onEditControllerChange?.(editController)
    return () => onEditControllerChange?.(null)
  }, [editController, onEditControllerChange])

  const selectMarkdownMode = useCallback((nextMode: WorkspaceMarkdownMode) => {
    const normalized = workspaceMarkdownModeForLayout(nextMode, layoutRef.current)
    const reveal = (value: string) => {
      if (normalized !== 'source') setMarkdownPreview(value)
      setMarkdownMode(normalized)
      if (normalized === 'source') requestAnimationFrame(() => editorRef.current?.focus())
    }
    const controller = editorRef.current
    if (!controller || editorFallback) {
      fallbackEditorRef.current?.blur()
      dismissAppKeyboard()
      reveal(draftRef.current)
      return
    }
    void withEditorCheckpointTimeout(controller.flushAndBlur()).then(snapshot => {
      acceptEditorSnapshot(snapshot)
      reveal(snapshot.value)
    }).catch(() => {
      const snapshot = controller.getSnapshot()
      acceptEditorSnapshot(snapshot)
      reveal(snapshot.value)
    })
  }, [acceptEditorSnapshot, editorFallback])
  const handleEditorStatus = useCallback((status: { fallback: boolean; ready: boolean }) => {
    editorReadyRef.current = status.ready
    setEditorFallback(status.fallback)
  }, [])
  const handleEditorLimit = useCallback((details: { maxBytes: number; attemptedBytes: number }) => {
    setSaveError(`Edit would be ${formatLimit(details.attemptedBytes)} and exceed the ${formatLimit(details.maxBytes)} mobile limit.`)
  }, [])
  const effectiveMarkdownMode = workspaceMarkdownModeForLayout(markdownMode, layout)
  const markdownPanes = workspaceMarkdownPaneVisibility(effectiveMarkdownMode)
  const formatted = useMemo(() => json && markdownPanes.preview
    ? formatJsonPreview(markdownPreview, effectivePreviewLimit)
    : null, [json, markdownPanes.preview, markdownPreview, effectivePreviewLimit])
  // One object per text: a fresh `source` identity makes the WebView reload the page.
  const htmlSource = useMemo(() => kind === 'html' ? { html: buildHtmlPage(markdownPreview), baseUrl: HTML_PAGE_BASE_URL } : null, [kind, markdownPreview])
  // Per text as well: the scan reads the whole file, up to megabytes, and this component renders again whenever its editing state changes.
  const htmlNamesExternalResources = useMemo(() => kind === 'html' && htmlPageNamesExternalResources(markdownPreview), [kind, markdownPreview])

  const progress = loading ? <DownloadProgressView label={`Opening ${name}…`} progress={downloadProgress} /> : null
  // Start the offline Android WebView while the native download is in flight.
  // The parent keys FilePreview per file; only a retry needs a new page here.
  if (kind === 'pdf' && !error && !tooLargeForPdf && (localPreview || (Platform.OS === 'android' && loading))) {
    return <PdfDocumentView key={Platform.OS === 'android' ? revision : localPreview} uri={localPreview} onError={setError}>{progress}</PdfDocumentView>
  }
  if (progress) return progress
  if (error) return <PreviewProblem title="Could not open file" message={error} onRetry={() => setRevision(value => value + 1)} onDownload={onDownload} />
  if (tooLargeForText) return <PreviewProblem title="Preview is memory bounded" message={`${name} is larger than the ${formatLimit(effectivePreviewLimit)} ${layout === 'pad' ? 'iPad' : 'iPhone'} ${kind === 'html' ? 'HTML' : 'text'} preview limit.`} onDownload={onDownload} />
  if (tooLargeForPdf) return <PreviewProblem title="Preview is memory bounded" message={`${name} is larger than the ${formatLimit(PDF_PREVIEW_MAX_BYTES)} PDF preview limit.`} onDownload={onDownload} />

  if (kind === 'image' && activePreviewURL) {
    return <View style={styles.imageCanvas}>
      <SwipeDismissImage
        onDismiss={imageViewer?.onDismiss}
        testID={imageViewer?.testID ?? 'file-preview-image-zoom-surface'}
        gestureTestID={imageViewer?.gestureTestID ?? 'file-preview-image-zoom-gesture'}
        resetKey={activePreviewURL}
        style={[styles.imageCanvas, { backgroundColor: colors.background }]}
      >
        <Image
          source={{ uri: activePreviewURL, headers, cacheKey: imageCacheKeys?.[activePreviewURL] }}
          contentFit="contain"
          priority={Platform.OS === 'android' ? 'high' : 'normal'}
          cachePolicy={fallbackPreviewURL && activePreviewURL !== fallbackPreviewURL ? 'none' : 'memory-disk'}
          onLoadStart={() => {
            imageSpeedRef.current.reset(0)
            setImageLoading(true)
            setImageProgress({ loadedBytes: 0, totalBytes: typeof size === 'number' && size > 0 ? size : null, bytesPerSecond: null })
          }}
          onProgress={event => {
            const loadedBytes = typeof event.loaded === 'number' && Number.isFinite(event.loaded) && event.loaded >= 0 ? event.loaded : 0
            const totalBytes = typeof event.total === 'number' && Number.isFinite(event.total) && event.total > 0
              ? event.total
              : typeof size === 'number' && size > 0 ? size : null
            const bytesPerSecond = imageSpeedRef.current.sample(loadedBytes)
            setImageProgress({ loadedBytes, totalBytes, bytesPerSecond })
          }}
          onLoad={() => {
            setImageLoading(false)
            setImageProgress(null)
          }}
          onLoadEnd={() => {
            setImageLoading(false)
          }}
          onError={event => {
            if (fallbackPreviewURL && activePreviewURL !== fallbackPreviewURL) {
              imageSpeedRef.current.reset(0)
              setImageLoading(true)
              setActivePreviewURL(fallbackPreviewURL)
            } else {
              setImageLoading(false)
              setError(event.error || 'The image could not be decoded.')
            }
          }}
          style={StyleSheet.absoluteFill}
        />
      </SwipeDismissImage>
      {imageLoading ? <View pointerEvents="none" style={[styles.imageLoadingOverlay, { backgroundColor: colors.background }]}>
        <DownloadProgressView label={`Opening ${name}…`} progress={imageProgress} pointerEvents="none" />
      </View> : null}
    </View>
  }
  if (textual && text) {
    const dataToggle = (csv || json) && !text.truncated ? <EditorAction
      icon={markdownPanes.preview ? Code2 : csv ? Columns2 : Eye}
      label={csv ? (markdownPanes.preview ? 'Source' : 'Table') : (markdownPanes.preview ? 'Original' : 'Format')}
      accessibilityLabel={csv ? (markdownPanes.preview ? 'Show CSV source' : 'Show CSV table') : (markdownPanes.preview ? 'Show original JSON' : 'Format JSON')}
      testID="file-viewer-data-toggle"
      onPress={() => selectMarkdownMode(markdownPanes.preview ? 'source' : 'preview')}
    /> : null
    const htmlToggle = kind === 'html' && !text.truncated ? <EditorAction
      icon={markdownPanes.preview ? Code2 : Eye}
      label={markdownPanes.preview ? 'Source' : 'Preview'}
      accessibilityLabel={markdownPanes.preview ? 'Show HTML source' : 'Show rendered page'}
      testID="file-viewer-html-toggle"
      onPress={() => selectMarkdownMode(markdownPanes.preview ? 'source' : 'preview')}
    /> : null
    const htmlPage = htmlSource && markdownPanes.preview ? <View style={styles.markdownPreviewPane}>
      {htmlNamesExternalResources ? <Text testID="file-viewer-html-blocked" style={[styles.htmlNotice, { color: colors.muted, backgroundColor: colors.raised }]}>External resources in this page are not loaded.</Text> : null}
      {/* The Canvas sheet's settings, minus its message bridge: the page gets no channel into the app. */}
      <WebView
        testID="file-viewer-html"
        source={htmlSource}
        // Every target reaches the handler below; the library itself opens whatever a narrower list leaves out.
        originWhitelist={['*']}
        javaScriptEnabled
        domStorageEnabled={false}
        cacheEnabled={false}
        incognito
        mixedContentMode="never"
        allowFileAccess={false}
        allowUniversalAccessFromFileURLs={false}
        setSupportMultipleWindows={false}
        allowsInlineMediaPlayback
        mediaPlaybackRequiresUserAction={false}
        style={styles.scroll}
        onShouldStartLoadWithRequest={navigation => {
          // iOS asks about the page's own load and its #fragment links. Any other target leaves the viewer
          // through the system browser, or does not open.
          if (navigation.url.split('#', 1)[0] === HTML_PAGE_BASE_URL) return true
          if (/^https?:\/\//i.test(navigation.url)) void Linking.openURL(navigation.url).catch(() => undefined)
          return false
        }}
      />
    </View> : null
    const plainTextEditor = <TextInput
      key={`${fallbackRevision}:plain`}
      ref={fallbackEditorRef}
      testID="workspace-file-editor-fallback"
      accessibilityLabel={`Edit ${name} in plain text mode`}
      multiline
      scrollEnabled
      autoCapitalize="none"
      autoCorrect={false}
      spellCheck={false}
      defaultValue={draftRef.current}
      onChangeText={updateDraft}
      textAlignVertical="top"
      style={[styles.editor, layout === 'pad' && styles.editorPad, { color: colors.text, backgroundColor: colors.background }]}
    />
    // Android's selectable Text can block first paint for seconds on a cached file.
    // CodeMirror draws only the visible lines and keeps the full preview selectable.
    const virtualizeText = json || (Platform.OS === 'android' && text.content.length > 64 * 1024)
    const displayedText = formatted?.value ?? text.content
    const nativeText = <ScrollView testID="file-viewer-text" style={styles.scroll} contentContainerStyle={[styles.document, layout === 'pad' && styles.documentPad]}>
      {!virtualizeText && text.truncated ? <TruncationNotice /> : null}
      <SelectableText selectable uiTextView style={[styles.code, { color: colors.text, backgroundColor: colors.surface }]}>{displayedText}</SelectableText>
    </ScrollView>
    const readOnlyText = virtualizeText ? <>
      {text.truncated ? <TruncationNotice /> : null}
      {formatted?.error ? <Text accessibilityRole="alert" style={[styles.htmlNotice, { color: colors.orange }]}>{formatted.error}</Text> : null}
      <MobileCodeEditor testID="file-viewer-text" path={editorPath} value={displayedText}
        readOnly showToolbar={false} renderFallback={() => nativeText} />
    </> : nativeText
    const previewPane = csv && markdownPanes.preview ? <CsvTable source={markdownPreview} />
      : formatted ? readOnlyText : htmlPage
    return <View style={styles.documentViewer}>
      {workspaceDocument || htmlToggle || dataToggle ? <View collapsable={false} pointerEvents="auto" style={[styles.editorToolbar, { borderColor: colors.border, backgroundColor: colors.surface }]}>
        <View style={styles.editorStatus}>
          {workspaceDocument ? <Text style={[styles.editorStatusText, { color: saveError || draftValidationError ? colors.red : dirty ? colors.orange : colors.muted }]} numberOfLines={1}>
            {saving ? 'Saving…' : saveError || draftValidationError || (exceedsTextLimit ? 'File on disk exceeds the preview limit. Local edits kept.' : dirty ? 'Unsaved changes' : editing ? 'Editing' : 'Read only')}
          </Text> : null}
        </View>
        {saveError ? <EditorAction icon={RefreshCw} label="Reload" accessibilityLabel="Reload file from disk" testID="workspace-file-edit-reload" onPress={reloadText} /> : null}
        {htmlToggle}
        {dataToggle}
        {editing
          ? <>
              {kind === 'markdown' ? <EditorAction icon={Code2} label="Source" accessibilityLabel="Show Markdown source" testID="workspace-markdown-source" selected={effectiveMarkdownMode === 'source'} onPress={() => selectMarkdownMode('source')} /> : null}
              {kind === 'markdown' && layout === 'pad' ? <EditorAction icon={Columns2} label="Split" accessibilityLabel="Show Markdown source and preview" testID="workspace-markdown-split" selected={effectiveMarkdownMode === 'split'} onPress={() => selectMarkdownMode('split')} /> : null}
              {kind === 'markdown' ? <EditorAction icon={Eye} label="Preview" accessibilityLabel="Preview Markdown" testID="workspace-markdown-preview" selected={effectiveMarkdownMode === 'preview'} onPress={() => selectMarkdownMode('preview')} /> : null}
              <EditorAction icon={RotateCcw} label="Revert" accessibilityLabel="Revert unsaved file changes" testID="workspace-file-edit-revert" disabled={saving || !dirty} onPress={confirmRevertDraft} />
              <EditorAction icon={Save} label={saving ? 'Saving' : 'Save'} accessibilityLabel="Save file" testID="workspace-file-edit-save" emphasized disabled={!canSaveCurrentDraft()} onPress={() => void saveEditing()} />
            </>
          : null}
      </View> : null}
      {editing ? <View style={[styles.editorPanes, layout === 'pad' && effectiveMarkdownMode === 'split' && styles.editorPanesSplit]}>
        <View
          pointerEvents={markdownPanes.source ? 'auto' : 'none'}
          accessibilityElementsHidden={!markdownPanes.source}
          importantForAccessibility={markdownPanes.source ? 'auto' : 'no-hide-descendants'}
          style={[styles.editorSourcePane, !markdownPanes.source && styles.hiddenEditorPane]}
        >
          <MobileCodeEditor
            ref={editorRef}
            testID="workspace-file-editor"
            path={editorPath}
            value={editorDocumentValueRef.current}
            readOnly={false}
            maxBytes={effectiveTextLimit}
            autoFocus={false}
            onChange={(value, metadata) => updateDraft(value, metadata)}
            onStatusChange={handleEditorStatus}
            onLimitExceeded={handleEditorLimit}
            onError={cause => setSaveError(viewerErrorMessage(cause))}
            renderFallback={() => plainTextEditor}
          />
        </View>
        {kind === 'markdown' ? <ScrollView
          testID="workspace-markdown-live-preview"
          pointerEvents={markdownPanes.preview ? 'auto' : 'none'}
          accessibilityElementsHidden={!markdownPanes.preview}
          importantForAccessibility={markdownPanes.preview ? 'auto' : 'no-hide-descendants'}
          style={[styles.markdownPreviewPane, !markdownPanes.preview && styles.hiddenEditorPane, layout === 'pad' && effectiveMarkdownMode === 'split' && [styles.markdownPreviewSplit, { borderColor: colors.border }]]}
          contentContainerStyle={[styles.document, layout === 'pad' && styles.documentPad]}
        ><MarkdownContent value={markdownPreview} /></ScrollView> : null}
        {previewPane}
      </View> : kind === 'markdown' ? <ScrollView testID="file-viewer-markdown" style={styles.scroll} contentContainerStyle={[styles.document, layout === 'pad' && styles.documentPad]}>
        {text.truncated ? <TruncationNotice /> : null}
        <MarkdownContent value={text.content} />
      </ScrollView> : previewPane ?? readOnlyText}
    </View>
  }
  return <PreviewProblem
    title={kind === 'video' ? 'Workspace video streaming is unavailable' : 'No in-app preview for this file'}
    message={kind === 'video' ? 'Generated and attached videos play in-app. Workspace videos can still be downloaded or shared.' : `${name} can still be downloaded or opened by another app.`}
    onDownload={onDownload}
  />
}

function EditorAction({ icon: Icon, label, accessibilityLabel, testID, emphasized = false, selected = false, disabled = false, onPress }: {
  icon: typeof Save
  label: string
  accessibilityLabel: string
  testID: string
  emphasized?: boolean
  selected?: boolean
  disabled?: boolean
  onPress: () => void
}) {
  const colors = usePalette()
  return <Pressable
    accessibilityRole="button"
    accessibilityLabel={accessibilityLabel}
    accessibilityState={{ disabled, selected }}
    testID={testID}
    disabled={disabled}
    pressRetentionOffset={14}
    onPress={onPress}
    style={({ pressed }) => [styles.editorAction, {
      backgroundColor: emphasized ? colors.blue : selected ? `${colors.blue}22` : colors.raised,
      opacity: disabled ? 0.4 : pressed ? 0.65 : 1,
    }]}
  >
    <Icon size={15} color={emphasized ? colors.textOnAccent : selected ? colors.blue : colors.text} strokeWidth={2} />
    <Text style={[styles.editorActionText, { color: emphasized ? colors.textOnAccent : selected ? colors.blue : colors.text }]}>{label}</Text>
  </Pressable>
}

function PreviewProblem({ title, message, onRetry, onDownload }: { title: string; message: string; onRetry?: () => void; onDownload: () => void }) {
  const colors = usePalette()
  return <View style={styles.center}>
    {onRetry ? <AlertCircle size={30} color={colors.orange} /> : <FileQuestion size={32} color={colors.muted} />}
    <Text style={[styles.problemTitle, { color: colors.text }]}>{title}</Text>
    <Text style={[styles.problemBody, { color: colors.muted }]}>{message}</Text>
    <View style={styles.problemActions}>
      {onRetry ? <Pressable accessibilityRole="button" accessibilityLabel="Retry file preview" onPress={onRetry} style={[styles.action, { backgroundColor: colors.raised }]}><RefreshCw size={16} color={colors.blue} /><Text style={{ color: colors.blue, fontWeight: '700' }}>Retry</Text></Pressable> : null}
      <Pressable accessibilityRole="button" accessibilityLabel="Download file" onPress={onDownload} style={[styles.action, { backgroundColor: colors.raised }]}><Download size={16} color={colors.blue} /><Text style={{ color: colors.blue, fontWeight: '700' }}>Download</Text></Pressable>
    </View>
  </View>
}

function TruncationNotice() {
  const colors = usePalette()
  return <View style={[styles.truncated, { backgroundColor: colors.raised }]}><Text style={{ color: colors.muted, fontSize: 11 }}>Showing a memory-bounded preview. Download for the complete file.</Text></View>
}

function viewerErrorMessage(cause: unknown): string {
  const value = cause instanceof Error ? cause.message : String(cause)
  return value.replace(/^Error invoking remote method '[^']+':\s*/i, '').replace(/^Error:\s*/i, '').trim() || 'The file could not be opened.'
}

function workspaceSaveErrorMessage(cause: unknown): string {
  const status = typeof cause === 'object' && cause !== null && 'status' in cause ? Number((cause as { status?: unknown }).status) : 0
  const detail = typeof cause === 'object' && cause !== null && 'detail' in cause ? (cause as { detail?: unknown }).detail : null
  const code = typeof detail === 'object' && detail !== null && 'code' in detail ? String((detail as { code?: unknown }).code ?? '') : ''
  if (status === 409 || code === 'workspace_file_conflict') return 'File changed on disk. Your edits are safe; reload before saving again.'
  return viewerErrorMessage(cause)
}

function workspaceSaveRequiresReload(cause: unknown): boolean {
  const status = typeof cause === 'object' && cause !== null && 'status' in cause ? Number((cause as { status?: unknown }).status) : 0
  const detail = typeof cause === 'object' && cause !== null && 'detail' in cause ? (cause as { detail?: unknown }).detail : null
  const code = typeof detail === 'object' && detail !== null && 'code' in detail ? String((detail as { code?: unknown }).code ?? '') : ''
  return status === 409 || status === 403 || code === 'workspace_file_conflict' || code === 'workspace_permission_denied'
}

function formatLimit(bytes: number): string { return `${Math.round(bytes / (1024 * 1024))} MiB` }

function countLines(value: string): number {
  let lines = 1
  for (let index = 0; index < value.length; index += 1) if (value.charCodeAt(index) === 10) lines += 1
  return lines
}

function withEditorCheckpointTimeout<T>(checkpoint: Promise<T>, timeoutMs = 900): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('Editor checkpoint timed out.')), timeoutMs)
    checkpoint.then(value => {
      clearTimeout(timer)
      resolve(value)
    }, cause => {
      clearTimeout(timer)
      reject(cause)
    })
  })
}

const styles = StyleSheet.create({
  center: { flex: 1, minHeight: 240, alignItems: 'center', justifyContent: 'center', padding: 24, gap: 10 },
  scroll: { flex: 1 },
  documentViewer: { flex: 1, minHeight: 0 },
  editorToolbar: { minHeight: 52, flexShrink: 0, borderBottomWidth: StyleSheet.hairlineWidth, paddingHorizontal: 10, flexDirection: 'row', alignItems: 'center', gap: 6 },
  editorStatus: { flex: 1, minWidth: 0 },
  editorStatusText: { fontSize: 11, lineHeight: 15, fontWeight: '700' },
  editorAction: { minWidth: 44, minHeight: 44, borderRadius: 8, paddingHorizontal: 10, flexShrink: 0, flexDirection: 'row', alignItems: 'center', justifyContent: 'center', gap: 5 },
  editorActionText: { fontSize: 11, fontWeight: '800' },
  editor: { flex: 1, minHeight: 0, paddingHorizontal: 14, paddingVertical: 14, fontSize: 13, lineHeight: 19, fontFamily: fonts.mono },
  editorPad: { paddingHorizontal: 24, paddingVertical: 20 },
  editorPanes: { flex: 1, minHeight: 0 },
  editorPanesSplit: { flexDirection: 'row' },
  editorSourcePane: { flex: 1, minWidth: 0, minHeight: 0 },
  markdownPreviewPane: { flex: 1, minWidth: 0, minHeight: 0 },
  markdownPreviewSplit: { borderLeftWidth: StyleSheet.hairlineWidth },
  htmlNotice: { paddingHorizontal: 14, paddingVertical: 7, fontSize: 11 },
  hiddenEditorPane: { display: 'none' },
  document: { width: '100%', maxWidth: 900, alignSelf: 'center', paddingHorizontal: 16, paddingVertical: 18 },
  documentPad: { paddingHorizontal: 28, paddingVertical: 24 },
  imageCanvas: { flex: 1, minHeight: 0 },
  imageLoadingOverlay: { ...StyleSheet.absoluteFill, alignItems: 'center', justifyContent: 'center' },
  code: { width: '100%', minHeight: 80, borderRadius: 8, padding: 14, fontSize: 13, lineHeight: 19, fontFamily: fonts.mono },
  problemTitle: { fontSize: 17, fontWeight: '800', textAlign: 'center' },
  problemBody: { maxWidth: 440, fontSize: 13, lineHeight: 18, textAlign: 'center' },
  problemActions: { minHeight: 48, flexDirection: 'row', flexWrap: 'wrap', alignItems: 'center', justifyContent: 'center', gap: 8 },
  action: { minHeight: 44, borderRadius: 8, paddingHorizontal: 14, flexDirection: 'row', alignItems: 'center', justifyContent: 'center', gap: 7 },
  truncated: { borderRadius: 7, padding: 10, marginBottom: 12 },
})
