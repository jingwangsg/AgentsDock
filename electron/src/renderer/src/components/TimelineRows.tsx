import { getLocale, t } from '@shared/i18n'
import { useLocale } from '../lib/i18n'
import { errorMessage } from '../lib/provider-runtime'
import { legacyOutgoingDeliveryStatus, outgoingDeliveryStatus } from '../lib/cross-chat-delivery-status'
import { timelineCount, timelineEventLabel, timelineStatusLabel } from '../lib/timeline-labels'
import { memo, useCallback, useEffect, useId, useMemo, useRef, useState, type ClipboardEvent } from 'react'
import { AlertTriangle, Archive, Bot, Check, ChevronRight, Clock3, Code2, Copy, FileText, History, LoaderCircle, MessageSquareShare, Pencil, Pin, RotateCcw, Siren, Sparkles, Square, TerminalSquare, Wrench, X } from 'lucide-react'
import { compactToolOutputPreview, formatBlobByteSize, formatOutputBlobPreview, validOutputBlob } from '@shared/event-compaction'
import { readableToolInput, readableValue } from '../lib/tool-input'
import { agentFileBelongsToSession } from '@shared/session-files'
import { isImportedProviderInterruption } from '@shared/provider-origin'
import { codexLifecycleSemanticKey, isCompactionCompletedEvent, isCompactionStartedEvent, isNativeSteerEvent } from '@shared/semantic-timeline'
import type { ChatReference, CodeDiffFileSummary, CrossChatExchange, Event, Health, PinnedItem, QueuedTurn, WorkspaceProfileScope } from '@shared/types'
import type { JobItem, MediaItem, MessageItem, ProgressItem, RenderTimelineItem, SystemItem } from '../lib/timeline'
import { progressEventSequence, progressToolStartSequences, cursorThoughtEvent, extractUnifiedDiff, isHandoffDigestEvent, isPublicCommentary, isTimelineError, jobDisplaySelection, jobResultPresentation, messageItemText, messageText, normalizeTraceReasoningEvents, omitTerminalClaudeFinalCommentary, summarizeStructuredToolDiff } from '../lib/timeline'
import { parseReviewableDiff, type CodeReviewTarget } from '../lib/unified-diff'
import { activeEmergencyAlert } from '../lib/emergency-alert'
import { reasoningItemKey } from '../lib/timeline-reasoning-stream'
import { useReasoningDisplay } from '../lib/reasoning-display'
import { formatDuration, formatTime, titleCase } from '../lib/format'
import { requirePinnedItemsScope } from '../lib/pinned-items'
import { chatReferenceCopyText, exactQueuedDeliverySkipAvailable, liveChatReferenceTitle, parseStoredChatReferences } from '../lib/chat-references'
import { liveChatTitle } from '../lib/live-chat-title'
import { isSubagentActive, subagentDisplayName, subagentLogText, subagentStatusLabel, subagentsForRun, type SubagentActivity, type SubagentStatus } from '../lib/subagents'
import { useAppStore } from '../store/app-store'
import { useDocumentVisible } from '../lib/use-document-visible'
import { MarkdownContent } from './MarkdownContent'
import { MediaGrid } from './MediaGrid'
import { ChatInboxGroup } from './ChatInboxGroup'
import { CrossChatPeerLink } from './CrossChatPeerLink'
import { chatMailAttachments, chatMailboxAvailable } from '@shared/chat-inbox'
import { isSharedChatCollaborator } from '@shared/chat-shares'

export const TimelineRowView = memo(function TimelineRowView({ item, sessionId, profileScope, onFindFile, pinnedItemIds, codexLifecycleActive = false, rewindIdle = false, checkpointRestoreSupported = false, steerRewindSupported = false, subagentEvents }: { item: RenderTimelineItem; sessionId: string; profileScope: WorkspaceProfileScope | null; onFindFile: (fileId: string) => void; pinnedItemIds: ReadonlySet<string>; codexLifecycleActive?: boolean; rewindIdle?: boolean; checkpointRestoreSupported?: boolean; steerRewindSupported?: boolean; subagentEvents?: Event[] }) {
  useLocale()
  if (item.kind === 'message') {
    const pinned = pinnedItemIds.has(`message:${item.events[0]?.id ?? item.event.id}`)
    return <div className={`turn-segment ${item.role}`}><Message item={item} sessionId={sessionId} profileScope={profileScope} pinned={pinned} rewindIdle={rewindIdle} checkpointRestoreSupported={checkpointRestoreSupported} steerRewindSupported={steerRewindSupported} /></div>
  }
  if (item.kind === 'progress') return <div className="turn-segment activity-segment"><RunActivity item={item} sessionId={sessionId} profileScope={profileScope} subagentEvents={subagentEvents} /></div>
  if (item.kind === 'trace') return <div className="turn-segment trace-segment"><TraceDisclosure events={item.events} sessionId={sessionId} promotedCommentaryIds={item.promotedCommentaryIds} includeCommentary={!item.active} /></div>
  if (item.kind === 'media') return <MediaRow item={item} sessionId={sessionId} profileScope={profileScope} onFindFile={onFindFile} pinnedItemIds={pinnedItemIds} />
  if (item.kind === 'job') return <JobView item={item} sessionId={sessionId} profileScope={profileScope} pinnedItemIds={pinnedItemIds} />
  return <SystemView item={item} sessionId={sessionId} profileScope={profileScope} pinned={pinnedItemIds.has(`message:${item.event.id}`)} codexLifecycleActive={codexLifecycleActive} />
})

function MediaRow({ item, sessionId, profileScope, onFindFile, pinnedItemIds }: { item: MediaItem; sessionId: string; profileScope: WorkspaceProfileScope | null; onFindFile: (fileId: string) => void; pinnedItemIds: ReadonlySet<string> }) {
  useLocale()
  return <div className="turn-segment media-segment"><MediaGrid files={item.files} sessionId={sessionId} profileScope={profileScope} onFind={file => onFindFile(file.id)} pinnedItemIds={pinnedItemIds} /></div>
}

function Message({ item, sessionId, profileScope, pinned, rewindIdle, checkpointRestoreSupported, steerRewindSupported }: { item: MessageItem; sessionId: string; profileScope: WorkspaceProfileScope | null; pinned: boolean; rewindIdle: boolean; checkpointRestoreSupported: boolean; steerRewindSupported: boolean }) {
  useLocale()
  const role = item.role
  const events = item.events
  const event = item.event
  const files = item.files
  // Current @Chat routes render inline in their exact authored positions.
  // Only historical action-specific records keep the separate read-only card.
  const chatReferences = role === 'user'
    ? [...new Map(item.events.flatMap(part => part.chat_references ?? []).map(reference => [
        `${reference.session_id}:${reference.source_text_start}:${reference.action}`,
        reference
      ])).values()].filter(reference => (
        reference.action !== 'route'
        && !(reference.target_kind === 'secure_peer' && reference.action === 'instruction')
      ))
    : []
  // One joined string: the selector returns a stable primitive, so only a title change re-renders.
  const chatReferenceTitles = useAppStore(state => chatReferences
    .map(reference => liveChatReferenceTitle(reference, state, sessionId))
    .join('\u0000')).split('\u0000')
  const primary = events[0] ?? event
  const collaborator = role === 'user' && isSharedChatCollaborator(primary)
    && events.every(part => isSharedChatCollaborator(part) && part.shared_chat_id === primary.shared_chat_id)
  const text = messageItemText(item)
  const pendingBusy = item.pending && item.pendingPhase !== 'submitted'
  const [copied, setCopied] = useState(false)
  const pinId = `message:${primary.id}`
  const togglePin = async () => {
    if (pinned) {
      await window.agentsDock.pins.remove(requirePinnedItemsScope(profileScope), sessionId, pinId)
      window.dispatchEvent(new CustomEvent('agentsdock:pins-changed', { detail: sessionId }))
      return
    }
    const pinItem: PinnedItem = {
      id: pinId, sessionId, kind: 'message', eventId: primary.id,
      title: role === 'user' ? primary.purpose === 'scheduled_job' ? 'Scheduled Job' : collaborator ? 'Collaborator' : 'You' : 'Assistant', body: text, subtitle: formatTime(event.ts), createdAt: Date.now()
    }
    await window.agentsDock.pins.put(requirePinnedItemsScope(profileScope), pinItem)
    window.dispatchEvent(new CustomEvent('agentsdock:pins-changed', { detail: sessionId }))
  }
  const copy = async () => {
    // A chip copies as its id token, which a paste turns back into the chip; parts join as in messageItemText.
    const copied = role !== 'user' ? text : events.map(part => {
      const partText = messageText(part)
      return chatReferenceCopyText(partText, parseStoredChatReferences(inlineTimelineChatReferences(part), partText, sessionId)).trim()
    }).filter(Boolean).join('\n\n')
    await window.agentsDock.native.writeClipboard(copied)
    setCopied(true)
    window.setTimeout(() => setCopied(false), 1200)
  }
  // A steer (a message sent while the agent worked) can be edited only where the server rewinds to steers.
  const canEditTurn = role === 'user' && !item.pending && rewindIdle && Boolean(item.runId) && (!isNativeSteerEvent(primary) || steerRewindSupported)
  const canRestoreCheckpoint = canEditTurn && checkpointRestoreSupported && Boolean(item.checkpointCommit)
  return (
    <div
      className={`message-row ${role}${item.pending ? ' pending' : ''}`}
      data-event-id={primary.id}
      data-event-count={item.events.length}
      aria-busy={pendingBusy || undefined}
    >
      <div className="message-surface">
        <header>
          <span>{role === 'user' ? t(primary.purpose === 'scheduled_job' ? 'timeline.ui.scheduledJob' : collaborator ? 'chatShare.collaborator' : 'timeline.ui.you') : primary.purpose === 'handoff_digest' ? t('timeline.ui.digest') : t('timeline.ui.assistant')}</span>
          {item.pending
            ? <span className="message-pending-status" role="status">{pendingBusy && <span className="activity-ring" aria-hidden="true" />}{t(item.pendingPhase === 'submitted' ? 'timeline.status.submitted' : 'timeline.status.submitting')}</span>
            : <time>{formatTime(event.ts)}</time>}
          {!item.pending && <button type="button" className={`pin-button ${pinned ? 'active' : ''}`} aria-pressed={pinned} title={pinned ? t('timeline.ui.unpinMessage') : t('timeline.ui.pinMessage')} onClick={() => runTimelineAction(togglePin())}><Pin size={12} fill={pinned ? 'currentColor' : 'none'} /></button>}
          <button type="button" title={t('timeline.ui.copyFullMessage')} onClick={() => runTimelineAction(copy())}>{copied ? <Check size={12} /> : <Copy size={12} />}</button>
          {canEditTurn && <button type="button" title={t('timeline.rewind.editTurn')} onClick={() => useAppStore.getState().beginEditingTurn(sessionId, item.runId!, primary.prompt ?? text, primary.seq, files)}><Pencil size={12} /></button>}
          {canRestoreCheckpoint && <button type="button" title={t('timeline.rewind.restoreCheckpoint')} onClick={() => window.dispatchEvent(new CustomEvent('agentsdock:confirm-restore-checkpoint', { detail: { sessionId, runId: item.runId, files } }))}><RotateCcw size={12} /></button>}
        </header>
        <div className="message-parts" onCopy={role === 'user' ? copySelectionWithChatTokens : undefined}>
          {role === 'assistant'
            ? <MarkdownContent
              key={primary.id}
              text={events.length > 1 ? text : messageText(primary)}
              fold={false}
              files={files}
              sessionId={sessionId}
              onChatReferenceClick={selectTimelineChatReference}
            />
            : events.map(part => <MarkdownContent
              key={part.id}
              text={messageText(part)}
              files={files}
              sessionId={sessionId}
              inlineChatReferences={inlineTimelineChatReferences(part)}
              inlineTeamReferences={part.team_references ?? []}
              onChatReferenceClick={selectTimelineChatReference}
            />)}
        </div>
        {chatReferences.length > 0 && <div className="sent-chat-references" aria-label={t('timeline.ui.referencedChats')}>
          {chatReferences.map((reference, index) => {
            const remote = reference.target_kind === 'secure_peer'
            const referenceLabel = (key: string, english: string) => remote ? english : t(key)
            return <button
              type="button"
              key={`${reference.session_id}:${reference.source_text_start}:${reference.action}`}
              disabled={remote}
              title={remote ? 'Remote route on a secure paired server' : undefined}
              onClick={remote ? undefined : () => runTimelineAction(useAppStore.getState().selectSession(reference.session_id))}
            ><MessageSquareShare size={12} /><span>{reference.action === 'direct_message'
              ? referenceLabel('timeline.ui.legacyChatReferenceTo', 'Legacy chat reference to')
              : reference.action === 'request_reply'
                  ? referenceLabel('timeline.ui.replyExpectedFrom', 'Reply expected from')
                  : reference.action === 'final_result'
                    ? referenceLabel('timeline.ui.finalResultTo', 'Final result to')
                    : referenceLabel('timeline.ui.agentMaySendTo', 'Agent may send to')} <strong>{chatReferenceTitles[index]}</strong>{remote ? ' · secure paired server' : ''}</span></button>
          })}
        </div>}
        {role === 'user' && files.length > 0 && <div className="message-attachments"><MediaGrid files={files} sessionId={sessionId} profileScope={profileScope} compact /></div>}
        {item.heldBy && <HeldSteerStatus call={item.heldBy} sessionId={sessionId} />}
      </div>
    </div>
  )
}

/** Claude Code shows a message typed while a tool runs as queued, with its send-now key, until the call returns. */
function HeldSteerStatus({ call, sessionId }: { call: Event; sessionId: string }) {
  useLocale()
  const shown = useAppStore(state => claudeHeldStateShown(state.health))
  const visible = useDocumentVisible()
  const [now, setNow] = useState(() => Date.now())
  const [sending, setSending] = useState(false)
  useEffect(() => {
    if (!shown || !visible) return
    setNow(Date.now())
    const timer = window.setInterval(() => setNow(Date.now()), 1000)
    return () => window.clearInterval(timer)
  }, [shown, visible])
  if (!shown) return null
  const duration = formatDuration(Math.max(0, now - Date.parse(call.ts)) / 1000)
  const sendNow = () => {
    setSending(true)
    runTimelineAction(window.agentsDock.claude.sendHeldNow(sessionId).finally(() => setSending(false)))
  }
  // No live region: the elapsed time changes every second.
  return <div className="message-held-status">
    <Clock3 size={12} aria-hidden="true" />
    <span>{t('timeline.ui.heldByTool', { tool: toolCallLabel(call), duration })}</span>
    <button type="button" disabled={sending} onClick={sendNow}>{t('timeline.ui.sendHeldNow')}</button>
  </div>
}

/**
 * A server that lists claude_send_now_v1 offers Send now for held messages and
 * marks a subagent's output, which telling a running call from a returned one
 * needs; with an older server the timeline shows neither.
 */
function claudeHeldStateShown(health: Health | null): boolean {
  return health?.capabilities?.claude_send_now_v1?.available === true
}

function toolCallLabel(call: Event): string {
  const line = readableToolInput(call.tool?.name, call.tool?.input).split('\n')[0].trim()
  // load-bearing: the activity header does not ellipsize.
  return boundedTracePreview(line || call.tool?.title?.trim() || call.tool?.name || '', RUNNING_TOOL_LABEL_CHARS)
}

function inlineTimelineChatReferences(event: Event): ChatReference[] {
  return (event.chat_references ?? []).filter(reference => (
    reference.action === 'route'
    || (reference.target_kind === 'secure_peer' && reference.action === 'instruction')
  ))
}

function selectTimelineChatReference(reference: ChatReference): void {
  if (reference.target_kind !== undefined) return
  runTimelineAction(useAppStore.getState().selectSession(reference.session_id))
}

/**
 * A selection copied within one user bubble carries each whole chip as its id token, as the Copy button
 * does. The text is the browser's own serialization of the selection, read while those chips' text
 * nodes hold their tokens; the text and the selection are put back before anything repaints.
 */
function copySelectionWithChatTokens(event: ClipboardEvent<HTMLElement>): void {
  const selection = window.getSelection()
  const range = selection?.rangeCount === 1 ? selection.getRangeAt(0) : null
  if (!selection || !range || !event.currentTarget.contains(range.startContainer) || !event.currentTarget.contains(range.endContainer)) return
  const wholeChips = [...event.currentTarget.querySelectorAll<HTMLElement>('[data-chat-token]')].filter(chip => {
    if (chip.childNodes.length !== 1 || !(chip.firstChild instanceof Text)) return false
    const selected = document.createRange()
    selected.selectNodeContents(chip)
    if (range.compareBoundaryPoints(Range.START_TO_START, selected) > 0) selected.setStart(range.startContainer, range.startOffset)
    if (range.compareBoundaryPoints(Range.END_TO_END, selected) < 0) selected.setEnd(range.endContainer, range.endOffset)
    return selected.toString() === chip.textContent
  })
  if (!wholeChips.length) return
  const { anchorNode, anchorOffset, focusNode, focusOffset } = selection
  // A selection edge inside a chip's text would move when that text changes, so it is held just outside the chip.
  const widened = range.cloneRange()
  if (wholeChips[0].contains(widened.startContainer)) widened.setStartBefore(wholeChips[0])
  if (wholeChips[wholeChips.length - 1].contains(widened.endContainer)) widened.setEndAfter(wholeChips[wholeChips.length - 1])
  selection.removeAllRanges()
  selection.addRange(widened)
  const labels = wholeChips.map(chip => (chip.firstChild as Text).data)
  wholeChips.forEach(chip => { (chip.firstChild as Text).data = chip.dataset.chatToken! })
  const copied = selection.toString()
  // Rich editors read the HTML copy, which keeps the message's formatting.
  const html = document.createElement('div')
  html.append(widened.cloneContents())
  wholeChips.forEach((chip, index) => { (chip.firstChild as Text).data = labels[index] })
  if (anchorNode && focusNode) selection.setBaseAndExtent(anchorNode, anchorOffset, focusNode, focusOffset)
  event.preventDefault()
  event.clipboardData.setData('text/plain', copied)
  event.clipboardData.setData('text/html', html.innerHTML)
}


function LiveCodexLifecycleMarker({ item }: { item: SystemItem }) {
  useLocale()
  const event = item.event
  const failed = codexLifecycleFailed(event)
  const compacting = isCompactionStartedEvent(event.type)
  const icon = failed
    ? <AlertTriangle size={12} />
    : compacting
      ? <LoaderCircle className="spin" size={12} />
      : <Sparkles size={12} />
  return <div className={`message-live-lifecycle${failed ? ' error' : ''}`} data-event-id={event.id}>
    <span className="system-icon">{icon}</span>
    <strong>{codexLifecycleTitle(event, compacting)}</strong>
    <time>{formatTime(item.anchorTs || event.ts)}</time>
  </div>
}

function LiveLifecycleMarker({ item, sessionId, profileScope }: { item: SystemItem; sessionId: string; profileScope: WorkspaceProfileScope | null }) {
  useLocale()
  if (codexLifecycleSemanticKey(item.event)) return <LiveCodexLifecycleMarker item={item} />
  return <div className="message-live-system">
    <SystemView item={item} sessionId={sessionId} profileScope={profileScope} pinned={false} codexLifecycleActive={false} />
  </div>
}

function runTimelineAction(operation: Promise<unknown>): void {
  void operation.catch(error => {
    useAppStore.getState().setError(error instanceof Error ? error.message : String(error))
  })
}

function timelineActionError(error: unknown): string {
  return errorMessage(error)
}

function mergeTraceEvents(first: Event[], second: Event[]): Event[] {
  const rawDeltaIds = new Set<string>()
  for (const event of second) {
    if (event.type === 'reasoning_delta') rawDeltaIds.add(event.id)
  }
  const syntheticTraceCounts = new Map<string, NonNullable<Event['trace_counts']>>()
  const byKey = new Map<string, Event>()
  for (const event of [...first, ...second]) {
    if (event.type === 'reasoning_done') continue
    if (event.type === 'reasoning_summary' && rawDeltaIds.has(event.id)) {
      if (event.trace_counts) syntheticTraceCounts.set(event.id, event.trace_counts)
      continue
    }
    const key = (event.type === 'reasoning_summary' || event.type === 'reasoning_text') && !isPublicCommentary(event)
      ? reasoningItemKey(event)
      : event.id
    const existing = byKey.get(key)
    const preservedCounts = existing?.trace_counts ?? syntheticTraceCounts.get(event.id)
    byKey.set(
      key,
      preservedCounts && !event.trace_counts
        ? { ...event, trace_counts: preservedCounts }
        : event
    )
  }
  return [...byKey.values()].sort((left, right) => left.seq - right.seq)
}

interface TraceReasoningEntry {
  kind: 'reasoning'
  key: string
  seq: number
  events: Event[]
}

interface TraceToolEntry {
  kind: 'tool'
  key: string
  seq: number
  started?: Event
  finished?: Event
}

interface TraceCommentaryEntry {
  kind: 'commentary'
  key: string
  seq: number
  event: Event
}

type TraceActivityEntry = TraceReasoningEntry | TraceToolEntry | TraceCommentaryEntry

interface TraceActivityPart {
  kind: 'activity'
  seq: number
  entry: TraceActivityEntry
}

interface TraceLifecyclePart {
  kind: 'lifecycle'
  seq: number
  system: SystemItem
}

type TracePart = TraceActivityPart | TraceLifecyclePart

interface RunCommentarySegment {
  kind: 'commentary'
  key: string
  seq: number
  entry: TraceCommentaryEntry
}

interface RunReasoningSegment {
  kind: 'reasoning'
  key: string
  seq: number
  entry: TraceReasoningEntry
}

interface RunSupportSegment {
  kind: 'support'
  key: string
  seq: number
  parts: TracePart[]
}

