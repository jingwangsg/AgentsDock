import { CANVAS_HOST_MESSAGE_SOURCE, CANVAS_PAGE_MESSAGE_SOURCE, canvasNameFromPath, canvasPageURL, sameCanvasState, type CanvasHostTheme } from '@shared/canvas'
export { canvasNameFromPath }
import { t } from '@shared/i18n'
import type { CanvasCommentInput, CanvasCommentThread, CanvasRecord, CanvasSummary, Session } from '@shared/types'
import { isImeComposingKeyEvent } from '../lib/ime'
import { ChevronDown, ChevronUp, Crosshair, Eye, FileCode2, FileDown, MessageSquare, RefreshCw, Search, TableOfContents, X } from 'lucide-react'
import {
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  useCallback,
  useEffect,
  useEffectEvent,
  useLayoutEffect,
  useMemo,
  useRef,
  useState
} from 'react'
import { createStore } from 'zustand'
import { useLocale } from '../lib/i18n'
import { saveLocalStorage } from '../lib/local-storage'
import { parseWorkspaceCodeReference, requestOpenCodeReference } from '../lib/workspace-file-links'
import { notifyTimelineViewportLayout } from '../lib/workspace-layout'
import { useAppStore } from '../store/app-store'
import { CanvasCommentComposer, type CanvasCommentDrafts } from './CanvasCommentComposer'
import { CanvasCommentThreads, canvasAnchorLabel } from './CanvasCommentThreads'
import { CodeMirrorEditor } from './CodeMirrorEditor'
import { DownloadProgressBar, usePreviewDownloadProgress } from './DownloadProgressBar'
import { decodeLinkTarget } from './MarkdownContent'
import './CanvasPane.css'

export interface CanvasTarget {
  sessionId: string
  name: string
}

interface SelectedElement {
  id: string | null
  tag: string
  text: string
  html: string
}

type CanvasAction =
  | { type: 'askAgent'; prompt: string }
  | { type: 'openFile'; path: string; line?: number }
  | { type: 'openAgent'; sessionId: string }

type PageMessage =
  | { kind: 'ready' }
  | { kind: 'state'; key: string; value: unknown }
  | { kind: 'action'; action: CanvasAction }
  | { kind: 'error'; error: string }
  | { kind: 'selection'; elements: SelectedElement[]; complete: boolean }
  | { kind: 'link'; url: string }
  // A link that is not a web address, as written in the page (canvas-protocol.ts BRIDGE_SHIM).
  | { kind: 'workspace-link'; href: string }
  // From the comment pins (canvas-protocol.ts COMMENT_PINS_SCRIPT).
  | { kind: 'comment-open'; id: string }
  | { kind: 'comment-anchors'; located: string[] }
  // From the floating table of contents (canvas-protocol.ts TOC_SCRIPT): whether the page has two or more headings to list.
  | { kind: 'toc'; available: boolean }

/** The in-iframe find reports over the same channel keyed on `type`, so it never collides with a runtime `kind`. */
interface FindResult { type: 'find-result'; total: number; active: number }

const STATE_SAVE_DELAY_MS = 400
const CANVAS_WIDTH_KEY = 'agentsdock:canvas-width'
const CANVAS_TOC_KEY = 'agentsdock:canvas-toc'

function hostTheme(): CanvasHostTheme {
  const style = getComputedStyle(document.documentElement)
  const read = (name: string, fallback: string) => style.getPropertyValue(name).trim() || fallback
  return {
    background: read('--bg', '#282c33'),
    foreground: read('--text', '#dce0e5'),
    muted: read('--muted', '#a9afbc'),
    border: read('--border', '#464b57'),
    accent: read('--accent', '#74ade8'),
    kind: document.documentElement.dataset.theme === 'light' ? 'light' : 'dark'
  }
}

const errorText = (caught: unknown) => caught instanceof Error ? caught.message : String(caught)
// The server's 409 text for a source save that lost to a newer revision (agentsdock_canvas.RevisionConflict).
const REVISION_CONFLICT = /changed since it was opened/

function appendDraft(sessionId: string, text: string): void {
  const store = useAppStore.getState()
  const current = store.drafts[sessionId] ?? ''
  store.setDraftForSession(sessionId, current.trim() ? `${current.replace(/\s+$/, '')}\n\n${text}` : text)
}

