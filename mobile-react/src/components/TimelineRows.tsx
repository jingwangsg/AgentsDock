import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { AccessibilityInfo, Pressable, StyleSheet, View } from 'react-native'
import { ActivityIndicator } from './material/ActivityIndicator'
import { Alert } from '../lib/alert'
import { useRecyclingState } from '@shopify/flash-list'
import * as Clipboard from 'expo-clipboard'
import * as Haptics from 'expo-haptics'
import { AlertTriangle, Check, ChevronDown, ChevronRight, Clock3, Code2, Copy, FileText, History, Pencil, Pin, RotateCcw, Siren, Sparkles, Wrench } from 'lucide-react-native'
import type { ChatReference, Event } from '../types'
import type { TimelineRow } from '../lib/timeline'
import {
  codexLifecycleSemanticKey,
  cursorThoughtEvent,
  isCompactionCompletedEvent,
  isCompactionStartedEvent,
  isHandoffDigestEvent,
  isTimelineError,
  jobDisplaySelection,
  jobResultPresentation,
  jobRunCount,
  jobRunIdentity,
  jobRunStatus,
  latestJobStatusEvent,
  mergeJobHistoryEvents,
  providerInteractionAuditSummary,
  rowText,
} from '../lib/timeline'
import { chatReferenceCopyText } from '../lib/chat-references'
import { formatDateTime, messageText } from '../lib/format'
import { liveChatTitle } from '../lib/live-chat-title'
import { canQueryScheduledJobHistory } from '../lib/job-history'
import { isImportedProviderInterruption } from '../lib/provider-origin'
import { checkpointRestoreAvailable, sessionRewindAvailable } from '../lib/session-rewind'
import { timelineEventLabel } from '../lib/timeline-labels'
import { registerCodeReviewFallback, reviewFallbackForEvents, summarizeStructuredToolDiff } from '../lib/code-review'
import { foldMarkdownSource } from '../lib/math'
import {
  inlineRoutePresentation,
  timelineChatReferenceIsRemote,
  timelineChatReferenceKey,
  timelineInlineReferencesForText,
} from '../lib/timeline-inline-references'
import {
  boundLoadedTraceEvents,
  boundedTraceText,
  buildMobileTraceItems,
  formatBlobByteSize,
  mergeTraceEventsPreservingCounts,
  normalizeTraceReasoningEvents,
  reasoningTraceHeadline,
  reasoningTracePreview,
  selectTraceDetailRenderEvents,
  summarizeTraceCounts,
  toolTraceHeadline,
  traceToolHasDetails,
  traceToolInputText,
  traceToolName,
  traceToolOutputBlob,
  traceToolOutputText,
  traceToolStatus,
  type MobileTraceToolEntry,
} from '../lib/trace-detail'
import { useAppStore } from '../store/useAppStore'
import { usePalette } from '../theme'
import { historicalRunSubagents, sameSubagentList, EMPTY_SUBAGENTS } from '../lib/run-subagents'
import type { SubagentActivity } from '../lib/subagents'
import { fonts } from '../lib/typography'
import { Text } from './AppText'
import { ChatReferenceChips, CrossChatExchangeCard, CrossChatHandoffCard, CrossChatMessageCard } from './CrossChatTimelineCards'
import { ImportedCrossChatDeliveryCard } from './ImportedCrossChatDeliveryCard'
import { IconButton } from './ui'
import { CopyTextButton } from './CopyTextButton'
import { MarkdownContent } from './MarkdownContent'
import { MediaGrid } from './MediaGrid'
import { SubagentRows } from './SubagentRows'

// Keep the default recycled Markdown/UITextView tree bounded. Full text stays
// available on demand, while ordinary scrolling parses at most this preview.
const MESSAGE_PREVIEW_CHARACTER_LIMIT = 3_200
const TRACE_EVENT_LIMIT = 40
const EMPTY_TRACE_EVENTS: Event[] = []
const EMPTY_SUBAGENT_STATES: Record<string, Event> = {}

export const TimelineRowView = memo(function TimelineRowView({ row, sessionId, onReview, fontScale, layoutWidth, onTraceExpanded }: { row: TimelineRow; sessionId: string; onReview: (runId: string) => void; fontScale: number; layoutWidth: number; onTraceExpanded?: (rowKey: string, expanded: boolean) => void }) {
  // layoutWidth deliberately participates in memo equality so recycled cells
  // are remeasured when the device rotates or an iPad split view changes size.
  void layoutWidth
  if (row.kind === 'message') return <MessageRowView row={row} sessionId={sessionId} fontScale={fontScale} />
  if (row.kind === 'trace') return <TraceRowView row={row} sessionId={sessionId} onReview={onReview} fontScale={fontScale} onTraceExpanded={onTraceExpanded} />
  if (row.kind === 'progress') return <ProgressRowView row={row} sessionId={sessionId} fontScale={fontScale} />
  if (row.kind === 'media') return <MediaRowView row={row} sessionId={sessionId} />
  if (row.kind === 'job') return <JobRowView row={row} sessionId={sessionId} onReview={onReview} fontScale={fontScale} onTraceExpanded={onTraceExpanded} />
  if (row.importedDelivery) return <ImportedCrossChatDeliveryCard row={row} fontScale={fontScale} />
  if (row.crossChatMessage) return <CrossChatMessageCard event={row.event} events={row.events} rowKey={row.key} anchorTs={row.anchorTs} sessionId={sessionId} fontScale={fontScale} layoutWidth={layoutWidth} />
  if (codexLifecycleSemanticKey(row.event)) return <CodexLifecycleRowView row={row} sessionId={sessionId} fontScale={fontScale} />
  if (row.key.startsWith('provider-interaction-audit:')) return <ProviderInteractionAuditView row={row} />
  const exchangeId = row.event.exchange_id?.trim() || row.event.cross_chat_exchange_id?.trim()
  if (row.event.type.startsWith('cross_chat_exchange_') && exchangeId) return <CrossChatExchangeCard event={row.event} events={row.events} rowKey={row.key} sessionId={sessionId} fontScale={fontScale} />
  if (row.event.type.startsWith('cross_chat_')) return <CrossChatHandoffCard event={row.event} rowKey={row.key} sessionId={sessionId} />
  if (row.event.type === 'emergency_alert_raised') return <EmergencyAlertView event={row.event} sessionId={sessionId} />
  return <SystemRowView row={row} fontScale={fontScale} />
})

function EmergencyAlertView({ event, sessionId }: { event: Event; sessionId: string }) {
  const colors = usePalette()
  const renderedEventId = useRef(event.id)
  renderedEventId.current = event.id
  const session = useAppStore(state => state.snapshots[sessionId]?.session ?? state.sessions.find(candidate => candidate.id === sessionId) ?? null)
  const eventAlertId = event.emergency_alert_id?.trim() || event.emergency_alert?.id?.trim() || ''
  const activeAlert = session?.emergency_alert?.status === 'active' ? session.emergency_alert : null
  const acknowledgeable = Boolean(eventAlertId && activeAlert?.id === eventAlertId)
  const [busy, setBusy] = useRecyclingState(false, [event.id])
  const [failed, setFailed] = useRecyclingState(false, [event.id])
  const acknowledge = async () => {
    if (!acknowledgeable || busy) return
    setBusy(true); setFailed(false)
    const ok = await useAppStore.getState().acknowledgeEmergency(sessionId, eventAlertId)
    if (renderedEventId.current !== event.id) return
    setFailed(!ok); setBusy(false)
  }
  return <View style={[styles.system, { backgroundColor: colors.dangerSurface, borderColor: colors.red }]}>
    <Siren size={16} color={colors.red} />
    <View style={{ flex: 1, gap: 5 }}><Text style={[styles.systemTitle, { color: colors.red }]}>Emergency alert raised</Text><Text selectable style={[styles.systemText, { color: colors.text }]}>{event.message || event.emergency_alert?.message || 'The agent requested immediate attention.'}</Text>{failed ? <Text accessibilityRole="alert" style={{ color: colors.red, fontSize: 11 }}>Couldn’t acknowledge. Try again.</Text> : null}{acknowledgeable ? <Pressable accessibilityRole="button" accessibilityLabel={`Acknowledge emergency${session?.title ? ` in ${session.title}` : ''}`} disabled={busy} onPress={() => void acknowledge()} style={[styles.emergencyAcknowledge, { backgroundColor: colors.red, opacity: busy ? 0.5 : 1 }]}>{busy ? <ActivityIndicator size="small" color={colors.textOnAccent} /> : <Text style={{ color: colors.textOnAccent, fontWeight: '800', fontSize: 11 }}>Acknowledge</Text>}</Pressable> : null}</View>
  </View>
}

