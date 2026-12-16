// Full-screen sheet that shows one chat's Canvas reports: port of the Electron CanvasPane, with
// element comments (persistent threads) and an editable source on servers that offer them.
import { useCallback, useEffect, useEffectEvent, useMemo, useRef, useState } from 'react'
import { Linking, Modal, Pressable, ScrollView, StyleSheet, View } from 'react-native'
import { Alert } from '../lib/alert'
import AsyncStorage from '@react-native-async-storage/async-storage'
import { KeyboardAvoidingView } from 'react-native-keyboard-controller'
import WebView, { type WebViewMessageEvent } from 'react-native-webview'
import { createStore, useStore } from 'zustand'
import { ChevronDown, ChevronUp, MessageSquare, MessageSquarePlus, RefreshCw, Search, TableOfContents, X } from 'lucide-react-native'
import { MobileCodeEditor, type MobileCodeEditorController } from '../editor/MobileCodeEditor'
import {
  buildCanvasPage,
  canvasCommentPinsScript,
  canvasFindScript,
  canvasFocusCommentScript,
  canvasSelectingScript,
  canvasTocScript,
  parseCanvasPageMessage,
  type CanvasCommentPin,
  type CanvasHostTheme,
  type CanvasSelectedElement,
} from '../lib/canvas-page'
import { cacheCanvas, cacheCanvasRuntime, cacheCanvasState, cachedCanvas, cachedCanvasRuntime, sameCanvasState } from '../lib/canvas-cache'
import { createDownloadSpeedTracker, formatDownloadProgressMetrics, type DownloadProgress } from '../lib/download-progress'
import { interactiveClientCapabilities } from '../lib/chat-references'
import { fonts } from '../lib/typography'
import { client, useAppStore } from '../store/useAppStore'
import { useAppColorScheme, usePalette } from '../theme'
import type { CanvasCommentThread, CanvasRecord, CanvasSummary, Event } from '../types'
import { Text, TextInput } from './AppText'
import { CanvasCommentComposer, type CanvasCommentDrafts } from './CanvasCommentComposer'
import { CanvasAnchor, CanvasCommentThreads, canvasAnchorLabel } from './CanvasCommentThreads'
import { DownloadProgressView } from './file-viewer/DownloadProgressView'
import { ModalSafeArea } from './ModalSafeArea'
import { ActivityIndicator } from './material/ActivityIndicator'
import { IconButton, SheetCloseButton } from './ui'

const STATE_SAVE_DELAY_MS = 400
const CANVAS_TOC_STORAGE_KEY = 'agentsdock.canvasToc'
// Opaque origin: the page has no server to talk to, and its CSP allows data: scripts only.
const CANVAS_PAGE_BASE_URL = 'about:blank'
const EMPTY_EVENTS: Event[] = []
// The server's 409 text for a source save that lost to a newer revision (agentsdock_canvas.RevisionConflict).
const REVISION_CONFLICT = /changed since it was opened/
const errorText = (caught: unknown) => caught instanceof Error ? caught.message : String(caught)

/** shell.html and vendor.js per runtime version: 650 KB that every canvas on a server shares; canvas-cache keeps them across app runs. */
const runtimeAssets = new Map<string, Promise<{ shell: string; vendor: string }>>()
const runtimeProgressListeners = new Map<string, Set<(progress: DownloadProgress) => void>>()
function loadRuntimeAssets(
  serverIdentity: string | null,
  version: string,
  onProgress?: (progress: DownloadProgress) => void,
): Promise<{ shell: string; vendor: string }> {
  let listeners = runtimeProgressListeners.get(version)
  if (!listeners) {
    listeners = new Set()
    runtimeProgressListeners.set(version, listeners)
  }
  if (onProgress) listeners.add(onProgress)
  let pending = runtimeAssets.get(version)
  if (!pending) {
    const speed = createDownloadSpeedTracker()
    speed.reset(0)
    const parts: Record<'shell' | 'vendor', { loaded: number; total: number | null }> = {
      shell: { loaded: 0, total: null },
      vendor: { loaded: 0, total: null },
    }
    const publish = (asset: 'shell' | 'vendor', next: DownloadProgress) => {
      parts[asset] = { loaded: next.loadedBytes, total: next.totalBytes }
      const loadedBytes = parts.shell.loaded + parts.vendor.loaded
      const totalBytes = parts.vendor.total != null ? (parts.shell.total ?? 0) + parts.vendor.total : null
      const combined: DownloadProgress = {
        loadedBytes,
        totalBytes,
        bytesPerSecond: speed.sample(loadedBytes),
        label: 'Loading canvas runtime…',
      }
      for (const listener of runtimeProgressListeners.get(version) ?? []) listener(combined)
    }
    pending = (async () => {
      const cached = serverIdentity ? await cachedCanvasRuntime(serverIdentity, version) : null
      if (cached) return cached
      const [shell, vendor] = await Promise.all([
        client.canvasRuntimeAsset('shell.html', { onProgress: next => publish('shell', next) }),
        client.canvasRuntimeAsset('vendor.js', { onProgress: next => publish('vendor', next) }),
      ])
      // The route serves the server's current runtime, which a cached record from before a server update predates.
      if (serverIdentity && version === useAppStore.getState().health?.capabilities?.canvas_v1?.runtime_version) {
        cacheCanvasRuntime(serverIdentity, version, { shell, vendor })
      }
      return { shell, vendor }
    })()
    // A failed download must not be served to the next open.
    pending.catch(() => runtimeAssets.delete(version)).finally(() => {
      runtimeProgressListeners.delete(version)
    })
    runtimeAssets.set(version, pending)
  }
  if (onProgress) {
    void pending.finally(() => { runtimeProgressListeners.get(version)?.delete(onProgress) }).catch(() => undefined)
  }
  return pending
}