export function CanvasPane({ session, target, onClose }: { session: Session; target: CanvasTarget; onClose: () => void }) {
  useLocale()
  const profileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const canvasCapability = useAppStore(state => state.health?.capabilities?.canvas_v1)
  // Older servers keep the draft-based feedback and the read-only source.
  const commentsAvailable = canvasCapability?.comments === true
  const sourceEditable = canvasCapability?.source_edit === true
  const [name, setName] = useState(target.name)
  const [canvases, setCanvases] = useState<CanvasSummary[]>([])
  const [record, setRecord] = useState<CanvasRecord | null>(null)
  /** Counts the records put on screen; each gets a new page, also when it differs only in state or runtime version. */
  const [pageGeneration, setPageGeneration] = useState(0)
  /** Why the last check with the server failed. Shown in place of the canvas, or below the canvas when one is on screen, which stays. */
  const [error, setError] = useState<string | null>(null)
  /** A check with the server is running. Over a slow link it takes tens of seconds, and until it ends the canvas on screen may be an earlier revision. */
  const [checking, setChecking] = useState(false)
  const [pageError, setPageError] = useState<string | null>(null)
  /** Why the source view could not read the source; shown where the source would be. */
  const [sourceError, setSourceError] = useState<string | null>(null)
  const [view, setView] = useState<'preview' | 'source'>('preview')
  const [reloadToken, setReloadToken] = useState(0)
  const [selecting, setSelecting] = useState(false)
  const [selection, setSelection] = useState<SelectedElement[] | null>(null)
  const selectionLive = useRef(selection)
  selectionLive.current = selection
  // Collapsing a thread unmounts its input. Keep drafts local to this Canvas without rerendering history on every keystroke.
  const drafts = useMemo(() => createStore<CanvasCommentDrafts>(() => ({})),
    [profileId, profileGeneration, session.id, session.backend, session.codex_provider ?? 'default', name])
  useLayoutEffect(() => { setSelection(null); setSelecting(false) }, [drafts])
  const [threads, setThreads] = useState<CanvasCommentThread[]>([])
  const [commentsOpen, setCommentsOpen] = useState(false)
  const [activeThread, setActiveThread] = useState<string | null>(null)
  const [located, setLocated] = useState<ReadonlySet<string> | null>(null)
  const [commentError, setCommentError] = useState<string | null>(null)
  /** Unsaved source edits and the revision they started from; null while the editor shows the saved source. */
  const [sourceDraft, setSourceDraft] = useState<{ text: string; baseRevision: number } | null>(null)
  /** What the source view shows. A draft keeps the editor through a new record whose source is still being read. */
  const sourceText = sourceDraft?.text ?? record?.source
  const [saving, setSaving] = useState(false)
  const [saveError, setSaveError] = useState<string | null>(null)
  const [findOpen, setFindOpen] = useState(false)
  const [findQuery, setFindQuery] = useState('')
  const [findResult, setFindResult] = useState<{ total: number; active: number }>({ total: 0, active: 0 })
  const findInputRef = useRef<HTMLInputElement>(null)
  // Read inside the page's `ready` handler (which resubscribes rarely) so a reload re-runs the open query.
  const findLive = useRef({ open: false, query: '' })
  const [tocVisible, setTocVisible] = useState(() => window.localStorage.getItem(CANVAS_TOC_KEY) !== 'hidden')
  const [tocAvailable, setTocAvailable] = useState(false)
  // Also read inside the `ready` handler, so a reloaded page gets the current choice.
  const tocLive = useRef(tocVisible)
  tocLive.current = tocVisible
  const iframeRef = useRef<HTMLIFrameElement>(null)
  /** Full persistent state of the canvas on screen; the page reports one key at a time and the server replaces the file wholesale. */
  const stateRef = useRef<Record<string, unknown>>({})
  /** Snapshot awaiting its debounced PUT. It carries its own name so switching canvases cannot redirect it. */
  const pendingSave = useRef<{ name: string; state: Record<string, unknown> } | null>(null)
  const saveTimer = useRef<number | null>(null)

  // Keyed on the object, not the name: re-clicking the same link after picking another canvas in the <select> must switch back.
  useEffect(() => { setName(target.name) }, [target])

  const flushSave = useCallback(async () => {
    if (saveTimer.current) window.clearTimeout(saveTimer.current)
    saveTimer.current = null
    const pending = pendingSave.current
    pendingSave.current = null
    if (!pending) return
    try {
      await window.agentsDock.canvas.putState(session.id, pending.name, pending.state)
    } catch (caught) {
      // pageError renders beside the iframe; `error` would replace it and destroy the live canvas.
      setPageError(caught instanceof Error ? caught.message : String(caught))
    }
  }, [session.id])

  const recordLive = useRef<CanvasRecord | null>(null)
  recordLive.current = record
  // A record replaces the one on screen only when its page would differ: another bundle (revision, runtime
  // version, compile result), or a state that is neither the one the page started from nor the one it holds now,
  // i.e. one another device saved. A check that finds the same canvas reloads nothing and keeps choices made while
  // it ran.
  const show = useCallback((next: CanvasRecord) => {
    const shown = recordLive.current
    const sameBundle = shown?.name === next.name && shown.revision === next.revision && shown.runtime_version === next.runtime_version
      && shown.diagnostics === next.diagnostics && shown.javascript === next.javascript
    const knownState = sameCanvasState(next.state, shown?.state) || sameCanvasState(next.state, stateRef.current)
    if (sameBundle && knownState) return
    recordLive.current = next
    setRecord(next)
    setPageGeneration(generation => generation + 1)
    stateRef.current = next.state ?? {}
  }, [])

  // Only the latest load may change the pane: an earlier one, for a canvas the user has left, can finish later.
  const loadGeneration = useRef(0)
  const load = useCallback(async () => {
    const generation = ++loadGeneration.current
    const live = () => generation === loadGeneration.current
    setError(null)
    setChecking(true)
    let listing: Promise<{ canvases: CanvasSummary[] }> | undefined
    try {
      // A reload must read back the last edit, not the state the server held before the pending PUT.
      await flushSave()
      // Not yet on screen: the cached copy shows at once, while the server is asked whether it is current.
      if (recordLive.current?.name !== name) {
        const cached = await window.agentsDock.canvas.cached(session.id, name)
        if (cached && live()) show(cached)
      }
      listing = window.agentsDock.canvas.list(session.id)
      const [list, current] = await Promise.all([listing, window.agentsDock.canvas.get(session.id, name)])
      if (!live()) return
      setCanvases(list.canvases)
      show(current)
    } catch (caught) {
      // A canvas the server no longer lists was deleted; a list that did not arrive leaves that unknown.
      const deleted = await listing?.then(list => !list.canvases.some(canvas => canvas.name === name), () => false)
      if (!live()) return
      // Otherwise the canvas on screen stays: a failed check does not show it is outdated, and the user may be reading it.
      if (deleted || recordLive.current?.name !== name) setRecord(null)
      setError(errorText(caught))
    } finally {
      if (live()) setChecking(false)
    }
  }, [flushSave, name, session.id, show])

  useEffect(() => { void load() }, [load, reloadToken])

  // The record comes without its source, which the page does not need: the source view reads it, for a record the
  // last check confirmed. It waits for a running check, which may bring another record; the end of a check, such as
  // the one Reload starts, also repeats a read that failed.
  useEffect(() => {
    if (view !== 'source' || checking || error || record?.name !== name || record.source !== undefined) return
    let wanted = true
    setSourceError(null)
    void window.agentsDock.canvas.source(session.id, name).then(loaded => {
      // A source save can have put its record on screen since this read started.
      if (!wanted || recordLive.current !== record) return
      // Another revision is an edit made since the record arrived: the check brings that record, and this runs again for it.
      if (loaded.revision === record.revision) setRecord({ ...record, source: loaded.source })
      else void load()
    }, caught => { if (wanted) setSourceError(errorText(caught)) })
    return () => { wanted = false }
  }, [checking, error, load, name, record, session.id, view])

  const commentScope = useRef({ writes: 0 })
  const checkRevision = useEffectEvent(async () => {
    const scope = commentScope.current
    const current = await window.agentsDock.canvas.list(session.id)
      .then(list => list.canvases.find(canvas => canvas.name === name) ?? null)
      .catch(() => undefined)
    if (scope !== commentScope.current) return
    if (current === null) onClose()
    // A failed check is retried even when the revision matches. Don't reload the page from a stale cache.
    else if (current === undefined || current.revision !== recordLive.current?.revision || error) void load()
  })
  useEffect(() => {
    const scope = commentScope.current
    setThreads([])
    setActiveThread(null)
    setLocated(null)
    setCommentError(null)
    let finishedEdits = new Set<string>()
    let initial = true
    let reading = false
    let pending = false
    let timer: number | undefined
    // Coalesce bursts of steps and keep one read in flight. A notice during that read needs one more snapshot.
    const refresh = async () => {
      if (!commentsAvailable) return
      if (reading) { pending = true; return }
      reading = true
      const writes = scope.writes
      try {
        const { threads } = await window.agentsDock.canvas.comments(session.id, name)
        if (scope !== commentScope.current) return
        if (writes !== scope.writes) { pending = true; return }
        setThreads(threads)
        const ended = threads.flatMap(thread => thread.messages.filter(message => message.mode === 'edit'
          && message.reply && !['running', 'queued'].includes(message.reply.status)).map(message => message.id))
        if (!initial && ended.some(id => !finishedEdits.has(id))) void checkRevision()
        finishedEdits = new Set(ended)
      } catch (caught) {
        if (scope === commentScope.current) setCommentError(errorText(caught))
      } finally {
        initial = false
        reading = false
        if (pending && scope === commentScope.current) { pending = false; void refresh() }
      }
    }
    const changed = (event: Event) => {
      const detail = (event as CustomEvent<{ sessionId?: string; commentsOnly?: boolean }>).detail
      if (detail?.sessionId !== session.id) return
      // A quick edit can already be in the first response if a notification overtakes it.
      initial = false
      if (!detail.commentsOnly) {
        void checkRevision()
        void refresh()
      } else {
        timer ??= window.setTimeout(() => { timer = undefined; void refresh() }, 100)
      }
    }
    void refresh()
    window.addEventListener('agentsdock:canvases-changed', changed)
    return () => {
      commentScope.current = { writes: 0 }
      window.clearTimeout(timer)
      window.removeEventListener('agentsdock:canvases-changed', changed)
    }
  }, [commentsAvailable, name, profileGeneration, profileId, session.id])

  // Pins for the open threads, numbered like the list; resent whenever the page (re)loads.
  const pins = useMemo(() => threads.flatMap((thread, index) => thread.status === 'open' ? [{
    id: thread.id, number: index + 1, canvasId: thread.anchor.canvas_id, tag: thread.anchor.tag, text: thread.anchor.text, label: canvasAnchorLabel(thread.anchor)
  }] : []), [threads])
  const pinsLive = useRef({ pins, active: activeThread })

  // Flush when the pane switches canvases and when it unmounts, so the last reported change is not dropped.
  useEffect(() => () => { void flushSave() }, [flushSave, name])

  const postToPage = useCallback((call: string, args: unknown[] = []) => {
    iframeRef.current?.contentWindow?.postMessage({ source: CANVAS_HOST_MESSAGE_SOURCE, call, args }, '*')
  }, [])

  const runFind = useCallback((query: string, options: { forward?: boolean; findNext?: boolean } = {}) => {
    postToPage('find', [query, { forward: options.forward ?? true, matchCase: false, findNext: options.findNext ?? false }])
  }, [postToPage])
  useEffect(() => { findLive.current = { open: findOpen, query: findQuery } }, [findOpen, findQuery])
  const openFind = useCallback(() => {
    setFindOpen(true)
    window.requestAnimationFrame(() => findInputRef.current?.select())
  }, [])
  const closeFind = useCallback(() => {
    setFindOpen(false)
    setFindResult({ total: 0, active: 0 })
    postToPage('clear-find')
  }, [postToPage])

  const handleAction = useCallback((action: CanvasAction) => {
    if (action.type === 'askAgent' && record) {
      appendDraft(session.id, `Canvas ${record.path}: ${action.prompt}`)
    } else if (action.type === 'openFile') {
      requestOpenCodeReference(session.id, { path: action.path, line: action.line })
    }
    // openAgent targets another chat; this pane belongs to one chat, so it is ignored.
  }, [record, session.id])

  useEffect(() => {
    const onMessage = (event: MessageEvent) => {
      if (!iframeRef.current || event.source !== iframeRef.current.contentWindow) return
      const data = event.data as { source?: string; message?: PageMessage } | null
      if (data?.source !== CANVAS_PAGE_MESSAGE_SOURCE || !data.message) return
      const message = data.message
      const asFind = message as unknown as FindResult
      if (asFind.type === 'find-result') {
        setFindResult({ total: asFind.total, active: asFind.active })
        return
      }
      switch (message.kind) {
        case 'ready':
          setPageError(null)
          // A fresh document lost any highlights: re-run the query the find bar still shows.
          if (findLive.current.open && findLive.current.query) runFind(findLive.current.query)
          postToPage('set-comments', [pinsLive.current.pins, pinsLive.current.active])
          postToPage('set-toc', [tocLive.current])
          break
        case 'toc':
          setTocAvailable(message.available)
          break
        case 'comment-open':
          setCommentsOpen(true)
          setActiveThread(message.id)
          break
        case 'comment-anchors':
          setLocated(new Set(message.located))
          break
        case 'state': {
          stateRef.current = { ...stateRef.current, [message.key]: message.value }
          pendingSave.current = { name, state: stateRef.current }
          if (saveTimer.current) window.clearTimeout(saveTimer.current)
          saveTimer.current = window.setTimeout(() => { void flushSave() }, STATE_SAVE_DELAY_MS)
          break
        }
        case 'action':
          handleAction(message.action)
          break
        case 'error':
          setPageError(message.error)
          break
        case 'selection':
          setSelection(message.elements.length ? message.elements : null)
          if (message.complete) setSelecting(false)
          break
        case 'link':
          if (/^https?:\/\//i.test(message.url)) void window.agentsDock.native.openExternal(message.url)
          break
        case 'workspace-link': {
          const reference = parseWorkspaceCodeReference(decodeLinkTarget(message.href))
          if (reference) requestOpenCodeReference(session.id, reference)
          break
        }
      }
    }
    window.addEventListener('message', onMessage)
    return () => window.removeEventListener('message', onMessage)
  }, [flushSave, handleAction, name, postToPage, runFind, session.id])

  useEffect(() => {
    const previous = pinsLive.current
    // An existing thread's anchor is immutable. Tool updates must not make the page locate every pin again.
    if (previous.active === activeThread && pins.length === previous.pins.length
      && pins.every((pin, i) => pin.id === previous.pins[i].id && pin.number === previous.pins[i].number)) return
    pinsLive.current = { pins, active: activeThread }
    postToPage('set-comments', [pins, activeThread])
  }, [activeThread, pins, postToPage])

  // Follow the app's light/dark and color theme switches inside the frame.
  useEffect(() => {
    const observer = new MutationObserver(() => postToPage('updateTheme', [hostTheme()]))
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ['data-theme', 'data-skin', 'data-color-theme'] })
    return () => observer.disconnect()
  }, [postToPage])

  const src = useMemo(() => {
    // No page until the chosen canvas's record is on screen: a page requested earlier finds no cached record and
    // downloads it a second time, in parallel with load().
    if (!profileId || !record || record.name !== name || record.diagnostics || !record.javascript) return null
    return canvasPageURL({ profileId, profileGeneration, sessionId: session.id, name, theme: hostTheme(), reloadKey: `${pageGeneration}-${reloadToken}` })
  }, [name, pageGeneration, profileGeneration, profileId, record, reloadToken, session.id])
  // Availability belongs to the page on screen, a new one per src and per return to the preview;
  // a page that never reports (an error page) leaves the toggle off.
  useEffect(() => { setTocAvailable(false) }, [src, view])

  const toggleSelecting = () => {
    const next = !selecting
    setSelecting(next)
    if (!next) setSelection(null)
    postToPage('setSelecting', [next])
  }

  const toggleToc = () => {
    const next = !tocVisible
    setTocVisible(next)
    saveLocalStorage(CANVAS_TOC_KEY, next ? 'shown' : 'hidden')
    postToPage('set-toc', [next])
  }

  const clearComposer = () => {
    setSelection(null)
    postToPage('clearSelection')
  }

  const isCurrent = () => {
    const state = useAppStore.getState()
    return !state.switchingProfileId && state.activeProfileId === profileId && state.profileGeneration === profileGeneration
      && state.selectedSessionId === session.id
  }
  const composer = { session, revision: record?.revision ?? 0, drafts, isCurrent }

  // An acknowledgement invalidates older reads, but belongs only to the original profile, chat and Canvas.
  const writeComment = async <T,>(request: Promise<T>, apply: (result: T) => void): Promise<boolean> => {
    const scope = commentScope.current
    setCommentError(null)
    try {
      const result = await request
      if (scope !== commentScope.current || !isCurrent()) return false
      scope.writes++
      apply(result)
      return true
    } catch (caught) {
      if (scope === commentScope.current && isCurrent()) throw caught
      return false
    }
  }

  const element = selection?.[0]
  const anchor = element && {
    canvas_id: element.id, tag: element.tag, text: element.text.slice(0, 400), html: element.html.slice(0, 2000)
  }
  const draftId = JSON.stringify(anchor)
  /** Ask answers in the thread and leaves the canvas alone; Edit asks the agent to change it. */
  const submitComment = async (input: CanvasCommentInput) => {
    if (!record || !selection || !anchor) return false
    if (!commentsAvailable) {
      const { mode, body } = input
      const elements = selection.map(element => ({ id: element.id, tag: element.tag, text: element.text.slice(0, 400) }))
      appendDraft(session.id, [
        `Canvas ${record.path} (revision ${record.revision}) ${mode === 'ask' ? 'question about' : 'requested change to'} the selected elements:`,
        JSON.stringify(elements, null, 2),
        mode === 'ask' ? `Question (answer it without modifying the canvas): ${body}` : `Requested change: ${body}`
      ].join('\n'))
      clearComposer()
      return true
    }
    return writeComment(window.agentsDock.canvas.comment(session.id, name, anchor, input), ({ thread }) => {
      // The socket notification can arrive before the POST acknowledges this same message.
      setThreads(current => current.some(item => item.id === thread.id) ? current : [...current, thread])
      if (selectionLive.current !== selection) return
      setActiveThread(thread.id)
      setCommentsOpen(true)
      clearComposer()
    })
  }

  const replyToThread = (thread: CanvasCommentThread, input: CanvasCommentInput) =>
    writeComment(window.agentsDock.canvas.reply(session.id, name, thread.id, input), ({ thread: updated }) => {
      const last = updated.messages.at(-1)
      setThreads(current => current.map(item => item.id === thread.id && !item.messages.some(m => m.id === last?.id) ? updated : item))
    })
  const reportThreadError = (caught: unknown) => setCommentError(errorText(caught))
  const setThreadStatus = (thread: CanvasCommentThread, status: CanvasCommentThread['status']) => {
    void writeComment(window.agentsDock.canvas.setCommentStatus(session.id, name, thread.id, status), () => {
      setThreads(current => current.map(item => item.id === thread.id ? { ...item, status } : item))
    }).catch(reportThreadError)
  }
  const deleteThread = (thread: CanvasCommentThread) => {
    if (!window.confirm(t('canvas.deleteCommentConfirm'))) return
    void writeComment(window.agentsDock.canvas.deleteComment(session.id, name, thread.id), () => {
      setThreads(current => current.filter(item => item.id !== thread.id))
    }).catch(reportThreadError)
  }
  const activateThread = (id: string) => {
    setActiveThread(id)
    setView('preview')
    postToPage('focus-comment', [id])
  }

  const discardUnsavedSource = () => !sourceDraft || window.confirm(t('canvas.discardSourceConfirm'))
  const saveSource = async (overwrite = false): Promise<void> => {
    if (!sourceDraft || saving) return
    setSaving(true)
    setSaveError(null)
    try {
      // Overwriting means saving over whatever revision is current now, after the user confirmed.
      const base = overwrite ? (await window.agentsDock.canvas.get(session.id, name)).revision : sourceDraft.baseRevision
      show(await window.agentsDock.canvas.putSource(session.id, name, sourceDraft.text, base))
      // The saved record is the server's current one, whatever an earlier check could not find out.
      setError(null)
      setSourceDraft(null)
    } catch (caught) {
      const message = errorText(caught)
      if (!overwrite && REVISION_CONFLICT.test(message) && window.confirm(t('canvas.overwriteConfirm'))) {
        setSaving(false)
        return saveSource(true)
      }
      setSaveError(message)
    } finally {
      setSaving(false)
    }
  }
  const fixWithAgent = () => {
    if (!record?.diagnostics) return
    void useAppStore.getState().sendPromptForSession(session.id, [
      `The canvas ${record.path} fails to compile:`,
      '',
      record.diagnostics,
      '',
      'Fix the canvas source so it compiles, then run the canvas check.'
    ].join('\n'), false, { consumeComposer: false })
  }

  // The chosen width lives on the conversation pane because the chat column beside the Canvas reads it too;
  // CanvasPane.css clamps it so neither side collapses on a smaller window.
  const paneRef = useRef<HTMLElement>(null)
  const resizeDrag = useRef<{ pointerId: number; startX: number; startWidth: number } | null>(null)
  useLayoutEffect(() => {
    const host = paneRef.current?.parentElement
    if (!host) return
    const saved = Number(window.localStorage.getItem(CANVAS_WIDTH_KEY))
    if (saved > 0) host.style.setProperty('--canvas-pane-user-width', `${saved}px`)
    return () => {
      host.style.removeProperty('--canvas-pane-user-width')
      document.body.classList.remove('canvas-resizing')
    }
  }, [])

  const setUserWidth = (width: number | null) => {
    const hostStyle = paneRef.current?.parentElement?.style
    if (width === null) hostStyle?.removeProperty('--canvas-pane-user-width')
    else hostStyle?.setProperty('--canvas-pane-user-width', `${Math.round(width)}px`)
  }
  // Keep the clamped width that rendered, so a drag past the limit does not reopen wider on a larger window.
  const commitWidth = () => {
    const width = Math.round(paneRef.current?.getBoundingClientRect().width ?? 0)
    if (!width) return
    setUserWidth(width)
    saveLocalStorage(CANVAS_WIDTH_KEY, String(width))
  }
  const beginResize = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (!paneRef.current) return
    event.preventDefault()
    event.currentTarget.setPointerCapture(event.pointerId)
    resizeDrag.current = { pointerId: event.pointerId, startX: event.clientX, startWidth: paneRef.current.getBoundingClientRect().width }
    document.body.classList.add('canvas-resizing')
    notifyTimelineViewportLayout('begin')
  }
  const moveResize = (event: ReactPointerEvent<HTMLDivElement>) => {
    const drag = resizeDrag.current
    if (!drag || drag.pointerId !== event.pointerId) return
    setUserWidth(drag.startWidth + drag.startX - event.clientX)
    notifyTimelineViewportLayout('update')
  }
  const finishResize = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (resizeDrag.current?.pointerId !== event.pointerId) return
    resizeDrag.current = null
    document.body.classList.remove('canvas-resizing')
    commitWidth()
    window.requestAnimationFrame(() => notifyTimelineViewportLayout('end'))
  }
  const resizeWithKeyboard = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    const step = event.shiftKey ? 40 : 16
    const delta = event.key === 'ArrowLeft' ? step : event.key === 'ArrowRight' ? -step : 0
    if (!delta || !paneRef.current) return
    event.preventDefault()
    notifyTimelineViewportLayout('begin')
    setUserWidth(paneRef.current.getBoundingClientRect().width + delta)
    commitWidth()
    window.requestAnimationFrame(() => notifyTimelineViewportLayout('end'))
  }
  const resetWidth = () => {
    notifyTimelineViewportLayout('begin')
    setUserWidth(null)
    window.localStorage.removeItem(CANVAS_WIDTH_KEY)
    window.requestAnimationFrame(() => notifyTimelineViewportLayout('end'))
  }

  const paneKeyDown = (event: ReactKeyboardEvent<HTMLElement>) => {
    if ((event.metaKey || event.ctrlKey) && !event.altKey && event.key.toLowerCase() === 'f' && view === 'preview' && src) {
      event.preventDefault()
      openFind()
    } else if ((event.metaKey || event.ctrlKey) && !event.altKey && event.key.toLowerCase() === 's' && view === 'source' && sourceDraft) {
      event.preventDefault()
      void saveSource()
    }
  }
  const canvasProgress = usePreviewDownloadProgress(`canvas:${session.id}:${name}`)
  const sourceProgress = usePreviewDownloadProgress(view === 'source' && sourceText === undefined ? `canvas-source:${session.id}:${name}` : null)

  return <aside ref={paneRef} className="canvas-pane" role="region" aria-label={t('canvas.title')} onKeyDown={paneKeyDown}>
    <div
      className="canvas-pane-resize-handle"
      role="separator"
      aria-label={t('canvas.resize')}
      aria-orientation="vertical"
      tabIndex={0}
      title={t('canvas.resizeHint')}
      onPointerDown={beginResize}
      onPointerMove={moveResize}
      onPointerUp={finishResize}
      onPointerCancel={finishResize}
      onDoubleClick={resetWidth}
      onKeyDown={resizeWithKeyboard}
    />
    <header className="canvas-pane-header">
      <strong title={record?.path ?? name}>{t('canvas.title')} · {name}</strong>
      {canvases.length > 1 && <select value={name} aria-label={t('canvas.title')} onChange={event => {
        if (!discardUnsavedSource()) return
        setSourceDraft(null)
        setName(event.target.value); setSelection(null); setSelecting(false)
      }}>
        {canvases.map(item => <option key={item.name} value={item.name}>{item.name}</option>)}
      </select>}
      <div className="segmented canvas-pane-view-toggle" role="group" aria-label={t('canvas.view')}>
        <button type="button" className={view === 'preview' ? 'active' : ''} aria-pressed={view === 'preview'} onClick={() => setView('preview')}><Eye size={13} aria-hidden="true" />{t('canvas.preview')}</button>
        <button type="button" className={view === 'source' ? 'active' : ''} aria-pressed={view === 'source'} onClick={() => setView('source')}><FileCode2 size={13} aria-hidden="true" />{t('canvas.source')}</button>
      </div>
      <button type="button" aria-pressed={findOpen} disabled={!src || view !== 'preview'} title={t('canvas.find')} aria-label={t('canvas.find')} onClick={() => (findOpen ? closeFind() : openFind())}><Search size={14} /></button>
      <button type="button" aria-pressed={tocVisible} disabled={!src || view !== 'preview' || !tocAvailable} title={t('canvas.toc')} aria-label={t('canvas.toc')} onClick={toggleToc}><TableOfContents size={14} /></button>
      <span className="canvas-pane-header-spacer" aria-hidden="true" />
      <button type="button" aria-pressed={selecting} disabled={!src || view !== 'preview'} title={t(commentsAvailable ? 'canvas.commentOnElement' : 'canvas.selectElement')} onClick={toggleSelecting}><Crosshair size={14} /></button>
      {commentsAvailable && <button type="button" aria-pressed={commentsOpen} title={t('canvas.comments')} aria-label={t('canvas.comments')} onClick={() => setCommentsOpen(value => !value)}>
        <MessageSquare size={14} />{pins.length > 0 && <span className="canvas-pane-comment-count">{pins.length}</span>}
      </button>}
      <button type="button" title={t('canvas.reload')} onClick={() => { setPageError(null); setReloadToken(token => token + 1) }}><RefreshCw size={14} className={checking ? 'spin' : undefined} /></button>
      <button type="button" disabled={!src} title={t('canvas.exportHtml')} aria-label={t('canvas.exportHtml')} onClick={() => {
        void window.agentsDock.canvas.exportHtml(session.id, name, hostTheme()).catch(error => useAppStore.getState().setError(errorText(error)))
      }}><FileDown size={14} /></button>
      <button type="button" title={t('canvas.close')} aria-label={t('canvas.close')} onClick={() => { if (discardUnsavedSource()) onClose() }}><X size={14} /></button>
    </header>
    <div className="canvas-pane-body">
      {findOpen && view === 'preview' && <div className="canvas-pane-find" role="search">
        <Search size={13} aria-hidden="true" />
        <input
          ref={findInputRef}
          type="text"
          aria-label={t('canvas.find')}
          placeholder={t('canvas.findPlaceholder')}
          value={findQuery}
          onChange={event => { setFindQuery(event.target.value); runFind(event.target.value) }}
          onKeyDown={event => {
            if (isImeComposingKeyEvent(event)) return
            if (event.key === 'Enter') { event.preventDefault(); runFind(findQuery, { findNext: true, forward: !event.shiftKey }) }
            else if (event.key === 'Escape') { event.preventDefault(); closeFind() }
          }}
        />
        <span className="canvas-pane-find-count">{findQuery ? t('canvas.findCount', { active: findResult.active, total: findResult.total }) : ''}</span>
        <button type="button" title={t('canvas.findPrev')} aria-label={t('canvas.findPrev')} disabled={findResult.total === 0} onClick={() => runFind(findQuery, { findNext: true, forward: false })}><ChevronUp size={14} /></button>
        <button type="button" title={t('canvas.findNext')} aria-label={t('canvas.findNext')} disabled={findResult.total === 0} onClick={() => runFind(findQuery, { findNext: true, forward: true })}><ChevronDown size={14} /></button>
        <button type="button" title={t('canvas.close')} aria-label={t('canvas.close')} onClick={closeFind}><X size={14} /></button>
      </div>}
      {error && !record
        ? <div className="canvas-pane-notice error">{error}</div>
        : !record
          ? <div className="canvas-pane-notice"><DownloadProgressBar label={t('canvas.loading')} progress={canvasProgress} /></div>
          : view === 'source'
            ? sourceText === undefined
              ? sourceError
                ? <div className="canvas-pane-notice error">{sourceError}</div>
                : <div className="canvas-pane-notice"><DownloadProgressBar label={t('canvas.loadingSource')} progress={sourceProgress} /></div>
              : sourceEditable
              ? <div className="canvas-pane-editor">
                <div className="canvas-pane-editor-bar">
                  <span title={record.path}>{sourceDraft ? t('canvas.sourceUnsaved') : t('canvas.sourceSaved')}</span>
                  {sourceDraft && sourceDraft.baseRevision !== record.revision && <span className="canvas-pane-editor-stale">{t('canvas.sourceChangedMeanwhile')}</span>}
                  <button type="button" className="quiet-button" disabled={!sourceDraft || saving} onClick={() => { setSourceDraft(null); setSaveError(null) }}>{t('canvas.discard')}</button>
                  <button type="button" className="primary-button" disabled={!sourceDraft || saving} onClick={() => void saveSource()}>{saving ? t('canvas.saving') : t('canvas.save')}</button>
                </div>
                {saveError && <div className="canvas-pane-notice error">{saveError}</div>}
                <CodeMirrorEditor
                  path={record.path}
                  value={sourceText}
                  readOnly={saving}
                  ariaLabel={t('canvas.sourceEditor')}
                  onChange={value => setSourceDraft(current => value === record.source ? null : { text: value, baseRevision: current?.baseRevision ?? record.revision })}
                />
              </div>
              : <pre className="canvas-pane-source">{sourceText}</pre>
            : record.diagnostics || !record.javascript
              ? <div className="canvas-pane-notice error">
                <strong>{t('canvas.compileFailed')}</strong><pre>{record.diagnostics ?? ''}</pre>
                {record.diagnostics && <button type="button" className="quiet-button canvas-pane-fix" onClick={fixWithAgent}>{t('canvas.fixWithAgent')}</button>}
              </div>
              : <>
                {canvasProgress && <div className="download-progress-banner"><DownloadProgressBar label={t('canvas.loading')} progress={canvasProgress} compact /></div>}
                {selecting && <div className="canvas-pane-selecting">{t('canvas.selecting')}</div>}
                <iframe ref={iframeRef} key={src ?? 'none'} src={src ?? undefined} sandbox="allow-scripts" title={`${t('canvas.title')} ${name}`} />
              </>}
      {pageError && view === 'preview' && <div className="canvas-pane-notice error"><strong>{t('canvas.pageError')}</strong><pre>{pageError}</pre></div>}
    </div>
    {error && record && <div className="canvas-pane-notice error" role="alert"><strong>{t('canvas.checkFailed')}</strong><pre>{error}</pre></div>}
    {commentsAvailable && commentsOpen && <CanvasCommentThreads
      sessionId={session.id}
      threads={threads}
      activeId={activeThread}
      located={located}
      onActivate={activateThread}
      onDeactivate={() => setActiveThread(null)}
      renderReply={thread => <CanvasCommentComposer {...composer} draftId={`reply:${thread.id}`} placeholder={t('canvas.replyPlaceholder')}
        onSubmit={input => replyToThread(thread, input)} />}
      onStatus={setThreadStatus}
      onDelete={deleteThread}
    />}
    {commentError && <div className="canvas-pane-notice error" role="alert">{commentError}</div>}
    {selection && anchor && view === 'preview' && <footer className="canvas-pane-feedback">
      <CanvasCommentComposer {...composer} key={draftId} draftId={draftId} placeholder={t('canvas.commentPlaceholder')} onSubmit={submitComment} />
      <small>{commentsAvailable ? canvasAnchorLabel(anchor) : selection.map(element => element.id ?? element.tag).join(', ')}</small>
    </footer>}
  </aside>
}