function MessageRowView({ row, sessionId, fontScale }: { row: Extract<TimelineRow, { kind: 'message' }>; sessionId: string; fontScale: number }) {
  const colors = usePalette()
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const pin = useAppStore(state => state.pinMessage)
  const removePin = useAppStore(state => state.removePin)
  const pinned = useAppStore(state => state.pins.some(value => value.id === `message:${row.events.at(-1)?.id}`))
  // Rewind targets an idle chat: no live run, no stop, and no send being admitted.
  const canEditTurn = useAppStore(state => row.role === 'user' && Boolean(row.runId)
    && sessionRewindAvailable(state.health, state.snapshots[sessionId]?.session.backend ?? state.sessions.find(candidate => candidate.id === sessionId)?.backend)
    && !state.activeSessionIds.has(sessionId)
    && !state.stoppingSessionIds.has(sessionId)
    && !state.turnAdmissionTokens[sessionId]
    && !state.sendingSessionIds.has(sessionId)
    && !state.rewindingSessionIds.has(sessionId))
  const canRestoreCheckpoint = useAppStore(state => canEditTurn && Boolean(row.checkpointCommit)
    && checkpointRestoreAvailable(state.health, state.snapshots[sessionId]?.session.backend ?? state.sessions.find(candidate => candidate.id === sessionId)?.backend))
  const full = useMemo(() => rowText(row), [row])
  const chatReferences = useMemo(
    () => row.role === 'user'
      ? [...new Map(row.events.flatMap(part => part.chat_references ?? []).map(reference => [
        timelineChatReferenceKey(reference),
        reference,
      ])).values()].filter(reference => (
        reference.action !== 'route'
        && !(timelineChatReferenceIsRemote(reference) && reference.action === 'instruction')
      ))
      : [],
    [row.events, row.role],
  )
  const inlineRoutes = useMemo(
    () => row.role === 'user' ? inlineRoutePresentation(row.events) : null,
    [row.events, row.role],
  )
  const fold = useMemo(() => {
    // Independent progress reports share a bubble. A prefix alone can hide
    // every update after a reconnect. Delta chunks are one Markdown document.
    let recent = ''
    if (full.length > MESSAGE_PREVIEW_CHARACTER_LIMIT && row.role === 'assistant'
      && row.events.length > 1 && !row.events.some(part => part.delta)) {
      for (let i = row.events.length - 1; i >= 0; i--) {
        const text = messageText(row.events[i]!).trim()
        if (!text) continue
        if (recent && text.length + 2 + recent.length > MESSAGE_PREVIEW_CHARACTER_LIMIT) break
        recent = recent ? `${text}\n\n${recent}` : text
      }
    }
    const hideEarlier = recent.length > 0 && recent.length < full.length
    const preview = hideEarlier
      ? foldMarkdownSource(recent, MESSAGE_PREVIEW_CHARACTER_LIMIT)
      : foldMarkdownSource(full, MESSAGE_PREVIEW_CHARACTER_LIMIT)
    return {
      folded: hideEarlier || preview.folded,
      cutIndex: preview.cutIndex,
      visible: `${hideEarlier ? '…\n\n' : ''}${preview.visible.trimEnd()}${preview.folded ? '\n\n…' : ''}`,
    }
  }, [full, row])
  const [expanded, setExpanded] = useRecyclingState(row.role === 'assistant', [row.key])
  const [feedback, setFeedback] = useRecyclingState<'Copied' | 'Pinned' | 'Unpinned' | 'Copy failed' | 'Pin failed' | null>(null, [row.key])
  const folded = fold.folded && !expanded
  const visible = folded ? fold.visible : full
  const visibleInlineRoutes = useMemo(
    () => inlineRoutes
      ? timelineInlineReferencesForText(visible, inlineRoutes.references, sessionId)
      : [],
    [inlineRoutes, sessionId, visible],
  )
  const fallbackRoutes = useMemo(() => {
    if (!inlineRoutes) return []
    const visibleKeys = new Set(visibleInlineRoutes.map(timelineChatReferenceKey))
    return [...new Map([
      ...inlineRoutes.fallbackReferences,
      ...inlineRoutes.references.filter(reference => !visibleKeys.has(timelineChatReferenceKey(reference))),
    ].map(reference => [timelineChatReferenceKey(reference), reference])).values()]
  }, [inlineRoutes, visibleInlineRoutes])
  const displayedChatReferences = useMemo(
    () => [...new Map([...chatReferences, ...fallbackRoutes].map(reference => [
      timelineChatReferenceKey(reference),
      reference,
    ])).values()],
    [chatReferences, fallbackRoutes],
  )
  const readOnlyReferenceKeys = useMemo(
    () => new Set(fallbackRoutes.map(timelineChatReferenceKey)),
    [fallbackRoutes],
  )
  const openRoute = useCallback(
    (reference: ChatReference) => openInlineRoute(reference, sessionId, activeProfileId, profileGeneration),
    [activeProfileId, profileGeneration, sessionId],
  )
  const event = row.events.at(-1)!
  useEffect(() => {
    if (!feedback) return
    const timer = setTimeout(() => setFeedback(null), 1_500)
    return () => clearTimeout(timer)
  }, [feedback])
  const copyFullText = async () => {
    try {
      // A chip copies as its chat's id, which a paste turns back into that chat's chip.
      await Clipboard.setStringAsync(inlineRoutes ? chatReferenceCopyText(inlineRoutes.text, inlineRoutes.references) : full)
      setFeedback('Copied')
      void Haptics.notificationAsync(Haptics.NotificationFeedbackType.Success).catch(() => undefined)
      void AccessibilityInfo.announceForAccessibility('Copied full message')
    } catch {
      setFeedback('Copy failed')
      void Haptics.notificationAsync(Haptics.NotificationFeedbackType.Error).catch(() => undefined)
    }
  }
  const togglePin = async () => {
    const before = useAppStore.getState()
    if (before.activeProfileId !== activeProfileId || before.profileGeneration !== profileGeneration || before.selectedSessionId !== sessionId || before.workspaceAdopting) return
    const next = pinned ? 'Unpinned' : 'Pinned'
    const saved = pinned
      ? await removePin(`message:${event.id}`, profileGeneration)
      : await pin(sessionId, event, full, profileGeneration)
    const after = useAppStore.getState()
    if (after.activeProfileId !== activeProfileId || after.profileGeneration !== profileGeneration || after.selectedSessionId !== sessionId) return
    setFeedback(saved ? next : 'Pin failed')
    void Haptics.notificationAsync(saved ? Haptics.NotificationFeedbackType.Success : Haptics.NotificationFeedbackType.Error).catch(() => undefined)
    if (saved) void AccessibilityInfo.announceForAccessibility(`${next} message`)
  }
  const beginEditingTurn = () => {
    if (!row.runId) return
    // Resend the original prompt, not its display form.
    const primary = row.events[0]
    useAppStore.getState().beginEditingTurn(
      sessionId,
      row.runId,
      primary?.prompt ?? full,
      primary?.seq,
      row.files,
      primary?.chat_references ?? undefined,
      primary?.team_references ?? undefined,
    )
  }
  const confirmRestoreCheckpoint = () => {
    if (!row.runId) return
    const runId = row.runId
    Alert.alert(
      'Restore checkpoint',
      'This reverts the workspace files to their state before this turn and rewinds the chat to this message. Later messages are removed.',
      [
        { text: 'Cancel', style: 'cancel' },
        { text: 'Restore checkpoint', style: 'destructive', onPress: () => { void useAppStore.getState().restoreCheckpoint(sessionId, runId, profileGeneration, row.files) } },
      ],
    )
  }
  return (
    <View style={[styles.messageWrap, row.role === 'user' && styles.userAlign]}>
      <View style={[styles.message, row.role === 'user' ? { backgroundColor: colors.user, borderColor: colors.border, borderWidth: 1, borderRadius: 6 } : { backgroundColor: 'transparent', borderColor: 'transparent' }]}>
        <View style={styles.metaRow}>
          <Text style={[styles.author, { color: colors.muted }]} numberOfLines={1}>{row.role === 'user' ? event.purpose === 'scheduled_job' ? 'Scheduled Job' : 'You' : 'Assistant'}</Text>
          <Text style={[styles.time, { color: colors.muted }]} numberOfLines={1}>{formatDateTime(event.ts)}</Text>
          <View style={styles.metaSpacer} />
          {feedback ? <Text testID={`message-action-feedback-${event.id}`} style={[styles.feedback, { color: feedback.includes('failed') ? colors.red : colors.green }]} numberOfLines={1}>{feedback}</Text> : null}
          <IconButton testID={`message-pin-${event.id}`} icon={Pin} size={15} selected={pinned} label={pinned ? 'Unpin message' : 'Pin message'} onPress={() => void togglePin()} />
          <IconButton testID={`message-copy-${event.id}`} icon={feedback === 'Copied' ? Check : Copy} size={15} selected={feedback === 'Copied'} label="Copy full text" onPress={() => void copyFullText()} />
          {canEditTurn ? <IconButton testID={`message-edit-turn-${event.id}`} icon={Pencil} size={15} label="Edit this turn" onPress={beginEditingTurn} /> : null}
          {canRestoreCheckpoint ? <IconButton testID={`message-restore-checkpoint-${event.id}`} icon={RotateCcw} size={15} label="Restore checkpoint" onPress={confirmRestoreCheckpoint} /> : null}
        </View>
        <MarkdownContent
          value={visible}
          fontScale={fontScale}
          inlineChatReferences={visibleInlineRoutes}
          sourceSessionId={sessionId}
          onChatReferencePress={openRoute}
        />
        {folded ? (
          <Pressable accessibilityRole="button" accessibilityLabel="Show full message" onPress={() => setExpanded(true)} style={[styles.fold, { borderColor: colors.blue, backgroundColor: colors.raised }]}>
            <Text style={{ color: colors.blue, fontSize: 12, fontWeight: '700' }}>{full.length - fold.cutIndex} characters hidden · Show full text</Text>
          </Pressable>
        ) : fold.folded ? (
          <Pressable accessibilityRole="button" accessibilityLabel="Collapse message" onPress={() => setExpanded(false)} style={styles.collapse}><Text style={{ color: colors.muted, fontSize: 12 }}>Collapse</Text></Pressable>
        ) : null}
        {displayedChatReferences.length ? <ChatReferenceChips references={displayedChatReferences} sessionId={sessionId} readOnlyReferenceKeys={readOnlyReferenceKeys} /> : null}
        {row.files.length ? <MediaGrid files={row.files} sessionId={sessionId} ownerKey={row.key} /> : null}
      </View>
    </View>
  )
}

function openInlineRoute(reference: ChatReference, sessionId: string, profileId: string | null, profileGeneration: number): void {
  if (timelineChatReferenceIsRemote(reference)) return
  const state = useAppStore.getState()
  if (
    state.activeProfileId !== profileId
    || state.profileGeneration !== profileGeneration
    || state.selectedSessionId !== sessionId
    || state.workspaceAdopting
  ) return
  const target = state.sessions.find(candidate => candidate.id === reference.session_id)
  if (!target || target.archived) {
    useAppStore.setState({ error: 'The referenced chat is not available in this server workspace.' })
    return
  }
  void state.selectSession(reference.session_id, profileGeneration).catch(error => {
    const current = useAppStore.getState()
    if (current.activeProfileId !== profileId || current.profileGeneration !== profileGeneration) return
    useAppStore.setState({ error: error instanceof Error ? error.message : String(error) })
  })
}

function mergeTraceEvents(first: Event[], second: Event[]): Event[] {
  return mergeTraceEventsPreservingCounts(first, second)
}

