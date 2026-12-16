import { t } from '@shared/i18n'
import { agentFileBelongsToSession } from '@shared/session-files'
import type { CanvasCommentAnchor, CanvasCommentMessage, CanvasCommentReply, CanvasCommentThread } from '@shared/types'
import { Check, LoaderCircle, Paperclip, RotateCcw, Trash2, X } from 'lucide-react'
import { type ReactNode, useEffect, useLayoutEffect, useRef, useState } from 'react'
import { formatDuration } from '../lib/format'
import { useDocumentVisible } from '../lib/use-document-visible'
import { MarkdownContent } from './MarkdownContent'
import { SideChatSteps } from './SideQuestionPanel'

/** The id can name a whole section. Prefer the selected text to raw markup for an unnamed element. */
export function canvasAnchorLabel(anchor: Pick<CanvasCommentAnchor, 'canvas_id' | 'tag' | 'text'>): string {
  const text = anchor.text.replace(/\s+/g, ' ').trim().slice(0, 40)
  if (anchor.canvas_id) return text ? `${anchor.canvas_id} · ${text}` : anchor.canvas_id
  return text || anchor.tag.toUpperCase()
}

/** What a reply shows besides an answer: that it is still coming, or how it ended. Null for a completed answer. */
function replyStatus(reply: CanvasCommentReply | null): string | null {
  if (!reply || reply.status === 'queued') return t('canvas.replyQueued')
  if (reply.status === 'running') return t('canvas.replyRunning')
  if (reply.status === 'cancelled') return t('canvas.replyCancelled')
  if (reply.status === 'done') return null
  return t(reply.status === 'stopped' ? 'canvas.replyStopped' : 'canvas.replyFailed')
}

// A native copy can take several seconds to emit its first action. Only this line needs a clock.
function WaitingForActivity({ since }: { since: string }) {
  const visible = useDocumentVisible()
  const [now, setNow] = useState(Date.now)
  useEffect(() => {
    if (!visible) return
    setNow(Date.now())
    const timer = window.setInterval(() => setNow(Date.now()), 1000)
    return () => window.clearInterval(timer)
  }, [visible])
  const duration = formatDuration((now - Date.parse(since)) / 1000)
  return <p className="canvas-comment-status running">
    <LoaderCircle className="spin" size={12} />{t('timeline.activity.workingFor', { duration })}
  </p>
}

function Reply({ sessionId, message }: { sessionId: string; message: CanvasCommentMessage }) {
  const reply = message.reply
  const live = reply?.status === 'running'
  if (live && !reply.steps?.length) return <WaitingForActivity since={message.created_at} />
  const status = live ? null : replyStatus(reply)
  if (!reply || (!reply.steps?.length && !reply.text)) return <p className="canvas-comment-status">{status}</p>
  return <div className={`canvas-comment-reply ${reply.status}`}>
    <SideChatSteps steps={reply.steps} live={live} compact />
    {status && <p className="canvas-comment-status">{status}</p>}
    {reply.text ? <MarkdownContent text={reply.text} sessionId={sessionId} compact fold={false} /> : null}
  </div>
}

