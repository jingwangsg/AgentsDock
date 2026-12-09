import { Fragment, useEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { Pressable, StyleSheet, View } from 'react-native'
import { ActivityIndicator } from './material/ActivityIndicator'
import { useRecyclingState } from '@shopify/flash-list'
import { useShallow } from 'zustand/react/shallow'
import { AlertTriangle, ChevronDown, ChevronRight, MessageSquareShare } from 'lucide-react-native'
import type { AgentServerClient } from '../api/AgentServerClient'
import { exactQueuedDeliverySkipAvailable } from '../lib/chat-references'
import { formatDateTime, messageText } from '../lib/format'
import { liveChatTitle } from '../lib/live-chat-title'
import { liveChatReferenceTitle, timelineChatReferenceIsRemote, timelineChatReferenceKey } from '../lib/timeline-inline-references'
import type {
  AgentFile,
  ChatReference,
  CrossChatExchange,
  CrossChatExchangeLeg,
  CrossChatExchangeStatus,
  Event,
} from '../types'
import { client, useAppStore } from '../store/useAppStore'
import { usePalette, type Palette } from '../theme'
import { fonts } from '../lib/typography'
import { Text } from './AppText'
import { MarkdownContent } from './MarkdownContent'
import { MediaGrid } from './MediaGrid'

const CROSS_CHAT_BODY_CHUNK = 4_000
const CROSS_CHAT_INLINE_TEXT_LIMIT = 2_000
const CROSS_CHAT_LONG_MESSAGE_CHARS = 640
const CROSS_CHAT_LONG_MESSAGE_LINES = 10
const EMPTY_READ_ONLY_REFERENCE_KEYS: ReadonlySet<string> = new Set()

const crossChatTimeFormatter = new Intl.DateTimeFormat(undefined, {
  hour: 'numeric',
  minute: '2-digit',
})

interface TimelineWorkspaceScope {
  profileId: string | null
  profileGeneration: number
  serverIdentity: string | null
  connected: boolean
  sessionId: string
  connection: AgentServerClient
  validationRevision: number
  serverInstanceId: string | null
}

function captureTimelineWorkspaceScope(sessionId: string): TimelineWorkspaceScope {
  const state = useAppStore.getState()
  return {
    profileId: state.activeProfileId,
    profileGeneration: state.profileGeneration,
    serverIdentity: state.profiles.find(profile => profile.id === state.activeProfileId)?.serverIdentity ?? null,
    connected: state.connected,
    sessionId,
    connection: client,
    validationRevision: client.validationRevision,
    serverInstanceId: state.health?.server_instance_id?.trim() || null,
  }
}

function timelineWorkspaceScopeCurrent(scope: TimelineWorkspaceScope): boolean {
  const state = useAppStore.getState()
  return client === scope.connection
    && scope.connection.validationRevision === scope.validationRevision
    && state.connected === scope.connected
    && state.activeProfileId === scope.profileId
    && state.profileGeneration === scope.profileGeneration
    && (state.profiles.find(profile => profile.id === state.activeProfileId)?.serverIdentity ?? null) === scope.serverIdentity
    && (state.health?.server_instance_id?.trim() || null) === scope.serverInstanceId
    && state.selectedSessionId === scope.sessionId
    && !state.switchingProfileId
    && !state.workspaceAdopting
}

function timelineWorkspaceProfileCurrent(scope: TimelineWorkspaceScope): boolean {
  const state = useAppStore.getState()
  return client === scope.connection
    && scope.connection.validationRevision === scope.validationRevision
    && state.connected === scope.connected
    && state.activeProfileId === scope.profileId
    && state.profileGeneration === scope.profileGeneration
    && (state.profiles.find(profile => profile.id === state.activeProfileId)?.serverIdentity ?? null) === scope.serverIdentity
    && (state.health?.server_instance_id?.trim() || null) === scope.serverInstanceId
    && !state.switchingProfileId
    && !state.workspaceAdopting
}

function useTimelineWorkspaceRevision(sessionId: string): string {
  return useAppStore(state => JSON.stringify([
    state.activeProfileId,
    state.profileGeneration,
    state.profiles.find(profile => profile.id === state.activeProfileId)?.serverIdentity ?? null,
    state.connected,
    state.connecting,
    state.switchingProfileId,
    client.validationRevision,
    state.health?.server_instance_id?.trim() || null,
    state.selectedSessionId === sessionId,
    state.workspaceAdopting,
  ]))
}

function timelineActionError(error: unknown): string {
  return (error instanceof Error ? error.message : String(error))
    .replace(/^Error invoking remote method '[^']+':\s*/iu, '')
    .replace(/^Error:\s*/iu, '')
    .trim()
}

function openTargetSession(
  targetSessionId: string,
  sourceSessionId: string,
  expectedGeneration: number,
  onError?: (message: string) => void,
): void {
  const scope = captureTimelineWorkspaceScope(sourceSessionId)
  const state = useAppStore.getState()
  if (
    scope.profileGeneration !== expectedGeneration
    || !timelineWorkspaceScopeCurrent(scope)
  ) {
    onError?.('This chat changed before the action could run. Try again from the current chat.')
    return
  }
  const target = state.sessions.find(session => session.id === targetSessionId)
  if (!target || target.archived) {
    onError?.('The referenced chat is not available in this server workspace.')
    return
  }
  void state.selectSession(targetSessionId, expectedGeneration).catch(error => {
    // selectedSessionId changes on successful navigation. Keep a failed
    // button action reportable while the authenticated profile remains bound.
    if (timelineWorkspaceProfileCurrent(scope)) onError?.(timelineActionError(error))
  })
}

export function ChatReferenceChips({
  references,
  sessionId,
  readOnlyReferenceKeys = EMPTY_READ_ONLY_REFERENCE_KEYS,
}: {
  references: ChatReference[]
  sessionId: string
  readOnlyReferenceKeys?: ReadonlySet<string>
}) {
  const colors = usePalette()
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const unique = useMemo(
    () => [...new Map(references.map(reference => [
      timelineChatReferenceKey(reference),
      reference,
    ])).values()],
    [references],
  )
  const identity = unique.map(reference => (
    `${timelineChatReferenceKey(reference)}:${readOnlyReferenceKeys.has(timelineChatReferenceKey(reference))}`
  )).join('|')
  // One joined string: the selector returns a stable primitive, so only a title change re-renders.
  const titles = useAppStore(state => unique
    .map(reference => liveChatReferenceTitle(reference, state, sessionId))
    .join('\u0000')).split('\u0000')
  const [openError, setOpenError] = useRecyclingState<string | null>(null, [profileGeneration, sessionId, identity])
  if (!unique.length) return null
  return <View accessibilityLabel="Referenced chats" style={styles.referenceList}>
    {unique.map((reference, index) => {
      const key = timelineChatReferenceKey(reference)
      const remote = timelineChatReferenceIsRemote(reference)
      const securePeer = reference.target_kind === 'secure_peer'
      const readOnly = remote || readOnlyReferenceKeys.has(key)
      const label = `${timelineReferencePrefix(reference)}${titles[index]}${securePeer ? ' · secure paired server' : ''}`
      const content = <>
        <MessageSquareShare size={13} color={readOnly ? colors.muted : colors.blue} />
        <Text style={[styles.referenceText, { color: readOnly ? colors.muted : colors.blue }]} numberOfLines={2}>
          {timelineReferencePrefix(reference)}
          <Text style={styles.referenceStrong}>{titles[index]}</Text>
          {securePeer ? ' · secure paired server' : ''}
        </Text>
      </>
      if (readOnly) return <View
        key={key}
        testID={`sent-chat-reference-${reference.session_id}-${reference.source_text_start}`}
        accessible
        accessibilityRole="text"
        accessibilityLabel={label}
        style={[styles.referenceChip, { borderColor: colors.border, backgroundColor: colors.raised }]}
      >{content}</View>
      return <Pressable
        key={key}
        testID={`sent-chat-reference-${reference.session_id}-${reference.source_text_start}`}
        accessibilityRole="button"
        accessibilityLabel={label}
        onPress={() => {
          setOpenError(null)
          openTargetSession(reference.session_id, sessionId, profileGeneration, setOpenError)
        }}
        style={[styles.referenceChip, { borderColor: colors.blue, backgroundColor: `${colors.blue}12` }]}
      >{content}</Pressable>
    })}
    {openError ? <InlineError prefix="Could not open referenced chat" message={openError} /> : null}
  </View>
}

function timelineReferencePrefix(reference: ChatReference): string {
  if (reference.action === 'direct_message') return 'Legacy chat reference to '
  if (reference.action === 'route') return 'Route hint for '
  if (reference.action === 'request_reply') return 'Reply expected from '
  if (reference.action === 'final_result') return 'Final result to '
  return 'Agent may send to '
}

interface CrossChatCardProps { event: Event; events?: Event[]; rowKey: string; sessionId: string; fontScale?: number }

interface CrossChatMessageCardProps extends CrossChatCardProps { anchorTs?: string; layoutWidth?: number }

/** One explicit async message, with no legacy exchange or automatic-reply controls. */
export function CrossChatMessageCard(props: CrossChatMessageCardProps) {
  const profileGeneration = useAppStore(state => state.profileGeneration)
  return <CrossChatMessageCardScoped key={`${profileGeneration}:${props.sessionId}:${props.rowKey}`} {...props} profileGeneration={profileGeneration} />
}

function isCrossServerPeer(peerId: string): boolean {
  return peerId.includes('/') || peerId.startsWith('cross_server:')
}

function CrossChatMessageCardScoped({
  event, events, rowKey, sessionId, anchorTs, layoutWidth = 640, fontScale = 1, profileGeneration,
}: CrossChatMessageCardProps & { profileGeneration: number }) {
  const colors = usePalette()
  const workspaceRevision = useTimelineWorkspaceRevision(sessionId)
  const lifecycle = events?.length ? events : [event]
  const envelopeId = event.cross_chat_envelope_id?.trim() || event.handoff_id?.trim() || event.message_id?.trim() || ''
  const conversationId = latestExchangeString(lifecycle, value => value.conversation_id)
  const sourceId = latestExchangeString(lifecycle, value => value.source_session_id)
  const targetId = latestExchangeString(lifecycle, value => value.target_session_id)
  const incoming = targetId === sessionId && sourceId !== sessionId
  const counterpartId = incoming ? sourceId : targetId
  const savedTitle = latestExchangeString(lifecycle, value => incoming ? value.source_title : value.target_title)
  const counterpartTitle = useAppStore(state => liveChatTitle(state, counterpartId, savedTitle)) || 'Unknown agent'
  const isCrossServerCounterpart = isCrossServerPeer(counterpartId)
  const counterpartAvailable = useAppStore(state => Boolean(
    counterpartId
    && !isCrossServerCounterpart
    && counterpartId !== sessionId
    && (sourceId === sessionId || targetId === sessionId)
    && state.sessions.some(candidate => candidate.id === counterpartId && !candidate.archived),
  ))
  const editedByUserFromEvent = incoming && lifecycle.some(value => value.message_edited_by_user === true)
  const attachments: AgentFile[] = Array.isArray(event.attachments)
    ? event.attachments
    : (lifecycle.find(value => Array.isArray(value.attachments))?.attachments as AgentFile[] | undefined) ?? []
  const preview = latestExchangeString(lifecycle, value => value.handoff_preview)
  const bodyChars = latestExchangeNumber(lifecycle, value => value.handoff_body_chars)
  const truncated = latestExchangeBoolean(lifecycle, value => value.handoff_body_truncated) === true
  const bodyHash = latestExchangeString(lifecycle, value => value.handoff_body_sha256)
  const moreBodyAvailable = truncated || (bodyChars ?? 0) > preview.length || /(?:…|\.\.\.)$/u.test(preview)
  const longBody = (bodyChars ?? preview.length) > CROSS_CHAT_LONG_MESSAGE_CHARS || preview.split('\n').length > CROSS_CHAT_LONG_MESSAGE_LINES
  const [body, setBody] = useState<string | null>(null)
  const [loadedEditedByUser, setLoadedEditedByUser] = useState(false)
  const [expanded, setExpanded] = useState(false)
  const [loading, setLoading] = useState(false)
  const [loadError, setLoadError] = useState('')
  const [cancelling, setCancelling] = useState(false)
  const [cancelledLocally, setCancelledLocally] = useState(false)
  const [cancelError, setCancelError] = useState('')
  const [openError, setOpenError] = useState('')
  const requestGeneration = useRef(0)
  const cancelRequest = useRef(0)
  const loadingRef = useRef(false)
  const cancellingRef = useRef(false)
  useEffect(() => {
    requestGeneration.current += 1
    cancelRequest.current += 1
    loadingRef.current = false
    cancellingRef.current = false
    setBody(null)
    setLoadedEditedByUser(false)
    setExpanded(false)
    setLoading(false)
    setLoadError('')
    setCancelling(false)
    setCancelledLocally(false)
    setCancelError('')
    setOpenError('')
    return () => {
      requestGeneration.current += 1
      cancelRequest.current += 1
      loadingRef.current = false
      cancellingRef.current = false
    }
  }, [rowKey, sessionId, profileGeneration, workspaceRevision, envelopeId, conversationId, sourceId, targetId, preview, bodyHash])

  const showFullMessage = async () => {
    if (loadingRef.current) return
    const scope = captureTimelineWorkspaceScope(sessionId)
    if (scope.profileGeneration !== profileGeneration || !timelineWorkspaceScopeCurrent(scope)) {
      setLoadError('This chat changed before the detail request could run.')
      return
    }
    if (body !== null || !moreBodyAvailable) { setExpanded(true); return }
    // Identity comes from authenticated lifecycle data. Display labels are
    // never used to infer a participant, route, or body lookup target.
    if (!envelopeId || !conversationId || !sourceId || !targetId || (sourceId !== sessionId && targetId !== sessionId)) {
      setLoadError('This message is missing its conversation or participant identity.')
      return
    }
    const request = ++requestGeneration.current
    loadingRef.current = true
    setLoading(true)
    setLoadError('')
    try {
      const loaded = await scope.connection.crossChatHandoff(envelopeId)
      if (request !== requestGeneration.current || !timelineWorkspaceScopeCurrent(scope)) return
      if (loaded.id !== envelopeId || loaded.message_id !== envelopeId
        || loaded.conversation_id !== conversationId || loaded.conversation_mode !== 'async_route_v1') {
        throw new Error('AgentsServer returned the wrong handoff')
      }
      if (loaded.source_session_id !== sourceId || loaded.target_session_id !== targetId) {
        throw new Error('AgentsServer returned different message participants')
      }
      const editedIncoming = incoming && (loaded.message_edited_by_user === true || editedByUserFromEvent)
      const effectiveBody = editedIncoming ? (loaded.target_body ?? loaded.body) : loaded.body
      if (typeof effectiveBody !== 'string' || !effectiveBody.trim()) {
        throw new Error('AgentsServer did not return a message body')
      }
      setBody(effectiveBody)
      if (incoming && loaded.message_edited_by_user === true) setLoadedEditedByUser(true)
      setExpanded(true)
    } catch (error) {
      if (request === requestGeneration.current && timelineWorkspaceScopeCurrent(scope)) setLoadError(timelineActionError(error))
    } finally {
      if (request === requestGeneration.current && timelineWorkspaceScopeCurrent(scope)) {
        loadingRef.current = false
        setLoading(false)
      }
    }
  }
  const status = latestExchangeString(lifecycle, value => value.handoff_status)
  const mailbox = lifecycle.some(value => value.delivery_mode === 'mailbox')
  const inboxState = event.inbox_state ?? null
  const failed = status === 'failed' || event.type === 'chat_conversation_message_failed'
  const cancelled = cancelledLocally || status === 'cancelled' || inboxState === 'cancelled' || event.type === 'chat_conversation_message_cancelled'
  const canCancelMailbox = !incoming
    && sourceId === sessionId
    && Boolean(envelopeId)
    && mailbox
    && inboxState === 'unread'
    && !failed
    && !cancelled
    && !isCrossServerPeer(targetId)
  const cancelMailbox = async () => {
    if (!canCancelMailbox || cancellingRef.current) return
    const scope = captureTimelineWorkspaceScope(sessionId)
    if (scope.profileGeneration !== profileGeneration || !timelineWorkspaceScopeCurrent(scope)) {
      setCancelError('This chat changed before the cancel request could run.')
      return
    }
    const request = ++cancelRequest.current
    cancellingRef.current = true
    setCancelling(true)
    setCancelError('')
    try {
      const result = await scope.connection.cancelCrossChatHandoff(envelopeId)
      if (request !== cancelRequest.current || !timelineWorkspaceScopeCurrent(scope)) return
      if (result.id !== envelopeId) throw new Error('AgentsServer returned the wrong handoff')
      if (result.source_session_id !== sourceId || result.target_session_id !== targetId) {
        throw new Error('AgentsServer returned different message participants')
      }
      if (result.conversation_id && conversationId && result.conversation_id !== conversationId) {
        throw new Error('AgentsServer returned the wrong handoff')
      }
      if (result.status !== 'cancelled') {
        throw new Error(`The message is ${statusLabel(result.status).toLowerCase()}; cancellation was not confirmed.`)
      }
      setCancelledLocally(true)
    } catch (error) {
      if (request === cancelRequest.current && timelineWorkspaceScopeCurrent(scope)) setCancelError(timelineActionError(error))
    } finally {
      if (request === cancelRequest.current && timelineWorkspaceScopeCurrent(scope)) {
        cancellingRef.current = false
        setCancelling(false)
      }
    }
  }
  const editedByUser = incoming && (editedByUserFromEvent || loadedEditedByUser)
  const mailboxStatusLabel = mailbox && !failed && !cancelled
    ? inboxState === 'read' ? 'Read' : inboxState === 'deleted' ? 'Deleted' : 'Unread'
    : ''
  const text = expanded ? body ?? preview : longBody ? crossChatCollapsedText(preview) : preview
  const title = incoming ? counterpartTitle : `Sent to ${counterpartTitle}`
  const toggleLabel = loading ? 'Loading full message…' : expanded ? 'Show less' : 'View message'
  const identity = `cross-chat-async-message-${envelopeId || event.id}`
  const time = formatCrossChatTime(anchorTs || event.ts)
  return <View testID={identity} style={styles.asyncMessage}>
    <View testID={`${identity}-surface`} style={[
      styles.asyncMessageSurface,
      {
        width: layoutWidth > 720 ? '82%' : '94%', alignSelf: incoming ? 'flex-end' : 'flex-start',
        backgroundColor: incoming ? colors.surface : colors.raised,
        borderColor: colors.border,
      },
    ]}>
      <View style={styles.asyncMessageHeader}>
        <MessageSquareShare size={13} color={colors.muted} />
        {counterpartAvailable ? (
          <Pressable
            testID={`${identity}-peer`}
            accessibilityRole="button"
            accessibilityLabel={`Open ${counterpartTitle}`}
            onPress={() => {
              setOpenError('')
              openTargetSession(counterpartId, sessionId, profileGeneration, setOpenError)
            }}
            style={({ pressed }) => [styles.asyncMessageTitleLink, { opacity: pressed ? 0.72 : 1 }]}
          >
            <Text accessibilityRole="header" style={[styles.asyncMessageTitle, { color: colors.blue }]} numberOfLines={2}>{title}</Text>
          </Pressable>
        ) : (
          <Text accessibilityRole="header" style={[styles.asyncMessageTitle, { color: colors.text }]} numberOfLines={2}>{title}</Text>
        )}
        {time ? <Text style={[styles.conversationTime, { color: colors.muted }]}>{time}</Text> : null}
      </View>
      {editedByUser ? <Text style={[styles.note, { color: colors.muted }]}>Edited by you</Text> : null}
      {text ? <MarkdownContent value={text} compact fontScale={fontScale} color={colors.text} />
        : <Text style={[styles.note, { color: colors.muted }]}>Message body available on demand.</Text>}
      {moreBodyAvailable || longBody ? <Pressable
        testID={`${identity}-toggle`}
        accessibilityRole="button"
        accessibilityLabel={toggleLabel}
        accessibilityState={{ expanded, disabled: loading, busy: loading }}
        disabled={loading}
        onPress={() => expanded ? setExpanded(false) : void showFullMessage()}
        style={({ pressed }) => [styles.conversationBodyToggle, { opacity: loading ? 0.6 : pressed ? 0.72 : 1 }]}
      ><Text style={[styles.conversationBodyToggleText, { color: colors.muted }]}>{toggleLabel}</Text></Pressable> : null}
      {attachments.length > 0 && !cancelled ? <MediaGrid files={attachments} sessionId={targetId || sessionId} compact ownerKey={`${rowKey}:attachments`} /> : null}
      {failed ? <InlineError message={latestExchangeString(lifecycle, value => value.message) || "Couldn't complete"} /> : null}
      {cancelled ? <Text style={[styles.note, { color: colors.muted }]}>Cancelled</Text> : null}
      {mailboxStatusLabel ? <Text style={[styles.note, { color: colors.muted }]}>{mailboxStatusLabel}</Text> : null}
      {canCancelMailbox ? <Pressable
        testID={`${identity}-cancel`}
        accessibilityRole="button"
        accessibilityLabel={cancelling ? 'Cancelling message…' : 'Cancel message'}
        accessibilityState={{ disabled: cancelling, busy: cancelling }}
        disabled={cancelling}
        onPress={() => void cancelMailbox()}
        style={({ pressed }) => [styles.conversationBodyToggle, { opacity: cancelling ? 0.6 : pressed ? 0.72 : 1 }]}
      ><Text style={[styles.conversationBodyToggleText, { color: colors.red }]}>{cancelling ? 'Cancelling…' : 'Cancel message'}</Text></Pressable> : null}
      {openError ? <InlineError prefix="Could not open referenced chat" message={openError} /> : null}
      {cancelError ? <InlineError prefix="Could not cancel message" message={cancelError} /> : null}
      {loadError ? <InlineError prefix="Could not load full message" message={loadError} /> : null}
    </View>
  </View>
}

interface CrossChatConversationLeg extends CrossChatExchangeLeg {
  /** Timeline previews retain this until authenticated detail supplies the full body. */
  bodyTruncated: boolean
}

export function CrossChatHandoffCard(props: CrossChatCardProps) {
  const profileGeneration = useAppStore(state => state.profileGeneration)
  return <CrossChatHandoffCardScoped
    key={`${profileGeneration}:${props.sessionId}:${props.rowKey}`}
    {...props}
    profileGeneration={profileGeneration}
  />
}

function CrossChatHandoffCardScoped({ event, rowKey, sessionId, profileGeneration }: CrossChatCardProps & { profileGeneration: number }) {
  const colors = usePalette()
  const workspaceRevision = useTimelineWorkspaceRevision(sessionId)
  const envelopeId = event.handoff_id?.trim() || event.correlation_id?.trim() || ''
  const sourceId = event.source_session_id?.trim() || ''
  const targetId = event.target_session_id?.trim() || ''
  const counterpartId = sourceId === sessionId ? targetId : sourceId || targetId
  const counterpartTitle = useAppStore(state => liveChatTitle(state, counterpartId, sourceId === sessionId ? event.target_title : event.source_title))
    || 'another chat'
  const counterpartAvailable = useAppStore(state => state.sessions.some(candidate => candidate.id === counterpartId && !candidate.archived))
  const preview = event.handoff_preview?.trim() || ''
  const truncated = event.handoff_body_truncated === true
  const [open, setOpen] = useRecyclingState(false, [profileGeneration, rowKey, sessionId])
  const [body, setBody] = useState(truncated ? '' : preview)
  const [bodyLoading, setBodyLoading] = useState(false)
  const [bodyError, setBodyError] = useState('')
  const [handoffStatusSnapshot, setHandoffStatusSnapshot] = useState<{ status: string; eventSeq: number } | null>(null)
  const [cancelling, setCancelling] = useState(false)
  const [cancelError, setCancelError] = useState('')
  const [openError, setOpenError] = useState('')
  const bodyRequest = useRef(0)
  const cancelRequest = useRef(0)
  const bodyLoadingRef = useRef(false)
  const cancellingRef = useRef(false)

  useEffect(() => {
    bodyRequest.current += 1
    cancelRequest.current += 1
    bodyLoadingRef.current = false
    cancellingRef.current = false
    setBody(truncated ? '' : preview)
    setBodyLoading(false)
    setBodyError('')
    setHandoffStatusSnapshot(null)
    setCancelling(false)
    setCancelError('')
    setOpenError('')
  }, [envelopeId, sourceId, targetId, event.handoff_body_sha256, preview, profileGeneration, rowKey, sessionId, truncated, workspaceRevision])

  const loadBody = async () => {
    if (!envelopeId || body || bodyLoadingRef.current || (!truncated && preview)) return
    const request = ++bodyRequest.current
    const scope = captureTimelineWorkspaceScope(sessionId)
    if (scope.profileGeneration !== profileGeneration || !timelineWorkspaceScopeCurrent(scope)) {
      setBodyError('This chat changed before the detail request could run.')
      return
    }
    bodyLoadingRef.current = true
    setBodyLoading(true)
    setBodyError('')
    try {
      const loaded = await scope.connection.crossChatHandoff(envelopeId)
      if (request !== bodyRequest.current || !timelineWorkspaceScopeCurrent(scope)) return
      if (loaded.id !== envelopeId) throw new Error('AgentsServer returned the wrong handoff')
      if (loaded.source_session_id !== sessionId && loaded.target_session_id !== sessionId) {
        throw new Error('This chat is not a participant in the handoff')
      }
      if ((sourceId && loaded.source_session_id !== sourceId) || (targetId && loaded.target_session_id !== targetId)) {
        throw new Error('AgentsServer returned different handoff participants')
      }
      if (typeof loaded.body !== 'string' || !loaded.body.trim()) throw new Error('AgentsServer did not return a message body')
      setBody(loaded.body)
    } catch (error) {
      if (request === bodyRequest.current && timelineWorkspaceScopeCurrent(scope)) setBodyError(timelineActionError(error))
    } finally {
      if (request === bodyRequest.current && timelineWorkspaceScopeCurrent(scope)) {
        bodyLoadingRef.current = false
        setBodyLoading(false)
      }
    }
  }

  const cancelHandoff = async () => {
    if (!envelopeId || cancellingRef.current) return
    const request = ++cancelRequest.current
    const scope = captureTimelineWorkspaceScope(sessionId)
    if (scope.profileGeneration !== profileGeneration || !timelineWorkspaceScopeCurrent(scope)) {
      setCancelError('This chat changed before the cancel request could run.')
      return
    }
    cancellingRef.current = true
    setCancelling(true)
    setCancelError('')
    try {
      const result = await scope.connection.cancelCrossChatHandoff(envelopeId)
      if (request !== cancelRequest.current || !timelineWorkspaceScopeCurrent(scope)) return
      if (result.id !== envelopeId) throw new Error('AgentsServer returned the wrong handoff')
      if (result.source_session_id !== sessionId && result.target_session_id !== sessionId) {
        throw new Error('This chat is not a participant in the handoff')
      }
      if ((sourceId && result.source_session_id !== sourceId) || (targetId && result.target_session_id !== targetId)) {
        throw new Error('AgentsServer returned different handoff participants')
      }
      if (typeof result.status !== 'string' || !result.status.trim()) throw new Error('AgentsServer did not confirm handoff cancellation')
      setHandoffStatusSnapshot({ status: result.status, eventSeq: event.seq })
      if (result.status !== 'cancelled') throw new Error(`The handoff is ${statusLabel(result.status).toLowerCase()}; cancellation was not confirmed.`)
    } catch (error) {
      if (request === cancelRequest.current && timelineWorkspaceScopeCurrent(scope)) setCancelError(timelineActionError(error))
    } finally {
      if (request === cancelRequest.current && timelineWorkspaceScopeCurrent(scope)) {
        cancellingRef.current = false
        setCancelling(false)
      }
    }
  }

  const displayEvent = handoffStatusSnapshot?.eventSeq === event.seq
    ? { ...event, handoff_status: handoffStatusSnapshot.status }
    : event
  const status = handoffStatus(displayEvent)
  const failed = /failed|error/u.test(status)
  const title = crossChatTitle(displayEvent, counterpartTitle, sessionId)
  const detail = messageText(event).trim()
  const canCancel = sourceId === sessionId && /queued|deferred/u.test(status) && Boolean(envelopeId)
  const hasDetail = Boolean(envelopeId || preview || detail || counterpartId || canCancel)
  const toggleOpen = () => {
    const next = !open
    setOpen(next)
    if (next) void loadBody()
  }

  return <View style={[styles.card, { borderColor: failed ? colors.red : colors.blue, backgroundColor: failed ? `${colors.red}12` : `${colors.blue}0D` }]}>
    <Pressable
      testID={`cross-chat-handoff-${envelopeId || event.id}`}
      accessibilityRole="button"
      accessibilityLabel={title}
      accessibilityState={{ expanded: open }}
      disabled={!hasDetail}
      onPress={toggleOpen}
      style={styles.cardHeader}
    >
      {failed ? <AlertTriangle size={15} color={colors.red} /> : <MessageSquareShare size={15} color={colors.blue} />}
      <View style={styles.heading}>
        <Text style={[styles.title, { color: failed ? colors.red : colors.text }]} numberOfLines={2}>{title}</Text>
        <Text style={[styles.meta, { color: colors.muted }]} numberOfLines={1}>{directionLabel(sourceId, sessionId)} · {statusLabel(status)} · {formatDateTime(event.ts)}</Text>
      </View>
      {hasDetail ? open ? <ChevronDown size={15} color={colors.muted} /> : <ChevronRight size={15} color={colors.muted} /> : null}
    </Pressable>
    {open ? <View style={[styles.detail, { borderTopColor: colors.border }]}>
      {detail && detail !== title ? <Text selectable style={[styles.detailText, { color: colors.text }]}>{boundedInlineText(detail)}</Text> : null}
      {body || preview ? <BoundedBody identity={`${envelopeId}:${event.handoff_body_sha256 || body.length}`} text={body || preview} /> : null}
      {bodyLoading ? <InlineStatus label="Loading full message…" /> : null}
      {!bodyLoading && truncated && !body && !bodyError ? <Text style={[styles.note, { color: colors.muted }]}>Preview shown while the full message loads.</Text> : null}
      {bodyError ? <InlineError prefix="Could not load full message" message={bodyError} /> : null}
      {cancelError ? <InlineError prefix="Could not cancel handoff" message={cancelError} /> : null}
      {openError ? <InlineError prefix="Could not open referenced chat" message={openError} /> : null}
      <View style={styles.actions}>
        {counterpartId && counterpartAvailable ? <CardAction testID={`cross-chat-open-${counterpartId}`} label={`Open ${counterpartTitle}`} onPress={() => {
          setOpenError('')
          openTargetSession(counterpartId, sessionId, profileGeneration, setOpenError)
        }} /> : null}
        {canCancel ? <CardAction testID={`cross-chat-cancel-handoff-${envelopeId}`} label={cancelling ? 'Cancelling…' : 'Cancel handoff'} destructive disabled={cancelling} onPress={() => void cancelHandoff()} /> : null}
      </View>
    </View> : null}
  </View>
}

export function CrossChatExchangeCard(props: CrossChatCardProps) {
  const profileGeneration = useAppStore(state => state.profileGeneration)
  return <CrossChatExchangeCardScoped
    key={`${profileGeneration}:${props.sessionId}:${props.rowKey}`}
    {...props}
    profileGeneration={profileGeneration}
  />
}

function CrossChatExchangeCardScoped({ event, events, rowKey, sessionId, profileGeneration, fontScale = 1 }: CrossChatCardProps & { profileGeneration: number }) {
  const workspaceRevision = useTimelineWorkspaceRevision(sessionId)
  const colors = usePalette()
  const exchangeId = event.exchange_id?.trim() || event.cross_chat_exchange_id?.trim() || ''
  const lifecycleEvents = useMemo(() => (events?.length ? events : [event])
    .filter(candidate => (candidate.exchange_id?.trim() || candidate.cross_chat_exchange_id?.trim() || '') === exchangeId)
    .sort((left, right) => left.seq - right.seq || left.id.localeCompare(right.id)), [event, events, exchangeId])
  const observedLegs = useMemo(() => lifecycleExchangeLegs(lifecycleEvents), [lifecycleEvents])
  const canSkipExactDelivery = useAppStore(state => exactQueuedDeliverySkipAvailable(state.health))
  const [open, setOpen] = useRecyclingState(false, [profileGeneration, rowKey, sessionId])
  const [showEarlier, setShowEarlier] = useRecyclingState(false, [profileGeneration, rowKey, sessionId])
  const [detailsOpen, setDetailsOpen] = useRecyclingState(false, [profileGeneration, rowKey, sessionId])
  const [exchangeSnapshot, setExchangeSnapshot] = useState<{ exchange: CrossChatExchange; eventSeq: number } | null>(null)
  const exchange = exchangeSnapshot?.exchange ?? null
  const snapshotCurrent = exchangeSnapshot?.eventSeq === event.seq
  const [loading, setLoading] = useState(false)
  const [loadError, setLoadError] = useState('')
  const [cancelling, setCancelling] = useState(false)
  const [cancelError, setCancelError] = useState('')
  const [skipping, setSkipping] = useState(false)
  const [skipError, setSkipError] = useState('')
  const [skippedQueuedId, setSkippedQueuedId] = useState('')
  const [deliveryPromoted, setDeliveryPromoted] = useState(false)
  const [openError, setOpenError] = useState('')
  const detailRequest = useRef(0)
  const cancelRequest = useRef(0)
  const skipRequest = useRef(0)
  const lastDetailRequestSeq = useRef<number | null>(null)
  const loadingRef = useRef(false)
  const cancellingRef = useRef(false)
  const skippingRef = useRef(false)

  useEffect(() => {
    detailRequest.current += 1
    cancelRequest.current += 1
    skipRequest.current += 1
    lastDetailRequestSeq.current = null
    loadingRef.current = false
    cancellingRef.current = false
    skippingRef.current = false
    setExchangeSnapshot(null)
    setLoading(false)
    setLoadError('')
    setCancelling(false)
    setCancelError('')
    setSkipping(false)
    setSkipError('')
    setSkippedQueuedId('')
    setDeliveryPromoted(false)
    setOpenError('')
    setDetailsOpen(false)
  }, [exchangeId, profileGeneration, rowKey, sessionId, workspaceRevision])

  const observedById = new Map(observedLegs.map(leg => [leg.id, leg]))
  const conversationLegs: CrossChatConversationLeg[] = (exchange
    ? [
        ...exchange.legs.filter(leg => leg.kind !== 'status').map(leg => {
          const observed = observedById.get(leg.id)
          return {
            ...leg,
            // Authenticated exchange detail contains the complete body. A later
            // timeline preview may update status, but cannot truncate it again.
            bodyTruncated: false,
            status: snapshotCurrent ? leg.status : observed?.status || leg.status,
            queued_id: leg.queued_id || observed?.queued_id || null,
            error_code: snapshotCurrent ? leg.error_code : observed?.error_code || leg.error_code,
            error: snapshotCurrent ? leg.error : observed?.error || leg.error,
          }
        }),
        ...observedLegs.filter(leg => !exchange.legs.some(candidate => candidate.id === leg.id)),
      ]
    : observedLegs
  ).sort((left, right) => left.ordinal - right.ordinal || left.created_at.localeCompare(right.created_at) || left.id.localeCompare(right.id))
  const firstLeg = conversationLegs[0] ?? null
  const requesterId = exchange?.requester_session_id
    || latestExchangeString(lifecycleEvents, candidate => candidate.requester_session_id)
    || firstLeg?.source_session_id
    || ''
  const responderId = exchange?.responder_session_id
    || latestExchangeString(lifecycleEvents, candidate => candidate.responder_session_id)
    || firstLeg?.target_session_id
    || ''
  const sourceId = latestExchangeString(lifecycleEvents, candidate => candidate.source_session_id) || firstLeg?.source_session_id || ''
  const targetId = latestExchangeString(lifecycleEvents, candidate => candidate.target_session_id) || firstLeg?.target_session_id || ''
  // The card reads chat titles and the counterpart's archived flag from the
  // list; subscribing to the list itself re-rendered every card on every live
  // event of the open chat, while titles change only on rename or auto-title.
  const titles = useAppStore(useShallow(state => Object.fromEntries(state.sessions.map(candidate => [candidate.id, candidate.title]))))
  const remoteChatTitles = useAppStore(state => state.remoteChatTitles)
  // liveChatTitle takes the list shape; rebuilt from the title record so this card still re-renders only on a title change.
  const titleSource = { sessions: Object.entries(titles).map(([id, title]) => ({ id, title })), remoteChatTitles }
  const titleFor = (id: string, fallback: string) => liveChatTitle(titleSource, id, latestParticipantTitle(lifecycleEvents, id, requesterId, responderId))
    || fallback
  const requesterTitle = titleFor(requesterId, requesterId === sessionId ? 'This chat' : 'Requesting agent')
  const responderTitle = titleFor(responderId, responderId === sessionId ? 'This chat' : 'Responding agent')
  const counterpartId = counterpartSessionId(sessionId, sourceId, targetId, requesterId, responderId)
  const counterpartTitle = titleFor(counterpartId, 'another chat')
  const counterpartAvailable = useAppStore(state => state.sessions.some(candidate => candidate.id === counterpartId && !candidate.archived))

  const loadExchange = async (expectedScope?: TimelineWorkspaceScope, force = false) => {
    if (!exchangeId || (!force && exchange && snapshotCurrent) || loadingRef.current || cancellingRef.current) return
    lastDetailRequestSeq.current = event.seq
    const request = ++detailRequest.current
    const scope = expectedScope ?? captureTimelineWorkspaceScope(sessionId)
    if (scope.profileGeneration !== profileGeneration || !timelineWorkspaceScopeCurrent(scope)) {
      setLoadError('This chat changed before the detail request could run.')
      return
    }
    loadingRef.current = true
    setLoading(true)
    setLoadError('')
    try {
      const loaded = await scope.connection.crossChatExchange(exchangeId)
      if (request !== detailRequest.current || !timelineWorkspaceScopeCurrent(scope)) return
      validateExchange(loaded, exchangeId, '', sessionId)
      if (observedLegs.some(observed => !loaded.legs.some(leg => leg.id === observed.id && leg.exchange_id === exchangeId))) {
        throw new Error('AgentsServer did not return this conversation message.')
      }
      setExchangeSnapshot({ exchange: loaded, eventSeq: event.seq })
    } catch (error) {
      if (request === detailRequest.current && timelineWorkspaceScopeCurrent(scope)) setLoadError(timelineActionError(error))
    } finally {
      if (request === detailRequest.current && timelineWorkspaceScopeCurrent(scope)) {
        loadingRef.current = false
        setLoading(false)
      }
    }
  }

  const cancelExchange = async (expectedScope?: TimelineWorkspaceScope): Promise<CrossChatExchange | null> => {
    if (!exchangeId || cancellingRef.current) return null
    const request = ++cancelRequest.current
    const scope = expectedScope ?? captureTimelineWorkspaceScope(sessionId)
    if (scope.profileGeneration !== profileGeneration || !timelineWorkspaceScopeCurrent(scope)) {
      setCancelError('This chat changed before the cancel request could run.')
      return null
    }
    cancellingRef.current = true
    // An older observational read must not restore active state after a cancel.
    detailRequest.current += 1
    lastDetailRequestSeq.current = null
    loadingRef.current = false
    setLoading(false)
    setCancelling(true)
    setCancelError('')
    try {
      const cancelled = await scope.connection.cancelCrossChatExchange(exchangeId)
      if (request !== cancelRequest.current || !timelineWorkspaceScopeCurrent(scope)) return null
      validateExchange(cancelled, exchangeId, '', sessionId)
      setExchangeSnapshot({ exchange: cancelled, eventSeq: event.seq })
      return cancelled
    } catch (error) {
      if (request === cancelRequest.current && timelineWorkspaceScopeCurrent(scope)) setCancelError(timelineActionError(error))
      return null
    } finally {
      if (request === cancelRequest.current && timelineWorkspaceScopeCurrent(scope)) {
        cancellingRef.current = false
        setCancelling(false)
      }
    }
  }

  const initialAction = (latestExchangeString(lifecycleEvents, candidate => candidate.exchange_initial_action)
    || exchange?.initial_action
    || null) as CrossChatExchange['initial_action']
  const terminalEventStatus = [...lifecycleEvents].reverse().map(candidate => candidate.exchange_status).find(terminalExchangeStatus) || null
  const latestEventStatus = (latestExchangeString(lifecycleEvents, candidate => candidate.exchange_status) || null) as CrossChatExchangeStatus | null
  const exchangeStatus = terminalEventStatus || (snapshotCurrent ? exchange?.status : null) || latestEventStatus || exchange?.status || 'active'
  const terminalStatus = terminalExchangeStatus(exchangeStatus) ? exchangeStatus : null
  const queuedDelivery = terminalStatus || deliveryPromoted
    ? null
    : conversationLegs.find(leg => leg.target_session_id === sessionId && leg.status === 'queued' && Boolean(leg.queued_id) && leg.queued_id !== skippedQueuedId) ?? null

  const skipQueuedDelivery = async () => {
    if (!queuedDelivery?.queued_id || !exchangeId || skippingRef.current) return
    const queuedId = queuedDelivery.queued_id
    const request = ++skipRequest.current
    const scope = captureTimelineWorkspaceScope(sessionId)
    if (scope.profileGeneration !== profileGeneration || !timelineWorkspaceScopeCurrent(scope)) {
      setSkipError('This chat changed before the queued delivery could be skipped.')
      return
    }
    skippingRef.current = true
    setSkipping(true)
    setSkipError('')
    try {
      await scope.connection.skipQueuedCrossChatDelivery(sessionId, queuedId, {
        cross_chat_exchange_id: exchangeId,
        cross_chat_exchange_leg_id: queuedDelivery.id,
      })
      if (request !== skipRequest.current || !timelineWorkspaceScopeCurrent(scope)) return
      setSkippedQueuedId(queuedId)
      await useAppStore.getState().syncSelectedSession('manual').catch(() => undefined)
    } catch (error) {
      if (request !== skipRequest.current || !timelineWorkspaceScopeCurrent(scope)) return
      const queue = await scope.connection.queue(sessionId).catch(() => null)
      if (request !== skipRequest.current || !timelineWorkspaceScopeCurrent(scope)) return
      if (queue && !queue.some(turn => turn.queued_id === queuedId)) {
        // The target may have started before the exact queue removal arrived.
        // Preserve this tap's cancel intent within its original exchange and
        // authenticated workspace, then reconcile the server's terminal state.
        setDeliveryPromoted(true)
        const reconciled = await cancelExchange(scope)
        if (!reconciled && request === skipRequest.current && timelineWorkspaceScopeCurrent(scope)) await loadExchange(scope, true)
      } else setSkipError(timelineActionError(error))
    } finally {
      if (request === skipRequest.current && timelineWorkspaceScopeCurrent(scope)) {
        skippingRef.current = false
        setSkipping(false)
      }
    }
  }

  const actionLeg = conversationLegs.find(leg => snapshotCurrent && leg.id === exchange?.active_leg_id)
    || [...conversationLegs].reverse().find(leg => !['delivered', 'failed', 'cancelled', 'expired'].includes(leg.status))
    || conversationLegs[conversationLegs.length - 1]
    || null
  const activeOwnerId = terminalStatus ? '' : actionLeg?.target_session_id || (exchangeStatus === 'waiting_request' ? requesterId : '')
  const activeOwnerTitle = activeOwnerId ? titleFor(activeOwnerId, activeOwnerId === sessionId ? 'This chat' : 'Other agent') : ''
  const title = counterpartId ? `Conversation with ${counterpartTitle}` : 'Agent conversation'
  const stateLabel = exchangeStateLabel(exchangeStatus, activeOwnerTitle, activeOwnerId === sessionId, actionLeg?.status || '')
  const maxLegs = latestExchangeNumber(lifecycleEvents, candidate => candidate.exchange_max_legs) ?? exchange?.max_legs ?? 6
  const usedLegs = latestExchangeNumber(lifecycleEvents, candidate => candidate.exchange_used_legs) ?? exchange?.used_legs ?? conversationLegs.length
  const remainingLegs = latestExchangeNumber(lifecycleEvents, candidate => candidate.exchange_remaining_legs) ?? exchange?.remaining_legs ?? null
  const participant = exchange ? exchangeParticipant(exchange, sessionId) : [requesterId, responderId, sourceId, targetId].includes(sessionId)
  const canCancel = participant && Boolean(exchangeId) && (!queuedDelivery || !canSkipExactDelivery) && ['waiting_request', 'active'].includes(exchangeStatus)
  const authorizationKind = latestExchangeString(lifecycleEvents, candidate => candidate.exchange_authorization_kind)
  const authorizationLabel = crossChatAuthorizationLabel(authorizationKind)
  const errorEvent = [...lifecycleEvents].reverse().find(candidate => (
    candidate.exchange_status === 'failed'
    || candidate.exchange_leg_status === 'failed'
    || candidate.type === 'cross_chat_exchange_failed'
    || candidate.type === 'cross_chat_exchange_leg_failed'
  ))
  const errorText = exchange?.error || conversationLegs.find(leg => leg.error)?.error || errorEvent?.message || exchange?.error_code || errorEvent?.exchange_error_code || ''
  const failed = exchangeStatus === 'failed' || conversationLegs.some(leg => leg.status === 'failed') || Boolean(errorText)
  const failureSummary = failed
    ? errorText && exchangeFailureMessageIsPlainLanguage(String(errorText))
      ? String(errorText)
      : `Conversation with ${counterpartTitle} could not be completed.`
    : ''
  const technicalNotes = [...new Set([
    ...(failed && errorText ? [exchangeRecoveryNote(String(errorText))] : []),
    ...conversationLegs.flatMap(leg => (
      leg.status === 'failed'
        ? [exchangeRecoveryNote(leg.error || leg.error_code || '')].filter(Boolean)
        : []
    )),
    ...(failed
      ? [exchange?.error_code, errorEvent?.exchange_error_code, ...conversationLegs.map(leg => leg.status === 'failed' ? leg.error_code : '')]
          .filter((value): value is string => Boolean(value))
          .map(code => `Reason code: ${code}`)
      : []),
  ])]
  const primaryIds = new Set([conversationLegs[0]?.id, conversationLegs.at(-1)?.id, terminalStatus ? null : actionLeg?.id].filter((value): value is string => Boolean(value)))
  const hiddenLegs = conversationLegs.filter(leg => !primaryIds.has(leg.id))
  const firstHiddenLegId = hiddenLegs[0]?.id || ''
  const allConversationLegsVisible = showEarlier || open
  const hasExpandableMessage = conversationLegs.some(leg => crossChatLegMayHaveMoreBody(leg, snapshotCurrent) || crossChatLegBodyIsLong(leg))
  const showConversationControls = Boolean(exchangeId) && (
    open
    || !exchange
    || !snapshotCurrent
    || hiddenLegs.length > 0
    || hasExpandableMessage
  )
  const showConversationDetails = Boolean(authorizationLabel || initialAction || maxLegs || technicalNotes.length)
  const preview = latestExchangeString(lifecycleEvents, candidate => candidate.handoff_preview)
  const conversationLabel = `Agent conversation between ${requesterTitle} and ${responderTitle}`
  const stateColor = crossChatConversationStateColor(colors, exchangeStatus, failed)
  const expandConversation = () => {
    setOpen(true)
    setShowEarlier(true)
    if (!exchange || !snapshotCurrent || conversationLegs.some(leg => crossChatLegMayHaveMoreBody(leg, snapshotCurrent))) void loadExchange()
  }
  const collapseConversation = () => {
    setOpen(false)
    setShowEarlier(false)
  }

  useEffect(() => {
    if (
      !open
      || !exchangeId
      || loadingRef.current
      || cancellingRef.current
      || lastDetailRequestSeq.current === event.seq
      || (exchange && snapshotCurrent)
    ) return
    void loadExchange()
  }, [event.seq, exchangeId, loading, cancelling, open, snapshotCurrent, workspaceRevision])

  return <CrossChatConversationSurface
    testID={`cross-chat-exchange-${exchangeId || event.id}`}
    failed={failed}
  >
    <View style={styles.conversationHeader}>
      <Text style={[styles.conversationEyebrow, { color: colors.muted }]}>Agent conversation</Text>
      <Text style={[styles.conversationTime, { color: colors.muted }]}>{formatCrossChatTime(event.ts)}</Text>
    </View>
    <View style={styles.conversationHeading}>
      <Text style={[styles.conversationTitle, { color: colors.text }]} numberOfLines={1}>{title}</Text>
      <View accessibilityRole="text" accessibilityLabel={`Conversation status: ${stateLabel}`} style={styles.conversationState}>
        {failed ? <AlertTriangle size={11} color={stateColor} /> : null}
        <Text style={[styles.conversationStateText, { color: stateColor }]} numberOfLines={1}>{stateLabel}</Text>
      </View>
    </View>
    <View accessible accessibilityRole="text" accessibilityLabel={conversationLabel} style={styles.conversationParticipants}>
      <Text style={[styles.conversationParticipant, { color: requesterId === sessionId ? colors.text : colors.muted }]} numberOfLines={1}>
        {requesterTitle}{requesterId === sessionId ? ' (this chat)' : ''}
      </Text>
      <Text accessibilityElementsHidden style={[styles.conversationBridge, { color: colors.muted }]}>↔</Text>
      <Text style={[styles.conversationParticipant, { color: responderId === sessionId ? colors.text : colors.muted }]} numberOfLines={1}>
        {responderTitle}{responderId === sessionId ? ' (this chat)' : ''}
      </Text>
    </View>
    {showConversationControls ? <View style={styles.conversationControls}>
      <ConversationControl
        testID={`cross-chat-toggle-conversation-${exchangeId}`}
        label={open ? 'Show less' : 'Show full conversation'}
        expanded={open}
        onPress={open ? collapseConversation : expandConversation}
      />
      {loading ? <ConversationInlineStatus label="Loading messages…" /> : null}
      {loadError && !loading ? <ConversationControl testID={`cross-chat-retry-exchange-${exchangeId}`} label="Retry loading" onPress={() => void loadExchange()} /> : null}
    </View> : null}
    {loadError ? <ConversationInlineError prefix="Could not load the full conversation" message={loadError} /> : null}
    <View accessibilityLabel={conversationLabel} style={styles.conversationTranscript}>
      {conversationLegs.map((leg, index) => {
        const isFirstHidden = leg.id === firstHiddenLegId
        const fold = isFirstHidden && !open ? <ConversationFold
          testID={allConversationLegsVisible ? `cross-chat-hide-earlier-${exchangeId}` : `cross-chat-show-earlier-${exchangeId}`}
          label={allConversationLegsVisible
            ? 'Hide earlier messages'
            : `Show ${hiddenLegs.length} earlier ${hiddenLegs.length === 1 ? 'message' : 'messages'}`}
          expanded={allConversationLegsVisible}
          onPress={() => setShowEarlier(value => !value)}
        /> : null
        if (!allConversationLegsVisible && !primaryIds.has(leg.id)) {
          return fold ? <Fragment key={`fold:${leg.id}`}>{fold}</Fragment> : null
        }
        const sourceTitle = titleFor(leg.source_session_id, leg.source_session_id === sessionId ? 'This chat' : 'Other agent')
        const targetTitle = titleFor(leg.target_session_id, leg.target_session_id === sessionId ? 'This chat' : 'Other agent')
        return <Fragment key={leg.id}>
          {fold}
          <ConversationLeg
            leg={leg}
            index={index}
            requesterId={requesterId}
            sessionId={sessionId}
            sourceTitle={sourceTitle}
            targetTitle={targetTitle}
            current={!terminalStatus && actionLeg?.id === leg.id}
            conversationExpanded={open}
            bodyComplete={snapshotCurrent}
            loading={loading}
            fontScale={fontScale}
            onRequestFull={() => void loadExchange()}
          />
        </Fragment>
      })}
      {!conversationLegs.length && preview ? <Text selectable style={[styles.conversationPreview, { color: colors.text }]}>{crossChatCollapsedText(preview)}</Text> : null}
      {!conversationLegs.length && !preview && !loading ? <Text style={[styles.conversationEmpty, { color: colors.muted }]}>Waiting for the first agent message.</Text> : null}
    </View>
    {failureSummary ? <Text accessibilityRole="alert" selectable style={[styles.conversationFailure, { color: colors.red }]}>{failureSummary}</Text> : null}
    {showConversationDetails ? <View style={styles.conversationDetails}>
      <Pressable
        testID={`cross-chat-details-${exchangeId}`}
        accessibilityRole="button"
        accessibilityLabel={detailsOpen ? 'Hide conversation details' : 'Show conversation details'}
        accessibilityState={{ expanded: detailsOpen }}
        onPress={() => setDetailsOpen(value => !value)}
        style={styles.conversationDetailsToggle}
      ><Text style={[styles.conversationDetailsToggleText, { color: colors.muted }]}>Details</Text></Pressable>
      {detailsOpen ? <View style={styles.conversationDetailLines}>
        {authorizationLabel ? <ConversationDetailLine label="Access" value={authorizationLabel} /> : null}
        {initialAction ? <ConversationDetailLine label="Started as" value={initialAction === 'instruction' ? 'Instruction' : 'Question with replies'} /> : null}
        <ConversationDetailLine label="Messages" value={`${usedLegs} of ${maxLegs}`} />
        {!terminalStatus && remainingLegs != null ? <ConversationDetailLine label="Remaining" value={String(remainingLegs)} /> : null}
        {technicalNotes.map(note => <ConversationDetailLine key={note} label="System note" value={note} />)}
      </View> : null}
    </View> : null}
    {cancelError ? <ConversationInlineError prefix="Could not end the conversation" message={cancelError} /> : null}
    {skipError ? <ConversationInlineError prefix="Could not remove the queued message" message={skipError} /> : null}
    {skippedQueuedId ? <Text accessibilityRole="text" accessibilityLiveRegion="polite" style={[styles.conversationNotice, { color: colors.muted }]}>Queued message removed.</Text> : null}
    {openError ? <ConversationInlineError prefix="Could not open referenced chat" message={openError} /> : null}
    <View style={styles.conversationActions}>
      {counterpartId && counterpartAvailable ? <ConversationAction testID={`cross-chat-open-${counterpartId}`} label={`Open ${counterpartTitle}`} onPress={() => { setOpenError(''); openTargetSession(counterpartId, sessionId, profileGeneration, setOpenError) }} /> : null}
      {queuedDelivery && canSkipExactDelivery ? <ConversationAction testID={`cross-chat-skip-delivery-${queuedDelivery.queued_id}`} label={skipping ? 'Removing…' : 'Remove queued message'} destructive disabled={skipping} onPress={() => void skipQueuedDelivery()} /> : null}
      {canCancel ? <ConversationAction testID={`cross-chat-cancel-exchange-${exchangeId}`} label={cancelling ? 'Ending…' : 'End conversation'} accessibilityHint="Stops future messages; work already in progress may still finish." destructive disabled={cancelling} onPress={() => void cancelExchange()} /> : null}
    </View>
  </CrossChatConversationSurface>
}

export function CrossChatConversationSurface({ testID, children, failed = false }: {
  testID: string
  children: ReactNode
  failed?: boolean
}) {
  const colors = usePalette()
  return <View style={styles.conversationShadow}>
    <View
      testID={testID}
      style={[
        styles.conversationCard,
        { borderColor: colors.border, backgroundColor: colors.raised },
      ]}
    >
      <View pointerEvents="none" style={[styles.conversationAccent, { backgroundColor: colors.blue }]} />
      <View style={styles.conversationLayout}>
        <View style={styles.conversationIcon}>
          {failed
            ? <AlertTriangle size={14} color={colors.blue} />
            : <MessageSquareShare size={14} color={colors.blue} />}
        </View>
        <View style={styles.conversationContent}>{children}</View>
      </View>
    </View>
  </View>
}

function validateExchange(exchange: CrossChatExchange, exchangeId: string, legId: string, sessionId: string): void {
  if (exchange.id !== exchangeId) throw new Error('AgentsServer returned the wrong exchange')
  if (!exchangeParticipant(exchange, sessionId)) throw new Error('This chat is not a participant in the exchange')
  if (legId && !exchange.legs.some(leg => leg.id === legId && leg.exchange_id === exchangeId)) {
    throw new Error('AgentsServer did not return this exchange leg')
  }
}

function latestExchangeString(events: readonly Event[], read: (event: Event) => string | null | undefined): string {
  for (let index = events.length - 1; index >= 0; index -= 1) {
    const value = read(events[index]!)?.trim() || ''
    if (value) return value
  }
  return ''
}

function latestExchangeNumber(events: readonly Event[], read: (event: Event) => number | null | undefined): number | null {
  for (let index = events.length - 1; index >= 0; index -= 1) {
    const value = read(events[index]!)
    if (typeof value === 'number' && Number.isFinite(value)) return value
  }
  return null
}

function latestExchangeBoolean(events: readonly Event[], read: (event: Event) => boolean | null | undefined): boolean | null {
  for (let index = events.length - 1; index >= 0; index -= 1) {
    const value = read(events[index]!)
    if (typeof value === 'boolean') return value
  }
  return null
}

function latestParticipantTitle(
  events: readonly Event[],
  sessionId: string,
  requesterId: string,
  responderId: string,
): string {
  for (let index = events.length - 1; index >= 0; index -= 1) {
    const event = events[index]!
    if (event.source_session_id?.trim() === sessionId && event.source_title?.trim()) return event.source_title.trim()
    if (event.target_session_id?.trim() === sessionId && event.target_title?.trim()) return event.target_title.trim()
    if (requesterId === sessionId && event.requester_title?.trim()) return event.requester_title.trim()
    if (responderId === sessionId && event.responder_title?.trim()) return event.responder_title.trim()
  }
  return ''
}

function exchangeStateLabel(
  status: CrossChatExchangeStatus | null,
  activeOwnerTitle = '',
  activeOwnerIsCurrent = false,
  activeLegStatus: CrossChatExchangeLeg['status'] | '' = '',
): string {
  if (status === 'completed') return 'Completed'
  if (status === 'failed') return "Couldn't complete"
  if (status === 'cancelled') return 'Cancelled before completion'
  if (status === 'expired') return 'Expired before completion'
  if (status === 'waiting_request') return 'Waiting to start'
  if (activeOwnerTitle) {
    const owner = activeOwnerIsCurrent ? 'This chat' : activeOwnerTitle
    if (['registered', 'submitting'].includes(activeLegStatus)) return `Sending to ${owner}`
    if (activeLegStatus === 'queued') return `Waiting for ${owner}`
    return `${owner} is working`
  }
  return 'In progress'
}

function crossChatConversationStateColor(
  colors: Palette,
  status: CrossChatExchangeStatus | null,
  failed: boolean,
): string {
  if (failed || status === 'failed') return colors.red
  if (status === 'completed') return colors.green
  if (status === 'cancelled' || status === 'expired') return colors.muted
  return colors.text
}

function crossChatAuthorizationLabel(kind: string): string | null {
  if (kind === 'configured_route') return 'Agent-authored same-server access'
  if (kind === 'explicit_prompt') return 'User-addressed'
  return null
}

function exchangeRecoveryNote(value: string): string {
  if (!/^Recovered terminal (?:cross-chat )?exchange(?: leg)? state(?: after restart|:)/iu.test(value.trim())) return value
  return 'Conversation status was synchronized from the server.'
}

function exchangeFailureMessageIsPlainLanguage(value: string): boolean {
  const trimmed = value.trim()
  return Boolean(trimmed)
    && exchangeRecoveryNote(trimmed) === trimmed
    && /\s/u.test(trimmed)
}

function crossChatLegMayHaveMoreBody(leg: CrossChatConversationLeg, bodyComplete = false): boolean {
  if (bodyComplete) return false
  if (leg.bodyTruncated) return true
  const body = leg.body.trim()
  if ((leg.body_chars ?? 0) > body.length) return true
  return body.endsWith('…') || body.endsWith('...')
}

function crossChatLegBodyIsLong(leg: CrossChatConversationLeg): boolean {
  return (leg.body_chars ?? leg.body.length) > CROSS_CHAT_LONG_MESSAGE_CHARS
    || leg.body.split('\n').length > CROSS_CHAT_LONG_MESSAGE_LINES
}

function crossChatCollapsedText(value: string): string {
  const lineClipped = value.split('\n').slice(0, CROSS_CHAT_LONG_MESSAGE_LINES).join('\n')
  const characters = Array.from(lineClipped)
  const clipped = characters.length > CROSS_CHAT_LONG_MESSAGE_CHARS
    ? characters.slice(0, CROSS_CHAT_LONG_MESSAGE_CHARS).join('')
    : lineClipped
  return `${clipped.trimEnd()}${clipped !== value ? '…' : ''}`
}

function formatCrossChatTime(value: string): string {
  const date = new Date(value)
  return Number.isFinite(date.getTime()) ? crossChatTimeFormatter.format(date) : ''
}

function lifecycleExchangeLegs(events: readonly Event[]): CrossChatConversationLeg[] {
  const byLeg = new Map<string, Event[]>()
  for (const event of events) {
    const legId = event.exchange_leg_id?.trim() || event.cross_chat_exchange_leg_id?.trim() || ''
    if (!legId || event.exchange_leg_kind === 'status') continue
    byLeg.set(legId, [...byLeg.get(legId) ?? [], event])
  }
  return [...byLeg.entries()].flatMap(([id, updates]) => {
    const ordered = updates.sort((left, right) => left.seq - right.seq || left.id.localeCompare(right.id))
    const latest = ordered[ordered.length - 1]!
    const kind = [...ordered].reverse().find(candidate => candidate.exchange_leg_kind)?.exchange_leg_kind ?? 'request'
    if (kind === 'status') return []
    const status = [...ordered].reverse().find(candidate => candidate.exchange_leg_status)?.exchange_leg_status ?? 'registered'
    const preview = latestExchangeString(ordered, candidate => candidate.handoff_preview)
    const bodyChars = latestExchangeNumber(ordered, candidate => candidate.handoff_body_chars) ?? preview.length
    const expectsReply = [...ordered].reverse().find(candidate => typeof candidate.exchange_expects_reply === 'boolean')?.exchange_expects_reply ?? false
    return [{
      id,
      exchange_id: latestExchangeString(ordered, candidate => candidate.exchange_id || candidate.cross_chat_exchange_id),
      parent_leg_id: null,
      ordinal: latestExchangeNumber(ordered, candidate => candidate.exchange_ordinal) ?? 0,
      kind,
      expects_reply: expectsReply,
      response_state: (['delivered', 'failed', 'cancelled', 'expired'].includes(status) ? 'closed' : 'open') as CrossChatExchangeLeg['response_state'],
      status,
      source_session_id: latestExchangeString(ordered, candidate => candidate.source_session_id),
      source_run_id: latestExchangeString(ordered, candidate => candidate.run_id),
      target_session_id: latestExchangeString(ordered, candidate => candidate.target_session_id),
      target_run_id: null,
      queued_id: latestExchangeString(ordered, candidate => candidate.queued_id) || null,
      body: preview,
      body_chars: bodyChars,
      body_sha256: latestExchangeString(ordered, candidate => candidate.handoff_body_sha256),
      bodyTruncated: latestExchangeBoolean(ordered, candidate => candidate.handoff_body_truncated) === true,
      error_code: latestExchangeString(ordered, candidate => candidate.exchange_error_code) || null,
      error: status === 'failed' ? latest.message?.trim() || null : null,
      created_at: ordered[0]!.ts,
      updated_at: latest.ts,
    }]
  }).sort((left, right) => left.ordinal - right.ordinal || left.created_at.localeCompare(right.created_at) || left.id.localeCompare(right.id))
}

function exchangeParticipant(exchange: CrossChatExchange, sessionId: string): boolean {
  return exchange.requester_session_id === sessionId || exchange.responder_session_id === sessionId
}

function terminalExchangeStatus(status: CrossChatExchangeStatus | null | undefined): boolean {
  return status === 'completed' || status === 'failed' || status === 'cancelled' || status === 'expired'
}

function counterpartSessionId(
  current: string,
  source: string,
  target: string,
  requester: string,
  responder: string,
): string {
  if (source === current) return target
  if (target === current) return source
  if (requester === current) return responder
  if (responder === current) return requester
  return source || target || requester || responder
}

function handoffStatus(event: Event): string {
  const generic = typeof event.status === 'string' ? event.status : ''
  return String(event.handoff_status || generic || event.type).toLocaleLowerCase()
}

function directionLabel(sourceId: string, sessionId: string): string {
  return sourceId && sourceId !== sessionId ? 'Incoming' : 'Outgoing'
}

function statusLabel(value: string): string {
  const words = value.replace(/^cross_chat_(?:exchange_)?/u, '').replaceAll('_', ' ').trim()
  if (!words) return 'Updated'
  return `${words[0]!.toLocaleUpperCase()}${words.slice(1)}`
}

function boundedInlineText(value: string): string {
  return value.length <= CROSS_CHAT_INLINE_TEXT_LIMIT
    ? value
    : `${value.slice(0, CROSS_CHAT_INLINE_TEXT_LIMIT).trimEnd()}…`
}

function crossChatTitle(event: Event, counterpartTitle: string, currentSessionId: string): string {
  const status = handoffStatus(event)
  const source = event.source_session_id?.trim() || ''
  const incoming = Boolean(source && source !== currentSessionId)
  const payload = event.handoff_action === 'final_result' ? 'Result' : 'Instruction'
  if (/failed|error/u.test(status)) return incoming ? `${payload} from ${counterpartTitle} failed` : `Delivery to ${counterpartTitle} failed`
  if (/cancel/u.test(status)) return incoming ? `${payload} from ${counterpartTitle} cancelled` : `Handoff to ${counterpartTitle} cancelled`
  if (/repl/u.test(status)) return `Reply received from ${counterpartTitle}`
  if (/running|started/u.test(status)) return incoming ? `Working on ${payload.toLocaleLowerCase()} from ${counterpartTitle}` : `Work started in ${counterpartTitle}`
  if (/queued|deferred/u.test(status)) return incoming ? `${payload} queued from ${counterpartTitle}` : `Queued in ${counterpartTitle}`
  if (/completed|finished|sent|delivered/u.test(status)) return incoming ? `${payload} from ${counterpartTitle} completed` : `Sent to ${counterpartTitle}`
  if (event.handoff_action === 'final_result') return `Sending result to ${counterpartTitle} when this turn completes`
  if (event.type.startsWith('cross_chat_watch_')) return `Watching ${counterpartTitle}`
  return incoming ? `${payload} from ${counterpartTitle}` : `Sending ${payload.toLocaleLowerCase()} to ${counterpartTitle}`
}

function ConversationLeg({
  leg,
  index,
  requesterId,
  sessionId,
  sourceTitle,
  targetTitle,
  current,
  conversationExpanded,
  bodyComplete,
  loading,
  fontScale,
  onRequestFull,
}: {
  leg: CrossChatConversationLeg
  index: number
  requesterId: string
  sessionId: string
  sourceTitle: string
  targetTitle: string
  current: boolean
  conversationExpanded: boolean
  bodyComplete: boolean
  loading: boolean
  fontScale: number
  onRequestFull: () => void
}) {
  const colors = usePalette()
  const identity = `${leg.exchange_id}:${leg.id}:${leg.body_sha256}`
  const [expanded, setExpanded] = useRecyclingState(false, [leg.exchange_id, leg.id, conversationExpanded])
  const [limit, setLimit] = useRecyclingState(CROSS_CHAT_BODY_CHUNK, [identity])
  const fromThisChat = leg.source_session_id === sessionId
  const requesterSide = leg.source_session_id === requesterId || (!requesterId && fromThisChat)
  const messageNumber = leg.ordinal > 0 ? leg.ordinal : index + 1
  const mayHaveMoreBody = crossChatLegMayHaveMoreBody(leg, bodyComplete)
  const longBody = crossChatLegBodyIsLong(leg)
  const bodyExpanded = conversationExpanded || expanded || !longBody
  const completeVisibleBody = bodyExpanded ? leg.body : crossChatCollapsedText(leg.body)
  const visibleBody = conversationExpanded ? completeVisibleBody : completeVisibleBody.slice(0, limit)
  const locallyHidden = Math.max(0, completeVisibleBody.length - visibleBody.length)
  const showBodyToggle = !conversationExpanded && (mayHaveMoreBody || longBody || locallyHidden > 0)
  const toggleLabel = mayHaveMoreBody && loading
    ? 'Loading…'
    : mayHaveMoreBody || !bodyExpanded || locallyHidden > 0
      ? 'Show more'
      : 'Show less'
  const toggleBody = () => {
    if (mayHaveMoreBody) {
      setExpanded(true)
      onRequestFull()
      return
    }
    if (!bodyExpanded) {
      setExpanded(true)
      return
    }
    if (locallyHidden > 0) {
      setLimit(value => Math.min(completeVisibleBody.length, value + CROSS_CHAT_BODY_CHUNK))
      return
    }
    setExpanded(false)
  }
  const failed = leg.status === 'failed'
  const speakerColor = failed ? colors.red : colors.text
  const accessibilityLabel = [
    `Message ${messageNumber} from ${sourceTitle} to ${targetTitle}.`,
    `${statusLabel(leg.status)}.`,
    fromThisChat ? 'From this chat.' : '',
    current ? 'Current conversation step.' : '',
  ].filter(Boolean).join(' ')

  return <View style={[
      styles.conversationLeg,
      requesterSide ? styles.conversationLegRequester : styles.conversationLegResponder,
    ]}>
    <View
      accessible
      accessibilityRole="text"
      accessibilityLabel={accessibilityLabel}
      accessibilityState={{ selected: current }}
      style={styles.conversationLegHeader}
    >
      <View style={styles.conversationSpeakerRow}>
        <Text style={[styles.conversationSpeaker, { color: speakerColor }]} numberOfLines={1}>{sourceTitle}</Text>
        {current ? <View accessibilityElementsHidden style={[styles.conversationCurrentDot, { backgroundColor: colors.selected }]} /> : null}
      </View>
      <Text style={[styles.conversationLegTime, { color: colors.muted }]}>{formatCrossChatTime(leg.updated_at || leg.created_at)}</Text>
    </View>
    {leg.body ? conversationExpanded || expanded
      ? <MarkdownContent value={`${visibleBody}${locallyHidden ? '…' : ''}`} compact color={colors.text} fontScale={fontScale} />
      : <Text selectable style={[styles.conversationBody, { color: colors.text }]}>{visibleBody}{locallyHidden ? '…' : ''}</Text>
      : null}
    {!leg.body && mayHaveMoreBody ? <Text style={[styles.conversationPlaceholder, { color: colors.muted }]}>Message body available on demand.</Text> : null}
    {showBodyToggle ? <Pressable
      testID={`cross-chat-message-toggle-${leg.id}`}
      accessibilityRole="button"
      accessibilityLabel={`${toggleLabel} for message ${messageNumber}`}
      accessibilityState={{ expanded: !mayHaveMoreBody && bodyExpanded && locallyHidden === 0, disabled: mayHaveMoreBody && loading }}
      disabled={mayHaveMoreBody && loading}
      onPress={toggleBody}
      style={({ pressed }) => [styles.conversationBodyToggle, { opacity: mayHaveMoreBody && loading ? 0.6 : pressed ? 0.72 : 1 }]}
    ><Text style={[styles.conversationBodyToggleText, { color: colors.muted }]}>{toggleLabel}</Text></Pressable> : null}
  </View>
}

function ConversationControl({
  testID,
  label,
  expanded,
  onPress,
}: {
  testID: string
  label: string
  expanded?: boolean
  onPress: () => void
}) {
  const colors = usePalette()
  return <Pressable
    testID={testID}
    accessibilityRole="button"
    accessibilityLabel={label}
    accessibilityState={typeof expanded === 'boolean' ? { expanded } : undefined}
    onPress={onPress}
    style={styles.conversationControl}
  >{({ pressed }) => <Text style={[styles.conversationControlText, { color: pressed ? colors.text : colors.muted }]}>{label}</Text>}</Pressable>
}

function ConversationFold({
  testID,
  label,
  expanded,
  onPress,
}: {
  testID: string
  label: string
  expanded: boolean
  onPress: () => void
}) {
  return <View style={styles.conversationFold}>
    <ConversationControl testID={testID} label={label} expanded={expanded} onPress={onPress} />
  </View>
}

function ConversationInlineStatus({ label }: { label: string }) {
  const colors = usePalette()
  return <View accessibilityRole="progressbar" style={styles.conversationInlineStatus}>
    <ActivityIndicator size="small" color={colors.muted} />
    <Text style={[styles.conversationStatusNote, { color: colors.muted }]}>{label}</Text>
  </View>
}

function ConversationInlineError({ prefix, message }: { prefix: string; message: string }) {
  const colors = usePalette()
  const detail = boundedInlineText(message)
  return <View accessibilityRole="alert" style={styles.conversationInlineError}>
    <AlertTriangle size={12} color={colors.red} />
    <Text selectable style={[styles.conversationInlineErrorText, { color: colors.red }]}>{prefix}: {detail}</Text>
  </View>
}

function ConversationDetailLine({
  label,
  value,
}: {
  label: string
  value: string
}) {
  const colors = usePalette()
  return <Text selectable style={[styles.conversationDetailLine, { color: colors.muted }]}>
    <Text style={{ fontWeight: '700' }}>{label}:</Text> {value}
  </Text>
}

function ConversationAction({
  testID,
  label,
  accessibilityHint,
  destructive = false,
  disabled = false,
  onPress,
}: {
  testID: string
  label: string
  accessibilityHint?: string
  destructive?: boolean
  disabled?: boolean
  onPress: () => void
}) {
  const colors = usePalette()
  return <Pressable
    testID={testID}
    accessibilityRole="button"
    accessibilityLabel={label}
    accessibilityHint={accessibilityHint}
    accessibilityState={{ disabled, busy: disabled }}
    disabled={disabled}
    onPress={onPress}
    style={({ pressed }) => [styles.conversationAction, { opacity: disabled ? 0.6 : pressed ? 0.72 : 1 }]}
  >{({ pressed }) => <Text style={[
    styles.conversationActionText,
    { color: destructive ? pressed ? colors.red : colors.muted : colors.blue },
  ]}>{label}</Text>}</Pressable>
}

function BoundedBody({ identity, text }: { identity: string; text: string }) {
  const colors = usePalette()
  const [limit, setLimit] = useRecyclingState(CROSS_CHAT_BODY_CHUNK, [identity])
  const visible = text.slice(0, limit)
  const hidden = Math.max(0, text.length - visible.length)
  return <View style={[styles.body, { borderColor: colors.border, backgroundColor: colors.surface }]}>
    <Text selectable style={[styles.bodyText, { color: colors.text }]}>{visible}{hidden ? '\n…' : ''}</Text>
    {hidden ? <Pressable
      accessibilityRole="button"
      accessibilityLabel={`Show ${Math.min(CROSS_CHAT_BODY_CHUNK, hidden)} more characters`}
      onPress={() => setLimit(current => Math.min(text.length, current + CROSS_CHAT_BODY_CHUNK))}
      style={styles.showMore}
    ><Text style={[styles.showMoreText, { color: colors.blue }]}>{hidden.toLocaleString()} characters hidden · Show more</Text></Pressable> : null}
  </View>
}

function InlineStatus({ label }: { label: string }) {
  const colors = usePalette()
  return <View accessibilityRole="progressbar" style={styles.inlineStatus}><ActivityIndicator size="small" color={colors.blue} /><Text style={[styles.note, { color: colors.muted }]}>{label}</Text></View>
}

function InlineError({ prefix, message }: { prefix?: string; message: string }) {
  const colors = usePalette()
  const detail = boundedInlineText(message)
  return <View accessibilityRole="alert" style={styles.inlineError}><AlertTriangle size={13} color={colors.red} /><Text selectable style={[styles.errorText, { color: colors.red }]}>{prefix ? `${prefix}: ${detail}` : detail}</Text></View>
}

function CardAction({ testID, label, onPress, destructive = false, disabled = false }: { testID: string; label: string; onPress: () => void; destructive?: boolean; disabled?: boolean }) {
  const colors = usePalette()
  const color = destructive ? colors.red : colors.blue
  return <Pressable
    testID={testID}
    accessibilityRole="button"
    accessibilityLabel={label}
    accessibilityState={{ disabled }}
    disabled={disabled}
    onPress={onPress}
    style={({ pressed }) => [styles.action, { borderColor: color, backgroundColor: `${color}${pressed ? '20' : '0D'}`, opacity: disabled ? 0.55 : 1 }]}
  ><Text style={[styles.actionText, { color }]} numberOfLines={1}>{label}</Text></Pressable>
}

const styles = StyleSheet.create({
  asyncMessage: { minWidth: 0, marginHorizontal: 14, marginVertical: 8 },
  asyncMessageSurface: { minWidth: 0, maxWidth: 760, paddingVertical: 10, paddingHorizontal: 13, borderWidth: 1, borderRadius: 10 },
  asyncMessageHeader: { minWidth: 0, flexDirection: 'row', alignItems: 'center', gap: 7, marginBottom: 7 },
  asyncMessageTitleLink: { flex: 1, minWidth: 0 },
  asyncMessageTitle: { flex: 1, minWidth: 0, fontSize: 11, lineHeight: 16, fontWeight: '700' },
  referenceList: { gap: 6, marginTop: 8 },
  referenceChip: { minHeight: 44, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 10, paddingVertical: 7, flexDirection: 'row', alignItems: 'center', gap: 7 },
  referenceText: { flex: 1, minWidth: 0, fontSize: 11.5, lineHeight: 16 },
  referenceStrong: { fontWeight: '800' },
  card: { marginHorizontal: 14, borderRadius: 8, borderWidth: StyleSheet.hairlineWidth, overflow: 'hidden' },
  cardHeader: { minHeight: 54, paddingHorizontal: 11, paddingVertical: 7, flexDirection: 'row', alignItems: 'center', gap: 8 },
  heading: { flex: 1, minWidth: 0, gap: 3 },
  title: { fontSize: 12, lineHeight: 16, fontWeight: '800' },
  meta: { fontSize: 10, lineHeight: 14 },
  detail: { borderTopWidth: StyleSheet.hairlineWidth, paddingHorizontal: 11, paddingVertical: 10, gap: 8 },
  detailText: { fontSize: 12, lineHeight: 17 },
  body: { borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, overflow: 'hidden' },
  bodyText: { paddingHorizontal: 10, paddingTop: 9, paddingBottom: 8, fontSize: 11.5, lineHeight: 17, fontFamily: fonts.mono },
  showMore: { minHeight: 44, paddingHorizontal: 10, justifyContent: 'center' },
  showMoreText: { fontSize: 11, fontWeight: '800' },
  note: { flex: 1, fontSize: 10.5, lineHeight: 15 },
  inlineStatus: { minHeight: 32, flexDirection: 'row', alignItems: 'center', gap: 7 },
  inlineError: { minHeight: 32, flexDirection: 'row', alignItems: 'center', gap: 7 },
  errorText: { flex: 1, fontSize: 10.5, lineHeight: 15 },
  actions: { flexDirection: 'row', flexWrap: 'wrap', gap: 7 },
  action: { minHeight: 44, maxWidth: '100%', borderRadius: 7, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 11, alignItems: 'center', justifyContent: 'center' },
  actionText: { fontSize: 11, fontWeight: '800' },
  conversationShadow: {
    marginHorizontal: 14,
    marginVertical: 8,
    borderRadius: 7,
    shadowColor: '#000',
    shadowOpacity: 0.1,
    shadowOffset: { width: 0, height: 8 },
    shadowRadius: 12,
    elevation: 5,
  },
  conversationCard: { position: 'relative', overflow: 'hidden', borderRadius: 7, borderWidth: 1 },
  conversationAccent: { position: 'absolute', top: 0, bottom: 0, left: 0, width: 3 },
  conversationLayout: { minWidth: 0, flexDirection: 'row', gap: 6, paddingHorizontal: 12, paddingVertical: 10 },
  conversationIcon: { width: 18, flexShrink: 0, alignItems: 'center', paddingTop: 1 },
  conversationContent: { minWidth: 0, flex: 1 },
  conversationHeader: { minWidth: 0, flexDirection: 'row', alignItems: 'center', gap: 6, marginBottom: 2 },
  conversationEyebrow: { flex: 1, minWidth: 0, fontSize: 9, lineHeight: 13, fontWeight: '700', letterSpacing: 0.6, textTransform: 'uppercase' },
  conversationTime: { flexShrink: 0, fontSize: 9, lineHeight: 13, fontVariant: ['tabular-nums'] },
  conversationHeading: { minWidth: 0, flexDirection: 'row', alignItems: 'center', gap: 9 },
  conversationTitle: { minWidth: 0, flex: 1, fontSize: 12, lineHeight: 16, fontWeight: '800' },
  conversationState: { maxWidth: '54%', flexShrink: 0, flexDirection: 'row', alignItems: 'center', gap: 4 },
  conversationStateText: { flexShrink: 1, fontSize: 9, lineHeight: 13, fontWeight: '700' },
  conversationParticipants: { minWidth: 0, flexDirection: 'row', alignItems: 'center', gap: 5, marginTop: 1, marginBottom: 8 },
  conversationParticipant: { minWidth: 0, flexShrink: 1, fontSize: 9, lineHeight: 13 },
  conversationBridge: { flexShrink: 0, fontSize: 11, lineHeight: 14 },
  conversationControls: { minHeight: 44, flexDirection: 'row', flexWrap: 'wrap', alignItems: 'center', justifyContent: 'flex-end', columnGap: 8 },
  conversationControl: { minWidth: 44, minHeight: 44, maxWidth: '100%', justifyContent: 'center', paddingHorizontal: 2 },
  conversationControlText: { fontSize: 9.5, lineHeight: 14, fontWeight: '700' },
  conversationTranscript: { minWidth: 0, gap: 12, marginTop: 3, marginBottom: 5, paddingVertical: 4 },
  conversationLeg: { width: '80%', minWidth: 0, paddingHorizontal: 2, paddingVertical: 3 },
  conversationLegRequester: { alignSelf: 'flex-start' },
  conversationLegResponder: { alignSelf: 'flex-end' },
  conversationLegHeader: { minWidth: 0, flexDirection: 'row', alignItems: 'center', gap: 6, marginBottom: 2 },
  conversationSpeakerRow: { minWidth: 0, flex: 1, flexDirection: 'row', alignItems: 'center', gap: 5 },
  conversationSpeaker: { minWidth: 0, flexShrink: 1, fontSize: 9.5, lineHeight: 14, fontWeight: '800' },
  conversationCurrentDot: { width: 5, height: 5, flexShrink: 0, borderRadius: 999 },
  conversationLegTime: { flexShrink: 0, fontSize: 9, lineHeight: 13, fontVariant: ['tabular-nums'] },
  conversationBody: { minWidth: 0, fontSize: 12, lineHeight: 19 },
  conversationPlaceholder: { marginTop: 6, fontSize: 9, lineHeight: 13 },
  conversationBodyToggle: { minWidth: 44, minHeight: 44, alignSelf: 'flex-start', justifyContent: 'center' },
  conversationBodyToggleText: { fontSize: 9.5, lineHeight: 14, fontWeight: '700' },
  conversationFold: { width: '100%', minHeight: 44, alignItems: 'center', justifyContent: 'center' },
  conversationPreview: { width: '80%', alignSelf: 'flex-start', paddingHorizontal: 2, paddingVertical: 3, fontSize: 12, lineHeight: 19 },
  conversationEmpty: { alignSelf: 'center', paddingVertical: 5, fontSize: 10, lineHeight: 15 },
  conversationFailure: { marginTop: 6, marginBottom: 2, fontSize: 10, lineHeight: 15 },
  conversationInlineStatus: { minHeight: 44, flexDirection: 'row', alignItems: 'center', gap: 6 },
  conversationStatusNote: { fontSize: 9, lineHeight: 13 },
  conversationInlineError: { minHeight: 32, flexDirection: 'row', alignItems: 'center', gap: 6 },
  conversationInlineErrorText: { minWidth: 0, flex: 1, fontSize: 9.5, lineHeight: 14 },
  conversationDetails: { marginTop: 3 },
  conversationDetailsToggle: { minWidth: 44, minHeight: 44, alignSelf: 'flex-start', justifyContent: 'center' },
  conversationDetailsToggleText: { fontSize: 9.5, lineHeight: 14, fontWeight: '700' },
  conversationDetailLines: { marginTop: -4, paddingBottom: 3 },
  conversationDetailLine: { marginVertical: 2, fontSize: 9, lineHeight: 14 },
  conversationNotice: { fontSize: 9.5, lineHeight: 14 },
  conversationActions: { minHeight: 44, flexDirection: 'row', flexWrap: 'wrap', alignItems: 'center', columnGap: 12, marginTop: 3 },
  conversationAction: { minWidth: 44, minHeight: 44, maxWidth: '100%', justifyContent: 'center' },
  conversationActionText: { fontSize: 10, lineHeight: 15, fontWeight: '700' },
})