function TraceRowView({ row, sessionId, onReview, fontScale, anchorSeq, includeCommentary = false, onTraceExpanded, scrollRowKey }: { row: Extract<TimelineRow, { kind: 'trace' }>; sessionId: string; onReview: (runId: string) => void; fontScale: number; anchorSeq?: number; includeCommentary?: boolean; onTraceExpanded?: (rowKey: string, expanded: boolean) => void; scrollRowKey?: string }) {
  const colors = usePalette()
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const loadRunTrace = useAppStore(state => state.loadRunTrace)
  const sessionBackend = useAppStore(state => state.snapshots[sessionId]?.session.backend ?? state.sessions.find(candidate => candidate.id === sessionId)?.backend)
  const backend = row.backend ?? sessionBackend
  const [open, setOpen] = useRecyclingState(false, [row.key])
  const [loadedEvents, setLoadedEvents] = useState<Event[] | null>(null)
  const [nextAfter, setNextAfter] = useState(0)
  const [hasMore, setHasMore] = useState(true)
  const [loadingMore, setLoadingMore] = useState(false)
  const [loadError, setLoadError] = useState<string | null>(null)
  const [detailLimited, setDetailLimited] = useState(false)
  const loadGeneration = useRef(0)
  const loadingMoreRef = useRef(false)
  const runId = useMemo(
    () => row.runId?.trim() || row.events.find(event => event.run_id?.trim())?.run_id?.trim() || null,
    [row.events, row.runId],
  )
  const prevHistoricalSubagents = useRef<SubagentActivity[]>(EMPTY_SUBAGENTS)
  const historicalSubagents = useAppStore(state => {
    const snap = state.snapshots?.[sessionId]
    const next = historicalRunSubagents(
      snap?.events ?? EMPTY_TRACE_EVENTS,
      state.subagentsBySession?.[sessionId] ?? EMPTY_SUBAGENT_STATES,
      row.backend ?? snap?.session.backend ?? state.sessions.find(candidate => candidate.id === sessionId)?.backend,
      runId,
      {
        afterSeq: row.afterSeq,
        throughSeq: row.throughSeq,
        snapshotMeta: state.subagentSnapshotMetaBySession?.[sessionId],
        semanticPaging: snap?.semanticPaging,
      },
    )
    if (sameSubagentList(prevHistoricalSubagents.current, next)) {
      return prevHistoricalSubagents.current
    }
    prevHistoricalSubagents.current = next
    return next
  })
  const traceAnchor = useMemo(
    // Anchor with the newest sampled event. A caller with no real occurrence
    // passes an empty sample and lets the API omit anchor_seq entirely.
    () => anchorSeq ?? (row.events.length ? Math.max(...row.events.map(event => event.seq)) : 0),
    [anchorSeq, row.events],
  )
  useEffect(() => {
    loadGeneration.current += 1
    setLoadedEvents(null)
    setNextAfter(0)
    setHasMore(true)
    setLoadingMore(false)
    loadingMoreRef.current = false
    setLoadError(null)
    setDetailLimited(false)
    return () => { loadGeneration.current += 1 }
  }, [profileGeneration, row.key, runId, sessionId])
  const displayEvents = useMemo(() => {
    const promotedIds = new Set(row.promotedCommentaryIds)
    // A loaded page holds the events as the server stored them; the row's own went through the projection.
    // load-bearing: read here, not when the page arrives, so a backend learned later still applies.
    const merged = loadedEvents ? mergeTraceEvents(row.events, loadedEvents.map(event => cursorThoughtEvent(event, backend))) : row.events
    return normalizeTraceReasoningEvents(merged).filter(event => (
      !promotedIds.has(event.id)
      // Commentary already owns the live assistant surface. Keep it out of
      // both sampled and remotely loaded active trace detail.
      && (includeCommentary || !row.active || event.phase !== 'commentary')
    ))
  }, [backend, includeCommentary, loadedEvents, row.active, row.events, row.promotedCommentaryIds])
  const traceSummary = useMemo(() => {
    let latestTool: Event | undefined
    let latestThought: Event | undefined
    let canonicalDiff: Event | null = null
    for (const event of displayEvents) {
      if (event.type === 'tool_started' || event.type === 'tool_finished') {
        latestTool = event
      } else if (event.type === 'reasoning_summary' || event.type === 'reasoning_text' || event.type === 'reasoning_delta') {
        latestThought = event
      } else if (event.type === 'code_diff') {
        canonicalDiff = event
      }
    }
    const counts = summarizeTraceCounts(
      loadedEvents ? mergeTraceEvents(row.events, loadedEvents) : row.events,
      displayEvents,
      { includeReasoning: true, includeCommentary: includeCommentary || !row.active },
    )
    return {
      canonicalDiff,
      preview: reasoningTracePreview(latestThought?.text) || toolTraceHeadline(latestTool),
      thoughtCount: counts.thoughtCount,
      toolCount: counts.toolCount,
    }
  }, [displayEvents, includeCommentary, loadedEvents, row.active, row.events])
  // Closed traces only need the one-pass summary above. Deferring the bounded
  // detail window avoids repeatedly filtering large lazy-loaded traces while
  // their recycled disclosure is collapsed.
  const detailWindow = useMemo(() => {
    if (!open) return null
    const traceEvents = displayEvents.filter(event => event.type !== 'raw_event')
    const renderWindow = loadedEvents
      ? selectTraceDetailRenderEvents(traceEvents)
      : { events: traceEvents.slice(-TRACE_EVENT_LIMIT), limited: traceEvents.length > TRACE_EVENT_LIMIT }
    return { ...renderWindow, hiddenCount: traceEvents.length - renderWindow.events.length }
  }, [displayEvents, loadedEvents, open])
  const visibleTraceEvents = detailWindow?.events ?? []
  const hiddenTraceEvents = detailWindow?.hiddenCount ?? 0
  const traceItems = useMemo(
    () => open ? buildMobileTraceItems(visibleTraceEvents) : [],
    [open, visibleTraceEvents],
  )
  const structuredDiff = useMemo(
    () => traceSummary.canonicalDiff ? null : summarizeStructuredToolDiff(displayEvents),
    [displayEvents, traceSummary.canonicalDiff],
  )
  const hasDiff = Boolean(traceSummary.canonicalDiff || structuredDiff?.filesChanged)
  const { preview, thoughtCount, toolCount } = traceSummary
  const metadata = [
    toolCount ? `${toolCount} ${toolCount === 1 ? 'tool' : 'tools'}` : '',
    thoughtCount ? `${thoughtCount} thinking ${thoughtCount === 1 ? 'summary' : 'summaries'}` : '',
    row.stoppedAt ? 'Stopped' : '',
  ].filter(Boolean).join(' · ')
  const toggleLabel = open ? 'Hide details' : 'Show details'
  const openReview = () => {
    if (!runId) return
    const fallback = reviewFallbackForEvents(profileGeneration, sessionId, runId, displayEvents)
    if (fallback) registerCodeReviewFallback(fallback)
    onReview(runId)
  }
  const showMore = async () => {
    if (!runId || loadingMoreRef.current) return
    const generation = loadGeneration.current
    const cursor = nextAfter
    loadingMoreRef.current = true
    setLoadingMore(true)
    setLoadError(null)
    try {
      const page = await loadRunTrace(sessionId, runId, traceAnchor, cursor, 160, profileGeneration)
      const current = useAppStore.getState()
      if (
        generation !== loadGeneration.current
        || current.profileGeneration !== profileGeneration
        || current.selectedSessionId !== sessionId
      ) return
      const nextCursor = page.next_after ?? cursor
      const bounded = boundLoadedTraceEvents(mergeTraceEvents(loadedEvents ?? [], page.events))
      setLoadedEvents(bounded.events)
      setNextAfter(nextCursor)
      setDetailLimited(bounded.limited)
      setHasMore(page.has_more && nextCursor > cursor && !bounded.limited)
    } catch (error) {
      const current = useAppStore.getState()
      if (
        generation !== loadGeneration.current
        || current.profileGeneration !== profileGeneration
        || current.selectedSessionId !== sessionId
      ) return
      setLoadError(error instanceof Error ? error.message : String(error))
    } finally {
      if (generation === loadGeneration.current) {
        loadingMoreRef.current = false
        setLoadingMore(false)
      }
    }
  }
  const showLess = () => {
    loadGeneration.current += 1
    setLoadedEvents(null)
    setNextAfter(0)
    setHasMore(true)
    setLoadingMore(false)
    loadingMoreRef.current = false
    setLoadError(null)
    setDetailLimited(false)
  }
  const toggleOpen = () => {
    const nextOpen = !open
    setOpen(nextOpen)
    onTraceExpanded?.(scrollRowKey ?? row.key, nextOpen)
  }
  return (
    <View style={styles.traceWrap}>
      <Pressable
        accessibilityRole="button"
        accessibilityLabel={`Reasoning trace. ${metadata || 'Activity details'}. ${toggleLabel}.`}
        accessibilityState={{ expanded: open }}
        onPress={toggleOpen}
        style={[styles.traceHeader, { backgroundColor: colors.raised, borderColor: colors.border }]}
      >
        {open ? <ChevronDown size={15} color={colors.muted} /> : <ChevronRight size={15} color={colors.muted} />}
        <Code2 size={14} color={colors.muted} />
        <View style={styles.traceHeading}>
          <View style={styles.traceHeadingMeta}>
            <Text style={[styles.traceTitle, { color: colors.text }]}>Reasoning trace</Text>
            {metadata ? <Text style={[styles.traceMeta, { color: colors.muted }]} numberOfLines={1}>{metadata}</Text> : null}
          </View>
          {!open && preview ? <Text style={[styles.traceHeadline, { color: colors.muted }]} numberOfLines={4}>{preview}</Text> : null}
        </View>
        <Text style={[styles.traceAction, { color: colors.blue }]}>{toggleLabel}</Text>
        {hasDiff && runId ? <Pressable
          accessibilityRole="button"
          accessibilityLabel="Review code changes"
          onPress={event => {
            event.stopPropagation()
            openReview()
          }}
          style={[styles.review, { backgroundColor: colors.surface }]}
        ><Text style={{ color: colors.blue, fontSize: 11, fontWeight: '700' }}>Review</Text></Pressable> : null}
      </Pressable>
      {historicalSubagents.length ? (
        <View style={styles.traceSubagents}>
          <SubagentRows key={row.key} agents={historicalSubagents} now={0} runLive={false} />
        </View>
      ) : null}
      {traceSummary.canonicalDiff && runId ? <CodeChangesCard event={traceSummary.canonicalDiff} onOpen={openReview} /> : null}
      {open ? <View style={[styles.traceBody, { borderColor: colors.border }]}>
        {hiddenTraceEvents ? <Text style={[styles.traceHidden, { color: colors.muted }]}>{hiddenTraceEvents} older trace updates hidden</Text> : null}
        {traceItems.map(item => {
          if (item.kind === 'tool') return <TraceToolRow key={item.key} entry={item} />
          const { event } = item
          const isReasoning = event.type === 'reasoning_summary' || event.type === 'reasoning_text' || event.type === 'reasoning_delta'
          const text = boundedTraceText(event)
          return <View key={item.key} style={styles.traceEvent}>
            {isReasoning
              ? <Sparkles size={13} color={colors.blue} />
              : <Code2 size={13} color={colors.blue} />}
            <View style={styles.traceEventBody}>
              <Text style={[styles.traceEventType, { color: colors.muted }]}>{event.type === 'reasoning_summary'
                ? event.phase === 'commentary' ? 'Agent update' : 'Thinking summary'
                : event.type === 'reasoning_text' || event.type === 'reasoning_delta'
                  ? 'Thinking'
                  : event.type.replaceAll('_', ' ')}</Text>
              {text.trim()
                ? isReasoning
                  ? <MarkdownContent value={text} sourceSessionId={sessionId} fontScale={fontScale} />
                  : <View style={styles.traceCode}>
                    <Text selectable style={[styles.traceText, styles.traceCodeText, { color: colors.text }]}>{text}</Text>
                    <CopyTextButton text={text} label="Copy" testID="trace-text-copy" />
                  </View>
                : null}
            </View>
          </View>
        })}
        {runId ? <View style={styles.traceDetailActions}>
          {loadedEvents != null ? <>
            {!detailLimited ? <Pressable
              testID={`trace-show-more-${row.key}`}
              accessibilityRole="button"
              accessibilityLabel={hasMore ? 'Load more reasoning trace' : 'Check for newer reasoning trace'}
              accessibilityState={{ disabled: loadingMore, busy: loadingMore }}
              disabled={loadingMore}
              onPress={() => void showMore()}
              style={[styles.traceDetailAction, { borderColor: colors.border, backgroundColor: colors.raised }]}
            >
              {loadingMore ? <ActivityIndicator size="small" color={colors.blue} /> : null}
              <Text style={[styles.traceDetailActionText, { color: colors.blue }]}>{hasMore ? 'Load more activity' : 'Check for newer activity'}</Text>
            </Pressable> : null}
            {loadedEvents.length || detailLimited ? <Pressable
                testID={`trace-show-less-${row.key}`}
                accessibilityRole="button"
                accessibilityLabel="Use compact reasoning trace"
                onPress={showLess}
                style={[styles.traceDetailAction, { borderColor: colors.border, backgroundColor: colors.raised }]}
              >
                <Text style={[styles.traceDetailActionText, { color: colors.blue }]}>Use compact trace</Text>
              </Pressable> : null}
          </> : <Pressable
                testID={`trace-show-more-${row.key}`}
                accessibilityRole="button"
                accessibilityLabel="Load available reasoning trace"
                accessibilityState={{ disabled: loadingMore, busy: loadingMore }}
                disabled={loadingMore}
                onPress={() => void showMore()}
                style={[styles.traceDetailAction, { borderColor: colors.border, backgroundColor: colors.raised }]}
              >
                {loadingMore ? <ActivityIndicator size="small" color={colors.blue} /> : null}
                <Text style={[styles.traceDetailActionText, { color: colors.blue }]}>Load available activity</Text>
              </Pressable>}
          {loadError ? <View accessibilityRole="alert" style={styles.traceDetailError}><AlertTriangle size={13} color={colors.red} /><Text style={[styles.traceDetailErrorText, { color: colors.red }]}>{loadError}</Text></View> : null}
          {detailLimited || (detailWindow?.limited && loadedEvents != null)
            ? <Text style={[styles.traceDetailLimitText, { color: colors.muted }]}>Trace detail is bounded to keep this chat responsive.</Text>
            : null}
        </View> : null}
      </View> : null}
    </View>
  )
}

