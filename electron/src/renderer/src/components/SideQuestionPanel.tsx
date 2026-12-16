import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState, useSyncExternalStore } from 'react'
import { ArrowDown, ArrowUp, Check, Copy, File as FileIcon, FilePen, Globe, Info, LoaderCircle, MessageSquare, MessageSquareShare, Paperclip, Pencil, RotateCcw, Square, SquareCheck, Terminal, Wrench, X } from 'lucide-react'
import { effectiveFileContentType } from '@shared/file-content-type'
import { isImeComposingKeyEvent } from '../lib/ime'
import { t } from '@shared/i18n'
import {
  buildSideChatMainAttachment,
  sideChatAttachmentsAvailable,
  sideChatMessageKey,
  sideChatRewindAvailable,
  sideChatSelectableMessageKeys,
  sideChatSyncAvailable,
  sideQuestionLimit,
  sideQuestionsAvailable,
  type SideChatMessageKey,
  type SideChatStep,
  type SideQuestionScope
} from '@shared/side-questions'
import type { AgentFile, NativeFileRef, Session, WorkspaceProfileScope } from '@shared/types'
import { formatBytes } from '../lib/format'
import { useLocale } from '../lib/i18n'
import { clipboardFiles, nativeFileRefsFromFiles, nativeFileRefsFromPaste, shouldFallbackToNativeClipboardFiles } from '../lib/native-files'
import { SideChatController, type SideChatExchange } from '../lib/side-chat'
import { useAppStore } from '../store/app-store'
import { MarkdownContent } from './MarkdownContent'
import { MediaGrid, MediaPreviewDialog } from './MediaGrid'
import './SideQuestionPanel.css'

function SideChatCopyButton({ text, label = t('sideChat.copy') }: { text: string; label?: string }) {
  const [copied, setCopied] = useState(false)
  const timer = useRef<number | null>(null)
  useEffect(() => () => { if (timer.current !== null) window.clearTimeout(timer.current) }, [])
  const copy = async () => {
    try {
      if (window.agentsDock?.native?.writeClipboard) {
        await window.agentsDock.native.writeClipboard(text)
      } else {
        await navigator.clipboard.writeText(text)
      }
      setCopied(true)
      if (timer.current !== null) window.clearTimeout(timer.current)
      timer.current = window.setTimeout(() => setCopied(false), 1200)
    } catch {
      setCopied(false)
    }
  }
  return <button type="button" className="side-chat-action" aria-label={copied ? t('sideChat.copied') : label}
    title={copied ? t('sideChat.copied') : label} onClick={() => { void copy() }}>
    {copied ? <Check size={12} /> : <Copy size={12} />}
  </button>
}

function SideChatAttachmentShelf({ sessionId, scope, files, pending, onRemove }: {
  sessionId: string
  scope: SideQuestionScope
  files: AgentFile[]
  pending: NativeFileRef[]
  onRemove: (fileId: string) => void
}) {
  useLocale()
  const [preview, setPreview] = useState<AgentFile | null>(null)
  return <div className="side-chat-attachments">
    {files.map(file => <div className="side-chat-attachment-chip" key={file.id}>
      {effectiveFileContentType(file).startsWith('image/') && window.agentsDock.files?.mediaURL
        ? <button type="button" className="image-zoom-button" aria-label={t('editor.previewOf', { name: file.filename })}
          onClick={() => setPreview(file)}>
          <img src={window.agentsDock.files.mediaURL(scope.profileId, scope.profileGeneration, sessionId, file.id)} alt="" />
        </button>
        : <span className="side-chat-attachment-icon" aria-hidden="true"><FileIcon size={14} /></span>}
      <span className="side-chat-attachment-details">
        <strong>{file.filename}</strong>
        <small>{formatBytes(file.size)}</small>
      </span>
      <button type="button" className="side-chat-attachment-remove"
        aria-label={t('ui.Composer.remove_6f8460e', { filename: String(file.filename) })}
        onClick={() => onRemove(file.id)}><X size={12} /></button>
    </div>)}
    {pending.map(file => <div className="side-chat-attachment-chip pending" role="status"
      aria-label={t('ui.Composer.uploading_222aa45', { filename: String(file.name) })} key={file.path}>
      <span className="side-chat-attachment-icon" aria-hidden="true"><LoaderCircle className="spin" size={13} /></span>
      <span className="side-chat-attachment-details">
        <strong>{file.name}</strong>
        <small>{t('ui.Composer.uploading_5ce44dd')}</small>
      </span>
    </div>)}
    <MediaPreviewDialog sessionId={sessionId} file={preview} files={files} onSelect={setPreview} onClose={() => setPreview(null)} />
  </div>
}