type RunActivitySegment = RunCommentarySegment | RunReasoningSegment | RunSupportSegment

const TRACE_REASONING_PREVIEW_CHARS = 600
const TRACE_REASONING_ACCESSIBLE_CHARS = 220
const TRACE_HEADER_PREVIEW_CHARS = 320
const RUNNING_TOOL_LABEL_CHARS = 80

function traceReasoningText(event: Event): string {
  return messageText(event).trim()
}

function traceToolIdentity(event: Event): string {
  const toolId = event.tool_id?.trim() || event.tool?.id?.trim() || ''
  return toolId ? `${event.run_id?.trim() || 'runless'}:${toolId}` : ''
}

function adjacentLegacyToolsMatch(started: Event, finished: Event): boolean {
  const startedName = started.tool?.name?.trim() || ''
  const finishedName = finished.tool?.name?.trim() || ''
  return Boolean(startedName)
    && startedName === finishedName
    && (started.run_id?.trim() || '') === (finished.run_id?.trim() || '')
}

function buildTraceActivity(events: Event[]): TraceActivityEntry[] {
  const entries: TraceActivityEntry[] = []
  const toolsByIdentity = new Map<string, number>()
  const normalized = normalizeTraceReasoningEvents(events)
  for (const event of [...normalized].sort((left, right) => progressEventSequence(left) - progressEventSequence(right) || left.seq - right.seq)) {
    if (event.type === 'reasoning_summary' || event.type === 'reasoning_text' || isPublicCommentary(event)) {
      if (!traceReasoningText(event)) continue
      if (isPublicCommentary(event)) {
        entries.push({ kind: 'commentary', key: event.id, seq: progressEventSequence(event), event })
        continue
      }
      const previous = entries.at(-1)
      if (previous?.kind === 'reasoning') {
        previous.events.push(event)
      } else {
        entries.push({ kind: 'reasoning', key: reasoningItemKey(event), seq: progressEventSequence(event), events: [event] })
      }
      continue
    }
    if (event.type !== 'tool_started' && event.type !== 'tool_finished') continue
    const identity = traceToolIdentity(event)
    const existingIndex = identity ? toolsByIdentity.get(identity) : undefined
    if (existingIndex != null) {
      const existing = entries[existingIndex]
      if (existing.kind === 'tool') {
        if (event.type === 'tool_started' && !existing.started) existing.started = event
        if (event.type === 'tool_finished') existing.finished = event
      }
      continue
    }
    if (!identity && event.type === 'tool_finished') {
      const previous = entries.at(-1)
      if (
        previous?.kind === 'tool'
        && previous.started
        && !previous.finished
        && !traceToolIdentity(previous.started)
        && adjacentLegacyToolsMatch(previous.started, event)
      ) {
        previous.finished = event
        continue
      }
    }
    const entry: TraceToolEntry = {
      kind: 'tool',
      key: identity ? `tool:${identity}` : `tool-event:${event.id}`,
      seq: event.seq,
      ...(event.type === 'tool_started' ? { started: event } : { finished: event })
    }
    entries.push(entry)
    if (identity) toolsByIdentity.set(identity, entries.length - 1)
  }
  return entries
}

function groupRunActivity(parts: TracePart[]): RunActivitySegment[] {
  const segments: RunActivitySegment[] = []
  let support: RunSupportSegment | null = null
  for (const part of parts) {
    if (part.kind === 'activity' && part.entry.kind === 'commentary') {
      support = null
      segments.push({
        kind: 'commentary',
        key: `commentary:${part.entry.key}`,
        seq: part.seq,
        entry: part.entry
      })
      continue
    }
    if (part.kind === 'activity' && part.entry.kind === 'reasoning') {
      support = null
      segments.push({ kind: 'reasoning', key: `reasoning:${part.entry.key}`, seq: part.seq, entry: part.entry })
      continue
    }
    if (!support) {
      const partKey = part.kind === 'activity' ? part.entry.key : part.system.key
      support = {
        kind: 'support',
        key: `support:${partKey}`,
        seq: part.seq,
        parts: []
      }
      segments.push(support)
    }
    support.parts.push(part)
  }
  return segments
}

function RunActivity({ item, sessionId, profileScope, subagentEvents }: { item: ProgressItem; sessionId: string; profileScope: WorkspaceProfileScope | null; subagentEvents?: Event[] }) {
  return <TraceDisclosure
    events={item.events}
    sessionId={sessionId}
    includeCommentary
    runActivity={item}
    profileScope={profileScope}
    subagentEvents={subagentEvents}
  />
}

const EMPTY_COMMENTARY_IDS: string[] = []
const EMPTY_SUBAGENTS: SubagentActivity[] = []

function TraceDisclosure({
  events,
  sessionId,
  anchorSeq,
  resetKey,
  promotedCommentaryIds = EMPTY_COMMENTARY_IDS,
  includeCommentary = false,
  runActivity,
  profileScope = null,
  showCodeChanges = true,
  subagentEvents
}: {
  events: Event[]
  sessionId: string
  anchorSeq?: number
  resetKey?: string
  promotedCommentaryIds?: string[]
  includeCommentary?: boolean
  runActivity?: ProgressItem
  profileScope?: WorkspaceProfileScope | null
  showCodeChanges?: boolean
  subagentEvents?: Event[]
}) {
  useLocale()
  const runActivityMode = Boolean(runActivity)
  const sessionBackend = useAppStore(state => state.snapshots[sessionId]?.session.backend
    ?? state.sessions.find(session => session.id === sessionId)?.backend)
  // The turn's own backend first: a chat can hold turns of an earlier backend. An activity carries its turn's
  // backend from the projection; a job's run trace holds only that run's events, which name theirs.
  const backend = (runActivity ? runActivity.backend : events.find(event => event.backend)?.backend)
    ?? sessionBackend ?? events.find(event => event.backend)?.backend
  const nativeCodex = backend === 'codex'
  // Cursor's own CLI shows no thought text while it works, so its chats get Claude's disclosure too.
  const thinkingDisclosure = backend === 'claude' || backend === 'cursor' || backend === 'gemini'
  const reasoningDisplay = useReasoningDisplay()
  const activityLive = Boolean(runActivity) && runActivity?.active !== false && !runActivity?.stoppedAt
  // The preference reveals traces only during the active turn. Completed and
  // stopped turns use the same compact history under either setting.
  const expandedReasoning = activityLive && reasoningDisplay === 'expanded'
  const [open, setOpen] = useState(() => activityLive)
  const [reasoningHistoryOpen, setReasoningHistoryOpen] = useState(false)
  useEffect(() => {
    if ((nativeCodex || thinkingDisclosure) && expandedReasoning) setOpen(true)
    setReasoningHistoryOpen(false)
  }, [expandedReasoning, nativeCodex, thinkingDisclosure])
  const previousActivity = useRef({
    key: runActivity?.key,
    live: activityLive
  })
  const [loadedEvents, setLoadedEvents] = useState<Event[] | null>(null)
  const detailStart = runActivity?.toolStartSequences ? 0 : runActivity?.afterSeq ?? 0
  const [nextAfter, setNextAfter] = useState(detailStart)
  const [hasMore, setHasMore] = useState(true)
  const [loadingMore, setLoadingMore] = useState(false)
  const [loadError, setLoadError] = useState<string | null>(null)
  const loadGeneration = useRef(0)
  const loadInFlight = useRef(false)
  const detailsRef = useRef<HTMLDivElement | null>(null)
  const pendingScrollToBottom = useRef(false)
  const detailsId = useId()
  const runId = useMemo(
    () => events.find(event => event.run_id?.trim())?.run_id?.trim() || null,
    [events]
  )
  const snapshotSubagentEvents = useAppStore(state => subagentEvents ?? state.snapshots[sessionId]?.events)
  const runSubagents = useMemo(() => {
    if (!runActivityMode || !runId || (backend !== 'claude' && backend !== 'codex' && backend !== 'cursor' && backend !== 'gemini')) {
      return EMPTY_SUBAGENTS
    }
    const baseEvents = snapshotSubagentEvents ?? events
    const source = loadedEvents ? mergeTraceEvents(baseEvents, loadedEvents) : baseEvents
    return source.length
      ? subagentsForRun(source, backend, runId, { afterSeq: runActivity?.afterSeq, throughSeq: runActivity?.throughSeq })
      : EMPTY_SUBAGENTS
  }, [backend, events, loadedEvents, runActivity?.afterSeq, runActivity?.throughSeq, runActivityMode, runId, snapshotSubagentEvents])
  const diffScope = JSON.stringify([sessionId, runId, resetKey, runActivity?.key])
  useEffect(() => setReasoningHistoryOpen(false), [diffScope])
  const [expandedDiffScope, setExpandedDiffScope] = useState<string | null>(() => open ? diffScope : null)
  const toggleDetails = () => {
    const nextOpen = !open
    pendingScrollToBottom.current = nextOpen
    setExpandedDiffScope(diffScope)
    setOpen(nextOpen)
    // One bounded page on explicit expansion, never a live-stream poll or an
    // automatic whole-history fetch. Further pages retain their own control.
    if (nextOpen && !loadedEvents) void showMore()
  }
  const traceAnchor = useMemo(
    // Anchor with the newest sampled event so a timeline index cached earlier
    // in the same turn cannot silently truncate the on-demand detail range.
    // Callers that synthesize a run_id onto a runless status summary must pass
    // the newest real run-scoped sequence instead; the synthetic summary does
    // not belong to the server's indexed run bounds.
    () => anchorSeq ?? (events.length ? Math.floor(Math.max(...events.map(event => event.seq))) : 0),
    [anchorSeq, events]
  )
  useEffect(() => {
    loadGeneration.current++
    loadInFlight.current = false
    pendingScrollToBottom.current = false
    setLoadedEvents(null)
    setNextAfter(detailStart)
    setHasMore(true)
    setLoadingMore(false)
    setLoadError(null)
    return () => {
      loadGeneration.current++
    }
  }, [resetKey, runActivity?.afterSeq, detailStart, runId, sessionId])
  useEffect(() => {
    const previous = previousActivity.current
    previousActivity.current = {
      key: runActivity?.key,
      live: activityLive
    }
    if (!runActivityMode) return
    if (previous.key !== runActivity?.key) {
      setOpen(activityLive)
      if (activityLive) setExpandedDiffScope(diffScope)
    }
    else if (activityLive && !previous.live) {
      setExpandedDiffScope(diffScope)
      setOpen(true)
    }
    else if ((nativeCodex || thinkingDisclosure) && previous.live && !activityLive) {
      // Keep an interrupted or replyless turn's trace open so live work does
      // not disappear into a single collapsed line; normal completion with a
      // final response still folds into the compact summary.
      if (runActivity?.hasFinalResponse !== false) setOpen(false)
      setReasoningHistoryOpen(false)
    }
  }, [activityLive, diffScope, nativeCodex, thinkingDisclosure, runActivityMode, runActivity?.hasFinalResponse, runActivity?.key])
  const displayEvents = useMemo(() => {
    const promotedIds = new Set(promotedCommentaryIds)
    // A loaded page holds the events as the server stored them; the row's own went through the projection.
    const merged = loadedEvents ? mergeTraceEvents(runActivity?.sourceEvents ?? events, loadedEvents.map(event => cursorThoughtEvent(event, backend))) : events
    const normalizedReasoning = normalizeTraceReasoningEvents(merged)
    const normalized = loadedEvents
      ? omitTerminalClaudeFinalCommentary(normalizedReasoning, runActivity?.finalEvents ?? normalizedReasoning)
      : normalizedReasoning
    const ordering = runActivity?.toolStartSequences && loadedEvents
      ? { ...runActivity, toolStartSequences: progressToolStartSequences(merged, runActivity.toolStartSequences) }
      : runActivity
    return normalized.filter(event => (
      !promotedIds.has(event.id)
      && (runActivity?.afterSeq == null || progressEventSequence(event, ordering) > runActivity.afterSeq)
      && (runActivity?.throughSeq == null || progressEventSequence(event, ordering) <= runActivity.throughSeq)
      && (includeCommentary || !isPublicCommentary(event))
    ))
  }, [backend, events, includeCommentary, loadedEvents, promotedCommentaryIds, runActivity?.afterSeq, runActivity?.throughSeq, runActivity?.finalEvents, runActivity?.orderingFinalEvents, runActivity?.sourceEvents, runActivity?.toolStartSequences])
  const activity = useMemo(() => buildTraceActivity(displayEvents), [displayEvents])
  // A single current activity owns the pulse. A finished tool is not still
  // running, and older summaries must not compete with a newer command.
  const latestActivity = [...activity].reverse().find(entry => entry.kind === 'tool'
    || (entry.kind === 'reasoning' && entry.events.some(event => event.phase !== 'reasoning')))
  const latestReasoning = latestActivity?.kind === 'reasoning'
    ? [...latestActivity.events].reverse().find(event => event.phase !== 'reasoning')! : null
  const activeReasoningKey = activityLive && latestActivity?.kind === 'reasoning'
    ? reasoningItemKey(latestReasoning!) : null
  const activeToolKey = activityLive && latestActivity?.kind === 'tool' && !latestActivity.finished
    ? latestActivity.key : null
  const historicalReasoningCount = activity.reduce((count, entry) => count + (entry.kind === 'reasoning'
    ? entry.events.filter(event => !activityLive || (event !== latestReasoning && event.phase !== 'reasoning')).length : 0), 0)
  const activityParts = useMemo<TracePart[]>(() => [
    ...activity.map(entry => ({ kind: 'activity' as const, seq: entry.seq, entry })),
    ...(runActivity?.lifecycle ?? []).map(system => ({ kind: 'lifecycle' as const, seq: system.seq, system }))
  ].sort((left, right) => left.seq - right.seq), [activity, runActivity?.lifecycle])
  const runActivitySegments = useMemo(
    // Hidden reasoning must not split adjacent commands into separate,
    // indistinguishable support rows. Visible reasoning still preserves its
    // original position between tools and commentary.
    () => runActivityMode ? groupRunActivity(activityParts.filter(part =>
      !nativeCodex || part.kind !== 'activity' || part.entry.kind !== 'reasoning'
      || expandedReasoning || (reasoningHistoryOpen && part.entry.events.some(event =>
        !activityLive || (event !== latestReasoning && event.phase !== 'reasoning')))
    )) : [],
    [activityLive, activityParts, expandedReasoning, latestReasoning, nativeCodex, reasoningHistoryOpen, runActivityMode]
  )
  const supportExtraTools = useMemo(() => {
    const extras = new Map<string, number>()
    if (!runActivityMode) return extras
    const supportSegments = runActivitySegments.filter((segment): segment is RunSupportSegment => segment.kind === 'support')
    if (!supportSegments.length) return extras
    const allSourceEvents = loadedEvents
      ? mergeTraceEvents(runActivity?.sourceEvents ?? events, loadedEvents)
      : (runActivity?.sourceEvents ?? events)
    const baselines = selectDisjointTraceCounts(allSourceEvents)
    if (!baselines.length) return extras
    for (const baseline of baselines) {
      const openIds = new Set((baseline.open_tool_ids ?? []).map(id => id.trim()).filter(Boolean))
      let visibleCovered = 0
      let target: RunSupportSegment | null = null
      for (const segment of supportSegments) {
        let coveredInSegment = 0
        for (const part of segment.parts) {
          if (part.kind !== 'activity' || part.entry.kind !== 'tool') continue
          const { started, finished } = part.entry
          const id = traceToolIdentity(started ?? finished!)
          const inInterval = (started != null && started.seq >= baseline.from_seq && started.seq <= baseline.through_seq)
            || (finished != null && finished.seq >= baseline.from_seq && finished.seq <= baseline.through_seq)
            || (id !== '' && openIds.has(id))
          if (inInterval) coveredInSegment += 1
        }
        visibleCovered += coveredInSegment
        if (coveredInSegment > 0) target = segment
      }
      const missing = Math.max(0, baseline.tool_count - visibleCovered)
      if (!missing) continue
      target ??= [...supportSegments].reverse().find(segment => segment.seq <= baseline.through_seq) ?? supportSegments[0]
      extras.set(target.key, (extras.get(target.key) ?? 0) + missing)
    }
    return extras
  }, [events, loadedEvents, runActivity?.sourceEvents, runActivityMode, runActivitySegments])
  const keepTerminalCommentaryVisible = Boolean(
    runActivity
    && !activityLive
    && runActivity.hasFinalResponse === false
  )
  const hasVisibleTerminalCommentary = keepTerminalCommentaryVisible
    && activity.some(entry => entry.kind === 'commentary')
  const summary = useMemo(
    () => summarizeTrace(
      nativeCodex && !expandedReasoning ? displayEvents.filter(event => event.phase !== 'reasoning') : displayEvents,
      sessionId,
      activity.filter(entry => entry.kind === 'tool').length,
      {
        allEvents: loadedEvents ? mergeTraceEvents(runActivity?.sourceEvents ?? events, loadedEvents) : (runActivity?.sourceEvents ?? events),
        includeReasoning: !nativeCodex || expandedReasoning,
        includeCommentary
      }
    ),
    [activity, displayEvents, events, expandedReasoning, includeCommentary, loadedEvents, nativeCodex, runActivity?.sourceEvents, sessionId]
  )
  const structuredDiffSummary = useMemo(
    () => summary.canonicalDiff ? null : summarizeStructuredToolDiff(displayEvents),
    [displayEvents, summary.canonicalDiff]
  )
  // Discover legacy changes only after an explicit expansion. Keep their
  // memoized summary when details close.
  const inspectLegacyDiff = !summary.canonicalDiff && !structuredDiffSummary && (open || expandedDiffScope === diffScope)
  const legacyDiff = useMemo(() => {
    if (!inspectLegacyDiff) return null
    const diff = extractUnifiedDiff(displayEvents)
    return {
      diff,
      files: parseReviewableDiff(diff)
    }
  }, [displayEvents, inspectLegacyDiff])
  const diffFiles = summary.canonicalDiff?.diff_files ?? structuredDiffSummary?.files ?? legacyDiff?.files
  const diffFileCount = summary.canonicalDiff?.files_changed ?? diffFiles?.length ?? 0
  const additions = summary.canonicalDiff?.additions ?? structuredDiffSummary?.additions ?? diffFiles?.reduce((sum, file) => sum + (file.additions ?? 0), 0) ?? 0
  const deletions = summary.canonicalDiff?.deletions ?? structuredDiffSummary?.deletions ?? diffFiles?.reduce((sum, file) => sum + (file.deletions ?? 0), 0) ?? 0
  const openReview = () => {
    const target: CodeReviewTarget = {
      sessionId,
      runId: summary.canonicalDiff?.run_id,
      source: summary.canonicalDiff ? null : legacyDiff?.diff ?? extractUnifiedDiff(displayEvents),
      files: diffFiles,
      additions,
      deletions,
      repositoryRoot: summary.canonicalDiff?.repository_root
    }
    window.dispatchEvent(new CustomEvent<CodeReviewTarget>('agentsdock:review-diff', { detail: target }))
  }
  const showMore = async () => {
    if (!runId || loadInFlight.current) return
    const generation = loadGeneration.current
    const cursor = nextAfter
    loadInFlight.current = true
    setLoadingMore(true)
    setLoadError(null)
    try {
      const page = await window.agentsDock.timeline.trace(sessionId, runId, traceAnchor, cursor)
      if (generation !== loadGeneration.current) return
      const nextCursor = page.next_after ?? cursor
      // An explicit details request must retain starts from earlier pages to
      // pair tool results across this message. Rendering still stays bounded.
      const boundedEvents = runActivity?.toolStartSequences ? page.events : page.events.filter(event => (
        (runActivity?.afterSeq == null || progressEventSequence(event, runActivity) > runActivity.afterSeq)
        && (runActivity?.throughSeq == null || progressEventSequence(event, runActivity) <= runActivity.throughSeq)
      ))
      setLoadedEvents(current => mergeTraceEvents(current ?? [], boundedEvents))
      setNextAfter(nextCursor)
      setHasMore(page.has_more && nextCursor > cursor
        && (runActivity?.toolStartSequences != null || runActivity?.orderingFinalEvents != null || runActivity?.throughSeq == null || nextCursor < runActivity.throughSeq))
    } catch (error) {
      if (generation !== loadGeneration.current) return
      setLoadError(error instanceof Error ? error.message : String(error))
    } finally {
      if (generation === loadGeneration.current) {
        loadInFlight.current = false
        setLoadingMore(false)
      }
    }
  }
  const showLess = () => {
    loadGeneration.current++
    loadInFlight.current = false
    setLoadedEvents(null)
    setNextAfter(detailStart)
    setHasMore(true)
    setLoadingMore(false)
    setLoadError(null)
  }
  const toolLabel = summary.toolCount
    ? timelineCount('tools', summary.toolCount)
    : ''
  const summaryLabel = summary.summaryCount
    ? timelineCount('summaries', summary.summaryCount)
    : ''
  const metadata = [toolLabel, summaryLabel].filter(Boolean).join(' · ')
  const traceTitle = t('timeline.ui.reasoningTrace')
  const toggleLabel = open ? t('timeline.ui.hideDetails') : t('timeline.ui.showDetails')
  const loadLabel = loadedEvents && runActivity?.throughSeq != null && !hasMore ? null : loadedEvents
    ? hasMore ? t('timeline.ui.loadMoreActivity') : t('timeline.ui.checkForNewerActivity')
    : t('timeline.ui.loadAvailableActivity')
  useEffect(() => {
    if (!open || !pendingScrollToBottom.current) return
    const details = detailsRef.current
    if (!details) return
    const scroller = details.closest<HTMLElement>('[data-virtuoso-scroller]')
    let frameId: number | null = null
    let settleFrameId: number | null = null
    const cancel = () => {
      pendingScrollToBottom.current = false
      if (frameId != null) {
        cancelAnimationFrame(frameId)
        frameId = null
      }
      if (settleFrameId != null) {
        cancelAnimationFrame(settleFrameId)
        settleFrameId = null
      }
    }
    const alignToBottom = () => {
      if (!pendingScrollToBottom.current) return
      const internallyScrollable = details.scrollHeight > details.clientHeight + 1
      if (internallyScrollable) {
        details.scrollTop = Math.max(0, details.scrollHeight - details.clientHeight)
      }
      const lastItem = details.querySelector<HTMLElement>('.trace-activity > :last-child') ?? details
      const viewportTarget = internallyScrollable ? details : lastItem
      if (scroller) {
        const targetRect = viewportTarget.getBoundingClientRect()
        const scrollerRect = scroller.getBoundingClientRect()
        if (targetRect.height > 0 && scrollerRect.height > 0 && targetRect.bottom > scrollerRect.bottom - 16) {
          scroller.scrollTop += targetRect.bottom - scrollerRect.bottom + 16
        }
      } else if (!internallyScrollable) {
        lastItem.scrollIntoView?.({ block: 'end', behavior: 'auto' })
      }
    }
    const targets: HTMLElement[] = scroller ? [details, scroller] : [details]
    const cancelEvents: Array<'wheel' | 'pointerdown' | 'touchstart'> = ['wheel', 'pointerdown', 'touchstart']
    for (const target of targets) {
      for (const eventName of cancelEvents) target.addEventListener(eventName, cancel, { passive: true })
    }
    alignToBottom()
    // Keep armed while the initial on-demand trace page loads so expansion lands
    // on the newest fetched item unless the user scrolls manually first.
    if (!loadingMore) {
      frameId = requestAnimationFrame(() => {
        frameId = null
        alignToBottom()
        // Virtuoso updates its total scrollHeight via ResizeObserver on the next
        // frame; one follow-up pass aligns newly grown bottom rows cleanly.
        settleFrameId = requestAnimationFrame(() => {
          settleFrameId = null
          alignToBottom()
          pendingScrollToBottom.current = false
        })
      })
    }
    return () => {
      if (frameId != null) cancelAnimationFrame(frameId)
      if (settleFrameId != null) cancelAnimationFrame(settleFrameId)
      for (const target of targets) {
        for (const eventName of cancelEvents) target.removeEventListener(eventName, cancel)
      }
    }
  }, [open, loadingMore, loadedEvents, activity.length, runActivitySegments.length])
  const activityHeader = runActivity
    ? <RunActivityHeader sessionId={sessionId} item={runActivity} events={events} open={open} detailsId={detailsId} onToggle={toggleDetails} subagents={runSubagents} />
    : null
  return (
    <div className={`trace${runActivity ? ' run-activity' : ''}${nativeCodex ? ' codex-native-activity' : ''}${thinkingDisclosure ? ' thinking-disclosure-activity' : ''} ${open ? 'open' : ''}`}>
      {activityHeader ?? <button
        type="button"
        className="trace-summary"
        aria-expanded={open}
        aria-controls={detailsId}
        aria-label={`${traceTitle}. ${metadata || t('timeline.ui.activityDetails')}. ${toggleLabel}.`}
        onClick={toggleDetails}
      >
        <ChevronRight size={14} />
        <Code2 size={14} />
        <span className="trace-summary-title"><strong>{traceTitle}</strong>{metadata && <small>{metadata}</small>}</span>
        <span className="trace-summary-action">{toggleLabel}</span>
        {!open && summary.preview && <span className="trace-summary-preview" aria-hidden="true">{summary.preview}</span>}
      </button>}
      {(open || hasVisibleTerminalCommentary) && <div id={detailsId} ref={detailsRef} className="trace-details" role="region" aria-label={t('timeline.ui.reasoningAndToolDetails')} aria-busy={loadingMore} tabIndex={0}>
        <ol className="trace-activity" aria-label={t('timeline.ui.chronologicalTraceActivity')}>
          {runActivity
            ? runActivitySegments.map(segment => segment.kind === 'commentary'
                ? <TraceCommentaryEvent key={segment.key} entry={segment.entry} sessionId={sessionId} />
                : open
                  ? segment.kind === 'reasoning'
                    ? nativeCodex
                      ? (expandedReasoning || reasoningHistoryOpen) && <CodexReasoningEvent key={segment.key} entry={{ ...segment.entry, events: segment.entry.events.filter(event => expandedReasoning || !activityLive || (event !== latestReasoning && event.phase !== 'reasoning')) }} sessionId={sessionId} expanded activeKey={expandedReasoning ? activeReasoningKey : null} labeled />
                      : <TraceReasoningEvent key={segment.key} entry={segment.entry} sessionId={sessionId} expanded={thinkingDisclosure ? expandedReasoning : true} />
                    : <RunActivitySupportGroup key={segment.key} parts={segment.parts} extraToolCount={supportExtraTools.get(segment.key) ?? 0} sessionId={sessionId} profileScope={profileScope} nativeCodex={nativeCodex} activeToolKey={activeToolKey} runLive={activityLive} />
                  : null)
            : activityParts.map(part => <TracePartView key={tracePartKey(part)} part={part} sessionId={sessionId} profileScope={profileScope} nativeCodex={nativeCodex} showPlaintext />)}
          {open && runActivity && nativeCodex && activityLive && latestReasoning && !expandedReasoning && <CodexReasoningEvent entry={{ kind: 'reasoning', key: reasoningItemKey(latestReasoning), seq: progressEventSequence(latestReasoning), events: [latestReasoning] }} sessionId={sessionId} activeKey={activeReasoningKey} />}
        </ol>
        {open && runActivity && nativeCodex && !activityLive && historicalReasoningCount > 0 && <button type="button" className="codex-activity-history-toggle" aria-expanded={reasoningHistoryOpen} onClick={() => setReasoningHistoryOpen(value => !value)}><ChevronRight size={12} aria-hidden="true" />{t('timeline.activity.earlierActivity')}</button>}
        {open && runId && (!nativeCodex || !activityLive || expandedReasoning) && <div className="trace-detail-actions">
          {loadLabel && <button type="button" disabled={loadingMore} onClick={() => void showMore()}>{loadingMore && <LoaderCircle className="spin" size={12} />}{loadLabel}</button>}
          {loadedEvents && <button type="button" disabled={loadingMore} onClick={showLess}>{t('timeline.ui.useCompactTrace')}</button>}
          {loadError && <span role="alert">{loadError}</span>}
        </div>}
      </div>}
      {showCodeChanges && diffFileCount > 0 && <CodeChangesCard fileCount={diffFileCount} files={diffFiles} additions={additions} deletions={deletions} onOpen={openReview} />}
    </div>
  )
}