function TraceToolRow({ entry }: { entry: MobileTraceToolEntry }) {
  const colors = usePalette()
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const loadBlobText = useAppStore(state => state.loadBlobText)
  const [open, setOpen] = useRecyclingState(false, [entry.key])
  const [loadedBlob, setLoadedBlob] = useRecyclingState<{ text: string; truncated: boolean } | null>(null, [profileGeneration, entry.key])
  const [loadingBlob, setLoadingBlob] = useRecyclingState(false, [profileGeneration, entry.key])
  const [blobError, setBlobError] = useRecyclingState<string | null>(null, [profileGeneration, entry.key])
  const name = traceToolName(entry)
  const status = traceToolStatus(entry)
  const hasDetails = traceToolHasDetails(entry)
  const statusColor = status.tone === 'error'
    ? colors.red
    : status.tone === 'success'
      ? colors.green
      : status.tone === 'running'
        ? colors.blue
        : colors.muted
  const input = open && hasDetails ? traceToolInputText(entry) : ''
  const outputBlob = open && hasDetails ? traceToolOutputBlob(entry) : null
  const previewOutput = open && hasDetails ? traceToolOutputText(entry) : ''
  const output = loadedBlob?.text ?? previewOutput
  const handleLoadFullBlob = async () => {
    if (!outputBlob || loadingBlob) return
    setLoadingBlob(true)
    setBlobError(null)
    try {
      const result = await loadBlobText(outputBlob.sha256, profileGeneration)
      setLoadedBlob(result)
    } catch (error) {
      setBlobError(error instanceof Error ? error.message : 'Could not load full output')
    } finally {
      setLoadingBlob(false)
    }
  }
  const headerContent = <>
    <Wrench size={13} color={colors.orange} />
    <Text style={[styles.traceToolName, { color: colors.text }]} numberOfLines={1}>{name}</Text>
    <Text style={[styles.traceToolStatus, { color: statusColor }]}>{status.label}</Text>
    {hasDetails ? (open ? <ChevronDown size={13} color={colors.muted} /> : <ChevronRight size={13} color={colors.muted} />) : null}
  </>
  return <View style={styles.traceToolRow}>
    {hasDetails ? <Pressable
      testID={`trace-tool-${entry.key}`}
      accessibilityRole="button"
      accessibilityLabel={`${name}. ${status.label}. ${open ? 'Hide tool details' : 'Show tool details'}.`}
      accessibilityState={{ expanded: open }}
      onPress={() => setOpen(value => !value)}
      style={({ pressed }) => [
        styles.traceToolHeader,
        { backgroundColor: colors.raised, borderColor: colors.border, opacity: pressed ? 0.72 : 1 },
      ]}
    >{headerContent}</Pressable> : <View
      testID={`trace-tool-${entry.key}`}
      style={[styles.traceToolHeader, { backgroundColor: colors.raised, borderColor: colors.border }]}
    >{headerContent}</View>}
    {open && hasDetails ? <View style={[styles.traceToolBody, { borderColor: colors.border, backgroundColor: colors.surface }]}>
      {input ? <View style={styles.traceToolSection}>
        <Text style={[styles.traceToolSectionLabel, { color: colors.muted }]}>Input</Text>
        <View style={styles.traceCode}>
          <Text selectable style={[styles.traceText, styles.traceCodeText, { color: colors.text }]}>{input}</Text>
          <CopyTextButton text={input} label="Copy" testID="trace-text-copy" />
        </View>
      </View> : null}
      {output ? <View style={[styles.traceToolSection, input ? { borderTopColor: colors.border, borderTopWidth: StyleSheet.hairlineWidth, paddingTop: 7 } : null]}>
        <Text style={[styles.traceToolSectionLabel, { color: colors.muted }]}>Result</Text>
        <View style={styles.traceCode}>
          <Text selectable style={[styles.traceText, styles.traceCodeText, { color: colors.text }]}>{output}</Text>
          <CopyTextButton text={output} label="Copy" testID="trace-text-copy" />
        </View>
        {outputBlob && !loadedBlob ? <View style={styles.traceDetailActions}>
          <Pressable
            testID={`trace-tool-load-blob-${entry.key}`}
            accessibilityRole="button"
            accessibilityLabel={`Load full tool output (${formatBlobByteSize(outputBlob.byte_size)})`}
            accessibilityState={{ disabled: loadingBlob, busy: loadingBlob }}
            disabled={loadingBlob}
            onPress={() => void handleLoadFullBlob()}
            style={[styles.traceDetailAction, { borderColor: colors.border, backgroundColor: colors.raised }]}
          >
            {loadingBlob ? <ActivityIndicator size="small" color={colors.blue} /> : null}
            <Text style={[styles.traceDetailActionText, { color: colors.blue }]}>
              {loadingBlob ? 'Loading full output…' : `Load full output (${formatBlobByteSize(outputBlob.byte_size)})`}
            </Text>
          </Pressable>
          {blobError ? <View accessibilityRole="alert" style={styles.traceDetailError}><AlertTriangle size={13} color={colors.red} /><Text style={[styles.traceDetailErrorText, { color: colors.red }]}>{blobError}</Text></View> : null}
        </View> : null}
        {loadedBlob?.truncated ? <Text style={[styles.traceDetailLimitText, { color: colors.muted }]}>Output truncated to keep this chat responsive.</Text> : null}
      </View> : null}
    </View> : null}
  </View>
}

function ProgressRowView({ row, sessionId, fontScale }: { row: Extract<TimelineRow, { kind: 'progress' }>; sessionId: string; fontScale: number }) {
  const colors = usePalette()
  const commentary = row.events.filter(event => event.phase === 'commentary')
  const latest = commentary.at(-1)
  const latestAnnouncement = latest
    ? reasoningTraceHeadline(latest.text?.trim() || '')
    : 'Working'
  return <View
    testID="trace-live-updates"
    accessible
    accessibilityRole="text"
    accessibilityLabel={`Live agent progress. ${latestAnnouncement}`}
    accessibilityLiveRegion="polite"
    style={[styles.progressWrap, { borderColor: colors.border, backgroundColor: colors.raised }]}
  >
    {row.hiddenCount > 0 ? <Text style={[styles.progressMeta, { color: colors.muted }]}>
      {row.hiddenCount} earlier live {row.hiddenCount === 1 ? 'update' : 'updates'} hidden while this turn is active
    </Text> : null}
    {commentary.map((event, index) => <ProgressLineView
      key={event.id}
      event={event}
      sessionId={sessionId}
      first={index === 0}
      fontScale={fontScale}
    />)}
  </View>
}