function lastRewindSeq(events: readonly Event[]): number | null {
  for (let index = events.length - 1; index >= 0; index -= 1) {
    if (events[index].type === 'history_rewound') return events[index].seq
  }
  return null
}

export function CanvasSheet({ sessionId, name, onClose }: { sessionId: string; name: string | null; onClose: () => void }) {
  const colors = usePalette()
  const generation = useAppStore(state => state.profileGeneration)
  return <Modal visible={name !== null} animationType="slide" presentationStyle="fullScreen" onRequestClose={onClose}>
    <ModalSafeArea style={[styles.fill, { backgroundColor: colors.background }]} edges={['top', 'bottom']}>
      <View style={styles.grabber} />
      {name !== null ? <CanvasSheetBody key={`${generation}:${sessionId}:${name}`} sessionId={sessionId} initialName={name} onClose={onClose} /> : null}
    </ModalSafeArea>
  </Modal>
}

function CanvasSheetBody({ sessionId, initialName, onClose }: { sessionId: string; initialName: string; onClose: () => void }) {
  const colors = usePalette()
  const scheme = useAppColorScheme()
  const [name, setName] = useState(initialName)
  const [canvases, setCanvases] = useState<CanvasSummary[]>([])
  const [record, setRecord] = useState<CanvasRecord | null>(null)
  const [runtime, setRuntime] = useState<{ version: string; shell: string; vendor: string } | null>(null)
  /** Why the last check with the server, or the runtime download after it, failed. Shown in place of the canvas, or above the canvas when one is on screen, which stays. */
  const [error, setError] = useState<string | null>(null)
  /** A check with the server is running. Over a slow link it takes tens of seconds, and until it ends the canvas on screen may be an earlier revision. */
  const [checking, setChecking] = useState(false)
  const [downloadProgress, setDownloadProgress] = useState<DownloadProgress | null>(null)
  const [runtimeProgress, setRuntimeProgress] = useState<DownloadProgress | null>(null)
  const [sourceProgress, setSourceProgress] = useState<DownloadProgress | null>(null)
  const [pageError, setPageError] = useState<string | null>(null)
  /** Why the source view could not read the source; shown where the source would be. */
  const [sourceError, setSourceError] = useState<string | null>(null)
  const [showSource, setShowSource] = useState(false)
  const [reloadToken, setReloadToken] = useState(0)
  const [findOpen, setFindOpen] = useState(false)
  const [findQuery, setFindQuery] = useState('')
  const [findResult, setFindResult] = useState<{ total: number; active: number }>({ total: 0, active: 0 })
  const [tocVisible, setTocVisible] = useState(true)
  const [tocAvailable, setTocAvailable] = useState(false)
  const canvasCapability = useAppStore(state => state.health?.capabilities?.canvas_v1)
  // Older servers keep the read-only source and no comments.
  const commentsAvailable = canvasCapability?.comments === true
  const sourceEditable = canvasCapability?.source_edit === true
  const [selecting, setSelecting] = useState(false)
  const [selection, setSelection] = useState<CanvasSelectedElement | null>(null)
  const anchor = selection && {
    canvas_id: selection.id, tag: selection.tag, text: selection.text.slice(0, 400), html: selection.html.slice(0, 2000),
  }
  // A draft, including any already uploaded files, belongs to one element or reply thread.
  const selectionKey = JSON.stringify(anchor)
  const [threads, setThreads] = useState<CanvasCommentThread[]>([])
  const [commentsOpen, setCommentsOpen] = useState(false)
  const [activeThread, setActiveThread] = useState<string | null>(null)
  const [located, setLocated] = useState<ReadonlySet<string> | null>(null)
  const [commentError, setCommentError] = useState<string | null>(null)
  /** Unsaved source edits and the revision they started from; null while the editor shows the saved source. */
  const [sourceDraft, setSourceDraft] = useState<{ text: string; baseRevision: number } | null>(null)
  const [saving, setSaving] = useState(false)
  const [saveError, setSaveError] = useState<string | null>(null)
  const editorRef = useRef<MobileCodeEditorController>(null)
  // The editor replaces its document when `value` changes; while a draft exists it keeps the
  // source the draft started from, so a reload after an agent edit cannot wipe the typing.
  const editorDocument = useRef('')
  const webViewRef = useRef<WebView>(null)
  /** Full persistent state of the canvas on screen; the page reports one key at a time and the server replaces the file wholesale. */
  const stateRef = useRef<Record<string, unknown>>({})
  /** Snapshot awaiting its debounced PUT. It carries its own name so switching canvases cannot redirect it. */
  const pendingSave = useRef<{ name: string; state: Record<string, unknown> } | null>(null)
  const saveTimer = useRef<ReturnType<typeof setTimeout> | null>(null)
  const loadGeneration = useRef(0)
  const connection = client

  const flushSave = useCallback(async () => {
    if (saveTimer.current) clearTimeout(saveTimer.current)
    saveTimer.current = null
    const pending = pendingSave.current
    pendingSave.current = null
    if (!pending || connection !== client) return
    try {
      const saved = await connection.putCanvasState(sessionId, pending.name, pending.state)
      if (connection !== client) return
      // The next open shows the cached copy before it asks the server, so the copy carries the state the page saved.
      const identity = useAppStore.getState().health?.server_identity
      if (identity) cacheCanvasState(identity, sessionId, pending.name, saved.state)
    } catch (caught) {
      // pageError renders above the WebView; `error` would replace it and destroy the live canvas.
      setPageError(caught instanceof Error ? caught.message : String(caught))
    }
  }, [connection, sessionId])

  const recordLive = useRef<CanvasRecord | null>(null)
  recordLive.current = record
  // As in the desktop pane: a record replaces the one on screen only when its page would differ, i.e. another bundle
  // (revision, runtime version, compile result), or a state that is neither the one the page started from nor the
  // one it holds now, i.e. one another device saved. A check that finds the same canvas rebuilds nothing and keeps
  // choices made while it ran.
  const show = useCallback((next: CanvasRecord) => {
    const shown = recordLive.current
    const sameBundle = shown?.name === next.name && shown.revision === next.revision && shown.runtime_version === next.runtime_version
      && shown.diagnostics === next.diagnostics && shown.javascript === next.javascript
    const knownState = sameCanvasState(next.state, shown?.state) || sameCanvasState(next.state, stateRef.current)
    if (sameBundle && knownState) return
    recordLive.current = next
    setRecord(next)
    stateRef.current = next.state ?? {}
  }, [])

  useEffect(() => {
    // The server compiles on first read, long enough for the user to switch canvases meanwhile; a stale response must not land on the new name.
    const generation = ++loadGeneration.current
    const live = () => generation === loadGeneration.current
    const showRuntime = async (identity: string | null, version: string | null) => {
      if (!version) return
      const assets = await loadRuntimeAssets(identity, version, next => {
        if (live()) setRuntimeProgress(next)
      })
      // Same version → same object, so the page is not rebuilt (and reloaded) a second time.
      if (live()) {
        setRuntimeProgress(null)
        setRuntime(previous => previous?.version === version ? previous : { version, ...assets })
      }
    }
    const fetchCanvas = () => client.getCanvas(sessionId, name, {
      label: `Loading canvas ${name}…`,
      onProgress: next => { if (live()) setDownloadProgress(next) },
    })
    void (async () => {
      setError(null)
      setChecking(true)
      setDownloadProgress({ loadedBytes: 0, totalBytes: null, bytesPerSecond: null, label: `Loading canvas ${name}…` })
      let listing: ReturnType<typeof client.listCanvases> | undefined
      try {
        // A reload must read back the last edit, not the state the server held before the pending PUT.
        await flushSave()
        const identity = useAppStore.getState().health?.server_identity ?? null
        const advertisedRuntimeVersion = useAppStore.getState().health?.capabilities?.canvas_v1?.runtime_version ?? null
        // Not yet on screen: the cached copy shows at once, while the server is asked whether it is current.
        const cached = identity ? await cachedCanvas(identity, sessionId, name) : null
        if (cached && live() && recordLive.current?.name !== name) {
          show(cached)
          await showRuntime(identity, cached.runtime_version)
        }
        let list: Awaited<ReturnType<typeof client.listCanvases>>
        let current: CanvasRecord | null = null
        let bundleCurrent = false
        listing = client.listCanvases(sessionId)
        if (cached) {
          const [canvasList, { state }] = await Promise.all([listing, client.getCanvasState(sessionId, name)])
          list = canvasList
          const listed = canvasList.canvases.find(canvas => canvas.name === name)
          // A cached copy whose revision, size and runtime version the server still lists has the current bundle: then
          // only the list and the state, which the page saves without a new revision, are fetched. The revision is the
          // file's mtime, which some file systems keep in whole seconds: the size catches most edits within one. A
          // copy from a server without the `source` option is measured by its source.
          bundleCurrent = listed?.revision === cached.revision && listed.size === (cached.size ?? new TextEncoder().encode(cached.source ?? '').length)
            && canvasList.capability?.runtime_version === cached.runtime_version
          if (bundleCurrent) current = sameCanvasState(state, cached.state) ? cached : { ...cached, state }
          current ??= await fetchCanvas()
        } else {
          // Prefetch the shared canvas runtime in parallel with the canvas record when health already
          // advertised its version, avoiding a second serial round-trip on slow links.
          const prefetchRuntime = advertisedRuntimeVersion
            ? showRuntime(identity, advertisedRuntimeVersion).catch(() => undefined)
            : Promise.resolve()
          ;[list, current] = await Promise.all([listing, fetchCanvas()])
          await prefetchRuntime
        }
        if (!live()) return
        setCanvases(list.canvases)
        show(current)
        // The same object comes back only when the cached copy is current, state included: nothing to write.
        if (identity && current !== cached) {
          if (bundleCurrent) cacheCanvasState(identity, sessionId, name, current.state)
          else cacheCanvas(identity, sessionId, name, current)
        }
        if (current.javascript) await showRuntime(identity, current.runtime_version)
      } catch (caught) {
        // A canvas the server no longer lists was deleted; a list that did not arrive leaves that unknown.
        const deleted = await listing?.then(listed => !listed.canvases.some(canvas => canvas.name === name), () => false)
        if (!live()) return
        // Otherwise the canvas on screen stays: a failed check does not show it is outdated, and the user may be reading it.
        if (deleted || recordLive.current?.name !== name) setRecord(null)
        setError(errorText(caught))
      } finally {
        if (live()) {
          setChecking(false)
          setDownloadProgress(null)
          setRuntimeProgress(null)
        }
      }
    })()
  }, [flushSave, name, reloadToken, sessionId, show])

  // The record comes without its source, which the page does not need: the source view reads it, for a record the
  // last check confirmed. It waits for a running check, which may bring another record; the end of a check, such as
  // the one Reload starts, also repeats a read that failed.
  useEffect(() => {
    if (!showSource || checking || error || record?.name !== name || record.source !== undefined) return
    let wanted = true
    const controller = new AbortController()
    setSourceError(null)
    setSourceProgress({ loadedBytes: 0, totalBytes: record.size ?? null, bytesPerSecond: null, label: 'Loading canvas source…' })
    void client.getCanvasSource(sessionId, name, {
      signal: controller.signal,
      expectedBytes: record.size ?? null,
      label: 'Loading canvas source…',
      onProgress: next => { if (wanted) setSourceProgress(next) },
    }).then(loaded => {
      // A source save can have put its record on screen since this read started.
      if (!wanted || recordLive.current !== record) return
      // Another revision is an edit made since the record arrived: the check brings that record, and this runs again for it.
      if (loaded.revision === record.revision) setRecord({ ...record, source: loaded.source })
      else setReloadToken(token => token + 1)
    }, caught => { if (wanted && !controller.signal.aborted) setSourceError(errorText(caught)) })
      .finally(() => { if (wanted) setSourceProgress(null) })
    return () => {
      wanted = false
      controller.abort()
    }
  }, [checking, error, name, record, sessionId, showSource])

  // A history rewind deletes the canvases it covers: re-list, and leave when the open one is gone.
  const rewoundSeq = useAppStore(state => lastRewindSeq(state.snapshots[sessionId]?.events ?? EMPTY_EVENTS))
  const seenRewind = useRef(rewoundSeq)
  useEffect(() => {
    if (seenRewind.current === rewoundSeq) return
    seenRewind.current = rewoundSeq
    void client.listCanvases(sessionId)
      .then(list => list.canvases.some(canvas => canvas.name === name))
      // Unknown → keep the sheet; the reload surfaces the error itself.
      .catch(() => true)
      .then(present => { if (present) setReloadToken(token => token + 1); else onClose() })
  }, [name, onClose, rewoundSeq, sessionId])

  // Flush when the sheet switches canvases and when it unmounts, so the last reported change is not dropped.
  useEffect(() => () => { void flushSave() }, [flushSave, name])

  // Only the composer subscribes to typing. The report and every previous answer stay out of each keystroke.
  const scope = useMemo(() => ({
    active: true, writes: 0, drafts: createStore<CanvasCommentDrafts>(() => ({})),
  }), [connection, sessionId, name])
  const sendingSelection = useStore(scope.drafts, state => state[selectionKey]?.sending)
  const checkRevision = useEffectEvent(async () => {
    const current = await connection.listCanvases(sessionId)
      .then(list => list.canvases.find(canvas => canvas.name === name))
      .catch(() => undefined)
    if (scope.active && current && (current.revision !== recordLive.current?.revision || error)) setReloadToken(token => token + 1)
  })
  const refreshComments = useRef<() => void>(() => {})
  useEffect(() => {
    scope.active = true
    setThreads([])
    setActiveThread(null)
    setLocated(null)
    setCommentError(null)
    return () => { scope.active = false }
  }, [scope])
  useEffect(() => {
    if (!commentsAvailable) return
    let disposed = false
    let reading = false
    let pending = false
    let finished: Set<string> | null = null
    // Steps are signalled by notices, not deltas. A burst during one GET needs only one more snapshot.
    const refresh = async () => {
      if (reading) { pending = true; return }
      reading = true
      const writes = scope.writes
      try {
        const result = await connection.listCanvasComments(sessionId, name)
        if (disposed) return
        if (scope.writes !== writes) { pending = true; return }
        setThreads(result.threads)
        const ended = result.threads.flatMap(thread => thread.messages.filter(message => message.mode === 'edit'
          && message.reply && !['running', 'queued'].includes(message.reply.status)).map(message => message.id))
        if (finished && ended.some(id => !finished?.has(id))) void checkRevision()
        finished = new Set(ended)
      } catch (caught) {
        if (!disposed) setCommentError(errorText(caught))
      } finally {
        reading = false
        if (pending && !disposed) { pending = false; void refresh() }
      }
    }
    refreshComments.current = () => {
      // An Edit can finish before even the initial snapshot arrives.
      finished ??= new Set()
      void refresh()
    }
    void refresh()
    return () => { disposed = true; refreshComments.current = () => {} }
  }, [commentsAvailable, connection, name, scope, sessionId])

  const running = useAppStore(state => state.activeSessionIds.has(sessionId))
  const live = useAppStore(state => state.syncStatus === 'live')
  const commentNotice = useAppStore(state => state.canvasCommentNotices[sessionId] ?? 0)
  const seen = useRef({ live, running, commentNotice })
  useEffect(() => {
    const turnOrReconnect = seen.current.running !== running || (live && !seen.current.live)
    if (turnOrReconnect || seen.current.commentNotice !== commentNotice) refreshComments.current()
    if (turnOrReconnect) void checkRevision()
    seen.current = { live, running, commentNotice }
  }, [commentNotice, live, running])

  // Pins for the open threads, numbered like the list; re-injected whenever the page (re)loads.
  const pins = useMemo<CanvasCommentPin[]>(() => threads.flatMap((thread, index) => thread.status === 'open' ? [{
    id: thread.id, number: index + 1, canvasId: thread.anchor.canvas_id, tag: thread.anchor.tag, text: thread.anchor.text, label: canvasAnchorLabel(thread.anchor),
  }] : []), [threads])
  const pinScript = useMemo(() => canvasCommentPinsScript(pins, activeThread), [activeThread, pins])
  const injectPins = useCallback(() => {
    webViewRef.current?.injectJavaScript(pinScript)
  }, [pinScript])
  useEffect(() => { injectPins() }, [injectPins])

  useEffect(() => {
    void AsyncStorage.getItem(CANVAS_TOC_STORAGE_KEY).then(value => { if (value === 'false') setTocVisible(false) }, () => undefined)
  }, [])
  const injectToc = useCallback(() => {
    webViewRef.current?.injectJavaScript(canvasTocScript(tocVisible))
  }, [tocVisible])
  useEffect(() => { injectToc() }, [injectToc])
  const toggleToc = () => {
    const next = !tocVisible
    setTocVisible(next)
    void AsyncStorage.setItem(CANVAS_TOC_STORAGE_KEY, String(next)).catch(() => undefined)
  }

  const receive = (event: WebViewMessageEvent) => {
    const message = parseCanvasPageMessage(event.nativeEvent.data)
    if (!message) return
    switch (message.kind) {
      case 'ready':
        setPageError(null)
        injectPins()
        injectToc()
        break
      case 'toc':
        setTocAvailable(message.available)
        break
      case 'selection':
        if (message.elements.length && !sendingSelection) setSelection(message.elements[0])
        if (message.complete) setSelecting(false)
        break
      case 'comment-open':
        if (sendingSelection) break
        setSelection(null)
        setCommentsOpen(true)
        setActiveThread(message.id)
        break
      case 'comment-anchors':
        setLocated(new Set(message.located))
        break
      case 'state':
        stateRef.current = { ...stateRef.current, [message.key]: message.value }
        pendingSave.current = { name, state: stateRef.current }
        if (saveTimer.current) clearTimeout(saveTimer.current)
        saveTimer.current = setTimeout(() => { void flushSave() }, STATE_SAVE_DELAY_MS)
        break
      case 'error':
        setPageError(message.error)
        break
      case 'find-result':
        setFindResult({ total: message.total, active: message.active })
        break
      case 'link':
        if (/^https?:\/\//i.test(message.url)) void Linking.openURL(message.url).catch(() => undefined)
        break
    }
  }

  const injectFind = (query: string, options: { forward?: boolean; findNext?: boolean } = {}) => {
    webViewRef.current?.injectJavaScript(canvasFindScript(query, options))
  }
  const closeFind = () => {
    setFindOpen(false)
    setFindResult({ total: 0, active: 0 })
    injectFind('')
  }

  // Zed's editor.background is `surface` here (theme.ts), the same token the desktop pane hands the runtime.
  const theme = useMemo<CanvasHostTheme>(
    () => ({ background: colors.surface, foreground: colors.text, muted: colors.muted, border: colors.border, accent: colors.blue, kind: scheme }),
    [colors, scheme],
  )
  /** What the source view shows. A draft keeps the editor through a new record whose source is still being read. */
  const sourceText = sourceDraft?.text ?? record?.source
  const compiled = record && !record.diagnostics && record.javascript ? record : null
  const source = useMemo(() => {
    if (!compiled || !runtime || runtime.version !== compiled.runtime_version) return null
    // State is read at build time: a theme switch or reload keeps edits made after the record was fetched.
    return { html: buildCanvasPage({ shell: runtime.shell, vendor: runtime.vendor, javascript: compiled.javascript, state: stateRef.current, theme }), baseUrl: CANVAS_PAGE_BASE_URL }
  }, [compiled, runtime, theme])
  // A compiled canvas whose page is not built, because its runtime did not arrive, has nothing on screen to keep.
  const onScreen = record !== null && !(compiled && !source)
  // Availability belongs to the page on screen, a new one per page HTML (the WebView reloads only when it
  // changes) and per return from the source; a page that never reports (a load error) leaves the toggle off.
  useEffect(() => { setTocAvailable(false) }, [source?.html, showSource])

  const toggleSelecting = () => {
    const next = !selecting
    setSelecting(next)
    if (!next) setSelection(null)
    webViewRef.current?.injectJavaScript(canvasSelectingScript(next))
  }
  const clearComposer = () => {
    setSelection(null)
    scope.drafts.setState({ [selectionKey]: {} })
    webViewRef.current?.injectJavaScript(canvasSelectingScript(false))
  }
  const writeComment = async <T,>(request: Promise<T>, apply: (result: T) => void) => {
    setCommentError(null)
    const result = await request
    if (!scope.active) return
    scope.writes++
    apply(result)
  }
  const composer = (draftKey = selectionKey, replyTo?: number) => <CanvasCommentComposer key={draftKey} sessionId={sessionId}
    replyTo={replyTo} drafts={scope.drafts} draftKey={draftKey}
    onSubmit={async (mode, body, options) => {
      if (!scope.active) return
      const state = useAppStore.getState()
      const session = state.sessions.find(value => value.id === sessionId)
      if (state.health?.capabilities?.canvas_v1?.comment_options !== true && Object.keys(options).length) {
        throw new Error('Update the server for models and files.')
      }
      const input = { mode, body, revision: record?.revision ?? 0, client_capabilities: interactiveClientCapabilities(session, state.health), side_chat: true as const, ...options }
      if (replyTo !== undefined) {
        await writeComment(connection.replyCanvasComment(sessionId, name, draftKey, input), ({ thread }) => {
          // A pushed snapshot can already contain a newer answer than the POST acknowledgement.
          const last = thread.messages.at(-1)
          setThreads(current => current.map(item => item.id === thread.id && !item.messages.some(msg => msg.id === last?.id) ? thread : item))
        })
      } else if (anchor && record) {
        await writeComment(connection.createCanvasComment(sessionId, name, anchor, input), ({ thread }) => {
          setThreads(current => current.some(item => item.id === thread.id) ? current : [...current, thread])
          setActiveThread(thread.id)
          setCommentsOpen(true)
          clearComposer()
        })
      }
    }} />
  const writeError = (caught: unknown) => { if (scope.active) setCommentError(errorText(caught)) }
  const setThreadStatus = (thread: CanvasCommentThread, status: CanvasCommentThread['status']) => {
    void writeComment(connection.setCanvasCommentStatus(sessionId, name, thread.id, status), () => {
      setThreads(current => current.map(item => item.id === thread.id ? { ...item, status } : item))
    }).catch(writeError)
  }
  const deleteThread = (thread: CanvasCommentThread) => {
    Alert.alert('Delete this comment thread?', 'A reply still running in the background is stopped; messages sent to the chat stay there.', [
      { text: 'Cancel', style: 'cancel' },
      { text: 'Delete', style: 'destructive', onPress: () => {
        if (!scope.active) return
        void writeComment(connection.deleteCanvasComment(sessionId, name, thread.id), () => {
          setThreads(current => current.filter(item => item.id !== thread.id))
        }).catch(writeError)
      } },
    ])
  }
  const activateThread = (id: string) => {
    setActiveThread(id)
    setShowSource(false)
    webViewRef.current?.injectJavaScript(canvasFocusCommentScript(id))
  }

  const saveSource = async (overwrite = false): Promise<void> => {
    if (!sourceDraft || saving) return
    setSaving(true)
    setSaveError(null)
    try {
      // Overwriting means saving over whatever revision is current now, after the user confirmed.
      const base = overwrite ? (await client.getCanvas(sessionId, name)).revision : sourceDraft.baseRevision
      const next = await client.putCanvasSource(sessionId, name, sourceDraft.text, base)
      show(next)
      // The saved record is the server's current one, whatever an earlier check could not find out.
      setError(null)
      const identity = useAppStore.getState().health?.server_identity
      if (identity) cacheCanvas(identity, sessionId, name, next)
      setSourceDraft(null)
      editorRef.current?.markClean(next.source)
    } catch (caught) {
      const message = errorText(caught)
      if (!overwrite && REVISION_CONFLICT.test(message)) {
        Alert.alert('The canvas changed', 'It changed after you started editing (usually the agent). Replace it with your version?', [
          { text: 'Keep editing', style: 'cancel' },
          { text: 'Replace', style: 'destructive', onPress: () => { void saveSource(true) } },
        ])
      } else {
        setSaveError(message)
      }
    } finally {
      setSaving(false)
    }
  }
  const discardSource = () => {
    setSourceDraft(null)
    setSaveError(null)
    if (record?.source !== undefined) editorRef.current?.replaceDocument(record.source, { clean: true })
  }
  const fixWithAgent = () => {
    if (!record?.diagnostics) return
    const state = useAppStore.getState()
    void state.sendPrompt(false, state.profileGeneration, sessionId, {
      consumeComposer: false,
      promptOverride: [`The canvas ${record.path} fails to compile:`, '', record.diagnostics, '', 'Fix the canvas source so it compiles, then run the canvas check.'].join('\n'),
    })
    onClose()
  }

  const switchTo = (next: string) => {
    if (next === name) return
    setRecord(null)
    setPageError(null)
    setShowSource(false)
    setSourceDraft(null)
    setSelection(null)
    setSelecting(false)
    setName(next)
  }
  const showSourceAction = { label: 'Show source', onPress: () => setShowSource(true) }

  return <>
    <View style={styles.top}>
      <Text style={[styles.title, { color: colors.text }]} numberOfLines={1}>Canvas · {name}</Text>
      {compiled && !showSource ? <IconButton icon={Search} size={16} selected={findOpen} label="Find in canvas" testID="canvas-find" onPress={() => (findOpen ? closeFind() : setFindOpen(true))} /> : null}
      {compiled && !showSource ? <IconButton icon={TableOfContents} size={16} selected={tocVisible} disabled={!tocAvailable} label="Table of contents" testID="canvas-toc" onPress={toggleToc} /> : null}
      {commentsAvailable && compiled && !showSource ? <IconButton icon={MessageSquarePlus} size={16} disabled={sendingSelection} selected={selecting} label="Comment on an element" testID="canvas-comment-select" onPress={toggleSelecting} /> : null}
      {commentsAvailable ? <Pressable testID="canvas-comments-toggle" accessibilityRole="button" accessibilityLabel={`Comments, ${pins.length} open`} accessibilityState={{ selected: commentsOpen }} onPress={() => setCommentsOpen(value => !value)}
        style={({ pressed }) => [styles.commentsToggle, { backgroundColor: commentsOpen ? colors.raised : 'transparent', opacity: pressed ? 0.7 : 1 }]}>
        <MessageSquare size={16} color={commentsOpen ? colors.text : colors.muted} />
        {pins.length ? <Text style={[styles.commentCount, { color: colors.textOnAccent, backgroundColor: colors.blue }]}>{pins.length}</Text> : null}
      </Pressable> : null}
      {checking && record ? <ActivityIndicator testID="canvas-checking" size="small" color={colors.muted} /> : null}
      <IconButton icon={RefreshCw} size={16} label="Reload canvas" testID="canvas-reload" onPress={() => { setPageError(null); setReloadToken(token => token + 1) }} />
      <SheetCloseButton onPress={onClose} label="Close canvas" testID="canvas-close" />
    </View>
    {canvases.length > 1 ? <ScrollView horizontal showsHorizontalScrollIndicator={false} keyboardShouldPersistTaps="always" style={styles.switcher} contentContainerStyle={styles.switcherContent}>
      {canvases.map(item => {
        const selected = item.name === name
        return <Pressable key={item.name} accessibilityRole="button" accessibilityLabel={`Show canvas ${item.name}`} accessibilityState={{ selected }} onPress={() => switchTo(item.name)} style={[styles.chip, { borderColor: selected ? colors.blue : colors.border, backgroundColor: selected ? `${colors.blue}1A` : colors.surface }]}>
          <Text style={[styles.chipText, { color: selected ? colors.blue : colors.text }]} numberOfLines={1}>{item.name}</Text>
        </Pressable>
      })}
    </ScrollView> : null}
    {findOpen && compiled && !showSource ? <View style={[styles.findBar, { borderColor: colors.border, backgroundColor: colors.surface }]}>
      <Search size={15} color={colors.muted} />
      <TextInput
        testID="canvas-find-input"
        style={[styles.findInput, { color: colors.text, backgroundColor: colors.raised, borderColor: colors.border }]}
        value={findQuery}
        onChangeText={text => { setFindQuery(text); injectFind(text) }}
        onSubmitEditing={() => injectFind(findQuery, { findNext: true, forward: true })}
        placeholder="Find in canvas"
        placeholderTextColor={colors.muted}
        autoFocus
        autoCapitalize="none"
        autoCorrect={false}
        returnKeyType="search"
      />
      <Text testID="canvas-find-count" style={[styles.findCount, { color: colors.muted }]}>{findQuery ? `${findResult.active}/${findResult.total}` : ''}</Text>
      <IconButton icon={ChevronUp} size={18} disabled={findResult.total === 0} label="Previous match" testID="canvas-find-prev" onPress={() => injectFind(findQuery, { findNext: true, forward: false })} />
      <IconButton icon={ChevronDown} size={18} disabled={findResult.total === 0} label="Next match" testID="canvas-find-next" onPress={() => injectFind(findQuery, { findNext: true, forward: true })} />
      <IconButton icon={X} size={18} label="Close find" testID="canvas-find-close" onPress={closeFind} />
    </View> : null}
    {/* keyboard-controller follows the IME inside a Modal's own window (its ModalAttachedWatcher); React
        Native's KeyboardAvoidingView does nothing on edge-to-edge Android, where the keyboard hid the composer. */}
    <KeyboardAvoidingView behavior="padding" style={styles.fill}>
    {error && onScreen ? <Notice title="Could not check the canvas for a newer version; the one shown may be out of date" detail={error} /> : null}
    {checking && onScreen && downloadProgress && downloadProgress.loadedBytes > 0 ? <CanvasUpdateProgressBar progress={downloadProgress} /> : null}
    <View style={styles.body}>
      {error && !onScreen
        ? <Notice title="The canvas could not be loaded" detail={error} />
        : !record
          ? <DownloadProgressView label={`Loading canvas ${name}…`} progress={downloadProgress} />
          : showSource
            ? <>
              <View style={styles.sourceBar}>
                <Text style={[styles.sourcePath, { color: sourceDraft ? colors.orange : colors.muted }]} numberOfLines={1}>{sourceEditable ? (sourceDraft ? 'Unsaved changes' : 'Saved') : record.path}</Text>
                {sourceEditable && sourceDraft ? <Pressable testID="canvas-source-discard" accessibilityRole="button" disabled={saving} onPress={discardSource} style={styles.actionButton}><Text style={[styles.action, { color: colors.muted }]}>Discard</Text></Pressable> : null}
                {sourceEditable && sourceDraft ? <Pressable testID="canvas-source-save" accessibilityRole="button" disabled={saving} onPress={() => void saveSource()} style={styles.actionButton}><Text style={[styles.action, { color: colors.blue }]}>{saving ? 'Saving…' : 'Save'}</Text></Pressable> : null}
                <Pressable accessibilityRole="button" onPress={() => setShowSource(false)} style={styles.actionButton}><Text style={[styles.action, { color: colors.blue }]}>Show preview</Text></Pressable>
              </View>
              {sourceDraft && sourceDraft.baseRevision !== record.revision ? <Text style={[styles.sourceNote, { color: colors.red }]}>The canvas changed after you started editing.</Text> : null}
              {saveError ? <Notice title="The canvas was not saved" detail={saveError} /> : null}
              {sourceText === undefined ? (sourceError ? <Notice title="The canvas source could not be loaded" detail={sourceError} /> : <DownloadProgressView label="Loading canvas source…" progress={sourceProgress} />) : sourceEditable
                ? <MobileCodeEditor
                  ref={editorRef}
                  testID="canvas-source-editor"
                  path={record.path}
                  value={sourceDraft ? editorDocument.current : (editorDocument.current = sourceText)}
                  readOnly={saving}
                  autoFocus={false}
                  onChange={value => setSourceDraft(current => value === record.source ? null : { text: value, baseRevision: current?.baseRevision ?? record.revision })}
                  onError={cause => setSaveError(errorText(cause))}
                  style={styles.fill}
                />
                : <ScrollView style={styles.fill} contentContainerStyle={styles.sourceContent}>
                  <ScrollView horizontal contentContainerStyle={styles.sourceRow}>
                    <Text selectable testID="canvas-source" style={[styles.code, { color: colors.text }]}>{sourceText}</Text>
                  </ScrollView>
                </ScrollView>}
            </>
            : !compiled
              ? <ScrollView style={styles.fill}>
                <Notice title="This canvas did not compile" detail={record.diagnostics ?? 'The server returned no compiled output for this canvas.'} actions={record.diagnostics ? [showSourceAction, { label: 'Fix with agent', onPress: fixWithAgent }] : [showSourceAction]} />
              </ScrollView>
              : <>
                {pageError ? <Notice title="The canvas reported an error" detail={pageError} actions={[showSourceAction]} /> : null}

                {source
                  ? <WebView
                    ref={webViewRef}
                    testID="canvas-webview"
                    source={source}
                    originWhitelist={[CANVAS_PAGE_BASE_URL]}
                    javaScriptEnabled
                    domStorageEnabled={false}
                    cacheEnabled={false}
                    incognito
                    mixedContentMode="never"
                    allowFileAccess={false}
                    allowUniversalAccessFromFileURLs={false}
                    setSupportMultipleWindows={false}
                    style={[styles.fill, { backgroundColor: colors.surface }]}
                    onMessage={receive}
                    // A reload drops the injected highlights; re-run the open query once the fresh page has mounted.
                    onLoadEnd={() => { if (findOpen && findQuery) injectFind(findQuery); injectPins(); injectToc() }}
                    // The report is self-contained; anything else is a link the runtime should have reported through the bridge.
                    onShouldStartLoadWithRequest={navigation => navigation.url === CANVAS_PAGE_BASE_URL}
                    onError={event => setPageError(event.nativeEvent.description || 'The canvas page failed to load.')}
                  />
                  : <DownloadProgressView label="Loading canvas runtime…" progress={runtimeProgress} />}
                {/* An overlay: pushing the page down while picking would move what the next tap lands on. */}
                {selecting ? <Text pointerEvents="none" style={[styles.selectingHint, { color: colors.text, backgroundColor: colors.raised, borderColor: colors.border }]}>Tap an element in the canvas to comment on it</Text> : null}
              </>}
    </View>
      {commentsAvailable && commentsOpen && !selection ? <CanvasCommentThreads
        sessionId={sessionId}
        threads={threads}
        activeId={activeThread}
        located={located}
        onActivate={activateThread}
        onDeactivate={() => setActiveThread(null)}
        composer={composer}
        onStatus={setThreadStatus}
        onDelete={deleteThread}
      /> : null}
      {commentError ? <Text accessibilityRole="alert" style={[styles.commentError, { color: colors.red }]}>{commentError}</Text> : null}
      {commentsAvailable && anchor && !showSource ? <View testID="canvas-comment-composer" style={[styles.composer, { borderColor: colors.border, backgroundColor: colors.surface }]}>
        <View style={styles.composerActions}>
          <CanvasAnchor anchor={anchor} />
          <Pressable accessibilityRole="button" accessibilityLabel="Cancel comment" disabled={sendingSelection} onPress={clearComposer} style={styles.actionButton}><Text style={[styles.action, { color: colors.muted }]}>Cancel</Text></Pressable>
        </View>
        {composer()}
      </View> : null}
    </KeyboardAvoidingView>
  </>
}

function CanvasUpdateProgressBar({ progress }: { progress: DownloadProgress }) {
  const colors = usePalette()
  const metrics = formatDownloadProgressMetrics(progress)
  return <View testID="canvas-update-progress" style={[styles.updateBar, { backgroundColor: colors.surface, borderColor: colors.border }]}>
    <View style={styles.updateBarHeader}>
      <Text style={[styles.updateBarText, { color: colors.muted }]} numberOfLines={1}>Updating canvas · {metrics.summary || 'Downloading…'}</Text>
    </View>
    {metrics.fraction != null ? <View style={[styles.updateTrack, { backgroundColor: colors.raised }]}>
      <View style={[styles.updateFill, { backgroundColor: colors.blue, width: `${Math.round(metrics.fraction * 100)}%` }]} />
    </View> : null}
  </View>
}

function Notice({ title, detail, actions = [] }: { title: string; detail: string; actions?: { label: string; onPress: () => void }[] }) {
  const colors = usePalette()
  return <View accessibilityRole="alert" style={[styles.notice, { borderColor: colors.red, backgroundColor: colors.dangerSurface }]}>
    <Text style={[styles.noticeTitle, { color: colors.red }]}>{title}</Text>
    <Text selectable style={[styles.code, { color: colors.text }]}>{detail}</Text>
    {actions.length ? <View style={styles.noticeActions}>
      {actions.map(action => <Pressable key={action.label} accessibilityRole="button" onPress={action.onPress} style={styles.actionButton}><Text style={[styles.action, { color: colors.blue }]}>{action.label}</Text></Pressable>)}
    </View> : null}
  </View>
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  grabber: { alignSelf: 'center', width: 36, height: 5, marginTop: 7, borderRadius: 3, backgroundColor: '#8a8a8a88' },
  top: { minHeight: 56, paddingLeft: 14, paddingRight: 6, paddingTop: 4, flexDirection: 'row', alignItems: 'center', gap: 4 },
  title: { flex: 1, fontSize: 16, fontWeight: '800' },
  switcher: { flexGrow: 0 },
  switcherContent: { paddingHorizontal: 14, paddingBottom: 8, gap: 8 },
  chip: { borderRadius: 14, borderWidth: 1, paddingHorizontal: 12, minHeight: 30, justifyContent: 'center' },
  chipText: { fontSize: 12, fontWeight: '700', maxWidth: 200 },
  body: { flex: 1, minHeight: 0 },
  notice: { marginHorizontal: 14, marginBottom: 8, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, padding: 12, gap: 6 },
  noticeTitle: { fontSize: 13, fontWeight: '800' },
  code: { fontFamily: fonts.mono, fontSize: 12, lineHeight: 17 },
  actionButton: { alignSelf: 'flex-start', minHeight: 32, justifyContent: 'center' },
  action: { fontSize: 12, fontWeight: '800' },
  findBar: { flexDirection: 'row', alignItems: 'center', gap: 6, paddingHorizontal: 14, paddingBottom: 8, minHeight: 44 },
  findInput: { flex: 1, height: 36, borderRadius: 8, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 10, fontSize: 14 },
  findCount: { minWidth: 42, textAlign: 'center', fontSize: 12, fontVariant: ['tabular-nums'] },
  sourceBar: { flexDirection: 'row', alignItems: 'center', gap: 10, paddingHorizontal: 14, minHeight: 36 },
  sourcePath: { flex: 1, fontSize: 11, fontFamily: fonts.mono },
  sourceContent: { padding: 14, paddingTop: 4 },
  sourceRow: { minWidth: '100%' },
  sourceNote: { paddingHorizontal: 14, paddingBottom: 6, fontSize: 12 },
  noticeActions: { flexDirection: 'row', gap: 16 },
  selectingHint: { position: 'absolute', top: 8, alignSelf: 'center', borderRadius: 8, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 10, paddingVertical: 5, fontSize: 12, overflow: 'hidden' },
  commentsToggle: { minHeight: 44, minWidth: 44, borderRadius: 8, paddingHorizontal: 8, flexDirection: 'row', alignItems: 'center', justifyContent: 'center', gap: 4 },
  commentCount: { minWidth: 18, paddingHorizontal: 5, borderRadius: 9, overflow: 'hidden', fontSize: 11, fontWeight: '800', textAlign: 'center', lineHeight: 18 },
  commentError: { paddingHorizontal: 14, paddingVertical: 6, fontSize: 12 },
  composer: { borderTopWidth: StyleSheet.hairlineWidth, padding: 10, gap: 8 },
  composerActions: { flexDirection: 'row', alignItems: 'center', gap: 8 },
  updateBar: { marginHorizontal: 14, marginBottom: 8, borderRadius: 6, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 10, paddingVertical: 6, gap: 5 },
  updateBarHeader: { flexDirection: 'row', alignItems: 'center', justifyContent: 'space-between' },
  updateBarText: { fontSize: 11, fontVariant: ['tabular-nums'] },
  updateTrack: { height: 3, borderRadius: 2, overflow: 'hidden' },
  updateFill: { height: 3, borderRadius: 2 },
})