function RunActivityHeader({ sessionId, item, events, open, detailsId, onToggle, subagents }: { sessionId: string; item: ProgressItem; events: Event[]; open: boolean; detailsId: string; onToggle: () => void; subagents: SubagentActivity[] }) {
  useLocale()
  const live = item.active !== false && !item.stoppedAt
  const stopped = Boolean(item.stoppedAt)
  const activeSubagents = subagents.filter(isSubagentActive)
  // Codex collaborators can outlive their turn; their elapsed time keeps ticking.
  const ticking = live || activeSubagents.length > 0
  const visible = useDocumentVisible()
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    if (!ticking || !visible) return
    setNow(Date.now())
    const timer = window.setInterval(() => setNow(Date.now()), 1000)
    return () => window.clearInterval(timer)
  }, [ticking, visible])
  const duration = activityDuration(item, events, now)
  const compacting = live && item.lifecycle?.some(marker => isCompactionStartedEvent(marker.event.type))
  const title = item.continues ? t('timeline.activity.progress') : stopped
    ? t('timeline.activity.stoppedAfter', { duration })
    : live
      ? compacting ? t('timeline.ui.compactingContext') : t('timeline.activity.workingFor', { duration })
      : t('timeline.activity.workedFor', { duration })
  const runningToolShown = useAppStore(state => claudeHeldStateShown(state.health))
  const rows = subagents.length ? <SubagentRows sessionId={sessionId} agents={subagents} now={now} runLive={live} /> : null
  if (live) {
    const runningTool = runningToolShown ? item.runningTool : undefined
    const toolElapsed = runningTool ? formatDuration(Math.max(0, now - Date.parse(runningTool.ts)) / 1000) : ''
    const running = activeSubagents.length
      ? ` · ${timelineCount('subagentsRunning', activeSubagents.length)} (${activeSubagents.slice(0, 2).map(subagentDisplayName).join(', ')})`
      : runningTool ? ` · ${toolCallLabel(runningTool)} (${toolElapsed})` : ''
    return <>
      <div className="run-activity-summary">
        <span className="activity-ring" aria-hidden="true" />
        <strong>{title}{running}</strong>
      </div>
      {rows}
    </>
  }
  return <>
    <button
      type="button"
      className="run-activity-summary"
      aria-expanded={open}
      aria-controls={detailsId}
      onClick={onToggle}
    ><ChevronRight size={14} aria-hidden="true" /><strong>{title}</strong></button>
    {rows}
  </>
}

const SUBAGENT_SUMMARY_ORDER: SubagentStatus[] = ['running', 'completed', 'failed', 'stopped', 'killed', 'tracking_lost']

interface PendingSubagentFocus {
  id: number
  sessionId: string
  key: string
  expiresAt: number
  highlightUntil: number | null
  originElement: Element | null
  userMovedFocus: boolean
  didFocusTarget: boolean
  rescheduleExpiry: (delayMs: number) => void
  cleanup: () => void
}

const SUBAGENT_FOCUS_MOUNT_TIMEOUT_MS = 4000
const SUBAGENT_FOCUS_HIGHLIGHT_MS = 1800

// load-bearing: Virtuoso unmounts off-screen turns and can transiently recycle
// a newly mounted turn while smooth scroll re-measures tall intervening items;
// keep the pending jump target alive for the remaining highlight duration so
// any remounted target SubagentRows re-opens and stays highlighted without
// stealing focus if the user already moved focus elsewhere (e.g. composer).
let pendingSubagentFocusSeq = 0
let pendingSubagentFocus: PendingSubagentFocus | null = null

function clearPendingSubagentFocus(expectedId?: number): void {
  if (!pendingSubagentFocus) return
  if (expectedId != null && pendingSubagentFocus.id !== expectedId) return
  const current = pendingSubagentFocus
  pendingSubagentFocus = null
  current.cleanup()
}

function SubagentRows({ sessionId, agents, now, runLive }: { sessionId: string; agents: SubagentActivity[]; now: number; runLive: boolean }) {
  const anyActive = agents.some(isSubagentActive)
  const [open, setOpen] = useState(anyActive)
  const [focusState, setFocusState] = useState<{ key: string; nonce: number; scrolledByTimeline: boolean; shouldFocus: boolean; focusId?: number } | null>(null)
  const rootRef = useRef<HTMLDivElement>(null)
  const agentsRef = useRef(agents)
  agentsRef.current = agents
  const highlightTimerRef = useRef<number | undefined>(undefined)
  const consumedFocusIdRef = useRef<number>(0)
  // A finished child stays listed while its turn continues, as in the CLI;
  // only the turn's own end folds the list into the summary line.
  useEffect(() => {
    if (anyActive) setOpen(true)
    else if (!runLive) setOpen(false)
  }, [anyActive, runLive])
  useEffect(() => () => window.clearTimeout(highlightTimerRef.current), [])
  const activateFocus = useCallback((targetKey: string, scrolledByTimeline: boolean, pendingId?: number) => {
    const nowMs = Date.now()
    const matchingPending = (
      pendingSubagentFocus
      && pendingSubagentFocus.key === targetKey
      && pendingSubagentFocus.sessionId === sessionId
      && (pendingId == null || pendingSubagentFocus.id === pendingId)
    ) ? pendingSubagentFocus : null

    let remainingHighlightMs = SUBAGENT_FOCUS_HIGHLIGHT_MS
    let shouldFocus = true
    if (matchingPending) {
      const id = matchingPending.id
      consumedFocusIdRef.current = id
      const active = document.activeElement
      const activeIsBody = !active || active === document.body || active === document.documentElement
      const activeIsTarget = Boolean(active?.closest?.('[data-subagent-key]')?.getAttribute('data-subagent-key') === targetKey)
      const activeIsOrigin = Boolean(active && active === matchingPending.originElement)
      const userFocusedElsewhere = !activeIsBody && !activeIsTarget && !activeIsOrigin
      if (userFocusedElsewhere) matchingPending.userMovedFocus = true
      shouldFocus = !matchingPending.userMovedFocus && (!matchingPending.didFocusTarget || activeIsBody || activeIsTarget)

      if (matchingPending.highlightUntil == null) {
        const until = nowMs + SUBAGENT_FOCUS_HIGHLIGHT_MS
        matchingPending.highlightUntil = until
        matchingPending.expiresAt = until
        matchingPending.rescheduleExpiry(SUBAGENT_FOCUS_HIGHLIGHT_MS)
      } else {
        remainingHighlightMs = matchingPending.highlightUntil - nowMs
        if (remainingHighlightMs <= 0) {
          clearPendingSubagentFocus(id)
          return
        }
      }
    } else {
      const active = document.activeElement
      const activeIsBody = !active || active === document.body || active === document.documentElement
      const activeIsJump = Boolean(active?.classList?.contains('subagent-row-continuation'))
      shouldFocus = activeIsBody || activeIsJump
    }

    setOpen(true)
    setFocusState(current => ({
      key: targetKey,
      nonce: (current?.nonce ?? 0) + 1,
      scrolledByTimeline,
      shouldFocus,
      focusId: matchingPending?.id ?? pendingId
    }))
    window.clearTimeout(highlightTimerRef.current)
    highlightTimerRef.current = window.setTimeout(() => {
      highlightTimerRef.current = undefined
      setFocusState(current => current?.key === targetKey ? null : current)
    }, remainingHighlightMs)
  }, [sessionId])
  useEffect(() => {
    if (!open || !focusState) return
    const rows = rootRef.current?.querySelectorAll<HTMLElement>('[data-subagent-key]')
    if (!rows) return
    for (const el of rows) {
      if (el.dataset.subagentKey === focusState.key) {
        el.scrollIntoView?.({ block: focusState.scrolledByTimeline ? 'nearest' : 'center', behavior: 'smooth' })
        const pending = pendingSubagentFocus && focusState.focusId === pendingSubagentFocus.id ? pendingSubagentFocus : null
        if (focusState.shouldFocus && !(pending?.userMovedFocus)) {
          const toggle = el.querySelector<HTMLButtonElement>('.subagent-row-toggle')
          if (toggle) {
            if (pending) pending.didFocusTarget = true
            toggle.focus({ preventScroll: true })
          }
        }
        break
      }
    }
  }, [focusState, open])
  useEffect(() => {
    const onFocus = (raw: globalThis.Event) => {
      const detail = (raw as CustomEvent<{ sessionId?: string; key?: string; scrolledByTimeline?: boolean; focusId?: number }>).detail
      if (!detail?.key) return
      if (detail.sessionId && detail.sessionId !== sessionId) return
      if (!agentsRef.current.some(agent => agent.key === detail.key)) return
      activateFocus(detail.key, Boolean(detail.scrolledByTimeline), detail.focusId)
    }
    window.addEventListener('agentsdock:focus-subagent', onFocus)
    return () => window.removeEventListener('agentsdock:focus-subagent', onFocus)
  }, [activateFocus, sessionId])
  useEffect(() => {
    const pending = pendingSubagentFocus
    if (!pending || pending.sessionId !== sessionId) return
    if (Date.now() > pending.expiresAt) {
      clearPendingSubagentFocus(pending.id)
      return
    }
    if (consumedFocusIdRef.current === pending.id) return
    if (agents.some(agent => agent.key === pending.key)) {
      activateFocus(pending.key, true, pending.id)
    }
  }, [activateFocus, agents, sessionId])
  const counts = new Map<SubagentStatus, number>()
  for (const agent of agents) {
    const status = isSubagentActive(agent) ? 'running' : agent.status
    counts.set(status, (counts.get(status) ?? 0) + 1)
  }
  const summary = [
    timelineCount('subagents', agents.length),
    ...SUBAGENT_SUMMARY_ORDER.filter(status => counts.has(status))
      .map(status => t('timeline.subagents.statusCount', { count: counts.get(status)!, status: subagentStatusLabel(status) }))
  ].join(' · ')
  return <div ref={rootRef} className={`subagent-rows${open ? ' open' : ''}`}>
    <button type="button" className="subagent-rows-summary" aria-expanded={open} onClick={() => setOpen(value => !value)}>
      <ChevronRight size={12} aria-hidden="true" /><Bot size={12} aria-hidden="true" /><span>{summary}</span>
    </button>
    {open && <ul className="subagent-rows-list" aria-label={t('timeline.subagents.title')}>
      {agents.map(agent => <SubagentRow key={agent.key} sessionId={sessionId} agent={agent} now={now} focused={focusState?.key === agent.key} />)}
    </ul>}
  </div>
}

const SUBAGENT_LOG_PREVIEW_LINES = 20

function focusSubagentRow(detail: { sessionId: string; key: string; runId?: string; seq?: number }): void {
  clearPendingSubagentFocus()
  const focusId = ++pendingSubagentFocusSeq
  const originElement = document.activeElement
  const onFocusIn = (ev: globalThis.Event) => {
    const pending = pendingSubagentFocus
    if (!pending || pending.id !== focusId) return
    const target = ev.target instanceof Element ? ev.target : null
    if (!target || target === pending.originElement) return
    if (target.closest?.('[data-subagent-key]')?.getAttribute('data-subagent-key') === detail.key) return
    pending.userMovedFocus = true
  }
  document.addEventListener('focusin', onFocusIn, true)
  let expiryTimer = window.setTimeout(() => clearPendingSubagentFocus(focusId), SUBAGENT_FOCUS_MOUNT_TIMEOUT_MS)
  pendingSubagentFocus = {
    id: focusId,
    sessionId: detail.sessionId,
    key: detail.key,
    expiresAt: Date.now() + SUBAGENT_FOCUS_MOUNT_TIMEOUT_MS,
    highlightUntil: null,
    originElement,
    userMovedFocus: false,
    didFocusTarget: false,
    rescheduleExpiry: (delayMs: number) => {
      window.clearTimeout(expiryTimer)
      expiryTimer = window.setTimeout(() => clearPendingSubagentFocus(focusId), delayMs)
    },
    cleanup: () => {
      document.removeEventListener('focusin', onFocusIn, true)
      window.clearTimeout(expiryTimer)
    }
  }
  window.dispatchEvent(new CustomEvent('agentsdock:focus-subagent', { detail: { ...detail, focusId, scrolledByTimeline: false } }))
}

function SubagentRow({ sessionId, agent, now, focused = false }: { sessionId: string; agent: SubagentActivity; now: number; focused?: boolean }) {
  const [logOpen, setLogOpen] = useState(false)
  const [showAll, setShowAll] = useState(false)
  const active = isSubagentActive(agent)
  const start = Date.parse(agent.startedAt)
  const end = active ? now : Date.parse(agent.updatedAt)
  const elapsed = formatDuration(Number.isFinite(start) && Number.isFinite(end) ? Math.max(0, end - start) / 1000 : 0)
  const detail = active ? agent.latestActivity : agent.summary || agent.latestActivity
  const logLines = logOpen ? subagentLogText(agent).split('\n') : []
  const hiddenLines = showAll ? 0 : Math.max(0, logLines.length - SUBAGENT_LOG_PREVIEW_LINES)
  const showResumedFrom = Boolean(agent.resumed || agent.resumedFromKey || (agent.continuationIndex != null && agent.continuationIndex > 1))
  const canJumpFrom = Boolean(agent.resumedFromKey && agent.resumedFromLoaded)
  const showResumedBy = Boolean(agent.resumedByKey)
  const canJumpBy = Boolean(agent.resumedByKey && agent.resumedByLoaded)
  const resumedFromLabel = `${t('timeline.subagent.resumedBadge')}${agent.continuationTotal && agent.continuationTotal > 1 && agent.continuationIndex ? ` ${agent.continuationIndex}/${agent.continuationTotal}` : ''}`
  const resumedByLabel = t('timeline.subagent.resumedWithStatus', { status: subagentStatusLabel(agent.resumedByStatus || 'running') })
  return <li data-subagent-key={agent.key} className={`subagent-row ${agent.status}${logOpen ? ' open' : ''}${focused ? ' focused' : ''}`}>
    <div className="subagent-row-head">
      <button type="button" className="subagent-row-toggle" aria-expanded={logOpen} onClick={() => { setLogOpen(value => !value); setShowAll(false) }}>
        <span className="subagent-row-status" title={subagentStatusLabel(agent.status)}>
          {active ? <span className="activity-ring" aria-hidden="true" />
            : agent.status === 'completed' ? <Check size={12} aria-hidden="true" />
              : agent.status === 'failed' ? <X size={12} aria-hidden="true" />
                : <Square size={10} aria-hidden="true" />}
        </span>
        <strong>{subagentDisplayName(agent)}</strong>
        {agent.kind && <small className="subagent-row-kind">{agent.kind}</small>}
        <span className="subagent-row-elapsed">{elapsed}</span>
        {detail && <span className="subagent-row-detail">{detail}</span>}
      </button>
      {(showResumedFrom || showResumedBy) && <span className="subagent-row-continuations">
        {showResumedFrom && (canJumpFrom
          ? <button
              type="button"
              className="subagent-row-continuation resumed"
              title={t('timeline.subagent.jumpToEarlier')}
              onClick={() => focusSubagentRow({ sessionId, key: agent.resumedFromKey!, runId: agent.resumedFromRunId, seq: agent.resumedFromSeq })}
            >{resumedFromLabel}</button>
          : <span className="subagent-row-continuation resumed static">{resumedFromLabel}</span>)}
        {showResumedBy && (canJumpBy
          ? <button
              type="button"
              className="subagent-row-continuation"
              title={t('timeline.subagent.jumpToResumed')}
              onClick={() => focusSubagentRow({ sessionId, key: agent.resumedByKey!, runId: agent.resumedByRunId, seq: agent.resumedBySeq })}
            >{resumedByLabel} ↗</button>
          : <span className="subagent-row-continuation static">{resumedByLabel}</span>)}
      </span>}
    </div>
    {logOpen && <>
      {hiddenLines > 0 && <button type="button" className="subagent-row-log-more" onClick={() => setShowAll(true)}>{t('timeline.subagents.showAllLog', { count: logLines.length })}</button>}
      <pre className="subagent-row-log">{logLines.slice(hiddenLines).join('\n')}</pre>
    </>}
  </li>
}