const ProgressLineView = memo(function ProgressLineView({ event, sessionId, first, fontScale }: { event: Event; sessionId: string; first: boolean; fontScale: number }) {
  const colors = usePalette()
  return <View
    testID={`trace-live-update-${event.id}`}
    style={[styles.progressItem, !first && { borderTopColor: colors.border, borderTopWidth: StyleSheet.hairlineWidth }]}
  >
    {/* Complete, like the desktop's live commentary: a reader follows the turn here, not in the trace. */}
    <MarkdownContent value={event.text?.trim() || ''} sourceSessionId={sessionId} fontScale={fontScale} />
  </View>
})

function MediaRowView({ row, sessionId }: { row: Extract<TimelineRow, { kind: 'media' }>; sessionId: string }) {
  const colors = usePalette()
  return <View style={[styles.mediaRow, { borderColor: colors.border, backgroundColor: colors.surface }]}><Text style={[styles.mediaTitle, { color: colors.text }]}>Files & media <Text style={{ color: colors.muted }}>{row.files.length}</Text></Text><MediaGrid files={row.files} sessionId={sessionId} ownerKey={row.key} /></View>
}

function JobRowView({ row, sessionId, onReview, fontScale, onTraceExpanded }: { row: Extract<TimelineRow, { kind: 'job' }>; sessionId: string; onReview: (runId: string) => void; fontScale: number; onTraceExpanded?: (rowKey: string, expanded: boolean) => void }) {
  const colors = usePalette()
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const loadJobRuns = useAppStore(state => state.loadJobRuns)
  const [open, setOpen] = useRecyclingState(false, [profileGeneration, row.key, sessionId])
  const [showHistory, setShowHistory] = useRecyclingState(false, [profileGeneration, row.key, sessionId])
  const [loadedHistory, setLoadedHistory] = useState<Extract<TimelineRow, { kind: 'job' }>['events']>([])
  const [historyLoaded, setHistoryLoaded] = useState(false)
  const [historySupported, setHistorySupported] = useState<boolean | null>(null)
  const [historyLoading, setHistoryLoading] = useState(false)
  const [historyError, setHistoryError] = useState<string | null>(null)
  const [historyHasMore, setHistoryHasMore] = useState(false)
  const [historyNextBefore, setHistoryNextBefore] = useState<number | null>(null)
  const [historyTotal, setHistoryTotal] = useState<number | null>(null)
  const historyGeneration = useRef(0)
  const selection = useMemo(() => jobDisplaySelection(row.events), [row.events])
  const latest = selection.latest ?? row.events.at(-1)!
  const latestSource = selection.latestSource ?? latest
  const presentation = useMemo(() => jobResultPresentation(latest), [latest])
  const latestStatusSource = useMemo(() => latestJobStatusEvent(row.events) ?? latest, [latest, row.events])
  const latestStatus = useMemo(() => jobRunStatus(latestStatusSource), [latestStatusSource])
  // A standalone run's own chat: the sidebar lists it only while it is the open chat, so this button is how the user opens it.
  const runSessionId = String(latestStatusSource.run_session_id || latestSource.run_session_id || '').trim()
  const statusSpecificRunId = String(
    latestStatusSource.job_status_run_id
    || latestStatusSource.job_latest_status_run_id
    || latestStatusSource.run_id
    || ''
  ).trim()
  const traceRunId = latestStatus.label === 'Deferred'
    ? statusSpecificRunId
    : statusSpecificRunId || String(latestStatusSource.job_latest_run_id || '').trim()
  const latestRunTrace = useMemo(
    () => traceRunId
      ? normalizeTraceReasoningEvents(row.events.filter(event => (
          event.run_id === traceRunId
          && ['reasoning_summary', 'reasoning_text', 'reasoning_delta', 'tool_started', 'tool_finished', 'code_diff'].includes(event.type)
        )))
      : [],
    [row.events, traceRunId],
  )
  const latestRunTraceAnchor = useMemo(() => {
    if (!traceRunId) return 0
    const runScoped = row.events.filter(event => event.run_id === traceRunId)
    return runScoped.length ? Math.max(...runScoped.map(event => event.seq)) : 0
  }, [row.events, traceRunId])
  const latestRunTraceRow = useMemo<Extract<TimelineRow, { kind: 'trace' }> | null>(
    () => traceRunId ? {
      kind: 'trace',
      key: `${row.key}:${jobRunIdentity(latestStatusSource) ?? `run:${traceRunId}:anchor:${latestRunTraceAnchor}`}:trace`,
      seq: latestRunTrace[0]?.seq ?? latestRunTraceAnchor,
      events: latestRunTrace,
      promotedCommentaryIds: [],
      runId: traceRunId,
      active: latestStatus.tone === 'running',
      // The run's own backend, as the projection gives a turn's trace; its start and end are on the card.
      backend: row.events.find(event => event.run_id === traceRunId && event.backend)?.backend,
    } : null,
    [latestRunTrace, latestRunTraceAnchor, latestStatus.tone, latestStatusSource, row.events, row.key, traceRunId],
  )
  const runCount = useMemo(() => jobRunCount(row.events), [row.events])
  const excludedRunIdentities = useMemo(
    () => new Set(
      [jobRunIdentity(latestStatusSource), jobRunIdentity(latestSource)]
        .filter((value): value is string => Boolean(value)),
    ),
    [latestSource, latestStatusSource],
  )
  const jobId = useMemo(
    () => {
      for (const event of row.events) {
        const candidate = String(event.job_id || event.job?.id || '').trim()
        if (candidate) return candidate
      }
      return null
    },
    [row.events],
  )
  const bundledHistory = useMemo(
    () => mergeJobHistoryEvents([...selection.previous].reverse()).filter(event => {
      const identity = jobRunIdentity(event)
      return event.id !== latestSource.id && (!identity || !excludedRunIdentities.has(identity))
    }).slice(0, 20),
    [excludedRunIdentities, latestSource.id, selection.previous],
  )
  const history = useMemo(
    () => mergeJobHistoryEvents(loadedHistory, bundledHistory).filter(event => {
      const identity = jobRunIdentity(event)
      return event.id !== latestSource.id && (!identity || !excludedRunIdentities.has(identity))
    }),
    [bundledHistory, excludedRunIdentities, latestSource.id, loadedHistory],
  )
  const excludedCount = Math.max(1, excludedRunIdentities.size)
  const totalRunCount = Math.max(runCount, historyTotal ?? 0)
  const displayRunCount = totalRunCount || 1
  const previousRunCount = Math.max(
    history.length,
    bundledHistory.length,
    Math.max(0, totalRunCount - excludedCount),
  )
  const loadableJobId = canQueryScheduledJobHistory(jobId) ? jobId : null
  const canLoadHistory = loadableJobId !== null

  useEffect(() => {
    historyGeneration.current += 1
    setLoadedHistory([])
    setHistoryLoaded(false)
    setHistorySupported(null)
    setHistoryLoading(false)
    setHistoryError(null)
    setHistoryHasMore(false)
    setHistoryNextBefore(null)
    setHistoryTotal(null)
    return () => { historyGeneration.current += 1 }
  }, [jobId, profileGeneration, row.key, sessionId])

  const loadHistory = async (beforeSeq: number | null, replace: boolean) => {
    if (!loadableJobId || historyLoading) return
    const generation = ++historyGeneration.current
    setHistoryLoading(true)
    setHistoryError(null)
    try {
      const page = await loadJobRuns(sessionId, loadableJobId, beforeSeq, 20, profileGeneration)
      if (
        generation !== historyGeneration.current
        || useAppStore.getState().profileGeneration !== profileGeneration
        || useAppStore.getState().selectedSessionId !== sessionId
      ) return
      setLoadedHistory(current => replace ? page.runs : mergeJobHistoryEvents(current, page.runs))
      setHistoryLoaded(true)
      setHistorySupported(page.supported)
      setHistoryHasMore(page.supported && page.has_more)
      setHistoryNextBefore(page.next_before)
      if (page.supported) setHistoryTotal(page.total)
    } catch (error) {
      if (generation !== historyGeneration.current) return
      setHistoryLoaded(true)
      setHistoryError(error instanceof Error ? error.message : String(error))
    } finally {
      if (generation === historyGeneration.current) setHistoryLoading(false)
    }
  }
  const toggleHistory = () => {
    const next = !showHistory
    setShowHistory(next)
    if (next && !historyLoaded) void loadHistory(null, true)
  }

  return <View style={[styles.job, { borderColor: colors.orange, backgroundColor: colors.amberSurface }]}>
    <Pressable
      testID={`job-latest-status-${jobId ?? latestSource.id}`}
      accessibilityRole="button"
      accessibilityLabel="Latest scheduled job status"
      accessibilityState={{ expanded: open }}
      onPress={() => setOpen(value => !value)}
      style={styles.jobDisclosure}
    >
      <View style={styles.jobHeader}>
        <Clock3 size={16} color={colors.orange} />
        <View style={styles.jobHeading}><Text style={[styles.jobTitle, { color: colors.text }]}>Latest Job Status</Text><Text style={[styles.jobMeta, { color: colors.muted }]} numberOfLines={1}>{row.title} · {displayRunCount} {displayRunCount === 1 ? 'run' : 'runs'} · {formatDateTime(latestStatusSource.ts || latest.ts)}</Text></View>
        <JobStatusPill status={latestStatus} />
        {open ? <ChevronDown size={15} color={colors.muted} /> : <ChevronRight size={15} color={colors.muted} />}
      </View>
      {!open ? <Text style={[styles.jobText, { color: colors.text }]} numberOfLines={2}>{presentation.preview}</Text> : null}
    </Pressable>
    {open
      ? presentation.structured
        ? <Text selectable style={[styles.jobStructuredText, { color: colors.text }]}>{presentation.detail}</Text>
        : <MarkdownContent value={presentation.detail} fontScale={fontScale} />
      : null}
    {runSessionId ? <Pressable testID={`job-open-run-chat-${jobId ?? latestSource.id}`} accessibilityRole="button" accessibilityLabel={latestStatus.tone === 'running' ? 'Running in its own chat. Open run chat' : 'Open run chat'} onPress={() => void useAppStore.getState().selectSession(runSessionId, profileGeneration)} style={styles.jobHistoryToggle}><ChevronRight size={14} color={colors.blue} /><Text style={[styles.jobHistoryAction, { color: colors.blue }]}>{latestStatus.tone === 'running' ? 'Running in its own chat · Open' : 'Open run chat'}</Text></Pressable> : null}
    {latestRunTraceRow ? <TraceRowView row={latestRunTraceRow} sessionId={sessionId} onReview={onReview} fontScale={fontScale} anchorSeq={latestRunTraceAnchor} includeCommentary onTraceExpanded={onTraceExpanded} scrollRowKey={row.key} /> : null}
    {canLoadHistory ? <View style={[styles.jobHistory, { borderTopColor: colors.border }]}>
      <Pressable
        testID={`job-previous-runs-${loadableJobId}`}
        accessibilityRole="button"
        accessibilityLabel={previousRunCount > 0 ? `Previous runs ${previousRunCount}` : 'Previous runs'}
        accessibilityState={{ expanded: showHistory }}
        onPress={toggleHistory}
        style={styles.jobHistoryToggle}
      >
        {showHistory ? <ChevronDown size={14} color={colors.muted} /> : <ChevronRight size={14} color={colors.muted} />}
        <Text style={[styles.jobHistoryTitle, { color: colors.text }]}>Previous runs</Text>
        {previousRunCount > 0 ? <Text style={[styles.jobHistoryCount, { color: colors.muted }]}>{previousRunCount.toLocaleString()}</Text> : null}
      </Pressable>
      {showHistory ? <View style={styles.jobHistoryBody}>
        {history.map(event => <JobHistoryRun key={jobRunIdentity(event) ?? event.id} event={event} sessionId={sessionId} onReview={onReview} fontScale={fontScale} onTraceExpanded={onTraceExpanded} scrollRowKey={row.key} />)}
        {historyLoading ? <View style={styles.jobHistoryStatus}><ActivityIndicator size="small" color={colors.orange} /><Text style={[styles.jobHistoryStatusText, { color: colors.muted }]}>Loading run history…</Text></View> : null}
        {!historyLoading && historyError ? <View style={styles.jobHistoryStatus}><AlertTriangle size={13} color={colors.red} /><Text style={[styles.jobHistoryStatusText, { color: colors.red }]}>{historyError}</Text><Pressable accessibilityRole="button" accessibilityLabel="Retry loading previous runs" onPress={() => void loadHistory(historyNextBefore, loadedHistory.length === 0)} style={styles.jobHistoryRetry}><Text style={[styles.jobHistoryAction, { color: colors.blue }]}>Retry</Text></Pressable></View> : null}
        {!historyLoading && historySupported === false && previousRunCount > history.length ? <Text style={[styles.jobHistoryStatusText, { color: colors.muted }]}>Showing {history.length} recent {history.length === 1 ? 'run' : 'runs'} saved with this chat. Update the server to load all {previousRunCount.toLocaleString()} previous runs.</Text> : null}
        {!historyLoading && historySupported !== false && historyHasMore && historyNextBefore != null ? <Pressable testID={`job-load-older-runs-${loadableJobId}`} accessibilityRole="button" accessibilityLabel="Load older scheduled runs" onPress={() => void loadHistory(historyNextBefore, false)} style={[styles.jobHistoryMore, { borderColor: colors.border, backgroundColor: colors.raised }]}><Text style={[styles.jobHistoryAction, { color: colors.blue }]}>Load older runs</Text></Pressable> : null}
        {!historyLoading && !historyError && history.length === 0 ? <Text style={[styles.jobHistoryStatusText, { color: colors.muted }]}>No prior run output was returned.</Text> : null}
      </View> : null}
    </View> : null}
  </View>
}