export function SideQuestionPanel({ session, scope, controller, active = true, focusVersion = 0, autoFocus = true, onFocusHandled }: {
  session: Session; scope: SideQuestionScope; controller: SideChatController; active?: boolean; focusVersion?: number; autoFocus?: boolean; onFocusHandled?: () => void
}) {
  useLocale()
  const subscribe = useCallback((listener: () => void) => controller.subscribe(scope, session.id, listener), [controller, scope.profileId, scope.profileGeneration, scope.serverIdentity, session.id])
  const getSnapshot = useCallback(() => controller.snapshot(scope, session.id), [controller, scope.profileId, scope.profileGeneration, scope.serverIdentity, session.id])
  const snapshot = useSyncExternalStore(subscribe, getSnapshot)
  const health = useAppStore(state => state.health)
  const connected = useAppStore(state => state.connected)
  const switchingProfileId = useAppStore(state => state.switchingProfileId)
  const textarea = useRef<HTMLTextAreaElement | null>(null)
  const history = useRef<HTMLDivElement | null>(null)
  const stickToBottom = useRef(true)
  const restoringScroll = useRef(false)
  const dragDepth = useRef(0)
  const [showLatest, setShowLatest] = useState(false)
  const [dragging, setDragging] = useState(false)
  const [selecting, setSelecting] = useState(false)
  const [selectedKeys, setSelectedKeys] = useState<Set<SideChatMessageKey>>(() => new Set())
  const [attachingKey, setAttachingKey] = useState<string | null>(null)
  const [attachedKey, setAttachedKey] = useState<string | null>(null)
  const [attachError, setAttachError] = useState<string | null>(null)
  const attachedTimer = useRef<number | null>(null)
  const inputId = useId()
  useEffect(() => () => { if (attachedTimer.current !== null) window.clearTimeout(attachedTimer.current) }, [])
  useEffect(() => {
    setSelecting(false)
    setSelectedKeys(new Set())
    setAttachingKey(null)
    setAttachedKey(null)
    setAttachError(null)
  }, [session.id, scope.profileId, scope.profileGeneration, snapshot.sideChatId])
  const supported = !window.agentsDock.sharedChat && Boolean(window.agentsDock.sideQuestions) && sideQuestionsAvailable(health, session.backend)
  const online = supported && connected && !switchingProfileId && Boolean(scope.profileId)
  const sync = sideChatSyncAvailable(health)
  const rewindSupported = sideChatRewindAvailable(health) && Boolean(window.agentsDock.sideQuestions?.rewind)
  const attachmentsSupported = sideChatAttachmentsAvailable(health) && Boolean(window.agentsDock.files?.upload)
  const ready = online && (!sync || snapshot.revision !== undefined)
  const profileScope: WorkspaceProfileScope | null = scope.profileId
    ? { profileId: scope.profileId, profileGeneration: scope.profileGeneration, serverIdentity: scope.serverIdentity ?? null }
    : null
  useEffect(() => {
    if (!active || !online) return
    return controller.connect(scope, session)
  }, [active, online, sync, controller, scope.profileId, scope.profileGeneration, scope.serverIdentity, session.id])
  const limit = sideQuestionLimit(health)
  const length = Array.from(snapshot.draft.trim()).length
  const hasContent = length > 0 || (attachmentsSupported && snapshot.uploads.length > 0)
  const canSend = ready && hasContent && length <= limit && !snapshot.pending && !snapshot.rewinding && !snapshot.clearing && snapshot.uploading.length === 0
  useEffect(() => {
    if (!active || !ready || (!autoFocus && !focusVersion)) return
    textarea.current?.focus({ preventScroll: true })
    if (!autoFocus) textarea.current?.closest('.side-chat-composer')?.scrollIntoView({ block: 'nearest' })
    onFocusHandled?.()
  }, [active, focusVersion, session.id, scope.profileId, scope.profileGeneration, ready, autoFocus, onFocusHandled])
  useLayoutEffect(() => {
    const element = history.current
    if (!element || !active) return
    const saved = controller.historyScroll(scope, session.id)
    stickToBottom.current = saved?.atBottom ?? true
    restoringScroll.current = true
    const restore = () => { element.scrollTop = stickToBottom.current ? element.scrollHeight : saved?.scrollTop ?? 0 }
    restore()
    setShowLatest(!stickToBottom.current)
    // The popup's available height is measured after its children first mount.
    const frame = requestAnimationFrame(() => {
      restore()
      restoringScroll.current = false
    })
    return () => { cancelAnimationFrame(frame); restoringScroll.current = false }
  }, [active, controller, scope.profileId, scope.profileGeneration, scope.serverIdentity, session.id, snapshot.sideChatId])
  useLayoutEffect(() => {
    const element = history.current
    if (!element || !active) return
    const followLatest = () => {
      if (stickToBottom.current) element.scrollTop = element.scrollHeight
    }
    followLatest()
    const observer = new ResizeObserver(followLatest)
    observer.observe(element)
    for (const exchange of element.children) observer.observe(exchange)
    return () => observer.disconnect()
  }, [active, snapshot.exchanges])
  const jumpToLatest = () => {
    stickToBottom.current = true
    setShowLatest(false)
    if (history.current) history.current.scrollTop = history.current.scrollHeight
    controller.saveHistoryScroll(scope, session.id, snapshot.sideChatId, {
      scrollTop: history.current?.scrollTop ?? 0, atBottom: true
    })
  }
  const send = () => {
    if (!canSend) return
    jumpToLatest()
    void controller.send(scope, session)
  }
  const handleFiles = async (files: FileList | File[], options?: { fromPaste?: boolean }) => {
    if (!ready || !attachmentsSupported) return
    try {
      const refs = options?.fromPaste
        ? await nativeFileRefsFromPaste(files)
        : await nativeFileRefsFromFiles(files)
      if (refs.length) await controller.attachFiles(scope, session.id, refs)
    } catch {
      // File staging errors are non-fatal; keep current draft intact.
    }
  }
  const chooseFiles = async () => {
    if (!ready || !attachmentsSupported || !window.agentsDock.files?.choose) return
    try {
      const refs = await window.agentsDock.files.choose()
      if (refs.length) await controller.attachFiles(scope, session.id, refs)
    } catch {
      // Cancelled file dialog or chooser failure leaves draft untouched.
    }
  }
  const startEdit = (exchange: SideChatExchange) => {
    setSelecting(false)
    setSelectedKeys(new Set())
    controller.beginEditing(scope, session.id, exchange)
    requestAnimationFrame(() => textarea.current?.focus({ preventScroll: true }))
  }
  const canEdit = ready && rewindSupported && !snapshot.pending && !snapshot.rewinding
  const allSelectableKeys = sideChatSelectableMessageKeys(snapshot.exchanges)
  const canAttachToMain = online && !session.archived && allSelectableKeys.length > 0 && Boolean(window.agentsDock.files?.stageTextAttachment)
  const isSelecting = selecting && canAttachToMain
  const activeSelectedKeys = allSelectableKeys.filter(key => selectedKeys.has(key))
  const allSelected = allSelectableKeys.length > 0 && activeSelectedKeys.length === allSelectableKeys.length
  const toggleSelectMode = () => {
    if (!canAttachToMain) return
    setAttachError(null)
    setSelecting(current => {
      if (current) {
        setSelectedKeys(new Set())
        return false
      }
      if (snapshot.editing) controller.cancelEditing(scope, session.id)
      setSelectedKeys(new Set())
      return true
    })
  }
  const toggleMessageSelection = (key: SideChatMessageKey) => {
    setSelectedKeys(current => {
      const next = new Set(current)
      if (next.has(key)) next.delete(key)
      else next.add(key)
      return next
    })
  }
  const toggleSelectAll = () => {
    setSelectedKeys(allSelected ? new Set() : new Set(allSelectableKeys))
  }
  const attachKeysToMain = async (keys: readonly SideChatMessageKey[], feedbackKey: string) => {
    if (!canAttachToMain || attachingKey !== null) return
    const payload = buildSideChatMainAttachment(snapshot.exchanges, keys, { chatTitle: session.title })
    if (!payload) return
    setAttachError(null)
    setAttachingKey(feedbackKey)
    const targetSessionId = session.id
    const targetProfileId = scope.profileId
    const targetProfileGeneration = scope.profileGeneration
    const scopeStillCurrent = () => {
      const state = useAppStore.getState()
      return state.activeProfileId === targetProfileId && state.profileGeneration === targetProfileGeneration
    }
    try {
      let ok = true
      if (payload.markdown) {
        const staged = await window.agentsDock.files.stageTextAttachment(payload.markdown, payload.filename)
        if (!scopeStillCurrent()) return
        ok = await useAppStore.getState().attachPathsForSession(targetSessionId, [staged])
      }
      if (!scopeStillCurrent()) return
      if (ok && payload.files.length > 0) {
        const merged = useAppStore.getState().addExistingUploadsForSession(targetSessionId, payload.files)
        if (!payload.markdown) ok = merged
      }
      if (!scopeStillCurrent()) return
      if (ok) {
        setSelecting(false)
        setSelectedKeys(new Set())
        setAttachedKey(feedbackKey)
        if (attachedTimer.current !== null) window.clearTimeout(attachedTimer.current)
        attachedTimer.current = window.setTimeout(() => setAttachedKey(null), 1600)
      } else {
        setAttachError(t('sideChat.attachToMainFailed'))
      }
    } catch {
      if (scopeStillCurrent()) setAttachError(t('sideChat.attachToMainFailed'))
    } finally {
      if (scopeStillCurrent()) setAttachingKey(current => current === feedbackKey ? null : current)
    }
  }

  useEffect(() => {
    if (!isSelecting) return
    const onWindowKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape' || document.querySelector('.dialog-overlay, .media-dialog, [role="dialog"][aria-modal="true"]')) return
      event.preventDefault()
      event.stopPropagation()
      setSelecting(false)
      setSelectedKeys(new Set())
    }
    window.addEventListener('keydown', onWindowKeyDown, true)
    return () => window.removeEventListener('keydown', onWindowKeyDown, true)
  }, [isSelecting])

  return <section
    className={`side-chat${dragging ? ' dragging' : ''}`}
    aria-label={t('sideChat.title')}
    data-session-id={session.id}
    onDragEnter={event => {
      if (!ready || !attachmentsSupported || !event.dataTransfer?.types?.includes('Files')) return
      event.preventDefault()
      dragDepth.current += 1
      setDragging(true)
    }}
    onDragOver={event => {
      if (!ready || !attachmentsSupported || !event.dataTransfer?.types?.includes('Files')) return
      event.preventDefault()
      event.dataTransfer.dropEffect = 'copy'
    }}
    onDragLeave={() => {
      if (!dragDepth.current) return
      dragDepth.current -= 1
      if (dragDepth.current <= 0) {
        dragDepth.current = 0
        setDragging(false)
      }
    }}
    onDrop={event => {
      if (!ready || !attachmentsSupported || !event.dataTransfer?.files?.length) return
      event.preventDefault()
      dragDepth.current = 0
      setDragging(false)
      void handleFiles(event.dataTransfer.files)
    }}
  >
    <div className="side-chat-toolbar">
      <details className="side-chat-context">
        <summary aria-label={t('sideChat.contextInfo')}><span>{t('sideChat.about', { title: session.title })}</span><Info size={13} /></summary>
        <p>{t('sideQuestion.context')}{snapshot.contextNote && <><br />{snapshot.contextNote}</>}</p>
      </details>
      {canAttachToMain && <div className="side-chat-export-actions">
        <button type="button" className={`side-chat-toolbar-btn${isSelecting ? ' active' : ''}`}
          aria-label={t('sideChat.selectMessages')} title={t('sideChat.selectMessages')}
          aria-pressed={isSelecting} disabled={attachingKey !== null} onClick={toggleSelectMode}>
          <SquareCheck size={12} /><span>{t('sideChat.selectShort')}</span>
        </button>
        <button type="button" className={`side-chat-toolbar-btn${attachedKey === 'all' || attachedKey === 'selected' ? ' attached' : ''}`}
          aria-label={t('sideChat.attachAllToChat')} title={t('sideChat.attachAllToChat')}
          disabled={attachingKey !== null} onClick={() => { void attachKeysToMain(allSelectableKeys, 'all') }}>
          {attachingKey === 'all' ? <LoaderCircle className="spin" size={12} />
            : (attachedKey === 'all' || attachedKey === 'selected') ? <Check size={12} />
            : <MessageSquareShare size={12} />}
          <span>{(attachedKey === 'all' || attachedKey === 'selected') ? t('sideChat.attachedToChatShort') : t('sideChat.attachToChatShort')}</span>
        </button>
      </div>}
    </div>
    <div className="side-chat-history" hidden={!snapshot.exchanges.length} ref={history} role="log" aria-label={t('sideChat.messages')} aria-live="polite"
      onScroll={event => {
        if (restoringScroll.current || !active) return
        const element = event.currentTarget
        stickToBottom.current = element.scrollHeight - element.scrollTop - element.clientHeight < 48
        setShowLatest(!stickToBottom.current)
        controller.saveHistoryScroll(scope, session.id, snapshot.sideChatId, {
          scrollTop: element.scrollTop, atBottom: stickToBottom.current
        })
      }}>
      {snapshot.exchanges.map(exchange => {
        const userKey = sideChatMessageKey(exchange.id, 'user')
        const assistantKey = sideChatMessageKey(exchange.id, 'assistant')
        const userSelectable = Boolean(exchange.question.trim() || exchange.files?.length)
        const assistantSelectable = Boolean(exchange.answer?.trim())
        const userSelected = isSelecting && selectedKeys.has(userKey)
        const assistantSelected = isSelecting && selectedKeys.has(assistantKey)
        return <div className="side-chat-exchange" key={exchange.id}>
        <div className="side-chat-user-row">
          <div
            className={`side-chat-user${snapshot.editing?.requestId === exchange.id ? ' editing' : ''}${isSelecting && userSelectable ? ' selectable' : ''}${userSelected ? ' selected' : ''}`}
            onClick={isSelecting && userSelectable ? event => {
              if ((event.target as HTMLElement).closest('button, a')) return
              toggleMessageSelection(userKey)
            } : undefined}
          >
            <div className="side-chat-message-actions">
              {isSelecting && userSelectable ? <button type="button" role="checkbox" aria-checked={userSelected}
                className={`side-chat-action side-chat-select-check${userSelected ? ' checked' : ''}`}
                aria-label={t('sideChat.toggleMessageSelection')} title={t('sideChat.toggleMessageSelection')}
                onClick={() => toggleMessageSelection(userKey)}>
                {userSelected ? <SquareCheck size={13} /> : <Square size={13} />}
              </button> : <>
                {canAttachToMain && userSelectable && <button type="button" className="side-chat-action"
                  aria-label={attachedKey === userKey ? t('sideChat.attachedToChatShort') : t('sideChat.attachMessageToChat')}
                  title={attachedKey === userKey ? t('sideChat.attachedToChatShort') : t('sideChat.attachMessageToChat')}
                  disabled={attachingKey !== null} onClick={() => { void attachKeysToMain([userKey], userKey) }}>
                  {attachingKey === userKey ? <LoaderCircle className="spin" size={12} />
                    : attachedKey === userKey ? <Check size={12} />
                    : <MessageSquareShare size={12} />}
                </button>}
                {exchange.question && <SideChatCopyButton text={exchange.question} label={t('sideChat.copy')} />}
                {canEdit && <button type="button" className="side-chat-action" aria-label={t('sideChat.editTurn')}
                  title={t('sideChat.editTurn')} onClick={() => startEdit(exchange)}><Pencil size={12} /></button>}
              </>}
            </div>
            {exchange.question && <div className="side-chat-user-text">{exchange.question}</div>}
            {exchange.files && exchange.files.length > 0 && <div className="side-chat-user-files">
              <MediaGrid files={exchange.files} sessionId={session.id} profileScope={profileScope} compact />
            </div>}
          </div>
        </div>
        <SideChatSteps steps={exchange.steps} live={exchange.state === 'pending'} />
        {exchange.answer && <div
          className={`side-chat-assistant${isSelecting && assistantSelectable ? ' selectable' : ''}${assistantSelected ? ' selected' : ''}`}
          onClick={isSelecting && assistantSelectable ? event => {
            if ((event.target as HTMLElement).closest('button, a')) return
            toggleMessageSelection(assistantKey)
          } : undefined}
        >
          <div className="side-chat-assistant-actions">
            {isSelecting && assistantSelectable ? <button type="button" role="checkbox" aria-checked={assistantSelected}
              className={`side-chat-action side-chat-select-check${assistantSelected ? ' checked' : ''}`}
              aria-label={t('sideChat.toggleMessageSelection')} title={t('sideChat.toggleMessageSelection')}
              onClick={() => toggleMessageSelection(assistantKey)}>
              {assistantSelected ? <SquareCheck size={13} /> : <Square size={13} />}
            </button> : <>
              {canAttachToMain && assistantSelectable && <button type="button" className="side-chat-action"
                aria-label={attachedKey === assistantKey ? t('sideChat.attachedToChatShort') : t('sideChat.attachMessageToChat')}
                title={attachedKey === assistantKey ? t('sideChat.attachedToChatShort') : t('sideChat.attachMessageToChat')}
                disabled={attachingKey !== null} onClick={() => { void attachKeysToMain([assistantKey], assistantKey) }}>
                {attachingKey === assistantKey ? <LoaderCircle className="spin" size={12} />
                  : attachedKey === assistantKey ? <Check size={12} />
                  : <MessageSquareShare size={12} />}
              </button>}
              <SideChatCopyButton text={exchange.answer} label={t('sideChat.copy')} />
            </>}
          </div>
          <MarkdownContent text={exchange.answer} sessionId={session.id} fold={false} />
        </div>}
        {exchange.state === 'pending' && <p className="side-chat-status" role="status"><LoaderCircle className="spin" size={13} />{t('sideChat.answering')}</p>}
        {exchange.state === 'cancelled' && <p className="side-chat-status">{t('sideChat.cancelled')}</p>}
        {exchange.state === 'error' && <p className="side-chat-error" role="alert">{sideQuestionError(exchange.error)}</p>}
      </div>})}
    </div>
    <div className="side-chat-bottom">
      {showLatest && <button type="button" className="icon-button side-chat-jump" aria-label={t('timeline.ui.jumpToLatest')}
        title={t('timeline.ui.jumpToLatest')} onClick={jumpToLatest}><ArrowDown size={14} /></button>}
      {dragging && <p className="side-chat-note side-chat-drop-hint" role="status">{t('sideChat.dropToAttach')}</p>}
      {!supported && health && <p className="side-chat-note" role="status">{t('sideQuestion.unsupported')}</p>}
      {(supported || !health) && !online && <p className="side-chat-note" role="status">{t('sideQuestion.connect')}</p>}
      {online && snapshot.loading && <p className="side-chat-note" role="status">{t('sideChat.syncing')}</p>}
      {online && snapshot.error === 'side_chat_sync_failed' && <button type="button" className="quiet-button"
        onClick={() => { void controller.refresh(scope, session.id) }}>{t('timeline.ui.retry')}</button>}
      {snapshot.historyOmitted && <p className="side-chat-note">{t('sideChat.historyOmitted')}</p>}
      {snapshot.error && <p className="side-chat-error" role="alert">{sideQuestionError(snapshot.error)}</p>}
      {attachError && <p className="side-chat-error" role="alert">{attachError}</p>}
      {length > limit && <p className="side-chat-error" role="status">{t('sideQuestion.limit', { count: length, limit })}</p>}
      {isSelecting && <div className="side-chat-selection-bar" role="region" aria-label={t('sideChat.selectMessages')}>
        <div className="side-chat-selection-summary">
          <button type="button" className="quiet-button" disabled={attachingKey !== null} onClick={toggleSelectAll}>
            {allSelected ? t('sideChat.deselectAll') : t('sideChat.selectAll')}
          </button>
          <span>{t('sideChat.selectedCount', { count: activeSelectedKeys.length })}</span>
        </div>
        <div className="side-chat-selection-actions">
          <button type="button" className="quiet-button" disabled={attachingKey !== null} onClick={toggleSelectMode}>
            {t('composer.rewind.cancel')}
          </button>
          <button type="button" className="side-chat-attach-confirm"
            disabled={activeSelectedKeys.length === 0 || attachingKey !== null}
            onClick={() => { void attachKeysToMain(activeSelectedKeys, 'selected') }}>
            {attachingKey === 'selected' ? <LoaderCircle className="spin" size={12} /> : <MessageSquareShare size={12} />}
            <span>{t('sideChat.attachSelected', { count: activeSelectedKeys.length })}</span>
          </button>
        </div>
      </div>}
      {snapshot.editing && <div className="side-chat-editing-banner" role="status">
        <span>{t('sideChat.editingTurn')}</span>
        <div className="side-chat-editing-actions">
          <button type="button" className="quiet-button" disabled={snapshot.rewinding}
            onClick={() => { void controller.rewind(scope, session.id, snapshot.editing!.requestId) }}>
            <RotateCcw size={12} />{t('sideChat.rewindOnly')}
          </button>
          <button type="button" className="quiet-button" disabled={snapshot.rewinding}
            onClick={() => controller.cancelEditing(scope, session.id)}>{t('composer.rewind.cancel')}</button>
        </div>
      </div>}
      {attachmentsSupported && (snapshot.uploads.length > 0 || snapshot.uploading.length > 0) && <SideChatAttachmentShelf
        sessionId={session.id}
        scope={scope}
        files={snapshot.uploads}
        pending={snapshot.uploading}
        onRemove={fileId => controller.removeUpload(scope, session.id, fileId)}
      />}
      {supported && <form className="side-chat-composer" onSubmit={event => { event.preventDefault(); send() }}>
        <label className="visually-hidden" htmlFor={inputId}>{t('sideChat.message')}</label>
        <textarea id={inputId} ref={textarea} value={snapshot.draft} rows={1} disabled={!ready || snapshot.rewinding}
          placeholder={t('sideChat.placeholder')} onChange={event => controller.setDraft(scope, session.id, event.target.value)}
          onPaste={event => {
            if (!attachmentsSupported || !ready) return
            const pasted = clipboardFiles(event.clipboardData)
            if (pasted.length) {
              event.preventDefault()
              void handleFiles(pasted, { fromPaste: true })
              return
            }
            const pastedText = event.clipboardData?.getData('text/plain') ?? ''
            if (shouldFallbackToNativeClipboardFiles(event.clipboardData, pastedText)) {
              event.preventDefault()
              void handleFiles([], { fromPaste: true })
            }
          }}
          onKeyDown={event => {
            if (isImeComposingKeyEvent(event)) return
            if (event.key === 'Escape' && snapshot.editing) {
              event.preventDefault()
              event.nativeEvent.stopPropagation()
              controller.cancelEditing(scope, session.id)
              return
            }
            if (event.key === 'Enter' && !event.shiftKey) {
              event.preventDefault(); send()
            }
          }} />
        <div className="side-chat-composer-actions">
          {attachmentsSupported && <button type="button" className="icon-button side-chat-attach"
            aria-label={t('sideChat.attach')} title={t('sideChat.attach')}
            disabled={!ready || snapshot.rewinding} onClick={() => { void chooseFiles() }}>
            <Paperclip size={15} />
          </button>}
          {snapshot.pending
            ? <button type="button" className="side-chat-send" aria-label={t('sideChat.cancel')} title={t('sideChat.cancel')}
              onClick={() => { void controller.cancel(scope, session.id) }}><Square size={12} fill="currentColor" /></button>
            : <button type="submit" className="side-chat-send" aria-label={t('sideChat.send')} title={t('sideChat.send')}
              disabled={!canSend}><ArrowUp size={16} /></button>}
        </div>
      </form>}
    </div>
  </section>
}

