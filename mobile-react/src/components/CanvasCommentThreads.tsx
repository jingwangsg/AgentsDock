// Comment threads under a Canvas: port of electron/src/renderer/src/components/CanvasCommentThreads.tsx.
import { useEffect, useRef, useState, type ReactNode } from 'react'
import { AppState, Pressable, ScrollView, StyleSheet, View } from 'react-native'
import { Check, RotateCcw, Trash2, X } from 'lucide-react-native'
import { dismissAppKeyboard } from '../lib/app-keyboard'
import { formatDuration } from '../lib/run-activity'
import { sessionRuntimeCatalog } from '../lib/runtime-catalog'
import { useAppStore } from '../store/useAppStore'
import { usePalette } from '../theme'
import type { CanvasCommentAnchor, CanvasCommentMessage, CanvasCommentReply, CanvasCommentThread } from '../types'
import { Text } from './AppText'
import { MarkdownContent } from './MarkdownContent'
import { SideChatSteps } from './SideChatSteps'
import { ActivityIndicator } from './material/ActivityIndicator'
import { IconButton } from './ui'

type Anchor = Pick<CanvasCommentAnchor, 'canvas_id' | 'tag' | 'text'>

export function canvasAnchorLabel(anchor: Anchor): string {
  const text = anchor.text.replace(/\s+/g, ' ').trim().slice(0, 40)
  if (anchor.canvas_id) return text ? `${anchor.canvas_id} · ${text}` : anchor.canvas_id
  return text || anchor.tag.toUpperCase()
}

export function CanvasAnchor({ anchor }: { anchor: Anchor }) {
  const colors = usePalette()
  const label = canvasAnchorLabel(anchor)
  const tag = anchor.tag.toUpperCase()
  return <>
    {/^H[1-6]$/.test(tag) && tag !== label ? <Text style={[styles.mode, { color: colors.muted, backgroundColor: colors.raised }]}>{tag}</Text> : null}
    <Text testID="canvas-comment-anchor" style={[styles.label, { color: colors.text }]} numberOfLines={1}>{label}</Text>
  </>
}

/** What a reply shows besides an answer: that it is still coming, or how it ended. Null for a completed answer. */
function replyStatus(reply: CanvasCommentReply | null): string | null {
  if (!reply || reply.status === 'queued') return 'Waiting for the agent…'
  if (reply.status === 'running') return 'Working…'
  if (reply.status === 'cancelled') return 'Removed from the queue'
  if (reply.status === 'done') return null
  return reply.status === 'stopped' ? 'Stopped' : 'The reply failed'
}

function WaitingForActivity({ since }: { since: string }) {
  const colors = usePalette()
  const [now, setNow] = useState(Date.now)
  const [active, setActive] = useState(AppState.currentState === 'active')
  useEffect(() => {
    const subscription = AppState.addEventListener('change', state => setActive(state === 'active'))
    return () => subscription.remove()
  }, [])
  useEffect(() => {
    if (!active) return
    setNow(Date.now())
    const timer = setInterval(() => setNow(Date.now()), 1000)
    return () => clearInterval(timer)
  }, [active])
  return <View style={[styles.message, styles.waiting]}>
    <ActivityIndicator size="small" color={colors.blue} />
    <Text style={[styles.status, { color: colors.muted }]}>Working for {formatDuration((now - Date.parse(since)) / 1000)}</Text>
  </View>
}

function Reply({ sessionId, message }: { sessionId: string; message: CanvasCommentMessage }) {
  const colors = usePalette()
  const reply = message.reply
  const live = reply?.status === 'running'
  if (live && !reply.steps?.length) return <WaitingForActivity since={message.created_at} />
  const status = live ? null : replyStatus(reply)
  return <View style={[styles.reply, { borderColor: colors.border }]}>
    {reply?.steps?.length ? <SideChatSteps steps={reply.steps} live={live} compact /> : null}
    {status ? <Text style={[styles.status, { color: colors.muted }]}>{status}</Text> : null}
    {reply?.text ? <MarkdownContent value={reply.text} sourceSessionId={sessionId} compact /> : null}
  </View>
}