export function CanvasCommentThreads({ sessionId, threads, activeId, located, onActivate, onDeactivate, renderReply, onStatus, onDelete }: {
  sessionId: string
  threads: CanvasCommentThread[]
  activeId: string | null
  /** Threads whose element exists in the rendered revision; null until the page reported. */
  located: ReadonlySet<string> | null
  onActivate: (id: string) => void
  onDeactivate: () => void
  renderReply: (thread: CanvasCommentThread) => ReactNode
  onStatus: (thread: CanvasCommentThread, status: CanvasCommentThread['status']) => void
  onDelete: (thread: CanvasCommentThread) => void
}) {
  const [showResolved, setShowResolved] = useState(false)
  const listRef = useRef<HTMLElement>(null)
  // Activating a thread collapses the active one. A thread below it then moves up, and one taller than the list
  // ends with its header above the list's top edge, where 'nearest' leaves it: bring the header into view.
  useLayoutEffect(() => {
    const thread = listRef.current?.querySelector('.canvas-comment-thread.active')
    thread?.scrollIntoView?.({ block: 'nearest' })
    thread?.querySelector('header')?.scrollIntoView?.({ block: 'nearest' })
  }, [activeId])
  // WebKit won't scroll a thread that already spans the viewport. Reveal its new reply once;
  // later steps must not scroll past a tool the reader has expanded.
  const last = threads.find(thread => thread.id === activeId)?.messages.at(-1)
  const pendingId = last && (!last.reply || last.reply.status === 'queued' || last.reply.status === 'running') ? last.id : null
  useLayoutEffect(() => {
    if (pendingId) listRef.current?.querySelector('.canvas-comment-thread.active .canvas-comment-reply-box')?.scrollIntoView?.({ block: 'nearest' })
  }, [pendingId])
  // Numbers follow creation order and match the pins, so a resolved thread keeps its number.
  const numbered = threads.map((thread, index) => ({ thread, number: index + 1 }))
  const open = numbered.filter(item => item.thread.status === 'open')
  const resolved = numbered.filter(item => item.thread.status === 'resolved')

  const renderThread = ({ thread, number }: { thread: CanvasCommentThread; number: number }) => {
    const active = thread.id === activeId
    // Only the active thread shows its messages. The header of another one says that a reply is still coming, or how its latest reply ended.
    const noted = active ? undefined : thread.messages.find(message => !message.reply || message.reply.status === 'queued' || message.reply.status === 'running') ?? thread.messages.at(-1)
    const status = noted && replyStatus(noted.reply)
    return <article key={thread.id} className={`canvas-comment-thread${active ? ' active' : ''}${thread.status === 'resolved' ? ' resolved' : ''}`}>
      <header>
        <button type="button" className="canvas-comment-anchor" aria-expanded={active} onClick={() => onActivate(thread.id)} title={t('canvas.showElement')}>
          <span className="canvas-comment-number">{number}</span>
          {/^h[1-6]$/.test(thread.anchor.tag) && thread.anchor.text.trim() && <span className="canvas-comment-mode">{thread.anchor.tag.toUpperCase()}</span>}
          <span className="canvas-comment-label">{canvasAnchorLabel(thread.anchor)}</span>
        </button>
        {located && !located.has(thread.id) && <span className="canvas-comment-detached">{t('canvas.elementGone')}</span>}
        {status && <p className="canvas-comment-status">{status}</p>}
        {thread.status === 'open'
          ? <button type="button" className="icon-button" title={t('canvas.resolve')} aria-label={t('canvas.resolve')} onClick={() => onStatus(thread, 'resolved')}><Check size={14} /></button>
          : <button type="button" className="icon-button" title={t('canvas.reopen')} aria-label={t('canvas.reopen')} onClick={() => onStatus(thread, 'open')}><RotateCcw size={14} /></button>}
        <button type="button" className="icon-button" title={t('canvas.deleteComment')} aria-label={t('canvas.deleteComment')} onClick={() => onDelete(thread)}><Trash2 size={14} /></button>
        {active && <button type="button" className="icon-button" title={t('canvas.collapseComment')} aria-label={t('canvas.collapseComment')} onClick={onDeactivate}><X size={14} /></button>}
      </header>
      {active && thread.messages.map(message => <div key={message.id} className="canvas-comment-exchange">
        <div className="canvas-comment-message">
          <span className={`canvas-comment-mode ${message.mode}`}>{t(message.mode === 'ask' ? 'canvas.modeAsk' : 'canvas.modeEdit')}</span>
          {message.body && <p>{message.body}</p>}
        </div>
        {message.model !== undefined && <span className="canvas-comment-model-info">
          {t('ui.Composer.RuntimeMenu.model_5e2c614')}: {message.model ?? t('ui.Composer.composerCommandValue.server_default_42b9983')}
          {message.effort && ` · ${message.effort}`}
        </span>}
        {(message.file_ids?.length ? message.file_ids : message.files?.map(file => file.id))?.map(id => {
          const file = message.files?.find(item => item.id === id && agentFileBelongsToSession(item, sessionId))
          return <span className="canvas-comment-file" key={id}>
            <Paperclip size={13} aria-hidden="true" /><span title={file?.filename}>{file?.filename ?? t('composer.queue.attachment')}</span>
          </span>
        })}
        <Reply sessionId={sessionId} message={message} />
      </div>)}
      {active && <div className="canvas-comment-reply-box">{renderReply(thread)}</div>}
    </article>
  }

  return <section ref={listRef} className="canvas-pane-comments" aria-label={t('canvas.comments')}>
    {!threads.length && <p className="canvas-comment-status">{t('canvas.noComments')}</p>}
    {open.map(renderThread)}
    {resolved.length > 0 && <button type="button" className="canvas-comment-resolved-toggle" aria-expanded={showResolved} onClick={() => setShowResolved(value => !value)}>
      {t('canvas.resolvedCount', { count: resolved.length })}
    </button>}
    {showResolved && resolved.map(renderThread)}
  </section>
}