const STEP_ICONS = { command: Terminal, file_change: FilePen, tool: Wrench, web_search: Globe, message: MessageSquare }

export function SideChatSteps({ steps, live, compact }: { steps?: SideChatStep[]; live: boolean; compact?: boolean }) {
  if (!steps?.length) return null
  const rows = steps.map(step => sideChatStep(step, live))
  if (live && !compact) return <ol className="side-chat-steps">{rows}</ol>
  const latest = live && (steps.findLast(step => step.status === 'running') ?? steps.at(-1))
  // In a narrow pane the directory prefix alone can fill the row. Keep full paths in the tooltip and list.
  const label = latest && (latest.kind === 'tool' || latest.kind === 'file_change'
    ? latest.title.replace(/(^|\s)(?:[a-z]:)?[/\\].*[/\\]/i, '$1')
    : latest.title.split('\n', 1)[0])
  return <details className="side-chat-steps">
    <summary>
      <span>{t('sideChat.steps', { count: steps.length })}</span>
      {latest && <span className="side-chat-latest" aria-live="polite">
        <LoaderCircle className="spin" size={12} />
        <span title={latest.title}>{label}</span>
      </span>}
    </summary>
    <ol>{rows}</ol>
  </details>
}

function sideChatStep(step: SideChatStep, live: boolean) {
  const Icon = STEP_ICONS[step.kind] ?? Wrench
  const row = <>
    {live && step.status === 'running' ? <LoaderCircle className="spin" size={12} /> : <Icon size={12} />}
    {step.kind === 'message' ? <span>{step.title}</span> : <code>{step.title}</code>}
    {step.status === 'failed' && <span className="visually-hidden">{t('sideChat.stepFailed')}</span>}
  </>
  return <li key={step.id} className={`side-chat-step ${step.status}`}>
    {step.output
      ? <details>
        <summary>{row}</summary>
        <div className="side-chat-step-output">
          <div className="side-chat-step-output-actions"><SideChatCopyButton text={step.output} label={t('sideChat.copy')} /></div>
          <pre>{step.output}</pre>
        </div>
      </details>
      : <div>{row}</div>}
  </li>
}