export function CanvasCommentThreads({ sessionId, threads, activeId, located, onActivate, onDeactivate, composer, onStatus, onDelete }: {
  sessionId: string
  threads: CanvasCommentThread[]
  activeId: string | null
  /** Threads whose element exists in the rendered revision; null until the page reported. */
  located: ReadonlySet<string> | null
  onActivate: (id: string) => void
  onDeactivate: () => void
  composer: (threadId: string, number: number) => ReactNode
  onStatus: (thread: CanvasCommentThread, status: CanvasCommentThread['status']) => void
  onDelete: (thread: CanvasCommentThread) => void
}) {
  const colors = usePalette()
  const session = useAppStore(state => state.sessions.find(item => item.id === sessionId))
  const runtime = useAppStore(state => state.runtime ?? state.cachedModelChoices)
  const models = session && sessionRuntimeCatalog(session, runtime)?.backends[session.backend]?.models
  const [showResolved, setShowResolved] = useState(false)
  const scrollRef = useRef<ScrollView>(null)
  const panelHeight = useRef(0)
  const layout = useRef<{ id: string; last?: CanvasCommentMessage; y: number; height: number } | null>(null)
  const revealed = useRef<{ id: string; message?: string; following: boolean } | null>(null)
  // Numbers follow creation order and match the pins, so a resolved thread keeps its number.
  const numbered = threads.map((thread, index) => ({ thread, number: index + 1 }))
  const open = numbered.filter(item => item.thread.status === 'open')
  const resolved = numbered.filter(item => item.thread.status === 'resolved')
  const selected = (showResolved ? numbered : open).find(item => item.thread.id === activeId)
  const last = selected?.thread.messages.at(-1)
  const pending = Boolean(last && (!last.reply || last.reply.status === 'queued' || last.reply.status === 'running'))
  // Reveal a new question and its answer once. Touching the history stops following that answer.
  const reveal = () => {
    const rect = layout.current
    // The panel can resize before the answer does. Its old height would hide the last lines.
    if (!rect || rect.id !== activeId || rect.last !== last || !panelHeight.current) return
    const previous = revealed.current
    const sameThread = previous?.id === activeId
    if (sameThread && previous.message === last?.id && (pending || !previous.following)) return
    revealed.current = { id: rect.id, message: last?.id, following: pending }
    const bottom = sameThread || pending ? rect.y + rect.height - panelHeight.current + 8 : 0
    scrollRef.current?.scrollTo({ y: Math.max(0, rect.y - 8, bottom), animated: true })
  }
  useEffect(() => { if (!activeId) revealed.current = null }, [activeId])

  const renderThread = ({ thread, number }: { thread: CanvasCommentThread; number: number }) => {
    const active = thread.id === activeId
    // Only the active thread shows its messages. The header of another one says that a reply is still coming, or how its latest reply ended.
    const noted = active ? undefined : thread.messages.find(message => !message.reply || message.reply.status === 'queued' || message.reply.status === 'running') ?? thread.messages.at(-1)
    const status = noted && replyStatus(noted.reply)
    return <View key={thread.id} testID={`canvas-comment-thread-${number}`} onLayout={active ? event => {
      layout.current = { id: thread.id, last, ...event.nativeEvent.layout }
      reveal()
    } : undefined} style={[styles.thread, { borderColor: active ? colors.blue : colors.border, backgroundColor: colors.background, opacity: thread.status === 'resolved' ? 0.7 : 1 }]}>
      <View style={styles.threadHeader}>
        <Pressable accessibilityRole="button" accessibilityLabel={`Show the element for comment ${number}`} accessibilityState={{ expanded: active }} onPress={() => onActivate(thread.id)} style={styles.anchor}>
          <View style={[styles.number, { backgroundColor: colors.blue }]}><Text style={[styles.numberText, { color: colors.textOnAccent }]}>{number}</Text></View>
          <CanvasAnchor anchor={thread.anchor} />
        </Pressable>
        {status ? <Text style={[styles.status, { color: colors.muted }]}>{status}</Text> : null}
        {thread.status === 'open'
          ? <IconButton icon={Check} size={16} touchSize={36} label="Resolve" onPress={() => onStatus(thread, 'resolved')} />
          : <IconButton icon={RotateCcw} size={16} touchSize={36} label="Reopen" onPress={() => onStatus(thread, 'open')} />}
        <IconButton icon={Trash2} size={16} touchSize={36} label="Delete thread" onPress={() => onDelete(thread)} />
        {active ? <IconButton icon={X} size={16} touchSize={36} label="Collapse thread" onPress={() => {
          // Collapsing removes the reply input, and Android keeps the keyboard of an input removed while it has the focus.
          dismissAppKeyboard()
          onDeactivate()
        }} /> : null}
      </View>
      {located && !located.has(thread.id) ? <Text style={[styles.status, { color: colors.muted }]}>Not in this revision</Text> : null}
      {active ? thread.messages.map(message => <View key={message.id} style={styles.exchange}>
        <View style={styles.message}>
          <Text style={[styles.mode, { color: message.mode === 'edit' ? colors.blue : colors.muted, backgroundColor: colors.raised }]}>{message.mode === 'ask' ? 'Ask' : 'Edit'}</Text>
          <View style={styles.content}>
            {message.body ? <Text selectable style={[styles.body, { color: colors.text }]}>{message.body}</Text> : null}
            {message.model !== undefined ? <Text style={[styles.status, { color: colors.muted }]}>
              {models?.find(option => option.value === message.model)?.label || message.model || 'Server default'}
            </Text> : null}
            {message.files?.map(file => <Text key={file.id} selectable style={[styles.status, { color: colors.muted }]}>{file.filename}</Text>)}
          </View>
        </View>
        <Reply sessionId={sessionId} message={message} />
      </View>) : null}
    </View>
  }

  return <View style={[styles.panel, { borderColor: colors.border, backgroundColor: colors.surface }]}>
    <ScrollView ref={scrollRef} testID="canvas-comments" style={styles.history} contentContainerStyle={styles.panelContent} keyboardShouldPersistTaps="handled"
      onTouchStart={() => { if (revealed.current) revealed.current.following = false }}
      onLayout={event => {
        panelHeight.current = event.nativeEvent.layout.height
        reveal()
      }}>
      {!threads.length ? <Text style={[styles.status, { color: colors.muted }]}>No comments yet. Tap the comment button, then an element, to comment on it.</Text> : null}
      {open.map(renderThread)}
      {resolved.length ? <Pressable accessibilityRole="button" accessibilityState={{ expanded: showResolved }} onPress={() => setShowResolved(value => !value)} style={styles.resolvedToggle}>
        <Text style={[styles.status, { color: colors.muted }]}>Resolved ({resolved.length})</Text>
      </Pressable> : null}
      {showResolved ? resolved.map(renderThread) : null}
    </ScrollView>
    {/* Android scrolls only the focused input above the keyboard, leaving controls below it unreachable. */}
    {selected ? <View style={styles.footer}>{composer(selected.thread.id, selected.number)}</View> : null}
  </View>
}