function JobHistoryRun({ event, sessionId, onReview, fontScale, onTraceExpanded, scrollRowKey }: { event: Extract<TimelineRow, { kind: 'job' }>['events'][number]; sessionId: string; onReview: (runId: string) => void; fontScale: number; onTraceExpanded?: (rowKey: string, expanded: boolean) => void; scrollRowKey: string }) {
  const colors = usePalette()
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const [open, setOpen] = useRecyclingState(false, [jobRunIdentity(event) ?? event.id])
  const runSessionId = event.run_session_id?.trim()
  const presentation = useMemo(() => jobResultPresentation(event), [event])
  const status = useMemo(() => jobRunStatus(event, presentation), [event, presentation])
  const traceRow = useMemo<Extract<TimelineRow, { kind: 'trace' }> | null>(() => {
    const runId = event.run_id?.trim()
    return runId ? {
      kind: 'trace',
      key: `job-history:${jobRunIdentity(event) ?? event.id}:trace`,
      seq: event.seq,
      events: [],
      promotedCommentaryIds: [],
      runId,
      active: false,
      backend: event.backend,
    } : null
  }, [event])
  return <View style={[styles.jobHistoryRun, { borderColor: colors.border, backgroundColor: colors.surface }]}>
    <Pressable
      accessibilityRole="button"
      accessibilityLabel={`Scheduled run ${formatDateTime(event.ts)}`}
      accessibilityState={{ expanded: open }}
      onPress={() => setOpen(value => !value)}
      style={styles.jobHistoryRunHeader}
    >
      <View style={styles.jobHistoryRunText}>
        <Text style={[styles.jobPreviousMeta, { color: colors.muted }]}>{formatDateTime(event.ts)}</Text>
        <Text style={[styles.jobPreviousText, { color: colors.text }]} numberOfLines={2}>{presentation.preview}</Text>
      </View>
      <JobStatusPill status={status} compact />
      {open ? <ChevronDown size={13} color={colors.muted} /> : <ChevronRight size={13} color={colors.muted} />}
    </Pressable>
    {open ? <View style={[styles.jobHistoryRunBody, { borderTopColor: colors.border }]}>
      {runSessionId ? <Pressable testID={`job-history-open-run-chat-${jobRunIdentity(event) ?? event.id}`} accessibilityRole="button" accessibilityLabel="Open run chat" onPress={() => void useAppStore.getState().selectSession(runSessionId, profileGeneration)} style={styles.jobHistoryToggle}><ChevronRight size={14} color={colors.blue} /><Text style={[styles.jobHistoryAction, { color: colors.blue }]}>Open run chat</Text></Pressable> : null}
      {presentation.structured
        ? <Text selectable style={[styles.jobStructuredText, { color: colors.text }]}>{presentation.detail}</Text>
        : <MarkdownContent value={presentation.detail} fontScale={fontScale} />}
      {traceRow ? <TraceRowView row={traceRow} sessionId={sessionId} onReview={onReview} fontScale={fontScale} anchorSeq={event.seq} includeCommentary onTraceExpanded={onTraceExpanded} scrollRowKey={scrollRowKey} /> : null}
    </View> : null}
  </View>
}

function JobStatusPill({ status, compact = false }: { status: ReturnType<typeof jobRunStatus>; compact?: boolean }) {
  const colors = usePalette()
  const color = status.tone === 'error'
    ? colors.red
    : status.tone === 'completed'
      ? colors.green
      : status.tone === 'running'
        ? colors.blue
        : status.tone === 'stopped'
          ? colors.muted
          : colors.orange
  return <View style={[styles.jobStatusPill, compact && styles.jobStatusPillCompact, { borderColor: color, backgroundColor: `${color}18` }]}>
    <Text style={[styles.jobStatusPillText, compact && styles.jobStatusPillTextCompact, { color }]}>{status.label}</Text>
  </View>
}

const ROUTE_AUDIT_COPY = {
  created: { title: 'Chat route created', verb: 'Created' },
  updated: { title: 'Chat route updated', verb: 'Updated' },
  deleted: { title: 'Chat route removed', verb: 'Removed' },
} as const
const PROVIDER_INTERRUPTION_COPY = {
  steer: 'Claude’s earlier response was interrupted by a steering message. Historical record; not a new message.',
  stop: 'Claude’s earlier response was stopped. Historical record; not a new message.',
  unknown: 'Claude recorded an interruption. Its cause is not confirmed. Historical record; not a new message.',
} as const

/** Bodies stay on the Hub; the receipt carries only recipient labels and counts. */
export function teamMessageSentLabel(event: Event): string {
  const recipients = event.recipients ?? []
  const names = recipients.map(recipient => recipient.kind === 'all' ? 'Bulletin' : recipient.display_name).filter(Boolean)
  const destination = names.length <= 3 ? names.join(', ') : `${names.slice(0, 3).join(', ')} +${names.length - 3}`
  const isSkill = event.kind === 'skill'
  const allServers = event.destination === 'all_servers'
  const bulletin = !allServers && recipients.some(recipient => recipient.kind === 'all')
  const messageTitle = event.title?.trim()
  const subject = messageTitle ? `“${messageTitle}”` : isSkill ? 'a team skill' : 'a team message'
  const destinationText = bulletin ? ' to Bulletin'
    : allServers ? ' to all server inboxes'
      : destination ? ` to ${destination}` : ' through Team Network'
  return `${isSkill ? 'Published' : bulletin ? 'Broadcast' : 'Sent'} ${subject}${destinationText}`
}