export function sideQuestionError(cause: unknown): string {
  const message = cause instanceof Error ? cause.message : String(cause)
  if (/side_chat_sync_failed/.test(message)) return t('sideChat.syncFailed')
  if (/side_chat_rewind_failed/.test(message)) return t('sideChat.rewindFailed')
  if (/side_chat_upload_failed/.test(message)) return t('sideChat.uploadFailed')
  if (/side_question_interrupted/.test(message)) return t('sideQuestion.interrupted')
  if (/side_question_history_unsupported/.test(message)) return t('sideChat.historyUnsupported')
  if (/side_question_cancel_failed/.test(message)) return t('sideQuestion.cancelFailed')
  if (/side_question_unsupported|side_question_http_(?:404|405|501)/.test(message)) return t('sideQuestion.unsupported')
  if (/side_question_http_(?:401|403)/.test(message)) return t('sideQuestion.unauthorized')
  if (/side_question_http_409/.test(message)) return t('sideQuestion.unavailableContext')
  if (/side_question_http_410/.test(message)) return t('sideQuestion.ended')
  if (/side_question_http_429/.test(message)) return t('sideQuestion.busy')
  if (/side_question_http_503/.test(message)) return t('sideQuestion.providerUnavailable')
  if (/side_question_http_504|side_question_timeout|timeout|timed out/i.test(message)) return t('sideQuestion.timeout')
  return t('sideQuestion.failed')
}