function activityDuration(item: ProgressItem | undefined, events: Event[], now: number): string {
  if (!item) return formatDuration(0)
  const start = Date.parse(item.startedAt || events[0]?.ts || '')
  const terminal = Date.parse(item.stoppedAt || item.finishedAt || events.at(-1)?.ts || '')
  if (!Number.isFinite(start)) return formatDuration(0)
  const end = item.active !== false && !item.stoppedAt ? now : terminal
  return formatDuration(Math.max(0, (Number.isFinite(end) ? end : start) - start) / 1000)
}

function tracePartKey(part: TracePart): string {
  return part.kind === 'activity' ? part.entry.key : part.system.key
}

function TracePartView({ part, sessionId, profileScope, nativeCodex = false, showPlaintext = false }: { part: TracePart; sessionId: string; profileScope: WorkspaceProfileScope | null; nativeCodex?: boolean; showPlaintext?: boolean }) {
  if (part.kind === 'lifecycle') {
    return <li className="run-activity-lifecycle"><LiveLifecycleMarker item={part.system} sessionId={sessionId} profileScope={profileScope} /></li>
  }
  if (part.entry.kind === 'commentary') return <TraceCommentaryEvent entry={part.entry} sessionId={sessionId} />
  if (part.entry.kind === 'reasoning') return nativeCodex
    ? <CodexReasoningEvent entry={{ ...part.entry, events: part.entry.events.filter(event => showPlaintext || event.phase !== 'reasoning') }} sessionId={sessionId} expanded labeled={showPlaintext} />
    : <TraceReasoningEvent entry={part.entry} sessionId={sessionId} />
  return <ToolEvent entry={part.entry} nativeCodex={nativeCodex} />
}

function runActivitySupportSummary(parts: TracePart[], extraToolCount = 0): string {
  let toolCount = extraToolCount
  let thinkingCount = 0
  let statusCount = 0
  for (const part of parts) {
    if (part.kind === 'lifecycle') {
      statusCount++
    } else if (part.entry.kind === 'tool') {
      toolCount++
    } else if (part.entry.kind === 'reasoning') {
      thinkingCount += part.entry.events.length
    }
  }
  return [
    toolCount ? timelineCount('toolCalls', toolCount) : '',
    thinkingCount ? timelineCount('thinkingUpdates', thinkingCount) : '',
    statusCount ? timelineCount('statusUpdates', statusCount) : ''
  ].filter(Boolean).join(' · ') || t('timeline.activity.supportingActivity')
}

function RunActivitySupportGroup({ parts, extraToolCount = 0, sessionId, profileScope, nativeCodex = false, activeToolKey = null, runLive = false }: { parts: TracePart[]; extraToolCount?: number; sessionId: string; profileScope: WorkspaceProfileScope | null; nativeCodex?: boolean; activeToolKey?: string | null; runLive?: boolean }) {
  useLocale()
  const [open, setOpen] = useState(false)
  const detailsId = useId()
  const activePart = nativeCodex && runLive ? parts.find(part => part.kind === 'activity'
    && part.entry.kind === 'tool' && part.entry.key === activeToolKey && !part.entry.finished) : undefined
  const activeTool = activePart?.kind === 'activity' && activePart.entry.kind === 'tool' ? activePart.entry : null
  const toolsOnly = nativeCodex && parts.every(part => part.kind === 'activity' && part.entry.kind === 'tool')
  if (!parts.length) return null
  if (toolsOnly && extraToolCount === 0 && parts.length === 1 && parts[0].kind === 'activity' && parts[0].entry.kind === 'tool') {
    return <ToolEvent entry={parts[0].entry} nativeCodex active={Boolean(activeTool)} runLive={runLive} />
  }
  const completedTools = toolsOnly && parts.every(part => part.kind === 'activity' && part.entry.kind === 'tool' && part.entry.finished)
  // One chronological group owns the current status and its command history;
  // the running tool must not create a second row beside the finished calls.
  const summary = activeTool ? `${t('timeline.ui.running')} ${toolHeadline(activeTool.started ?? activeTool.finished!)}`
    : completedTools ? t('timeline.activity.ranCommands') : runActivitySupportSummary(parts, extraToolCount)
  return <li className={`run-activity-support${open ? ' open' : ''}`}>
    <button
      type="button"
      className={`run-activity-support-toggle${nativeCodex ? ' codex-activity-line' : ''}${activeTool ? ' is-active' : ''}`}
      aria-expanded={open}
      aria-controls={detailsId}
      onClick={() => setOpen(value => !value)}
    >{toolsOnly || activeTool ? <TerminalSquare size={14} aria-hidden="true" /> : <ChevronRight size={12} aria-hidden="true" />}<span>{summary}</span>{(toolsOnly || activeTool) && <ChevronRight size={12} aria-hidden="true" />}</button>
    {open && <ol id={detailsId} className="run-activity-support-details" aria-label={summary}>
      {parts.map(part => nativeCodex && part.kind === 'activity' && part.entry.kind === 'tool'
        ? <ToolEvent key={part.entry.key} entry={part.entry} nativeCodex runLive={runLive} />
        : <TracePartView key={tracePartKey(part)} part={part} sessionId={sessionId} profileScope={profileScope} />)}
    </ol>}
  </li>
}

function TraceCommentaryEvent({ entry, sessionId }: { entry: TraceCommentaryEntry; sessionId: string }) {
  return <li className="trace-activity-item commentary" data-event-seq={entry.seq}>
    <span className="trace-activity-marker" aria-hidden="true"><Sparkles size={12} /></span>
    <div className="trace-commentary"><MarkdownContent text={traceReasoningText(entry.event)} sessionId={sessionId} fold={false} /></div>
  </li>
}

function selectDisjointTraceCounts(events: readonly Event[]): NonNullable<Event['trace_counts']>[] {
  const candidates: NonNullable<Event['trace_counts']>[] = []
  for (const event of events) {
    const counts = event.trace_counts
    if (
      !counts
      || !Number.isFinite(counts.from_seq)
      || !Number.isFinite(counts.through_seq)
      || counts.from_seq <= 0
      || counts.through_seq < counts.from_seq
      || !Number.isFinite(counts.tool_count)
      || counts.tool_count < 0
      || !Number.isFinite(counts.summary_count)
      || counts.summary_count < 0
    ) continue
    candidates.push(counts)
  }
  if (!candidates.length) return []
  candidates.sort((left, right) => (
    left.from_seq - right.from_seq
    || (right.through_seq - right.from_seq) - (left.through_seq - left.from_seq)
    || right.tool_count - left.tool_count
  ))
  const selected: NonNullable<Event['trace_counts']>[] = []
  for (const candidate of candidates) {
    const previous = selected.at(-1)
    if (previous && candidate.from_seq <= previous.through_seq) continue
    selected.push(candidate)
  }
  return selected
}

function summarizeTrace(
  events: Event[],
  sessionId: string,
  toolCount: number,
  options?: { allEvents?: readonly Event[]; includeReasoning?: boolean; includeCommentary?: boolean }
): {
  toolCount: number
  summaryCount: number
  preview: string
  canonicalDiff?: Event
} {
  let summaryCount = 0
  let lastTool: Event | undefined
  let lastThought: Event | undefined
  let canonicalDiff: Event | undefined
  for (const event of events) {
    if (event.type === 'tool_started' || event.type === 'tool_finished') {
      lastTool = event
    } else if ((event.type === 'reasoning_summary' || event.type === 'reasoning_text' || isPublicCommentary(event)) && traceReasoningText(event)) {
      summaryCount++
      lastThought = event
    }
    if (event.session_id === sessionId && event.type === 'code_diff' && event.run_id) canonicalDiff = event
  }
  const baselines = selectDisjointTraceCounts(options?.allEvents ?? events)
  let resolvedToolCount = toolCount
  let resolvedSummaryCount = summaryCount
  if (baselines.length) {
    const includeReasoning = options?.includeReasoning ?? true
    const includeCommentary = options?.includeCommentary ?? true
    let baselineTools = 0
    let baselineSummaries = 0
    const seenToolIds = new Set<string>()
    const openToolIds = new Set<string>()
    for (const baseline of baselines) {
      baselineTools += baseline.tool_count
      baselineSummaries += baseline.summary_count
        + (includeReasoning ? baseline.reasoning_count ?? 0 : 0)
        + (includeCommentary ? baseline.commentary_count ?? 0 : 0)
      for (const id of baseline.open_tool_ids ?? []) {
        const clean = id.trim()
        if (!clean || seenToolIds.has(clean)) continue
        seenToolIds.add(clean)
        openToolIds.add(clean)
      }
    }
    const covered = (seq: number) => baselines.some(interval => seq >= interval.from_seq && seq <= interval.through_seq)
    let pendingLegacy: { runId: string; name: string } | null = null
    const seenReasoningItems = new Set<string>()
    const ordered = [...events].sort((left, right) => left.seq - right.seq)
    for (const event of ordered) {
      if (covered(event.seq)) continue
      if (event.type === 'tool_started') {
        const id = event.tool_id?.trim() || event.tool?.id?.trim() || ''
        if (id) {
          if (!seenToolIds.has(id)) {
            seenToolIds.add(id)
            openToolIds.add(id)
            baselineTools += 1
          }
        } else {
          baselineTools += 1
          pendingLegacy = { runId: event.run_id?.trim() || '', name: event.tool?.name?.trim() || '' }
        }
      } else if (event.type === 'tool_finished') {
        const id = event.tool_id?.trim() || event.tool?.id?.trim() || ''
        if (id) {
          if (openToolIds.has(id)) {
            openToolIds.delete(id)
          } else if (!seenToolIds.has(id)) {
            seenToolIds.add(id)
            baselineTools += 1
          }
        } else {
          const runId = event.run_id?.trim() || ''
          const name = event.tool?.name?.trim() || ''
          if (pendingLegacy && pendingLegacy.name && pendingLegacy.name === name && pendingLegacy.runId === runId) {
            pendingLegacy = null
          } else {
            baselineTools += 1
            pendingLegacy = null
          }
        }
      } else if ((event.type === 'reasoning_summary' || event.type === 'reasoning_text' || isPublicCommentary(event)) && traceReasoningText(event)) {
        if (isPublicCommentary(event)) {
          if (includeCommentary) baselineSummaries += 1
          continue
        }
        const itemId = event.item_id?.trim()
        if (itemId) {
          const key = `${event.run_id?.trim() || ''}:${itemId}`
          if (seenReasoningItems.has(key)) continue
          seenReasoningItems.add(key)
        }
        if (event.phase === 'reasoning' && !includeReasoning) continue
        baselineSummaries += 1
      }
    }
    resolvedToolCount = baselineTools
    resolvedSummaryCount = baselineSummaries
  }
  const supersededCursorRetryNotice = Boolean(
    lastThought
    && lastTool
    && lastTool.seq > lastThought.seq
    && lastThought.type === 'reasoning_summary'
    && lastThought.phase === 'commentary'
    && lastThought.backend === 'cursor'
    && lastThought.imported !== true
  )
  return {
    toolCount: resolvedToolCount,
    summaryCount: resolvedSummaryCount,
    preview: boundedTracePreview(
      (!supersededCursorRetryNotice && lastThought ? traceSummaryPreview(traceReasoningText(lastThought)) : '') || toolHeadline(lastTool),
      TRACE_HEADER_PREVIEW_CHARS
    ),
    canonicalDiff
  }
}