function SystemRowView({ row, fontScale }: { row: Extract<TimelineRow, { kind: 'system' }>; fontScale: number }) {
  const colors = usePalette()
  const event = row.event
  const routeAudit = event.type === 'agent_handoff_route_created' ? 'created'
    : event.type === 'agent_handoff_route_updated' ? 'updated'
      : event.type === 'agent_handoff_route_deleted' ? 'deleted' : null
  const handoverArchived = event.type === 'agent_handoff_chat_archived'
  // Route aliases are protocol handles, not chat names. Keep the receipt's
  // original data intact and resolve its exact target only for presentation.
  const routeTargetTitle = useAppStore(state => (routeAudit || handoverArchived)
    ? liveChatTitle(state, event.target_session_id, event.target_title)
    : undefined)
  const [showDigest, setShowDigest] = useRecyclingState(false, [row.key])
  // A batch removed by Reload history leaves no mark; only a rewind is a point in the conversation.
  if (event.type === 'history_rewound' && event.reason === 'history_reload') return null
  if (event.type === 'history_rewound' || event.type === 'workspace_checkpoint_restored') {
    return <View testID={`lifecycle-${event.type}-${event.id}`} style={[styles.system, { backgroundColor: colors.surface, borderColor: colors.border }]}>
      <History size={16} color={colors.muted} />
      <View style={{ flex: 1 }}>
        <Text style={[styles.systemTitle, { color: colors.muted }]}>{event.type === 'history_rewound' ? 'Rewound to here' : 'Workspace restored to checkpoint'}</Text>
        <Text style={[styles.systemText, { color: colors.muted }]}>{formatDateTime(event.ts)}</Text>
      </View>
    </View>
  }
  const error = isTimelineError(event)
  const digest = isHandoffDigestEvent(event)
  const interruption = isImportedProviderInterruption(event)
  const generating = digest && !['handoff_digest_received', 'handoff_digest_sent', 'handoff_digest_error'].includes(event.type)
  const title = interruption ? 'Claude interruption'
    : handoverArchived ? 'Chat archived after handover'
      : routeAudit ? ROUTE_AUDIT_COPY[routeAudit].title
        : event.type === 'team_message_sent' ? 'Team Network'
          : event.type === 'provider_background_task_update' ? 'Claude background task'
            : digest ? digestStatusTitle(event) : timelineEventLabel(event.type)
  const text = interruption ? PROVIDER_INTERRUPTION_COPY[event.provider_origin.cause]
    : handoverArchived ? `Archived ${routeTargetTitle?.trim() || event.target_title?.trim() || 'another chat'}${event.handover_and_archive ? ' (handover and archive)' : ''}. You can restore it from Archived.`
      : routeAudit ? `${ROUTE_AUDIT_COPY[routeAudit].verb} approved chat route to ${routeTargetTitle?.trim() || event.target_title?.trim() || 'another chat'}.`
        : event.type === 'team_message_sent' ? teamMessageSentLabel(event)
          : digest ? digestStatusText(event) : messageText(event) || title
  const digestBody = event.type === 'handoff_digest_received' ? event.digest?.trim() : ''
  const accent = error ? colors.red : digest ? colors.orange : colors.blue
  return <View style={[styles.system, { backgroundColor: error ? colors.dangerSurface : digest ? colors.amberSurface : colors.surface, borderColor: accent }]}>
    {error ? <AlertTriangle size={16} color={accent} /> : generating ? <ActivityIndicator size="small" color={accent} style={styles.digestSpinner} /> : digest ? <Sparkles size={16} color={accent} /> : <Check size={16} color={accent} />}
    <View style={{ flex: 1 }}><Text style={[styles.systemTitle, { color: error ? colors.red : colors.muted }]}>{title}</Text><Text selectable style={[styles.systemText, { color: error ? colors.red : colors.text }]}>{text}</Text>{digestBody ? <><Pressable accessibilityRole="button" accessibilityLabel={showDigest ? 'Hide digest' : 'View digest'} accessibilityState={{ expanded: showDigest }} onPress={() => setShowDigest(value => !value)} style={styles.digestToggle}><Text style={{ color: colors.blue, fontSize: 12, fontWeight: '700' }}>{showDigest ? 'Hide digest' : 'View digest'}</Text></Pressable>{showDigest ? <MarkdownContent value={digestBody} fontScale={fontScale} /> : null}</> : null}</View>
  </View>
}

function ProviderInteractionAuditView({ row }: { row: Extract<TimelineRow, { kind: 'system' }> }) {
  const colors = usePalette()
  const [open, setOpen] = useRecyclingState(false, [row.key])
  const audit = useMemo(
    () => providerInteractionAuditSummary(row.events?.length ? row.events : [row.event]),
    [row.event, row.events],
  )
  const provider = row.key.split(':')[1] || 'provider'
  const providerName = `${provider.charAt(0).toUpperCase()}${provider.slice(1)}`
  const countLabel = [
    audit.requestCount ? `${audit.requestCount} ${audit.requestCount === 1 ? 'request' : 'requests'}` : '',
    audit.resolvedCount ? `${audit.resolvedCount} resolved` : '',
  ].filter(Boolean).join(' · ') || `${audit.entries.length} updates`
  return <View style={[styles.interactionAudit, { backgroundColor: colors.surface, borderColor: colors.blue }]}>
    <Pressable
      accessibilityRole="button"
      accessibilityLabel={`${providerName} request history, ${countLabel}`}
      accessibilityState={{ expanded: open }}
      onPress={() => setOpen(value => !value)}
      style={styles.interactionAuditHeader}
    >
      <History size={15} color={colors.blue} />
      <View style={styles.interactionAuditHeading}>
        <Text style={[styles.interactionAuditTitle, { color: colors.text }]}>{providerName} request history</Text>
        <Text style={[styles.interactionAuditCount, { color: colors.muted }]}>{countLabel}</Text>
      </View>
      <Text style={[styles.interactionAuditTime, { color: colors.muted }]}>{formatDateTime(row.event.ts)}</Text>
      {open ? <ChevronDown size={14} color={colors.muted} /> : <ChevronRight size={14} color={colors.muted} />}
    </Pressable>
    {open ? <View style={[styles.interactionAuditBody, { borderTopColor: colors.border }]}>
      <Text style={[styles.interactionAuditHelp, { color: colors.muted }]}>Current requests stay actionable in the approval panel. This is the compact audit history.</Text>
      {audit.entries.map(entry => <View key={entry.id} style={[styles.interactionAuditEntry, { borderTopColor: colors.border }]}>
        <View style={styles.interactionAuditEntryText}>
          <Text selectable style={[styles.interactionAuditEntryLabel, { color: colors.text }]}>{entry.label}</Text>
          <Text selectable style={[styles.interactionAuditEntryStatus, { color: entry.resolved ? colors.green : colors.orange }]}>{entry.status}</Text>
        </View>
        <Text style={[styles.interactionAuditEntryTime, { color: colors.muted }]}>{formatDateTime(entry.latest.ts)}</Text>
      </View>)}
    </View> : null}
  </View>
}

function CodexLifecycleRowView({ row, sessionId, fontScale }: { row: Extract<TimelineRow, { kind: 'system' }>; sessionId: string; fontScale: number }) {
  const colors = usePalette()
  const [open, setOpen] = useRecyclingState(false, [row.key])
  const event = row.event
  // A start marker with no completion is "Compacting" only while the chat is
  // still running; afterwards it is a historical start without a completion.
  const liveCompaction = useAppStore(state => isCompactionStartedEvent(event.type) && state.activeSessionIds.has(sessionId))
  const failed = codexLifecycleFailed(event)
  const detail = messageText(event).trim()
  const accent = failed ? colors.red : colors.blue
  const title = codexLifecycleTitle(event, liveCompaction)
  return <View style={[styles.lifecycle, { borderColor: accent, backgroundColor: failed ? colors.dangerSurface : colors.surface }]}>
    <Pressable
      accessibilityRole="button"
      accessibilityLabel={title}
      accessibilityState={{ expanded: open }}
      disabled={!detail}
      onPress={() => setOpen(value => !value)}
      style={styles.lifecycleSummary}
    >
      {failed ? <AlertTriangle size={14} color={accent} /> : liveCompaction ? <ActivityIndicator size="small" color={accent} style={styles.lifecycleSpinner} /> : <Sparkles size={14} color={accent} />}
      <Text style={[styles.lifecycleTitle, { color: failed ? colors.red : colors.text }]}>{title}</Text>
      <Text style={[styles.lifecycleTime, { color: colors.muted }]}>{formatDateTime(event.ts)}</Text>
      {detail ? open ? <ChevronDown size={14} color={colors.muted} /> : <ChevronRight size={14} color={colors.muted} /> : null}
    </Pressable>
    {open && detail ? <View style={[styles.lifecycleDetail, { borderTopColor: colors.border }]}><MarkdownContent value={detail} fontScale={fontScale} /></View> : null}
  </View>
}

function codexLifecycleTitle(event: Extract<TimelineRow, { kind: 'system' }>['event'], liveCompaction = false): string {
  if (event.type === 'codex_goal_budget_limited') return 'Goal budget reached'
  if (isCompactionStartedEvent(event.type)) return liveCompaction ? 'Compacting context…' : 'Context compaction started'
  if (isCompactionCompletedEvent(event.type)) return codexLifecycleFailed(event) ? 'Context compaction failed' : 'Context compacted'
  return timelineEventLabel(event.type)
}

/** Port of the desktop CodeChangesCard: one tap-through to the run's review. */
function CodeChangesCard({ event, onOpen }: { event: Event; onOpen: () => void }) {
  const colors = usePalette()
  const files = event.diff_files ?? []
  const fileCount = event.files_changed ?? files.length
  if (fileCount <= 0) return null
  const visibleFiles = files.slice(0, 3)
  const remainingFiles = Math.max(0, fileCount - visibleFiles.length)
  return <Pressable
    testID={`code-changes-${event.id}`}
    accessibilityRole="button"
    accessibilityLabel={`Review ${fileCount} edited ${fileCount === 1 ? 'file' : 'files'}`}
    onPress={onOpen}
    style={({ pressed }) => [styles.changesCard, { backgroundColor: colors.surface, borderColor: colors.border, opacity: pressed ? 0.7 : 1 }]}
  >
    <FileText size={17} color={colors.blue} />
    <View style={styles.changesBody}>
      <Text style={[styles.changesTitle, { color: colors.text }]}>Edited {fileCount} {fileCount === 1 ? 'file' : 'files'}</Text>
      {visibleFiles.length ? <Text style={[styles.changesFiles, { color: colors.muted }]} numberOfLines={1}>
        {visibleFiles.map(file => file.path.split(/[\\/]/).pop() || file.path).join(' · ')}{remainingFiles > 0 ? ` +${remainingFiles}` : ''}
      </Text> : null}
      <Text style={styles.changesStats}>
        <Text style={{ color: colors.green, fontWeight: '800' }}>+{event.additions ?? 0}</Text>
        {' '}
        <Text style={{ color: colors.red, fontWeight: '800' }}>−{event.deletions ?? 0}</Text>
      </Text>
    </View>
    <Text style={{ color: colors.blue, fontSize: 11, fontWeight: '800' }}>Review</Text>
  </Pressable>
}

function codexLifecycleFailed(event: Extract<TimelineRow, { kind: 'system' }>['event']): boolean {
  if (isTimelineError(event)) return true
  return isCompactionCompletedEvent(event.type)
    && typeof event.status === 'string'
    && event.status !== 'completed'
}

function digestStatusTitle(event: Extract<TimelineRow, { kind: 'system' }>['event']): string {
  if (event.type === 'handoff_digest_received') return 'Context Digest'
  if (event.type.endsWith('_sent')) return 'Digest Sent'
  if (event.type.endsWith('_error')) return 'Digest Failed'
  return 'Creating Digest'
}