const styles = StyleSheet.create({
  panel: { flexGrow: 0, maxHeight: '45%', borderTopWidth: StyleSheet.hairlineWidth },
  history: { flexGrow: 0, flexShrink: 1 },
  panelContent: { padding: 10, gap: 8 },
  footer: { paddingHorizontal: 10, paddingBottom: 8 },
  thread: { borderWidth: StyleSheet.hairlineWidth, borderRadius: 8, padding: 8, gap: 6 },
  threadHeader: { flexDirection: 'row', alignItems: 'center', gap: 2 },
  anchor: { flex: 1, minWidth: 0, minHeight: 36, flexDirection: 'row', alignItems: 'center', gap: 8 },
  number: { minWidth: 22, height: 22, paddingHorizontal: 6, borderTopLeftRadius: 11, borderTopRightRadius: 11, borderBottomRightRadius: 11, borderBottomLeftRadius: 2, alignItems: 'center', justifyContent: 'center' },
  numberText: { fontSize: 11, fontWeight: '800' },
  label: { flex: 1, fontSize: 13, fontWeight: '600' },
  exchange: { gap: 4 },
  message: { flexDirection: 'row', alignItems: 'flex-start', gap: 6 },
  waiting: { minHeight: 32, alignItems: 'center' },
  mode: { fontSize: 11, fontWeight: '800', paddingHorizontal: 6, paddingVertical: 1, borderRadius: 4, overflow: 'hidden' },
  content: { flex: 1, gap: 2 },
  body: { fontSize: 14, lineHeight: 20 },
  reply: { paddingLeft: 10, borderLeftWidth: 2, gap: 4 },
  status: { fontSize: 12 },
  resolvedToggle: { minHeight: 32, justifyContent: 'center' },
})