function traceSummaryPreview(value?: string | null): string {
  return (value || '')
    .trim()
    .replace(/^#{1,6}\s+/gm, '')
    .replace(/\*\*([^*]+)\*\*/g, '$1')
    .replace(/__([^_]+)__/g, '$1')
    .replace(/`([^`]+)`/g, '$1')
    .replace(/\n{3,}/g, '\n\n')
}

function boundedTracePreview(value: string, limit: number): string {
  if (value.length <= limit) return value
  return `${value.slice(0, Math.max(0, limit - 1)).trimEnd()}…`
}

function CodexReasoningEvent({ entry, sessionId, activeKey = null, expanded = false, labeled = false }: { entry: TraceReasoningEntry; sessionId: string; activeKey?: string | null; expanded?: boolean; labeled?: boolean }) {
  return <>{entry.events.map(event => <CodexReasoningUpdate key={reasoningItemKey(event)} event={event} sessionId={sessionId} active={reasoningItemKey(event) === activeKey} expanded={expanded} labeled={labeled} />)}</>
}

function CodexReasoningUpdate({ event, sessionId, active, expanded, labeled }: { event: Event; sessionId: string; active: boolean; expanded: boolean; labeled: boolean }) {
  const [open, setOpen] = useState(expanded)
  useEffect(() => setOpen(expanded), [expanded])
  const detailsId = useId()
  const text = traceReasoningText(event)
  const headline = boundedTracePreview(traceSummaryPreview(text).split('\n').find(line => line.trim()) || '', TRACE_REASONING_PREVIEW_CHARS)
  return <li className={`trace-activity-item reasoning codex-reasoning${active ? ' has-active-reasoning' : ''}`} data-event-seq={progressEventSequence(event)}>
    <div className="trace-reasoning">
      {(labeled || event.phase === 'reasoning') && <small className="muted codex-reasoning-kind">{t(event.phase === 'reasoning' ? 'timeline.activity.providerReasoning' : 'timeline.activity.reasoningSummary')}</small>}
      <button type="button" className={`codex-activity-line${active ? ' is-active' : ''}${open ? ' is-expanded' : ''}`} aria-label={boundedTracePreview(headline, TRACE_REASONING_ACCESSIBLE_CHARS)} aria-expanded={open} aria-controls={detailsId} onClick={() => setOpen(value => !value)} title={headline}>
        {!open && <Sparkles size={14} aria-hidden="true" />}<span className={open ? 'sr-only' : undefined}>{headline}</span><ChevronRight size={12} aria-hidden="true" />
      </button>
      {event.partial === true && <small className="muted codex-partial-summary">{t(event.phase === 'reasoning' ? 'timeline.activity.partialProviderReasoning' : 'timeline.ui.partialThinkingSummary')}</small>}
      {open && <div id={detailsId} className="trace-reasoning-body codex-reasoning-detail"><MarkdownContent text={text} sessionId={sessionId} fold={false} /></div>}
    </div>
  </li>
}

function TraceReasoningEvent({ entry, sessionId, expanded = true }: { entry: TraceReasoningEntry; sessionId: string; expanded?: boolean }) {
  useLocale()
  const [open, setOpen] = useState(expanded)
  useEffect(() => setOpen(expanded), [expanded])
  const detailsId = useId()
  const preview = boundedTracePreview(
    entry.events.map(event => traceSummaryPreview(traceReasoningText(event))).filter(Boolean).join('\n'),
    TRACE_REASONING_PREVIEW_CHARS
  )
  const updateLabel = entry.events.length === 1 ? t('timeline.ui.thinkingSummary') : timelineCount('thinkingUpdates', entry.events.length)
  const accessiblePreview = boundedTracePreview(preview.replace(/\s+/g, ' '), TRACE_REASONING_ACCESSIBLE_CHARS)
  return <li className="trace-activity-item reasoning" data-event-seq={entry.seq}>
    <span className="trace-activity-marker" aria-hidden="true"><Sparkles size={12} /></span>
    <div className="trace-reasoning">
      <button type="button" className="trace-reasoning-toggle" aria-label={open ? updateLabel : `${updateLabel}. ${accessiblePreview}`} aria-expanded={open} aria-controls={detailsId} onClick={() => setOpen(value => !value)}>
        <span className="trace-reasoning-preview" aria-hidden="true">{open ? updateLabel : preview}</span>
        {!open && entry.events.length > 1 && <small>{timelineCount('updates', entry.events.length)}</small>}
        <ChevronRight size={12} aria-hidden="true" />
      </button>
      {open && <div id={detailsId} className="trace-reasoning-body" tabIndex={0}>
        {entry.events.map(event => <div className="trace-reasoning-update" key={reasoningItemKey(event)}>
          {event.partial === true && <small className="muted">{t('timeline.ui.partialThinkingSummary')}</small>}
          <MarkdownContent text={traceReasoningText(event)} sessionId={sessionId} fold={false} />
        </div>)}
      </div>}
    </div>
  </li>
}

/** Copies a tool call's input or result, like the code toolbar on Markdown code blocks. */
function ToolTextCopyButton({ text }: { text: string }) {
  const [copied, setCopied] = useState(false)
  const copy = async () => {
    try {
      await window.agentsDock.native.writeClipboard(text)
      setCopied(true)
      window.setTimeout(() => setCopied(false), 1200)
    } catch (error) {
      useAppStore.getState().setError(error instanceof Error ? error.message : String(error))
    }
  }
  return <button type="button" className="tool-event-copy" title={t('timeline.ui.copy')} aria-label={t('timeline.ui.copy')} onClick={() => void copy()}>
    {copied ? <Check size={12} aria-hidden="true" /> : <Copy size={12} aria-hidden="true" />}
  </button>
}

function traceToolHasInput(entry: TraceToolEntry): boolean {
  const input = entry.started?.tool?.input ?? entry.finished?.tool?.input
  if (input == null) return false
  return typeof input !== 'object' || Array.isArray(input) || Object.keys(input).length > 0
}

function traceToolInput(entry: TraceToolEntry): string {
  const input = entry.started?.tool?.input ?? entry.finished?.tool?.input
  if (!traceToolHasInput(entry) || input == null) return ''
  return readableToolInput(entry.started?.tool?.name ?? entry.finished?.tool?.name, input)
}

/** A result that is one JSON object or array reads as key: value lines; anything else stays as the tool wrote it. */
function readableToolOutput(output: string): string {
  const trimmed = output.trim()
  const first = trimmed[0]
  const last = trimmed[trimmed.length - 1]
  if (!((first === '{' && last === '}') || (first === '[' && last === ']'))) return output
  try {
    return readableValue(JSON.parse(trimmed))
  } catch {
    return output
  }
}

function traceToolStatus(entry: TraceToolEntry): { label: string; tone: string } {
  if (!entry.finished) return { label: t('timeline.ui.running'), tone: 'running' }
  if (entry.finished.stopped) return { label: t('timeline.ui.stopped'), tone: 'stopped' }
  if (entry.finished.is_error || (entry.finished.exit_code != null && entry.finished.exit_code !== 0)) {
    return {
      label: entry.finished.exit_code != null ? t('timeline.trace.exitCode', { code: entry.finished.exit_code }) : t('timeline.ui.failed'),
      tone: 'error'
    }
  }
  return { label: t('timeline.ui.success'), tone: 'success' }
}

function ToolEvent({ entry, nativeCodex = false, active = false, runLive = false }: { entry: TraceToolEntry; nativeCodex?: boolean; active?: boolean; runLive?: boolean }) {
  useLocale()
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const [open, setOpen] = useState(false)
  const [loadedBlob, setLoadedBlob] = useState<{ generation: number; sha256: string; text: string; truncated: boolean } | null>(null)
  const [loadingBlob, setLoadingBlob] = useState(false)
  const [blobError, setBlobError] = useState<string | null>(null)
  const detailsId = useId()
  const event = entry.started ?? entry.finished!
  const name = entry.started?.tool?.name || entry.finished?.tool?.name || t('timeline.ui.tool')
  const status = traceToolStatus(entry)
  const input = open ? traceToolInput(entry) : ''
  const rawOutput = entry.finished?.output || entry.finished?.message || ''
  const candidateBlob = validOutputBlob(entry.finished?.output_blob)
  const outputBlob = candidateBlob && (!rawOutput || entry.finished?.output_truncated === true) ? candidateBlob : null
  const activeLoadedBlob = outputBlob && loadedBlob?.generation === profileGeneration && loadedBlob.sha256 === outputBlob.sha256
    ? loadedBlob
    : null
  const previewOutput = open
    ? outputBlob
      ? formatOutputBlobPreview(outputBlob)
      : rawOutput
        ? compactToolOutputPreview(readableToolOutput(rawOutput))
        : ''
    : ''
  const output = activeLoadedBlob
    ? (activeLoadedBlob.truncated ? `${activeLoadedBlob.text}\n… (output truncated)` : activeLoadedBlob.text)
    : previewOutput
  const hasDetails = traceToolHasInput(entry) || Boolean(rawOutput) || Boolean(outputBlob)
  const canLoadFullBlob = Boolean(outputBlob && !activeLoadedBlob && typeof window.agentsDock?.timeline?.blob === 'function')
  const loadFullBlob = async () => {
    if (!outputBlob || loadingBlob || typeof window.agentsDock?.timeline?.blob !== 'function') return
    const requestedGeneration = profileGeneration
    const requestedSha = outputBlob.sha256
    setLoadingBlob(true)
    setBlobError(null)
    try {
      const result = await window.agentsDock.timeline.blob(requestedSha)
      if (useAppStore.getState().profileGeneration !== requestedGeneration) return
      setLoadedBlob({ generation: requestedGeneration, sha256: requestedSha, text: result.text, truncated: result.truncated })
    } catch (error) {
      if (useAppStore.getState().profileGeneration !== requestedGeneration) return
      setBlobError(errorMessage(error))
    } finally {
      setLoadingBlob(false)
    }
  }
  const nativeLabel = !entry.finished && runLive ? t('timeline.ui.running')
    : !entry.finished ? t('timeline.ui.stopped')
    : status.tone === 'success' ? t('timeline.activity.ran') : status.label
  const headline = nativeCodex ? <>
    <TerminalSquare size={14} aria-hidden="true" /><span>{nativeLabel} {toolHeadline(event)}</span>
    {hasDetails && <ChevronRight size={12} aria-hidden="true" />}
  </> : <>
    <strong>{name}</strong>
    <small className={`tool-event-status ${status.tone}`}>{status.label}</small>
    {hasDetails && <ChevronRight size={12} aria-hidden="true" />}
  </>
  return <li className="trace-activity-item tool" data-event-seq={entry.seq}>
    <span className="trace-activity-marker" aria-hidden="true"><Wrench size={12} /></span>
    <div className="tool-event">
      {hasDetails
        ? <button type="button" className={`tool-event-toggle${nativeCodex ? ' codex-activity-line' : ''}${active ? ' is-active' : ''}`} aria-expanded={open} aria-controls={detailsId} onClick={() => setOpen(value => !value)}>{headline}</button>
        : <div className={`tool-event-toggle${nativeCodex ? ' codex-activity-line' : ''}${active ? ' is-active' : ''}`}>{headline}</div>}
      {open && hasDetails && <div id={detailsId} className="tool-event-body">
        {input && <section><small>{t('timeline.ui.input')}<ToolTextCopyButton text={input} /></small><pre>{input}</pre></section>}
        {(output || outputBlob) && <section>
          <small>{t('timeline.ui.result')}<ToolTextCopyButton text={output} /></small>
          {output && <pre>{output}</pre>}
          {canLoadFullBlob && outputBlob && <div className="trace-detail-actions">
            <button type="button" disabled={loadingBlob} onClick={() => void loadFullBlob()}>
              {loadingBlob ? 'Loading full output…' : `Load full output (${formatBlobByteSize(outputBlob.byte_size)})`}
            </button>
          </div>}
          {blobError && <p className="tool-event-blob-error" role="alert">{blobError}</p>}
        </section>}
      </div>}
    </div>
  </li>
}

function SystemView({ item, sessionId, profileScope, pinned, codexLifecycleActive }: { item: SystemItem; sessionId: string; profileScope: WorkspaceProfileScope | null; pinned: boolean; codexLifecycleActive: boolean }) {
  useLocale()
  const event = item.event
  const routeAudit = event.type === 'agent_handoff_route_created' ? 'created'
    : event.type === 'agent_handoff_route_updated' ? 'updated'
      : event.type === 'agent_handoff_route_deleted' ? 'deleted' : null
  const handoverArchived = event.type === 'agent_handoff_chat_archived'
  const routeTargetTitle = useAppStore(state => (routeAudit || handoverArchived) && profileScope
    && state.activeProfileId === profileScope.profileId
    && state.profileGeneration === profileScope.profileGeneration
    ? state.sessions.find(session => session.id === event.target_session_id)?.title : undefined)
  if (event.type === 'turn_started' && event.purpose === 'restart_resume' && event.provider_generated) {
    return <article className="system-row" data-event-id={event.id}>
      <span className="system-icon"><History size={15} /></span>
      <div><header><strong>{t('timeline.restartResumed')}</strong><time>{formatTime(event.ts)}</time></header></div>
    </article>
  }
  if (isImportedProviderInterruption(event)) return <article className="system-row" data-event-id={event.id}>
    <span className="system-icon"><History size={15} /></span>
    <div><header><strong>{t('timeline.providerInterruption.title')}</strong><time>{formatTime(event.provider_origin.timestamp)}</time></header>
      <p>{t(`timeline.providerInterruption.${event.provider_origin.cause}`)}</p>
    </div>
  </article>
  if (item.importedDelivery) return <ImportedCrossChatDeliveryView item={item} sessionId={sessionId} profileScope={profileScope} />
  if (item.mailboxMessages) return <ChatInboxGroup item={item} sessionId={sessionId} profileScope={profileScope} />
  if (item.crossChatMessage) return <CrossChatMessageView item={item} sessionId={sessionId} profileScope={profileScope} />
  if (codexLifecycleSemanticKey(event)) return <CodexLifecycleView item={item} sessionId={sessionId} active={codexLifecycleActive} />
  if (item.key.startsWith('provider-interaction-audit:')) return <ProviderInteractionAuditView item={item} />
  if (event.type.startsWith('cross_chat_exchange_') && event.exchange_id?.trim()) return <CrossChatExchangeView item={item} sessionId={sessionId} profileScope={profileScope} />
  if (event.type.startsWith('cross_chat_')) return <CrossChatView item={item} sessionId={sessionId} profileScope={profileScope} />
  if (event.type === 'team_message_sent') return <TeamMessageSentView event={event} profileScope={profileScope} />
  if (event.type === 'emergency_alert_raised') return <EmergencyAlertView event={event} sessionId={sessionId} />
  // A batch removed by Reload history leaves no mark; only a rewind is a point in the conversation.
  if (event.type === 'history_rewound' && event.reason === 'history_reload') return null
  if (event.type === 'history_rewound' || event.type === 'workspace_checkpoint_restored') return <article className="system-row" data-event-id={event.id}>
    <span className="system-icon"><History size={15} /></span>
    <div><header><strong>{t(event.type === 'history_rewound' ? 'timeline.rewind.rewoundHere' : 'timeline.rewind.checkpointRestored')}</strong><time>{formatTime(event.ts)}</time></header>
      {(event.read_mail_removed ?? 0) > 0 && <p>{t('timeline.rewind.readMailRemoved', { count: event.read_mail_removed! })}</p>}
    </div>
  </article>
  if (handoverArchived) {
    const archivedTitle = routeTargetTitle?.trim() || event.target_title?.trim() || t('timeline.ui.anotherChat')
    return <article className="system-row" data-event-id={event.id}>
      <span className="system-icon"><Archive size={15} /></span>
      <div><header><strong>{t('timeline.handoverArchived.title')}</strong><time>{formatTime(event.ts)}</time></header>
        <p>{t(event.handover_and_archive ? 'timeline.handoverArchived.handoverMessage' : 'timeline.handoverArchived.message', { title: archivedTitle })}</p>
      </div>
    </article>
  }
  const error = isTimelineError(event)
  const digest = isHandoffDigestEvent(event)
  const providerBackgroundTask = event.type === 'provider_background_task_update'
  const generating = digest && !['handoff_digest_received', 'handoff_digest_sent', 'handoff_digest_error'].includes(event.type)
  const icon = error ? <AlertTriangle size={15} /> : generating ? <LoaderCircle className="spin" size={15} /> : digest ? <Sparkles size={15} /> : <TerminalSquare size={15} />
  const title = routeAudit ? t(`timeline.route.${routeAudit}.title`)
    : providerBackgroundTask ? t('mergeTimeline.claudeBackgroundTask') : digest ? digestStatusTitle(event) : timelineEventLabel(event.type)
  // Route aliases are protocol handles, not chat names. Keep the receipt's
  // original data intact and resolve its exact target only for presentation.
  const text = routeAudit ? t(`timeline.route.${routeAudit}.message`, {
    title: routeTargetTitle?.trim() ? routeTargetTitle : event.target_title?.trim() ? event.target_title : t('timeline.ui.anotherChat')
  }) : digest ? digestStatusText(event) : messageText(event) || timelineEventLabel(event.type)
  const digestBody = event.type === 'handoff_digest_received' ? event.digest?.trim() : ''
  return <article className={`system-row ${error ? 'error' : digest ? 'digest' : ''}`} data-event-id={event.id}><span className="system-icon">{icon}</span><div><header><strong>{title}</strong><time>{formatTime(event.ts)}</time><button type="button" className={`pin-button ${pinned ? 'active' : ''}`} aria-pressed={pinned} title={pinned ? t('timeline.ui.unpinItem') : t('timeline.ui.pinItem')} onClick={() => runTimelineAction(toggleSystemPin(event, sessionId, profileScope, pinned, title, digestBody || text))}><Pin size={12} fill={pinned ? 'currentColor' : 'none'} /></button></header>{routeAudit ? <p>{text}</p> : <MarkdownContent text={text} sessionId={sessionId} compact />}{digestBody && <details className="digest-body"><summary>{t('timeline.ui.viewDigest')}</summary><MarkdownContent text={digestBody} sessionId={sessionId} /></details>}</div></article>
}

function ImportedCrossChatDeliveryView({ item, sessionId, profileScope }: { item: SystemItem; sessionId: string; profileScope: WorkspaceProfileScope | null }) {
  useLocale()
  const delivery = item.importedDelivery!
  const [expanded, setExpanded] = useState(false)
  useEffect(() => setExpanded(false), [item.key, sessionId])
  const message = { body: delivery.body, preview: '', bodyChars: delivery.body.length, bodyTruncated: false }
  const longBody = crossChatLegBodyIsLong(message)
  if (delivery.kind === 'status') return <article className="system-row" data-event-id={item.event.id}>
    <span className="system-icon"><MessageSquareShare size={14} /></span>
    <div>
      <header><strong>{t('timeline.exchange.statusUpdate')}</strong><time>{formatTime(item.event.ts)}</time></header>
      <MarkdownContent text={delivery.body} sessionId={sessionId} compact />
    </div>
  </article>
  return <article className="cross-chat-message incoming" data-event-id={item.event.id}>
    <div className="cross-chat-message-surface">
      <header>
        <MessageSquareShare size={13} aria-hidden="true" />
        <CrossChatPeerLink peerId={item.event.source_session_id} sessionId={sessionId} profileScope={profileScope}>{delivery.sender}</CrossChatPeerLink>
        <time>{formatTime(item.event.ts)}</time>
      </header>
      {delivery.editedByUser && <small>{t('timeline.handoff.editedByYou')}</small>}
      <MarkdownContent text={expanded || !longBody ? delivery.body : crossChatLegCollapsedText(message)} sessionId={sessionId} fold={false} />
      {longBody && <button type="button" className="cross-chat-message-expand" aria-expanded={expanded} onClick={() => setExpanded(value => !value)}>{expanded ? t('timeline.ui.showLess') : t('timeline.ui.viewMessage')}</button>}
    </div>
  </article>
}

function TeamMessageSentView({ event, profileScope }: { event: Event; profileScope: WorkspaceProfileScope | null }) {
  useLocale()
  const recipients = event.recipients ?? []
  const messageTitle = event.title?.trim()
  const names = recipients.map(recipient => (
    recipient.kind === 'all' ? t('teamNetwork.bulletin') : recipient.display_name
  )).filter(Boolean)
  const destination = names.length <= 3
    ? names.join(', ')
    : `${names.slice(0, 3).join(', ')} +${names.length - 3}`
  const isSkill = event.kind === 'skill'
  const allServers = event.destination === 'all_servers'
  const bulletin = !allServers && recipients.some(recipient => recipient.kind === 'all')
  const subject = messageTitle
    ? `“${messageTitle}”`
    : isSkill
      ? t('teamNetwork.timeline.skillSubject')
      : t('teamNetwork.timeline.messageSubject')
  const destinationText = bulletin ? t('teamNetwork.timeline.toBulletin')
    : allServers ? t('teamNetwork.timeline.toAllInboxes')
      : destination ? t('teamNetwork.timeline.toRecipient', { name: destination }) : t('teamNetwork.timeline.throughNetwork')
  const label = t(isSkill ? 'teamNetwork.timeline.published' : bulletin ? 'teamNetwork.timeline.broadcast' : 'teamNetwork.timeline.sent', { subject, destination: destinationText })
  const open = () => window.dispatchEvent(new CustomEvent('agentsdock:open-teamspace', {
    detail: { section: bulletin ? 'feed' : 'mail',
      ...(event.team_id && event.message_id ? { teamId: event.team_id, messageId: event.message_id,
        ...(bulletin ? {} : { mailboxBox: 'sent' }),
        ...(profileScope ? { profileId: profileScope.profileId,
          ...(profileScope.serverIdentity ? { serverIdentity: profileScope.serverIdentity } : {}) } : {}) } : {}) }
  }))
  return <button type="button" className="system-row team-message-sent" aria-label={t('teamNetwork.timeline.openMessage', { label })} onClick={open} data-event-id={event.id} data-message-id={event.message_id || undefined}>
    <span className="system-icon"><MessageSquareShare size={15} /></span>
    <span className="team-message-sent-label">{label}</span>
    <time>{formatTime(event.ts)}</time>
    <ChevronRight size={14} />
  </button>
}

interface ProviderInteractionAuditEntry {
  id: string
  latest: Event
  requested?: Event
  resolved?: Event
}

function ProviderInteractionAuditView({ item }: { item: SystemItem }) {
  useLocale()
  const events = item.events?.length ? item.events : [item.event]
  const provider = item.key.split(':')[1] || 'provider'
  const providerName = provider.charAt(0).toUpperCase() + provider.slice(1)
  const entries = providerInteractionAuditEntries(events)
  const requestCount = events.filter(event => event.type.endsWith('_interaction_requested')).length
  const resolvedCount = events.filter(event => event.type.endsWith('_interaction_resolved')).length
  const countLabel = [
    requestCount ? timelineCount('requests', requestCount) : '',
    resolvedCount ? timelineCount('resolved', resolvedCount) : ''
  ].filter(Boolean).join(' · ') || timelineCount('updates', events.length)

  return <details className="system-row provider-interaction-audit" data-event-id={item.event.id}>
    <summary>
      <span className="system-icon" aria-hidden="true"><History size={14} /></span>
      <strong>{t('timeline.requests.history', { provider: providerName })}</strong>
      <span className="provider-interaction-audit-count">{countLabel}</span>
      <time>{formatTime(item.event.ts)}</time>
    </summary>
    <div className="provider-interaction-audit-detail">
      <p>{t('mergeTimeline.requestHistoryReadOnly')}</p>
      <ol>
        {entries.map(entry => <li key={entry.id}>
          <span>
            <strong>{providerInteractionAuditLabel(entry)}</strong>
            <small>{providerInteractionAuditStatus(entry)}</small>
          </span>
          <time>{formatTime(entry.latest.ts)}</time>
        </li>)}
      </ol>
    </div>
  </details>
}

function providerInteractionAuditEntries(events: Event[]): ProviderInteractionAuditEntry[] {
  const entries = new Map<string, ProviderInteractionAuditEntry>()
  for (const event of [...events].sort((left, right) => left.seq - right.seq)) {
    const id = event.interaction_id?.trim() || event.interaction?.id?.trim() || event.id
    const existing = entries.get(id)
    const entry: ProviderInteractionAuditEntry = existing
      ? { ...existing, latest: event.seq >= existing.latest.seq ? event : existing.latest }
      : { id, latest: event }
    if (event.type.endsWith('_interaction_requested')) entry.requested = event
    if (event.type.endsWith('_interaction_resolved')) entry.resolved = event
    entries.set(id, entry)
  }
  return [...entries.values()].sort((left, right) => right.latest.seq - left.latest.seq)
}

function providerInteractionAuditLabel(entry: ProviderInteractionAuditEntry): string {
  const event = entry.requested ?? entry.resolved ?? entry.latest
  const method = event.interaction?.method || event.request_method || ''
  if (method.includes('commandExecution')) return t('timeline.ui.commandApproval')
  if (method.includes('fileChange') || method === 'applyPatchApproval') return t('timeline.ui.fileChangeApproval')
  if (method.includes('requestUserInput')) return t('timeline.ui.userInputRequest')
  if (method.includes('elicitation')) return t('timeline.ui.mCPInputRequest')
  if (method.includes('permissions')) return t('timeline.ui.permissionApproval')
  if (method.includes('tool')) return t('timeline.ui.toolApproval')
  if (method.includes('Approval') || method.includes('requestApproval')) return t('timeline.ui.approvalRequest')
  return t('timeline.ui.interactionRequest')
}

function providerInteractionAuditStatus(entry: ProviderInteractionAuditEntry): string {
  const resolution = entry.resolved?.resolution?.trim()
  if (!entry.resolved) return t('timeline.ui.requested')
  if (!resolution || resolution === 'answered') return t('timeline.ui.resolved')
  return timelineStatusLabel(resolution)
}

function EmergencyAlertView({ event, sessionId }: { event: Event; sessionId: string }) {
  useLocale()
  const session = useAppStore(state => (
    state.snapshots[sessionId]?.session
    ?? state.sessions.find(candidate => candidate.id === sessionId)
    ?? null
  ))
  const activeAlert = activeEmergencyAlert(session)
  const eventAlertId = event.emergency_alert_id?.trim() || event.emergency_alert?.id?.trim() || ''
  const acknowledgeable = Boolean(eventAlertId && activeAlert?.id === eventAlertId)
  const [acknowledging, setAcknowledging] = useState(false)
  const [acknowledgementFailed, setAcknowledgementFailed] = useState(false)
  useEffect(() => {
    setAcknowledging(false)
    setAcknowledgementFailed(false)
  }, [activeAlert?.id])
  const acknowledge = async () => {
    if (!acknowledgeable || acknowledging) return
    setAcknowledging(true)
    setAcknowledgementFailed(false)
    try {
      const acknowledged = await useAppStore.getState().acknowledgeEmergency(sessionId, eventAlertId)
      setAcknowledgementFailed(!acknowledged)
    } catch (error) {
      setAcknowledgementFailed(true)
      throw error
    } finally {
      setAcknowledging(false)
    }
  }
  const label = session?.title
    ? t('timeline.emergency.acknowledgeIn', { title: session.title })
    : t('timeline.ui.acknowledgeEmergency')
  return <article className="system-row emergency" data-event-id={event.id} data-alert-id={eventAlertId || undefined}>
    <span className="system-icon"><Siren size={15} aria-hidden="true" /></span>
    <div>
      <header><strong>{t('timeline.ui.emergencyAlertRaised')}</strong><time>{formatTime(event.ts)}</time></header>
      <p className="emergency-event-message">{event.message || t('timeline.ui.theAgentRequestedImmediateAttention')}</p>
      {acknowledgeable && <div className="emergency-event-actions">
        {acknowledgementFailed && <span role="alert">{t('timeline.ui.couldnTAcknowledgeTryAgain')}</span>}
        <button
          type="button"
          disabled={acknowledging}
          aria-busy={acknowledging}
          aria-label={label}
          onClick={() => runTimelineAction(acknowledge())}
        >{acknowledging && <LoaderCircle className="spin" size={13} aria-hidden="true" />}{t('timeline.ui.acknowledge')}</button>
      </div>}
    </div>
  </article>
}

interface TimelineWorkspaceScope {
  profileId: string | null
  profileGeneration: number
  serverIdentity: string | null
  connected: boolean
  connectionGeneration: number
  serverInstanceId: string | null
  sessionId: string
}

function captureTimelineWorkspaceScope(sessionId: string): TimelineWorkspaceScope {
  const state = useAppStore.getState()
  return {
    profileId: state.activeProfileId,
    profileGeneration: state.profileGeneration,
    serverIdentity: state.profiles.find(profile => profile.id === state.activeProfileId)?.serverIdentity ?? null,
    connected: state.connected,
    connectionGeneration: state.connectionGeneration,
    serverInstanceId: state.health?.server_instance_id ?? null,
    sessionId
  }
}

function timelineWorkspaceScopeCurrent(scope: TimelineWorkspaceScope): boolean {
  const state = useAppStore.getState()
  return state.connected === scope.connected
    && state.connectionGeneration === scope.connectionGeneration
    && (state.health?.server_instance_id ?? null) === scope.serverInstanceId
    && state.activeProfileId === scope.profileId
    && state.profileGeneration === scope.profileGeneration
    && (state.profiles.find(profile => profile.id === state.activeProfileId)?.serverIdentity ?? null) === scope.serverIdentity
    && (
      state.selectedSessionId === scope.sessionId
      || state.chatPanes.primary === scope.sessionId
      || state.chatPanes.secondary === scope.sessionId
    )
}

async function refreshTimelineQueue(scope: TimelineWorkspaceScope): Promise<QueuedTurn[]> {
  const state = useAppStore.getState()
  const request = state.beginQueuedTurnsRequest(scope.sessionId)
  const turns = await window.agentsDock.queue.list(scope.sessionId)
  if (timelineWorkspaceScopeCurrent(scope)) {
    useAppStore.getState().applyQueuedTurnsResponse(scope.sessionId, request, turns)
  }
  return turns
}

function exchangeParticipant(exchange: CrossChatExchange, sessionId: string): boolean {
  return exchange.requester_session_id === sessionId || exchange.responder_session_id === sessionId
}

function terminalExchangeStatus(status: CrossChatExchange['status'] | null | undefined): boolean {
  return status === 'completed' || status === 'failed' || status === 'cancelled' || status === 'expired'
}

interface CrossChatConversationLeg {
  id: string
  ordinal: number
  kind: 'request' | 'reply'
  expectsReply: boolean | null
  status: string
  sourceId: string
  targetId: string
  sourceTitle: string
  targetTitle: string
  preview: string
  body: string
  bodyChars: number | null
  bodyTruncated: boolean
  errorCode: string
  error: string
  queuedId: string
  ts: string
}

const CROSS_CHAT_LONG_MESSAGE_CHARS = 640
const CROSS_CHAT_LONG_MESSAGE_LINES = 10

type CrossChatMessageBody = Pick<CrossChatConversationLeg, 'body' | 'preview' | 'bodyChars' | 'bodyTruncated'>

function crossChatLegMayHaveMoreBody(leg: CrossChatMessageBody): boolean {
  if (leg.body) return false
  if (leg.bodyTruncated) return true
  const preview = leg.preview.trim()
  if ((leg.bodyChars ?? 0) > preview.length) return true
  return preview.endsWith('…') || preview.endsWith('...')
}

function crossChatLegBodyIsLong(leg: CrossChatMessageBody): boolean {
  const body = leg.body || leg.preview
  return (leg.bodyChars ?? body.length) > CROSS_CHAT_LONG_MESSAGE_CHARS
    || body.split('\n').length > CROSS_CHAT_LONG_MESSAGE_LINES
}

function crossChatLegCollapsedText(leg: CrossChatMessageBody): string {
  const source = leg.preview || leg.body
  const lines = source.split('\n')
  const lineClipped = lines.slice(0, CROSS_CHAT_LONG_MESSAGE_LINES).join('\n')
  const characters = Array.from(lineClipped)
  const clipped = characters.length > CROSS_CHAT_LONG_MESSAGE_CHARS
    ? characters.slice(0, CROSS_CHAT_LONG_MESSAGE_CHARS).join('')
    : lineClipped
  return `${clipped.trimEnd()}${clipped !== source ? '…' : ''}`
}

function latestExchangeString(events: Event[], read: (event: Event) => string | null | undefined): string {
  for (let index = events.length - 1; index >= 0; index -= 1) {
    const value = read(events[index])?.trim() || ''
    if (value) return value
  }
  return ''
}

function latestExchangeNumber(events: Event[], read: (event: Event) => number | null | undefined): number | null {
  for (let index = events.length - 1; index >= 0; index -= 1) {
    const value = read(events[index])
    if (typeof value === 'number' && Number.isFinite(value)) return value
  }
  return null
}

function latestExchangeBoolean(events: Event[], read: (event: Event) => boolean | null | undefined): boolean | null {
  for (let index = events.length - 1; index >= 0; index -= 1) {
    const value = read(events[index])
    if (typeof value === 'boolean') return value
  }
  return null
}

function lifecycleConversationLegs(events: Event[]): CrossChatConversationLeg[] {
  const byLeg = new Map<string, Event[]>()
  for (const event of events) {
    const legId = event.exchange_leg_id?.trim() || event.cross_chat_exchange_leg_id?.trim() || ''
    if (!legId || event.exchange_leg_kind === 'status') continue
    byLeg.set(legId, [...(byLeg.get(legId) ?? []), event])
  }
  return [...byLeg.entries()].flatMap(([id, updates]) => {
    const ordered = [...updates].sort((left, right) => left.seq - right.seq)
    const rawKind = latestExchangeString(ordered, event => event.exchange_leg_kind)
    if (rawKind === 'status') return []
    const status = latestExchangeString(ordered, event => event.exchange_leg_status) || 'registered'
    const kind: CrossChatConversationLeg['kind'] = rawKind === 'reply' ? 'reply' : 'request'
    const failedUpdate = [...ordered].reverse().find(event => (
      event.exchange_leg_status === 'failed'
      || event.type === 'cross_chat_exchange_leg_failed'
    ))
    return [{
      id,
      ordinal: latestExchangeNumber(ordered, event => event.exchange_ordinal) ?? 0,
      kind,
      expectsReply: latestExchangeBoolean(ordered, event => event.exchange_expects_reply),
      status,
      sourceId: latestExchangeString(ordered, event => event.source_session_id),
      targetId: latestExchangeString(ordered, event => event.target_session_id),
      sourceTitle: latestExchangeString(ordered, event => event.source_title),
      targetTitle: latestExchangeString(ordered, event => event.target_title),
      preview: latestExchangeString(ordered, event => event.handoff_preview),
      body: '',
      bodyChars: latestExchangeNumber(ordered, event => event.handoff_body_chars),
      bodyTruncated: latestExchangeBoolean(ordered, event => event.handoff_body_truncated) === true,
      errorCode: failedUpdate?.exchange_error_code?.trim() || '',
      error: failedUpdate?.message?.trim() || '',
      queuedId: latestExchangeString(ordered, event => event.queued_id),
      ts: ordered[0]?.ts || ''
    }]
  }).sort((left, right) => left.ordinal - right.ordinal || left.ts.localeCompare(right.ts) || left.id.localeCompare(right.id))
}

function exchangeStateLabel(
  status: CrossChatExchange['status'] | null,
  activeLegStatus = '',
  expectsReply = true
): string {
  if (status === 'completed') return t('timeline.ui.completed')
  if (status === 'failed') return t('timeline.ui.couldnTComplete')
  if (status === 'cancelled') return t('timeline.ui.cancelledBeforeCompletion')
  if (status === 'expired') return t('timeline.ui.expiredBeforeCompletion')
  if (status === 'waiting_request') return t('timeline.ui.waitingToStart')
  if (expectsReply) {
    if (['registered', 'submitting'].includes(activeLegStatus)) return t('timeline.exchange.replyPendingSending')
    if (activeLegStatus === 'queued') return t('timeline.exchange.replyPendingQueued')
    if (activeLegStatus === 'running') return t('timeline.exchange.replyPendingProcessing')
    return t('timeline.exchange.replyPending')
  }
  return activeLegStatus === 'queued' ? t('timeline.exchange.deliveryQueued') : t('timeline.exchange.deliveryInProgress')
}

function exchangeRecoveryNote(value: string): string {
  if (!/^Recovered terminal (?:cross-chat )?exchange(?: leg)? state(?: after restart|:)/iu.test(value.trim())) return value
  return t('timeline.ui.conversationStatusWasSynchronizedFromTheServer')
}

function exchangeFailureMessageIsPlainLanguage(value: string): boolean {
  const trimmed = value.trim()
  return Boolean(trimmed)
    && exchangeRecoveryNote(trimmed) === trimmed
    && /\s/u.test(trimmed)
}

function CrossChatMessageView({ item, sessionId, profileScope }: { item: SystemItem; sessionId: string; profileScope: WorkspaceProfileScope | null }) {
  useLocale()
  const mailboxAvailable = useAppStore(state => chatMailboxAvailable(state.health))
  const events = item.events ?? [item.event]
  const envelopeId = item.event.cross_chat_envelope_id?.trim() || item.event.handoff_id?.trim() || item.event.message_id?.trim() || ''
  const conversationId = latestExchangeString(events, event => event.conversation_id)
  const sourceId = latestExchangeString(events, event => event.source_session_id)
  const targetId = latestExchangeString(events, event => event.target_session_id)
  const incoming = targetId === sessionId && sourceId !== sessionId
  const editedByUser = incoming && latestExchangeBoolean(events, event => event.message_edited_by_user) === true
  const messageRevision = editedByUser ? latestExchangeNumber(events, event => event.message_revision) : null
  const bodyRevisionKey = `${editedByUser ? 'edited' : 'original'}:${messageRevision ?? ''}`
  const bodyEvents = editedByUser ? events.filter(event => event.message_edited_by_user === true
    && event.message_revision === messageRevision) : events
  const counterpartId = incoming ? sourceId : targetId
  // The files belong to the receiving chat; a cancelled message's copies are deleted.
  const attachments = chatMailAttachments(item.event)
  const savedTitle = latestExchangeString(events, event => incoming ? event.source_title : event.target_title)
  const counterpartTitle = useAppStore(state => liveChatTitle(state, counterpartId, savedTitle)) || t('timeline.ui.unknownAgent')
  const [loadedBody, setLoadedBody] = useState<{ revisionKey: string; text: string } | null>(null)
  const body = loadedBody?.revisionKey === bodyRevisionKey ? loadedBody.text : null
  const [expanded, setExpanded] = useState(false)
  const [loading, setLoading] = useState(false)
  const [loadError, setLoadError] = useState('')
  const [cancelling, setCancelling] = useState(false)
  const [cancelError, setCancelError] = useState('')
  const [cancelledLocally, setCancelledLocally] = useState(false)
  const requestGeneration = useRef(0)
  useEffect(() => {
    requestGeneration.current++
    setLoadedBody(null)
    setExpanded(false)
    setLoading(false)
    setLoadError('')
    setCancelling(false)
    setCancelError('')
    setCancelledLocally(false)
    return () => { requestGeneration.current++ }
  }, [item.key, sessionId, bodyRevisionKey, profileScope?.profileId, profileScope?.profileGeneration, profileScope?.serverIdentity])
  const message: CrossChatMessageBody = {
    preview: latestExchangeString(bodyEvents, event => event.handoff_preview), body: '',
    bodyChars: latestExchangeNumber(bodyEvents, event => event.handoff_body_chars),
    bodyTruncated: latestExchangeBoolean(bodyEvents, event => event.handoff_body_truncated) === true
  }
  const moreBodyAvailable = crossChatLegMayHaveMoreBody(message)
  const longBody = crossChatLegBodyIsLong(message)
  const preview = longBody ? crossChatLegCollapsedText(message) : message.preview
  const text = expanded ? body ?? message.preview : preview
  const showFullMessage = async () => {
    if (loading) return
    if (body !== null || !moreBodyAvailable) { setExpanded(true); return }
    const scope = captureTimelineWorkspaceScope(sessionId)
    const request = ++requestGeneration.current
    setLoading(true)
    setLoadError('')
    try {
      const handoff = await window.agentsDock.handoffs.get(envelopeId)
      if (request !== requestGeneration.current || !timelineWorkspaceScopeCurrent(scope)) return
      if (handoff.id !== envelopeId || handoff.message_id !== envelopeId
        || !conversationId || handoff.conversation_id !== conversationId
        || handoff.conversation_mode !== 'async_route_v1') {
        throw new Error(t('timeline.ui.agentsServerReturnedTheWrongHandoff'))
      }
      if (handoff.source_session_id !== sourceId || handoff.target_session_id !== targetId
        || (sourceId !== sessionId && targetId !== sessionId)) {
        throw new Error(t('timeline.ui.thisChatIsNotAParticipantInTheHandoff'))
      }
      let effectiveBody = handoff.body
      if (editedByUser) {
        if (messageRevision === null || !Number.isSafeInteger(messageRevision) || messageRevision < 1
          || handoff.message_edited_by_user !== true || handoff.message_revision !== messageRevision
          || typeof handoff.target_body !== 'string' || !handoff.target_body.trim()) {
          throw new Error(t('timeline.handoff.editedBodyUnavailable'))
        }
        effectiveBody = handoff.target_body
      }
      setLoadedBody({ revisionKey: bodyRevisionKey, text: effectiveBody })
      setExpanded(true)
    } catch (error) {
      if (request === requestGeneration.current && timelineWorkspaceScopeCurrent(scope)) setLoadError(timelineActionError(error))
    } finally {
      if (request === requestGeneration.current && timelineWorkspaceScopeCurrent(scope)) setLoading(false)
    }
  }
  const status = latestExchangeString(events, event => event.handoff_status)
  const failed = status === 'failed' || item.event.type === 'chat_conversation_message_failed'
  const cancelled = cancelledLocally || status === 'cancelled' || item.event.inbox_state === 'cancelled' || item.event.type === 'chat_conversation_message_cancelled'
  const isCrossServerTarget = targetId.includes('/') || targetId.startsWith('cross_server:')
  const cancelMailbox = async () => {
    if (cancelling || isCrossServerTarget) return
    const scope = captureTimelineWorkspaceScope(sessionId), request = requestGeneration.current
    setCancelling(true)
    setCancelError('')
    try {
      const receipt = await window.agentsDock.handoffs.cancel(envelopeId)
      if (request !== requestGeneration.current || !timelineWorkspaceScopeCurrent(scope)) return
      if (receipt.id !== envelopeId || receipt.source_session_id !== sourceId || receipt.target_session_id !== targetId
        || receipt.conversation_id !== conversationId || receipt.status !== 'cancelled') throw Error('Receipt mismatch')
      setCancelledLocally(true)
    } catch {
      if (request === requestGeneration.current && timelineWorkspaceScopeCurrent(scope)) setCancelError(t('timeline.inbox.cancelError'))
    } finally { if (request === requestGeneration.current && timelineWorkspaceScopeCurrent(scope)) setCancelling(false) }
  }
  return <article
    className={`cross-chat-message ${incoming ? 'incoming' : 'outgoing'}${failed ? ' failed' : ''}`}
    data-event-id={item.event.id}
    data-message-id={envelopeId}
  >
    <div className="cross-chat-message-surface">
      <header>
        <MessageSquareShare size={13} aria-hidden="true" />
        <CrossChatPeerLink peerId={sourceId === sessionId || targetId === sessionId ? counterpartId : undefined} sessionId={sessionId} profileScope={profileScope}>
          {incoming ? counterpartTitle : t('timeline.handoff.to', { title: counterpartTitle })}
        </CrossChatPeerLink>
        <time>{formatTime(item.anchorTs || item.event.ts)}</time>
      </header>
      {editedByUser && <small>{t('timeline.handoff.editedByYou')}</small>}
      {text && <MarkdownContent text={text} sessionId={sessionId} fold={false} />}
      {!text && <small>{t('timeline.ui.messageBodyAvailableOnDemand')}</small>}
      {(moreBodyAvailable || longBody) && <button
        type="button"
        className="cross-chat-message-expand"
        disabled={loading}
        onClick={() => expanded ? setExpanded(false) : void showFullMessage()}
      >{loading ? t('timeline.ui.loadingFullMessage') : expanded ? t('timeline.ui.showLess') : t('timeline.ui.viewMessage')}</button>}
      {attachments.length > 0 && !cancelled && <MediaGrid files={attachments} sessionId={targetId} profileScope={profileScope} compact />}
      {failed && <small className="cross-chat-message-error">{latestExchangeString(events, event => event.message) || t('timeline.ui.couldnTComplete')}</small>}
      {incoming && cancelled && <small>{t('timeline.status.cancelled')}</small>}
      {!incoming && <small className="cross-chat-exchange-state" role="status">{t(cancelledLocally ? 'timeline.inbox.cancelled' : outgoingDeliveryStatus(item.event, events))}</small>}
      {!incoming && item.event.delivery_mode === 'mailbox' && item.event.inbox_state === 'unread' && !cancelled && mailboxAvailable && !isCrossServerTarget
        && <button className="quiet-button" disabled={cancelling} onClick={() => void cancelMailbox()}>{t('timeline.inbox.cancel')}</button>}
      {cancelError && <small className="cross-chat-message-error" role="alert">{cancelError}</small>}
      {loadError && <small className="cross-chat-message-error" role="alert">{t('timeline.ui.couldNotLoadFullMessage')} {loadError}</small>}
    </div>
  </article>
}

function CrossChatExchangeView({ item, sessionId, profileScope }: { item: SystemItem; sessionId: string; profileScope: WorkspaceProfileScope | null }) {
  useLocale()
  const event = item.event
  const exchangeId = event.exchange_id?.trim() || event.cross_chat_exchange_id?.trim() || ''
  const lifecycleEvents = (item.events?.length ? item.events : [event])
    .filter(candidate => (
      candidate.exchange_id?.trim() || candidate.cross_chat_exchange_id?.trim() || ''
    ) === exchangeId)
    .sort((left, right) => left.seq - right.seq)
  const lifecycleLegs = lifecycleConversationLegs(lifecycleEvents)
  const [exchangeSnapshot, setExchangeSnapshot] = useState<{
    exchange: CrossChatExchange
    eventSeq: number
  } | null>(null)
  const exchange = exchangeSnapshot?.exchange ?? null
  const snapshotCurrent = exchangeSnapshot?.eventSeq === event.seq
  const lifecycleLegById = new Map(lifecycleLegs.map(leg => [leg.id, leg]))
  const conversationLegs = exchange
    ? [
        ...exchange.legs.filter(leg => leg.kind !== 'status').map(leg => {
          const observed = lifecycleLegById.get(leg.id)
          return {
            id: leg.id,
            ordinal: leg.ordinal,
            kind: leg.kind === 'reply' ? 'reply' as const : 'request' as const,
            expectsReply: leg.expects_reply,
            status: snapshotCurrent ? leg.status : observed?.status || leg.status,
            sourceId: leg.source_session_id,
            targetId: leg.target_session_id,
            sourceTitle: observed?.sourceTitle || '',
            targetTitle: observed?.targetTitle || '',
            preview: observed?.preview || '',
            body: leg.body,
            bodyChars: leg.body_chars,
            bodyTruncated: observed?.bodyTruncated ?? false,
            errorCode: (snapshotCurrent ? leg.error_code : observed?.errorCode || leg.error_code) || '',
            error: (snapshotCurrent ? leg.error : observed?.error || leg.error) || '',
            queuedId: leg.queued_id || observed?.queuedId || '',
            ts: observed?.ts || leg.created_at || leg.updated_at
          }
        }),
        ...lifecycleLegs.filter(leg => !exchange.legs.some(candidate => candidate.id === leg.id))
      ].sort((left, right) => left.ordinal - right.ordinal || left.ts.localeCompare(right.ts) || left.id.localeCompare(right.id))
    : lifecycleLegs
  const firstLeg = conversationLegs[0] ?? null
  const requesterId = exchange?.requester_session_id
    || latestExchangeString(lifecycleEvents, candidate => candidate.requester_session_id)
    || firstLeg?.sourceId
    || ''
  const responderId = exchange?.responder_session_id
    || latestExchangeString(lifecycleEvents, candidate => candidate.responder_session_id)
    || firstLeg?.targetId
    || ''
  const sessions = useAppStore(state => state.sessions)
  const canSkipQueuedDelivery = useAppStore(state => exactQueuedDeliverySkipAvailable(state.health))
  const workspaceRevision = useAppStore(state => {
    const profile = state.profiles.find(candidate => candidate.id === state.activeProfileId)
    const visible = state.selectedSessionId === sessionId
      || state.chatPanes.primary === sessionId
      || state.chatPanes.secondary === sessionId
    return JSON.stringify([
      state.activeProfileId, state.profileGeneration, profile?.serverIdentity ?? null,
      state.connected, state.connectionGeneration, state.health?.server_instance_id ?? null, visible
    ])
  })
  const requesterTitleSnapshot = latestExchangeString(lifecycleEvents, candidate => candidate.requester_title)
    || firstLeg?.sourceTitle
  const responderTitleSnapshot = latestExchangeString(lifecycleEvents, candidate => candidate.responder_title)
    || firstLeg?.targetTitle
  const remoteChatTitles = useAppStore(state => state.remoteChatTitles)
  const participantTitle = (id: string, fallback = '') => (
    liveChatTitle({ sessions, remoteChatTitles }, id)
    || (id === requesterId ? requesterTitleSnapshot : '')
    || (id === responderId ? responderTitleSnapshot : '')
    || fallback
    || t('timeline.ui.unknownAgent')
  )
  const counterpartId = requesterId === sessionId
    ? responderId
    : responderId === sessionId
      ? requesterId
      : firstLeg?.sourceId === sessionId ? firstLeg.targetId : firstLeg?.sourceId || responderId || requesterId
  const counterpartTitle = participantTitle(counterpartId, t('timeline.ui.anotherChat'))
  const [loading, setLoading] = useState(false)
  const [loadError, setLoadError] = useState('')
  const [cancelling, setCancelling] = useState(false)
  const [cancelError, setCancelError] = useState('')
  const [skippingDelivery, setSkippingDelivery] = useState(false)
  const [skipError, setSkipError] = useState('')
  const [skippedQueuedId, setSkippedQueuedId] = useState('')
  const [deliveryPromoted, setDeliveryPromoted] = useState(false)
  const [messageExpansion, setMessageExpansion] = useState<Record<string, boolean>>({})
  const detailRequestGeneration = useRef(0)
  const cancelRequestGeneration = useRef(0)
  const skipRequestGeneration = useRef(0)
  useEffect(() => {
    detailRequestGeneration.current += 1
    cancelRequestGeneration.current += 1
    skipRequestGeneration.current += 1
    setExchangeSnapshot(null)
    setLoading(false)
    setLoadError('')
    setCancelling(false)
    setCancelError('')
    setSkippingDelivery(false)
    setSkipError('')
    setSkippedQueuedId('')
    setDeliveryPromoted(false)
    setMessageExpansion({})
  }, [exchangeId, sessionId, workspaceRevision])

  const loadExchange = async () => {
    if (!exchangeId || (exchange && snapshotCurrent) || loading) return
    const request = ++detailRequestGeneration.current
    const scope = captureTimelineWorkspaceScope(sessionId)
    setLoading(true)
    setLoadError('')
    try {
      const loaded = await window.agentsDock.exchanges.get(exchangeId)
      if (request !== detailRequestGeneration.current || !timelineWorkspaceScopeCurrent(scope)) return
      if (loaded.id !== exchangeId) throw new Error(t('timeline.ui.agentsServerReturnedTheWrongExchange'))
      if (!exchangeParticipant(loaded, sessionId)) throw new Error(t('timeline.ui.thisChatIsNotAParticipantInTheExchange'))
      if (lifecycleLegs.some(timelineLeg => !loaded.legs.some(leg => leg.id === timelineLeg.id && leg.exchange_id === exchangeId))) {
        throw new Error(t('timeline.ui.agentsServerDidNotReturnThisExchangeLeg'))
      }
      setExchangeSnapshot({ exchange: loaded, eventSeq: event.seq })
    } catch (error) {
      if (request === detailRequestGeneration.current && timelineWorkspaceScopeCurrent(scope)) {
        setLoadError(timelineActionError(error))
      }
    } finally {
      if (request === detailRequestGeneration.current && timelineWorkspaceScopeCurrent(scope)) setLoading(false)
    }
  }

  const cancelExchange = async (): Promise<CrossChatExchange | null> => {
    if (!exchangeId || cancelling) return null
    const request = ++cancelRequestGeneration.current
    const scope = captureTimelineWorkspaceScope(sessionId)
    setCancelling(true)
    setCancelError('')
    try {
      const cancelled = await window.agentsDock.exchanges.cancel(exchangeId)
      if (request !== cancelRequestGeneration.current || !timelineWorkspaceScopeCurrent(scope)) return null
      if (cancelled.id !== exchangeId) throw new Error(t('timeline.ui.agentsServerReturnedTheWrongExchange'))
      if (!exchangeParticipant(cancelled, sessionId)) throw new Error(t('timeline.ui.thisChatIsNotAParticipantInTheExchange'))
      setExchangeSnapshot({ exchange: cancelled, eventSeq: event.seq })
      return cancelled
    } catch (error) {
      if (request === cancelRequestGeneration.current && timelineWorkspaceScopeCurrent(scope)) {
        setCancelError(timelineActionError(error))
      }
      return null
    } finally {
      if (request === cancelRequestGeneration.current && timelineWorkspaceScopeCurrent(scope)) setCancelling(false)
    }
  }

  const initialAction = (latestExchangeString(lifecycleEvents, candidate => candidate.exchange_initial_action)
    || exchange?.initial_action
    || null) as CrossChatExchange['initial_action']
  const terminalEventStatus = [...lifecycleEvents].reverse()
    .map(candidate => candidate.exchange_status)
    .find(status => terminalExchangeStatus(status)) || null
  const latestEventStatus = (latestExchangeString(lifecycleEvents, candidate => candidate.exchange_status)
    || null) as CrossChatExchange['status'] | null
  const exchangeStatus = terminalEventStatus
    || (snapshotCurrent ? exchange?.status : null)
    || latestEventStatus
    || exchange?.status
    || 'active'
  const terminalStatus = terminalExchangeStatus(exchangeStatus) ? exchangeStatus : null
  const queuedDelivery = terminalStatus || deliveryPromoted
    ? null
    : conversationLegs.find(leg => (
      leg.targetId === sessionId
      && leg.status === 'queued'
      && Boolean(leg.queuedId)
      && leg.queuedId !== skippedQueuedId
    )) ?? null
  const actionLeg = conversationLegs.find(leg => snapshotCurrent && leg.id === exchange?.active_leg_id)
    || [...conversationLegs].reverse().find(leg => !['delivered', 'failed', 'cancelled', 'expired'].includes(leg.status))
    || conversationLegs[conversationLegs.length - 1]
    || null
  const participant = exchange
    ? exchangeParticipant(exchange, sessionId)
    : requesterId === sessionId
      || responderId === sessionId
      || conversationLegs.some(leg => leg.sourceId === sessionId || leg.targetId === sessionId)
  const canCancel = participant
    && Boolean(exchangeId)
    && (!queuedDelivery || !canSkipQueuedDelivery)
    && ['waiting_request', 'active'].includes(String(exchangeStatus || ''))
  const errorEvent = [...lifecycleEvents].reverse().find(candidate => (
    candidate.exchange_status === 'failed'
    || candidate.exchange_leg_status === 'failed'
    || candidate.type === 'cross_chat_exchange_failed'
    || candidate.type === 'cross_chat_exchange_leg_failed'
  ))
  const failureMessage = exchange?.error
    || conversationLegs.find(leg => leg.error)?.error
    || errorEvent?.message?.trim()
    || exchange?.error_code
    || conversationLegs.find(leg => leg.errorCode)?.errorCode
    || errorEvent?.exchange_error_code
    || ''
  const failed = exchangeStatus === 'failed'
    || conversationLegs.some(leg => leg.status === 'failed')
  const failureSummary = failed
    ? failureMessage && exchangeFailureMessageIsPlainLanguage(failureMessage)
      ? failureMessage
      : t('timeline.exchange.failed', { title: counterpartTitle })
    : ''
  const stateLabel = exchangeStateLabel(
    exchangeStatus,
    actionLeg?.status || '',
    actionLeg?.expectsReply ?? initialAction !== 'instruction'
  )

  const setLegBodyExpanded = (leg: CrossChatConversationLeg, expanded: boolean) => {
    setMessageExpansion(current => ({ ...current, [leg.id]: expanded }))
    if (expanded && (crossChatLegMayHaveMoreBody(leg) || !leg.body && !leg.preview)) void loadExchange()
  }


  const skipQueuedDelivery = async () => {
    if (!queuedDelivery || !exchangeId || skippingDelivery) return
    const queuedId = queuedDelivery.queuedId
    const legId = queuedDelivery.id
    const request = ++skipRequestGeneration.current
    const scope = captureTimelineWorkspaceScope(sessionId)
    setSkippingDelivery(true)
    setSkipError('')
    try {
      await window.agentsDock.queue.skipCrossChatDelivery(sessionId, queuedId, {
        cross_chat_exchange_id: exchangeId,
        cross_chat_exchange_leg_id: legId
      })
      if (request !== skipRequestGeneration.current || !timelineWorkspaceScopeCurrent(scope)) return
      setSkippedQueuedId(queuedId)
      // The exact skip is already durable; refreshing is only projection repair.
      await refreshTimelineQueue(scope).catch(() => undefined)
    } catch (error) {
      if (request !== skipRequestGeneration.current || !timelineWorkspaceScopeCurrent(scope)) return
      const refreshed = await refreshTimelineQueue(scope).catch(() => null)
      if (request !== skipRequestGeneration.current || !timelineWorkspaceScopeCurrent(scope)) return
      if (refreshed && !refreshed.some(turn => turn.queued_id === queuedId)) {
        // Promotion can win the skip race. Do not leave a stale action attached
        // to the older queued event while the durable timeline catches up.
        setDeliveryPromoted(true)
        // The target claimed the delivery before the exact queue skip landed.
        // Preserve the user's cancel intent by escalating to exchange cancel;
        // capable servers interrupt that exact running target. If cancellation
        // itself loses to completion or cannot reconcile, load terminal truth.
        const reconciled = await cancelExchange()
        if (!reconciled) await loadExchange()
        return
      }
      setSkipError(timelineActionError(error))
    } finally {
      if (request === skipRequestGeneration.current && timelineWorkspaceScopeCurrent(scope)) {
        setSkippingDelivery(false)
      }
    }
  }

  // Queueing is a leg state, not a replacement for the conversation history.
  const queuedActionLeg = !terminalStatus && actionLeg?.status === 'queued' ? actionLeg : null

  const displayedLegs = item.crossChatLegId
    ? conversationLegs.filter(leg => leg.id === item.crossChatLegId)
    : conversationLegs

  return <div className="cross-chat-legacy-messages" data-event-id={event.id} data-exchange-id={exchangeId}>
    {displayedLegs.map((leg, index) => {
      const incoming = leg.targetId === sessionId && leg.sourceId !== sessionId
      const sourceTitle = participantTitle(leg.sourceId, leg.sourceTitle || t('timeline.ui.otherAgent'))
      const targetTitle = participantTitle(leg.targetId, leg.targetTitle || t('timeline.ui.otherAgent'))
      const actionMessage = actionLeg?.id === leg.id
      const currentLeg = !terminalStatus && actionMessage
      const queuedMessage = queuedActionLeg?.id === leg.id
      const queuedMessageRemoved = queuedMessage && Boolean(skippedQueuedId) && skippedQueuedId === leg.queuedId
      const queuedMessageStarting = queuedMessage && deliveryPromoted && !queuedMessageRemoved
      const mayHaveMoreBody = crossChatLegMayHaveMoreBody(leg) || !leg.body && !leg.preview
      const longBody = crossChatLegBodyIsLong(leg)
      const expanded = messageExpansion[leg.id] ?? !longBody
      const text = expanded ? leg.body || leg.preview : crossChatLegCollapsedText(leg)
      const cancelQueuedMessage = queuedMessage && !queuedMessageRemoved
        ? queuedDelivery?.id === leg.id && canSkipQueuedDelivery ? skipQueuedDelivery : canCancel ? cancelExchange : null
        : null
      return <article key={leg.id}
        className={`cross-chat-message ${incoming ? 'incoming' : 'outgoing'}${leg.status === 'failed' ? ' failed' : ''}`}
        data-exchange-leg-id={leg.id} data-message-number={leg.ordinal || index + 1}
      >
        <div className="cross-chat-message-surface">
          <header>
            <MessageSquareShare size={13} aria-hidden="true" />
            <CrossChatPeerLink peerId={leg.sourceId === sessionId || leg.targetId === sessionId ? incoming ? leg.sourceId : leg.targetId : undefined} sessionId={sessionId} profileScope={profileScope}>
              {incoming ? sourceTitle : t('timeline.handoff.to', { title: targetTitle })}
            </CrossChatPeerLink>
            {leg.ts && <time>{formatTime(item.anchorTs || leg.ts)}</time>}
          </header>
          {text ? <MarkdownContent text={text} sessionId={sessionId} fold={false} />
            : <small>{t('timeline.ui.messageBodyAvailableOnDemand')}</small>}
          {(mayHaveMoreBody || longBody) && <button type="button" className="cross-chat-message-expand"
            aria-expanded={!mayHaveMoreBody && expanded} disabled={mayHaveMoreBody && loading}
            onClick={() => setLegBodyExpanded(leg, mayHaveMoreBody || !expanded)}
          >{mayHaveMoreBody && loading ? t('timeline.ui.loadingFullMessage') : mayHaveMoreBody || !expanded ? t('timeline.ui.viewMessage') : t('timeline.ui.showLess')}</button>}
          {(leg.status === 'failed' || actionMessage && failed) && <small className="cross-chat-message-error" role="alert">{failureSummary}</small>}
          {actionMessage && <small className="cross-chat-exchange-state" role="status"
            title={!terminalStatus ? t('timeline.exchange.statusScope') : undefined} aria-description={!terminalStatus ? t('timeline.exchange.statusScope') : undefined}>
            {queuedMessageRemoved ? t('timeline.exchange.queuedMessageRemoved') : queuedMessageStarting ? t('timeline.status.starting') : stateLabel}
          </small>}
          {cancelQueuedMessage && <button type="button" className="cross-chat-message-expand"
            aria-label={t('mergeTimeline.cancelQueuedMessage')} disabled={skippingDelivery || cancelling}
            onClick={() => void cancelQueuedMessage()}
          >{skippingDelivery || cancelling ? t('timeline.ui.cancelling') : t('mergeTimeline.cancel')}</button>}
          {currentLeg && !queuedActionLeg && canCancel && <button type="button" className="cross-chat-message-expand"
            title={t('mergeTimeline.cancelQueuedAndRunning')} disabled={cancelling} onClick={() => void cancelExchange()}
          >{cancelling ? t('timeline.ui.ending') : t('timeline.ui.endConversation')}</button>}
          {loadError && <small className="cross-chat-message-error" role="alert">{t('timeline.ui.couldNotLoadFullMessage')} {loadError}</small>}
          {currentLeg && cancelError && <small className="cross-chat-message-error" role="alert">{t('timeline.ui.couldNotEndTheConversation')} {cancelError}</small>}
          {currentLeg && skipError && <small className="cross-chat-message-error" role="alert">{t('timeline.ui.couldNotRemoveTheQueuedMessage')} {skipError}</small>}
        </div>
      </article>
    })}
    {!displayedLegs.length && <div className="cross-chat-message outgoing">
      <div className="cross-chat-message-surface">
        <header><MessageSquareShare size={13} aria-hidden="true" /><CrossChatPeerLink peerId={requesterId === sessionId || responderId === sessionId ? counterpartId : undefined} sessionId={sessionId} profileScope={profileScope}>{counterpartTitle}</CrossChatPeerLink><time>{formatTime(event.ts)}</time></header>
        <small>{stateLabel}</small>
        <button type="button" className="cross-chat-message-expand" disabled={loading} onClick={() => void loadExchange()}>{loading ? t('timeline.ui.loadingMessages') : t('timeline.ui.viewMessage')}</button>
        {canCancel && <button type="button" className="cross-chat-message-expand" disabled={cancelling} onClick={() => void cancelExchange()}>{t('timeline.ui.endConversation')}</button>}
        {loadError && <small className="cross-chat-message-error" role="alert">{loadError}</small>}
      </div>
    </div>}
  </div>
}

function CrossChatView({ item, sessionId, profileScope }: { item: SystemItem; sessionId: string; profileScope: WorkspaceProfileScope | null }) {
  useLocale()
  const event = item.event
  const envelopeId = event.handoff_id?.trim() || event.correlation_id?.trim() || ''
  const sourceId = event.source_session_id?.trim() || ''
  const targetId = event.target_session_id?.trim() || ''
  const counterpartId = sourceId === sessionId ? targetId : sourceId || targetId
  const counterpartTitle = useAppStore(state => liveChatTitle(state, counterpartId, sourceId === sessionId ? event.target_title : event.source_title))
    || t('timeline.ui.anotherChat')
  const workspaceRevision = useAppStore(state => {
    const profile = state.profiles.find(candidate => candidate.id === state.activeProfileId)
    const visible = state.selectedSessionId === sessionId
      || state.chatPanes.primary === sessionId
      || state.chatPanes.secondary === sessionId
    return JSON.stringify([
      state.activeProfileId, state.profileGeneration, profile?.serverIdentity ?? null,
      state.connected, state.connectionGeneration, state.health?.server_instance_id ?? null, visible
    ])
  })
  const [cancelled, setCancelled] = useState(false)
  const [cancelling, setCancelling] = useState(false)
  const [cancelError, setCancelError] = useState('')
  const displayEvent = cancelled ? { ...event, handoff_status: 'cancelled' } : event
  const status = String(displayEvent.handoff_status || displayEvent.status || displayEvent.type).toLocaleLowerCase()
  const failed = isTimelineError(event) || /failed|error/u.test(status)
  const title = crossChatTitle(displayEvent, counterpartTitle, sessionId)
  const detail = messageText(event).trim()
  const preview = event.handoff_preview?.trim() || ''
  const truncated = event.handoff_body_truncated === true
  const [body, setBody] = useState(truncated ? '' : preview)
  const [bodyLoading, setBodyLoading] = useState(false)
  const [bodyError, setBodyError] = useState('')
  const bodyRequest = useRef(0)
  const cancelRequest = useRef(0)
  useEffect(() => {
    bodyRequest.current += 1
    cancelRequest.current += 1
    setCancelled(false)
    setCancelling(false)
    setCancelError('')
    setBody(truncated ? '' : preview)
    setBodyLoading(false)
    setBodyError('')
  }, [envelopeId, event.seq, preview, sessionId, truncated, workspaceRevision])
  const loadBody = async () => {
    if (!truncated || body || bodyLoading || !envelopeId) return
    const request = ++bodyRequest.current
    const scope = captureTimelineWorkspaceScope(sessionId)
    setBodyLoading(true)
    setBodyError('')
    try {
      const handoff = await window.agentsDock.handoffs.get(envelopeId)
      if (request !== bodyRequest.current || !timelineWorkspaceScopeCurrent(scope)) return
      if (handoff.id !== envelopeId) throw new Error(t('timeline.ui.agentsServerReturnedTheWrongHandoff'))
      if (handoff.source_session_id !== sessionId && handoff.target_session_id !== sessionId) {
        throw new Error(t('timeline.ui.thisChatIsNotAParticipantInTheHandoff'))
      }
      setBody(handoff.body)
    } catch (error) {
      if (request === bodyRequest.current && timelineWorkspaceScopeCurrent(scope)) setBodyError(timelineActionError(error))
    } finally {
      if (request === bodyRequest.current && timelineWorkspaceScopeCurrent(scope)) setBodyLoading(false)
    }
  }
  const cancelHandoff = async () => {
    if (!envelopeId || cancelling) return
    const request = ++cancelRequest.current
    const scope = captureTimelineWorkspaceScope(sessionId)
    setCancelling(true)
    setCancelError('')
    try {
      const response = await window.agentsDock.handoffs.cancel(envelopeId)
      if (request !== cancelRequest.current || !timelineWorkspaceScopeCurrent(scope)) return
      if (response.id !== envelopeId) throw new Error(t('timeline.ui.agentsServerReturnedTheWrongHandoff'))
      if (response.source_session_id !== sessionId && response.target_session_id !== sessionId) {
        throw new Error(t('timeline.ui.thisChatIsNotAParticipantInTheHandoff'))
      }
      setCancelled(true)
    } catch (error) {
      if (request === cancelRequest.current && timelineWorkspaceScopeCurrent(scope)) setCancelError(timelineActionError(error))
    } finally {
      if (request === cancelRequest.current && timelineWorkspaceScopeCurrent(scope)) setCancelling(false)
    }
  }
  const canCancel = sourceId === sessionId && /queued|deferred/u.test(status) && Boolean(envelopeId)
  const incoming = targetId === sessionId && sourceId !== sessionId
  return <article className={`cross-chat-message ${incoming ? 'incoming' : 'outgoing'}${failed ? ' failed' : ''}`} data-event-id={event.id}>
    <div className="cross-chat-message-surface">
      <header><MessageSquareShare size={13} aria-hidden="true" /><CrossChatPeerLink peerId={sourceId === sessionId || targetId === sessionId ? counterpartId : undefined} sessionId={sessionId} profileScope={profileScope}>{incoming ? counterpartTitle : t('timeline.handoff.to', { title: counterpartTitle })}</CrossChatPeerLink><time>{formatTime(item.anchorTs || event.ts)}</time></header>
      {body || preview ? <MarkdownContent text={body || preview} sessionId={sessionId} fold={false} /> : <small>{detail || title}</small>}
      {truncated && !body && <button type="button" className="cross-chat-message-expand" disabled={bodyLoading} onClick={() => void loadBody()}>{bodyLoading ? t('timeline.ui.loadingFullMessage') : t('timeline.ui.viewMessage')}</button>}
      {failed && preview && <small className="cross-chat-message-error">{detail || title}</small>}
      {incoming && cancelled && <small>{t('timeline.status.cancelled')}</small>}
      {!incoming && <small className="cross-chat-exchange-state" role="status">{t(legacyOutgoingDeliveryStatus(status, displayEvent.type))}</small>}
      {bodyError && <small className="cross-chat-message-error" role="alert">{t('timeline.ui.couldNotLoadFullMessage')} {bodyError}</small>}
      {cancelError && <small className="cross-chat-message-error" role="alert">{t('timeline.ui.couldNotCancelHandoff')} {cancelError}</small>}
      {canCancel && <button type="button" className="cross-chat-message-expand" disabled={cancelling} onClick={() => void cancelHandoff()}>{cancelling ? t('timeline.ui.cancelling') : t('timeline.ui.cancelHandoff')}</button>}
    </div>
  </article>
}

function crossChatTitle(event: Event, counterpartTitle: string, currentSessionId: string): string {
  const status = String(event.handoff_status || event.status || event.type).toLocaleLowerCase()
  const source = event.source_session_id?.trim() || ''
  const incoming = Boolean(source && source !== currentSessionId)
  const payload = event.handoff_action === 'final_result' ? t('timeline.ui.result') : t('timeline.ui.instruction')
  const params = { payload, title: counterpartTitle }
  if (/failed|error/u.test(status)) return t(incoming ? 'timeline.handoff.incomingFailed' : 'timeline.handoff.deliveryFailed', params)
  if (/cancel/u.test(status)) return t(incoming ? 'timeline.handoff.incomingCancelled' : 'timeline.handoff.cancelled', params)
  if (/repl/u.test(status)) return t('timeline.handoff.reply', params)
  if (/running|started/u.test(status)) return t(incoming ? 'timeline.handoff.workingIncoming' : 'timeline.handoff.working', { ...params, payload: payload.toLocaleLowerCase() })
  if (/queued|deferred/u.test(status)) return t(incoming ? 'timeline.handoff.incomingQueued' : 'timeline.handoff.queued', params)
  if (/completed|finished|sent|delivered/u.test(status)) return t(incoming ? 'timeline.handoff.incomingCompleted' : 'timeline.handoff.sent', params)
  if (event.handoff_action === 'final_result') return t('timeline.handoff.resultOnCompletion', params)
  if (event.type.startsWith('cross_chat_watch_')) return t('timeline.handoff.watching', params)
  return t(incoming ? 'timeline.handoff.incoming' : 'timeline.handoff.sending', { ...params, payload: incoming ? payload : payload.toLocaleLowerCase() })
}

function CodexLifecycleView({ item, sessionId, active }: { item: SystemItem; sessionId: string; active: boolean }) {
  useLocale()
  const event = item.event
  const error = isTimelineError(event) || codexLifecycleFailed(event)
  const liveCompaction = active && isCompactionStartedEvent(event.type)
  const title = codexLifecycleTitle(event, liveCompaction)
  const detail = codexLifecycleDetail(event)
  const icon = error
    ? <AlertTriangle size={13} />
    : liveCompaction
      ? <LoaderCircle className="spin" size={13} />
      : <Sparkles size={13} />
  const summary = <><span className="system-icon">{icon}</span><strong>{title}</strong><time>{formatTime(item.anchorTs || event.ts)}</time></>
  if (!detail) {
    return <article className={`system-row codex-lifecycle ${error ? 'error' : ''}`} data-event-id={event.id}>
      <div className="codex-lifecycle-summary">{summary}</div>
    </article>
  }
  return <details className={`system-row codex-lifecycle ${error ? 'error' : ''}`} data-event-id={event.id}>
    <summary>{summary}</summary>
    <div className="codex-lifecycle-detail"><MarkdownContent text={detail} sessionId={sessionId} compact fold={false} /></div>
  </details>
}

function codexLifecycleTitle(event: Event, liveCompaction = false): string {
  if (event.type === 'codex_goal_budget_limited') return t('timeline.ui.goalBudgetReached')
  if (isCompactionStartedEvent(event.type)) return liveCompaction ? t('timeline.ui.compactingContext') : t('timeline.ui.contextCompactionStarted')
  if (isCompactionCompletedEvent(event.type)) return codexLifecycleFailed(event) ? t('timeline.ui.contextCompactionFailed') : t('timeline.ui.contextCompacted')
  return titleCase(event.type)
}

function codexLifecycleFailed(event: Event): boolean {
  if (isTimelineError(event)) return true
  return isCompactionCompletedEvent(event.type)
    && typeof event.status === 'string'
    && event.status !== 'completed'
}

function codexLifecycleDetail(event: Event): string {
  const message = messageText(event).trim()
  if (message) return message
  return ''
}

function digestStatusTitle(event: Event): string {
  if (event.type === 'handoff_digest_received') return t('timeline.ui.contextDigest')
  if (event.type.endsWith('_sent')) return t('timeline.ui.digestSent')
  if (event.type.endsWith('_error')) return t('timeline.ui.digestFailed')
  return t('timeline.ui.creatingDigest')
}

function digestStatusText(event: Event): string {
  if (event.type === 'handoff_digest_received' || event.type.endsWith('_sent') || event.type.endsWith('_error')) {
    return messageText(event) || (event.type.endsWith('_sent') ? t('timeline.ui.contextDigestCreatedAndSent') : t('timeline.ui.contextDigestGenerationFailed'))
  }
  return t('timeline.ui.creatingAContextDigestFromThisChatAndSendingItToTheTarget')
}

function JobView({ item, sessionId, profileScope, pinnedItemIds }: { item: JobItem; sessionId: string; profileScope: WorkspaceProfileScope | null; pinnedItemIds: ReadonlySet<string> }) {
  useLocale()
  const selection = useMemo(() => jobDisplaySelection(item), [item])
  const { latest, latestSource, previous } = selection
  const presentation = useMemo(() => jobResultPresentation(latest), [latest])
  const latestStatusSource = item.latestStatus ?? latest
  const latestStatus = useMemo(
    () => jobRunStatus(
      latestStatusSource,
      latestStatusSource.id === latest.id ? presentation : undefined
    ),
    [getLocale(), latestStatusSource, presentation]
  )
  const [showStructuredDetail, setShowStructuredDetail] = useState(false)
  const [showHistory, setShowHistory] = useState(false)
  const [loadedHistory, setLoadedHistory] = useState<Event[]>([])
  const [historyLoaded, setHistoryLoaded] = useState(false)
  const [historySupported, setHistorySupported] = useState<boolean | null>(null)
  const [historyLoading, setHistoryLoading] = useState(false)
  const [historyError, setHistoryError] = useState<string | null>(null)
  const [historyHasMore, setHistoryHasMore] = useState(false)
  const [historyNextBefore, setHistoryNextBefore] = useState<number | null>(null)
  const historyGeneration = useRef(0)
  const structuredDetailId = `job-result-detail-${latest.id}`
  // Status-only scheduler notices are not executions. The projector derives
  // this count from distinct run IDs or the server's durable run_count, so a
  // bundle of runless busy/deferred notices must not become dozens of runs.
  const runCount = item.runCount
  const statusSpecificRunId = String(
    latestStatusSource.job_status_run_id
    || latestStatusSource.job_latest_status_run_id
    || latestStatusSource.run_id
    || ''
  ).trim()
  const displayedRunId = String(latestSource.run_id || '').trim()
  // job_latest_run_id is the newest actual execution, not necessarily the run
  // that produced the current scheduler status. A runless deferral commonly
  // carries that previous ID in its semantic summary.
  const statusRunId = latestStatus.label === t('timeline.ui.deferred')
    ? statusSpecificRunId
    : statusSpecificRunId || String(latestStatusSource.job_latest_run_id || '').trim()
  const excludedRunIds = useMemo(
    () => new Set([statusRunId, displayedRunId].filter(Boolean)),
    [displayedRunId, statusRunId]
  )
  const excludedRunAttempts = useMemo(() => {
    const attempts = new Map<string, Set<number>>()
    const add = (runId: string, seq: number) => {
      if (!runId || seq <= 0) return
      const sequences = attempts.get(runId) ?? new Set<number>()
      sequences.add(seq)
      attempts.set(runId, sequences)
    }
    add(statusRunId, jobHistoryAttemptSeq(latestStatusSource))
    add(displayedRunId, jobHistoryAttemptSeq(latestSource))
    return attempts
  }, [displayedRunId, latestSource, latestStatusSource, statusRunId])
  const runlessDeferred = latestStatus.label === t('timeline.ui.deferred')
    && !statusSpecificRunId
    && !displayedRunId
  const currentRunlessStatusSeq = runlessDeferred
    ? Number(
        latestStatusSource.job_status_seq
        || latestStatusSource.job_latest_status_seq
        || latestSource.seq
        || 0
      )
    : 0
  const previousRunCount = Math.max(
    0,
    runCount - (runlessDeferred ? 0 : Math.max(1, excludedRunIds.size))
  )
  const jobId = useMemo(() => (
    item.jobId?.trim()
    || item.events.find(event => event.job_id)?.job_id?.trim()
    || item.id.replace(/^job:/, '').replace(/:segment:\d+$/, '').trim()
  ), [item.events, item.id, item.jobId])
  const timelineGroupId = item.timelineGroupId?.trim() || item.key
  // A standalone run's own chat shows the job card too; the job lives in the chat that scheduled it.
  const ownerSessionId = useAppStore(state => state.sessions.find(session => session.id === sessionId)?.scheduled_job_run?.session_id)
  const scheduleExists = useAppStore(state => state.jobs.some(job => (
    job.id === jobId && (job.session_id === sessionId || job.session_id === ownerSessionId)
  )))
  const runSessionId = String(latestStatusSource.run_session_id || latestSource.run_session_id || '').trim()
  const bundledHistory = useMemo(() => [...previous].reverse().slice(0, 20), [previous])
  const history = useMemo(
    () => (
      historyLoaded && historySupported === true
        ? loadedHistory
        : mergeJobHistoryEvents(loadedHistory, bundledHistory)
    )
      .filter(event => {
        const runId = String(event.run_id || '').trim()
        if (runId && excludedRunAttempts.get(runId)?.has(jobHistoryAttemptSeq(event))) return false
        if (!runId && currentRunlessStatusSeq > 0 && event.seq === currentRunlessStatusSeq) return false
        return event.id !== latestSource.id
      }),
    [
      bundledHistory,
      currentRunlessStatusSeq,
      excludedRunAttempts,
      historyLoaded,
      historySupported,
      latestSource.id,
      loadedHistory
    ]
  )
  const traceRunId = statusRunId || (
    latestStatusSource.id === latestSource.id ? displayedRunId : ''
  )
  const latestRunTrace = useMemo(() => {
    if (!traceRunId) return []
    const traceSource = String(latestStatusSource.run_id || '').trim() === traceRunId
      ? latestStatusSource
      : { ...latestStatusSource, run_id: traceRunId }
    return normalizeTraceReasoningEvents(mergeTraceEvents([traceSource], item.events.filter(event => (
      event.run_id === traceRunId
      && ['reasoning_summary', 'reasoning_text', 'reasoning_delta', 'tool_started', 'tool_finished', 'code_diff'].includes(event.type)
    ))))
  }, [item.events, latestStatusSource, traceRunId])
  const latestRunTraceAnchor = useMemo(() => {
    if (!traceRunId) return 0
    const runScoped = item.events.filter(event => event.run_id === traceRunId)
    return runScoped.length ? Math.max(...runScoped.map(event => event.seq)) : 0
  }, [item.events, traceRunId])
  const latestRunTraceResetKey = useMemo(() => {
    const occurrenceId = latestStatusSource.job_occurrence_id?.trim()
      || latestSource.job_occurrence_id?.trim()
      || ''
    const scheduledAt = latestStatusSource.job_scheduled_run_at
      ?? latestSource.job_scheduled_run_at
      ?? null
    const scheduledAtIso = latestStatusSource.job_scheduled_run_at_iso?.trim()
      || latestSource.job_scheduled_run_at_iso?.trim()
      || ''
    const occurrence = occurrenceId
      ? `occurrence:${occurrenceId}`
      : scheduledAt != null
        ? `scheduled:${scheduledAt}`
        : scheduledAtIso
          ? `scheduled-iso:${scheduledAtIso}`
          : `start:${latestStatusSource.job_start_seq || latestSource.job_start_seq || ''}`
    return `${timelineGroupId}:${occurrence}`
  }, [latestSource, latestStatusSource, timelineGroupId])
  const codeDiff = latestSource.run_id
    ? [...item.events].reverse().find(event => (
      event.session_id === sessionId
      && event.type === 'code_diff'
      && event.run_id === latestSource.run_id
    ))
    : undefined
  const codeDiffFileCount = codeDiff?.files_changed ?? codeDiff?.diff_files?.length ?? 0
  const files = deduplicateFiles(item.events
    .filter(event => latestSource.run_id
      ? event.run_id === latestSource.run_id
      : runlessDeferred ? event.id === latestSource.id : true)
    .flatMap(event => [event.artifact, event.file].filter((file): file is NonNullable<typeof file> => (
      Boolean(file) && agentFileBelongsToSession(file, sessionId)
    ))))
  const openReview = () => {
    if (!codeDiff?.run_id) return
    const target: CodeReviewTarget = {
      sessionId,
      runId: codeDiff.run_id,
      files: codeDiff.diff_files,
      additions: codeDiff.additions,
      deletions: codeDiff.deletions,
      repositoryRoot: codeDiff.repository_root
    }
    window.dispatchEvent(new CustomEvent<CodeReviewTarget>('agentsdock:review-diff', { detail: target }))
  }
  useEffect(() => {
    historyGeneration.current += 1
    setShowHistory(false)
    setLoadedHistory([])
    setHistoryLoaded(false)
    setHistorySupported(null)
    setHistoryLoading(false)
    setHistoryError(null)
    setHistoryHasMore(false)
    setHistoryNextBefore(null)
    return () => {
      historyGeneration.current += 1
    }
  }, [item.id, jobId, sessionId, timelineGroupId])
  const loadHistory = async (beforeSeq: number | null, replace: boolean) => {
    if (!jobId || historyLoading) return
    const generation = ++historyGeneration.current
    setHistoryLoading(true)
    setHistoryError(null)
    try {
      const page = await window.agentsDock.jobs.runs(
        sessionId,
        jobId,
        beforeSeq,
        20,
        timelineGroupId
      )
      if (generation !== historyGeneration.current) return
      // Legacy servers ignore unknown query parameters and return the job's
      // lifetime history. Do not let that silently leak runs across timeline
      // cards: only accept pages that echo the requested contiguous group.
      const groupSupported = page.supported && page.timeline_group_id === timelineGroupId
      setLoadedHistory(current => groupSupported
        ? (replace ? page.runs : mergeJobHistoryEvents(current, page.runs))
        : (replace ? [] : current))
      setHistoryLoaded(true)
      setHistorySupported(groupSupported)
      setHistoryHasMore(groupSupported && page.has_more)
      setHistoryNextBefore(groupSupported ? page.next_before : null)
    } catch (cause) {
      if (generation !== historyGeneration.current) return
      setHistoryLoaded(true)
      setHistoryError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      if (generation === historyGeneration.current) setHistoryLoading(false)
    }
  }
  const toggleHistory = () => {
    const next = !showHistory
    setShowHistory(next)
    if (next && !historyLoaded) void loadHistory(item.endSeq + 1, true)
  }
  return <article className={`job-row${scheduleExists ? '' : ' historical'}`} data-job-state={scheduleExists ? 'scheduled' : 'historical'}>
    <header className="job-summary">{scheduleExists ? <Clock3 size={15} /> : <History size={15} />}<span><strong>{t('timeline.ui.scheduledJob')}</strong><small>{item.title} · {scheduleExists ? '' : t('timeline.job.historical')}{timelineCount('runs', runCount)} · {formatTime(latestStatusSource.ts || latest.ts)}</small></span><b className={`job-status-pill ${latestStatus.tone}`}>{latestStatus.label}</b></header>
    <div className="job-latest">
      {presentation.structured ? <>
        <div className="job-result-preview">{presentation.preview}</div>
        <button className="job-detail-toggle" aria-expanded={showStructuredDetail} aria-controls={structuredDetailId} onClick={() => setShowStructuredDetail(value => !value)}><ChevronRight size={13} />{showStructuredDetail ? t('timeline.ui.hideDetails') : t('timeline.ui.showDetails')}</button>
        {showStructuredDetail && <pre id={structuredDetailId} className="job-structured-detail">{presentation.detail}</pre>}
      </> : <MarkdownContent text={presentation.detail} files={files} sessionId={sessionId} fold={false} />}
      {runSessionId && <button type="button" className="job-detail-toggle" onClick={() => runTimelineAction(useAppStore.getState().selectSession(runSessionId))}><MessageSquareShare size={12} />{t(latestStatus.tone === 'running' ? 'timeline.job.runningInOwnChat' : 'timeline.job.openRunChat')}</button>}
      {files.length > 0 && <MediaGrid files={files} sessionId={sessionId} profileScope={profileScope} compact pinnedItemIds={pinnedItemIds} />}
      {codeDiffFileCount > 0 ? <CodeChangesCard fileCount={codeDiffFileCount} files={codeDiff?.diff_files} additions={codeDiff?.additions ?? 0} deletions={codeDiff?.deletions ?? 0} onOpen={openReview} /> : null}
      {traceRunId && !runSessionId && <div className="job-run-trace"><TraceDisclosure events={latestRunTrace} sessionId={sessionId} anchorSeq={latestRunTraceAnchor} resetKey={latestRunTraceResetKey} includeCommentary showCodeChanges={codeDiffFileCount === 0 || codeDiff?.run_id !== traceRunId} /></div>}
    </div>
    {previousRunCount > 0 && <div className="job-history">
      <button type="button" className="job-history-toggle" aria-label={t('timeline.job.previousRuns', { count: previousRunCount })} aria-expanded={showHistory} onClick={toggleHistory}>
        <ChevronRight size={13} />
        <span>{t('timeline.ui.previousRuns')}</span>
        <small>{previousRunCount.toLocaleString()}</small>
      </button>
      {showHistory && <div className="job-history-body">
        {history.map(event => <JobHistoryRun key={event.run_id || event.id} event={event} sessionId={sessionId} />)}
        {historyLoading && <div className="job-history-status"><LoaderCircle className="spin" size={12} />  {t('timeline.ui.loadingRunHistory')}</div>}
        {!historyLoading && historyError && <div className="job-history-status error"><AlertTriangle size={12} /> <span>{historyError}</span><button type="button" onClick={() => void loadHistory(historyNextBefore, loadedHistory.length === 0)}>{t('timeline.ui.retry')}</button></div>}
        {!historyLoading && historySupported === false && previousRunCount > history.length && <div className="job-history-status">{t(history.length === 1 ? 'timeline.job.bundledHistory.one' : 'timeline.job.bundledHistory.other', { count: history.length, total: previousRunCount.toLocaleString(getLocale()) })}</div>}
        {!historyLoading && historySupported !== false && historyHasMore && historyNextBefore != null && <button type="button" className="job-history-more" onClick={() => void loadHistory(historyNextBefore, false)}>{t('timeline.ui.loadOlderRuns')}</button>}
        {!historyLoading && !historyError && history.length === 0 && <div className="job-history-status">{t('timeline.ui.noPriorRunOutputWasReturned')}</div>}
      </div>}
    </div>}
  </article>
}

function JobHistoryRun({ event, sessionId }: { event: Event; sessionId: string }) {
  useLocale()
  const presentation = useMemo(() => jobResultPresentation(event), [event])
  const status = useMemo(() => jobRunStatus(event, presentation), [getLocale(), event, presentation])
  const [open, setOpen] = useState(false)
  return <details className="job-history-run" onToggle={toggle => setOpen(toggle.currentTarget.open)}>
    <summary>
      <time>{formatTime(event.ts)}</time>
      <span>{presentation.preview}</span>
      <b className={`job-status-pill ${status.tone}`}>{status.label}</b>
      <ChevronRight size={12} />
    </summary>
    {open && <div className="job-history-run-body">
      {event.run_session_id?.trim() && <button type="button" className="job-detail-toggle" onClick={() => runTimelineAction(useAppStore.getState().selectSession(event.run_session_id!.trim()))}><MessageSquareShare size={12} />{t('timeline.job.openRunChat')}</button>}
      {presentation.structured
        ? <pre>{presentation.detail}</pre>
        : <div className="job-history-markdown"><MarkdownContent text={presentation.detail} sessionId={sessionId} fold={false} /></div>}
      {event.run_id && <div className="job-run-trace"><TraceDisclosure events={[event]} sessionId={sessionId} resetKey={event.job_occurrence_id?.trim() || event.id} includeCommentary /></div>}
    </div>}
  </details>
}

function mergeJobHistoryEvents(...groups: Event[][]): Event[] {
  const byRun = new Map<string, Event>()
  for (const event of groups.flat()) {
    // Current servers expose one stable `job_run:*` ID per occurrence. Keep
    // that identity because providers are allowed to recycle raw run IDs.
    const key = event.id.startsWith('job_run:')
      ? event.id
      : event.run_id?.trim() || event.id
    const current = byRun.get(key)
    if (!current || event.seq > current.seq) byRun.set(key, event)
  }
  return [...byRun.values()].sort((left, right) => right.seq - left.seq)
}

function jobHistoryAttemptSeq(event: Event): number {
  return Math.max(
    event.seq,
    Number(event.job_run_status_seq || 0),
    Number(event.job_status_seq || 0),
    Number(event.job_latest_status_seq || 0)
  )
}

function jobRunStatus(event: Event, presentation?: ReturnType<typeof jobResultPresentation>): { label: string; tone: string } {
  const eventStatus = typeof event.status === 'string' ? event.status.trim() : ''
  const status = (
    event.job_status
    || event.job_latest_status
    || event.job_run_status
    || eventStatus
  ).toLowerCase()
  if (isTimelineError(event) || event.type === 'job_error' || ['failed', 'error'].includes(status)) {
    return { label: t('timeline.ui.failed'), tone: 'error' }
  }
  if (event.type === 'turn_stopped' || event.stopped === true || ['stopped', 'cancelled', 'canceled'].includes(status)) {
    return { label: t('timeline.ui.cancelled'), tone: 'stopped' }
  }
  if (['deferred'].includes(status) || event.type === 'job_deferred') return { label: t('timeline.ui.deferred'), tone: 'queued' }
  if (['running', 'active', 'started'].includes(status) || event.type === 'turn_started' || event.type === 'job_started' || event.type === 'job_ran') {
    return { label: t('timeline.ui.running'), tone: 'running' }
  }
  if (['queued', 'pending'].includes(status)) return { label: t('timeline.ui.queued'), tone: 'queued' }
  if (['completed', 'complete', 'succeeded', 'success', 'done'].includes(status) || event.type === 'turn_finished' || event.type === 'job_finished') {
    return { label: t('timeline.ui.completed'), tone: 'completed' }
  }
  if (presentation?.structured) {
    try {
      const parsed = JSON.parse(presentation.detail) as Record<string, unknown>
      const structuredStatus = String(parsed.status || parsed.queue_status || '').trim().toLowerCase()
      if (['failed', 'error'].includes(structuredStatus)) return { label: t('timeline.ui.failed'), tone: 'error' }
      if (['stopped', 'cancelled', 'canceled'].includes(structuredStatus)) return { label: t('timeline.ui.cancelled'), tone: 'stopped' }
      if (structuredStatus === 'deferred') return { label: t('timeline.ui.deferred'), tone: 'queued' }
      if (['running', 'active', 'started'].includes(structuredStatus)) return { label: t('timeline.ui.running'), tone: 'running' }
      if (['queued', 'pending'].includes(structuredStatus)) return { label: t('timeline.ui.queued'), tone: 'queued' }
      if (['completed', 'complete', 'succeeded', 'success', 'done'].includes(structuredStatus)) return { label: t('timeline.ui.completed'), tone: 'completed' }
    } catch { /* presentation detail is best-effort UI data */ }
  }
  return { label: t('timeline.ui.updated'), tone: 'updated' }
}

function CodeChangesCard({ fileCount, files, additions, deletions, onOpen }: { fileCount: number; files?: CodeDiffFileSummary[] | null; additions: number; deletions: number; onOpen: () => void }) {
  useLocale()
  const visibleFiles = files?.slice(0, 3) ?? []
  const remainingFiles = Math.max(0, fileCount - visibleFiles.length)
  return <button type="button" className="changes-card" onClick={onOpen}><FileText size={17} /><span>
    <strong>{timelineCount('editedFiles', fileCount)}</strong>
    {visibleFiles.length > 0 && <small className="changes-file-list">
      {visibleFiles.map((file, index) => <span className="changes-file-name" key={`${file.path}:${index}`} title={file.path}>{file.path.split(/[\\/]/).pop() || file.path}</span>)}
      {remainingFiles > 0 && <span className="changes-file-remaining">+{remainingFiles}</span>}
    </small>}
    <small><b>+{additions}</b> <i>-{deletions}</i></small>
  </span><span className="review-label">{t('timeline.ui.review')}</span></button>
}

function deduplicateFiles<T extends { id: string }>(files: T[]): T[] {
  return [...new Map(files.map(file => [file.id, file])).values()]
}

async function toggleSystemPin(event: Event, sessionId: string, profileScope: WorkspaceProfileScope | null, pinned: boolean, title = titleCase(event.type), body = messageText(event)) {
  if (pinned) {
    await window.agentsDock.pins.remove(requirePinnedItemsScope(profileScope), sessionId, `message:${event.id}`)
    window.dispatchEvent(new CustomEvent('agentsdock:pins-changed', { detail: sessionId }))
    return
  }
  await window.agentsDock.pins.put(requirePinnedItemsScope(profileScope), { id: `message:${event.id}`, sessionId, kind: 'message', eventId: event.id, title, body, subtitle: formatTime(event.ts), createdAt: Date.now() })
  window.dispatchEvent(new CustomEvent('agentsdock:pins-changed', { detail: sessionId }))
}

function toolHeadline(event?: Event): string {
  if (!event) return ''
  const input = event.tool?.input
  if (input && typeof input === 'object' && !Array.isArray(input)) {
    const fields = input as Record<string, unknown>
    for (const key of ['command', 'cmd', 'CommandLine', 'toolSummary', 'file_path', 'Path'] as const) {
      const candidate = fields[key]
      if (typeof candidate === 'string' && candidate.trim()) return candidate.trim()
    }
  }
  return event.tool?.title?.trim() || event.tool?.name || ''
}