function digestStatusText(event: Extract<TimelineRow, { kind: 'system' }>['event']): string {
  if (event.type === 'handoff_digest_received' || event.type.endsWith('_sent') || event.type.endsWith('_error')) {
    return messageText(event) || (event.type.endsWith('_sent') ? 'Context digest created and sent.' : 'Context digest generation failed.')
  }
  return 'Creating a context digest from this chat and sending it to the target chat.'
}

const styles = StyleSheet.create({
  messageWrap: { width: '100%', paddingHorizontal: 14 }, userAlign: { alignItems: 'flex-end' },
  message: { width: '100%', maxWidth: 940, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 14, paddingTop: 9, paddingBottom: 12 },
  metaRow: { minWidth: 0, minHeight: 40, flexDirection: 'row', alignItems: 'center', gap: 4 }, metaSpacer: { flex: 1, minWidth: 0 }, author: { flexShrink: 0, fontSize: 10, fontWeight: '700' }, time: { minWidth: 0, flexShrink: 1, fontSize: 10 }, feedback: { minWidth: 0, flexShrink: 1, fontSize: 10, fontWeight: '800' },
  fold: { alignSelf: 'flex-start', minHeight: 44, paddingHorizontal: 10, paddingVertical: 7, borderRadius: 5, borderWidth: StyleSheet.hairlineWidth, justifyContent: 'center' }, collapse: { alignSelf: 'flex-start', minHeight: 44, paddingVertical: 5, justifyContent: 'center' },
  traceWrap: { paddingHorizontal: 14 }, traceSubagents: { marginHorizontal: -14, marginTop: 6 }, traceHeader: { minHeight: 52, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 12, paddingVertical: 7, flexDirection: 'row', alignItems: 'center', gap: 7 },
  traceHeading: { flex: 1, minWidth: 0, gap: 3 }, traceHeadingMeta: { flexDirection: 'row', alignItems: 'baseline', gap: 7 }, traceTitle: { flexShrink: 0, fontSize: 12, fontWeight: '700' }, traceMeta: { flex: 1, minWidth: 0, fontSize: 10.5 }, traceHeadline: { fontSize: 10.5, lineHeight: 15 }, traceAction: { flexShrink: 0, fontSize: 10.5, fontWeight: '800' }, review: { minHeight: 44, borderRadius: 5, paddingHorizontal: 8, paddingVertical: 5, justifyContent: 'center' },
  traceBody: { marginHorizontal: 8, borderLeftWidth: StyleSheet.hairlineWidth, paddingVertical: 8, paddingLeft: 11, gap: 9 }, traceHidden: { fontSize: 10, fontWeight: '700' }, traceEvent: { flexDirection: 'row', gap: 8 }, traceEventBody: { flex: 1, minWidth: 0 }, traceEventType: { fontSize: 10, fontWeight: '700', textTransform: 'capitalize' }, traceText: { fontSize: 12, fontFamily: fonts.mono, lineHeight: 17, marginTop: 3 }, traceCode: { flexDirection: 'row', alignItems: 'flex-start', gap: 4 }, traceCodeText: { flex: 1, minWidth: 0 },
  traceToolRow: { gap: 5 },
  traceToolHeader: { minHeight: 38, borderRadius: 6, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 9, paddingVertical: 6, flexDirection: 'row', alignItems: 'center', gap: 7 },
  traceToolName: { flex: 1, minWidth: 0, fontSize: 12, fontWeight: '700' },
  traceToolStatus: { flexShrink: 0, fontSize: 10.5, fontWeight: '700' },
  traceToolBody: { borderRadius: 6, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 9, paddingVertical: 8, gap: 7 },
  traceToolSection: { gap: 2 },
  traceToolSectionLabel: { fontSize: 10, fontWeight: '700', textTransform: 'uppercase', letterSpacing: 0.3 },
  traceDetailActions: { gap: 7, paddingTop: 3 },
  traceDetailAction: { minHeight: 44, borderRadius: 6, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 10, flexDirection: 'row', alignItems: 'center', justifyContent: 'center', gap: 7 },
  traceDetailActionText: { fontSize: 11, fontWeight: '800' },
  traceDetailError: { minHeight: 32, flexDirection: 'row', alignItems: 'center', gap: 7 },
  traceDetailErrorText: { flex: 1, fontSize: 11, lineHeight: 15 },
  traceDetailLimitText: { fontSize: 10.5, lineHeight: 15 },
  progressWrap: { marginHorizontal: 14, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 12, paddingTop: 5, paddingBottom: 3, overflow: 'hidden' },
  progressMeta: { paddingTop: 5, paddingBottom: 3, fontSize: 10, fontWeight: '700' },
  progressItem: { paddingTop: 4, paddingBottom: 5 },
  mediaRow: { marginHorizontal: 14, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, padding: 10, gap: 10 }, mediaTitle: { fontSize: 12, fontWeight: '800' },
  job: { marginHorizontal: 14, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, padding: 12, gap: 9 },
  emergencyAcknowledge: { minHeight: 38, alignSelf: 'flex-start', borderRadius: 6, paddingHorizontal: 12, alignItems: 'center', justifyContent: 'center' },
  jobDisclosure: { gap: 9 },
  jobHeader: { minHeight: 44, flexDirection: 'row', alignItems: 'center', gap: 8 },
  jobHeading: { flex: 1, minWidth: 0 },
  jobTitle: { fontSize: 12, fontWeight: '800' },
  jobMeta: { fontSize: 10, marginTop: 2 },
  jobText: { fontSize: 14, lineHeight: 20 },
  jobStructuredText: { fontSize: 12, lineHeight: 17, fontFamily: fonts.mono },
  jobStatusPill: { flexShrink: 0, minHeight: 24, borderRadius: 12, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 8, alignItems: 'center', justifyContent: 'center' },
  jobStatusPillCompact: { minHeight: 21, borderRadius: 11, paddingHorizontal: 6 },
  jobStatusPillText: { fontSize: 10, fontWeight: '800' },
  jobStatusPillTextCompact: { fontSize: 9 },
  jobHistory: { borderTopWidth: StyleSheet.hairlineWidth, paddingTop: 7 },
  jobHistoryToggle: { minHeight: 44, flexDirection: 'row', alignItems: 'center', gap: 6 },
  jobHistoryTitle: { flex: 1, fontSize: 12, fontWeight: '800' },
  jobHistoryCount: { fontSize: 11, fontWeight: '700' },
  jobHistoryBody: { gap: 7, paddingBottom: 2 },
  jobHistoryRun: { borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, overflow: 'hidden' },
  jobHistoryRunHeader: { minHeight: 54, paddingHorizontal: 9, paddingVertical: 7, flexDirection: 'row', alignItems: 'center', gap: 7 },
  jobHistoryRunText: { minWidth: 0, flex: 1, gap: 2 },
  jobHistoryRunBody: { borderTopWidth: StyleSheet.hairlineWidth, paddingHorizontal: 10, paddingVertical: 9 },
  jobPreviousMeta: { fontSize: 9.5, fontWeight: '700' },
  jobPreviousText: { fontSize: 12.5, lineHeight: 17 },
  jobHistoryStatus: { minHeight: 44, flexDirection: 'row', alignItems: 'center', gap: 7, paddingHorizontal: 4 },
  jobHistoryStatusText: { flex: 1, fontSize: 11, lineHeight: 15 },
  jobHistoryAction: { fontSize: 11, fontWeight: '800' },
  jobHistoryRetry: { minWidth: 52, minHeight: 44, alignItems: 'center', justifyContent: 'center' },
  jobHistoryMore: { minHeight: 44, borderRadius: 6, borderWidth: StyleSheet.hairlineWidth, alignItems: 'center', justifyContent: 'center' },
  system: { marginHorizontal: 14, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, padding: 12, flexDirection: 'row', gap: 10 }, systemTitle: { fontSize: 10, fontWeight: '800', textTransform: 'capitalize' }, systemText: { fontSize: 13.5, lineHeight: 19, marginTop: 4 },
  interactionAudit: { marginHorizontal: 14, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, overflow: 'hidden' },
  interactionAuditHeader: { minHeight: 52, paddingHorizontal: 11, paddingVertical: 7, flexDirection: 'row', alignItems: 'center', gap: 7 },
  interactionAuditHeading: { flex: 1, minWidth: 0, gap: 2 },
  interactionAuditTitle: { fontSize: 11.5, fontWeight: '800' },
  interactionAuditCount: { fontSize: 10.5 },
  interactionAuditTime: { flexShrink: 0, fontSize: 9.5 },
  interactionAuditBody: { borderTopWidth: StyleSheet.hairlineWidth, paddingHorizontal: 12, paddingVertical: 9 },
  interactionAuditHelp: { fontSize: 10.5, lineHeight: 15, paddingBottom: 7 },
  interactionAuditEntry: { minHeight: 48, borderTopWidth: StyleSheet.hairlineWidth, flexDirection: 'row', alignItems: 'center', gap: 8, paddingVertical: 7 },
  interactionAuditEntryText: { flex: 1, minWidth: 0, gap: 2 },
  interactionAuditEntryLabel: { fontSize: 11.5, fontWeight: '700' },
  interactionAuditEntryStatus: { fontSize: 10.5, fontWeight: '700' },
  interactionAuditEntryTime: { flexShrink: 0, fontSize: 9.5 },
  lifecycle: { marginHorizontal: 14, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, overflow: 'hidden' },
  lifecycleSummary: { minHeight: 44, paddingHorizontal: 11, flexDirection: 'row', alignItems: 'center', gap: 7 },
  lifecycleTitle: { flex: 1, minWidth: 0, fontSize: 11.5, fontWeight: '800' }, lifecycleTime: { fontSize: 9.5 },
  lifecycleDetail: { borderTopWidth: StyleSheet.hairlineWidth, paddingHorizontal: 12, paddingVertical: 9 },
  lifecycleSpinner: { width: 14, height: 14 },
  changesCard: { marginTop: 7, minHeight: 56, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 12, paddingVertical: 8, flexDirection: 'row', alignItems: 'center', gap: 10 },
  changesBody: { flex: 1, minWidth: 0, gap: 2 }, changesTitle: { fontSize: 12, fontWeight: '800' }, changesFiles: { fontSize: 10.5 }, changesStats: { fontSize: 10.5 },
  digestSpinner: { width: 16, height: 16 },
  digestToggle: { alignSelf: 'flex-start', minHeight: 44, paddingTop: 8, paddingBottom: 4, justifyContent: 'center' },
})
