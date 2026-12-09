import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { KeyboardAvoidingView, Modal, Platform, Pressable, ScrollView, StyleSheet, View } from 'react-native'
import { useSafeAreaInsets } from 'react-native-safe-area-context'
import {
  AlertTriangle,
  ChevronLeft,
  PanelLeftClose,
  PanelLeftOpen,
  Plus,
  Send,
  Server,
  Square,
  Trash2,
  UserPlus,
  Users,
  X,
} from 'lucide-react-native'
import { Alert } from '../lib/alert'
import { formatChatDateTime } from '../lib/format'
import { providerSessionId, rankMentionRows } from '../lib/session-order'
import { readyChatBackends } from '../lib/runtime-catalog'
import { newIdempotencyKey } from '../lib/team-network'
import { client, useAppStore } from '../store/useAppStore'
import { radius, usePalette } from '../theme'
import type {
  Backend,
  CrossServerChats,
  GroupChat,
  GroupChatEvent,
  GroupChatMember,
  GroupChatMemberRef,
  NewAgentSettings,
} from '../types'
import { Text, TextInput } from './AppText'
import { BackendMark } from './BackendMark'
import { MarkdownContent } from './MarkdownContent'
import { ModalSafeArea } from './ModalSafeArea'
import { NewAgentSheet, type NewAgentHosts } from './NewAgentSheet'
import { useTextPrompt } from './TextPromptDialog'
import { ActivityIndicator } from './material/ActivityIndicator'
import { IconButton, SheetCloseButton } from './ui'

export function groupVisibleForServer(group: GroupChat, activeServerIdentity: string | null): boolean {
  if (!activeServerIdentity || !group.home_server_identity) return true
  if (group.home_server_identity === activeServerIdentity) return true
  if (group.entry_server_identity === activeServerIdentity) return true
  return group.members.some(member => member.server_identity === activeServerIdentity)
}

interface MentionOption {
  serverIdentity: string
  serverName: string
  sessionId: string
  providerSessionId?: string | null
  title: string
  folder: string
  backend: Backend
  supported: boolean
  alreadyMember: boolean
}

interface SelectedMention {
  server_identity: string
  server_name: string
  session_id: string
  title: string
  backend: Backend
}

const EMPTY_EVENTS: GroupChatEvent[] = []
const RELAY_OPTIONS = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10] as const

function memberKey(serverIdentity: string, sessionId: string): string {
  return `${serverIdentity}\0${sessionId}`
}

function asBackend(value: string | null | undefined): Backend {
  if (value === 'claude' || value === 'codex' || value === 'gemini' || value === 'cursor') return value
  return 'codex'
}

function findAtTrigger(value: string): { start: number; query: string } | null {
  const match = /(?:^|\s)@([^\s@]*)$/.exec(value)
  if (!match) return null
  const query = match[1] ?? ''
  return { start: value.length - query.length - 1, query }
}

export function GroupChatScreen({
  group,
  compact,
  sidebarCollapsed,
  onToggleSidebar,
  onBack,
}: {
  group: GroupChat
  compact: boolean
  sidebarCollapsed: boolean
  onToggleSidebar: () => void
  onBack: () => void
}) {
  const colors = usePalette()
  const insets = useSafeAreaInsets()
  const { promptText, textPromptDialog } = useTextPrompt()
  const profileGeneration = useAppStore(state => state.profileGeneration)
  const events = useAppStore(state => state.groupChatEvents[group.id] ?? EMPTY_EVENTS)
  const hasMore = useAppStore(state => Boolean(state.groupChatHasMore[group.id]))
  const loading = useAppStore(state => state.groupChatLoading)
  const sessions = useAppStore(state => state.sessions)
  const health = useAppStore(state => state.health)
  const runtime = useAppStore(state => state.runtime)
  const fontScale = useAppStore(state => state.fontScale)
  const activeServerIdentity = health?.server_identity?.trim() || null

  const [draft, setDraft] = useState('')
  const [mentions, setMentions] = useState<SelectedMention[]>([])
  const [sending, setSending] = useState(false)
  const [stopping, setStopping] = useState(false)
  const [loadingOlder, setLoadingOlder] = useState(false)
  const [atTrigger, setAtTrigger] = useState<{ start: number; query: string } | null>(null)
  const [servers, setServers] = useState<CrossServerChats[]>([])
  const [canCreateCrossServer, setCanCreateCrossServer] = useState(true)
  const [addSheetOpen, setAddSheetOpen] = useState(false)
  const [addSearch, setAddSearch] = useState('')
  const [relaySheetOpen, setRelaySheetOpen] = useState(false)
  const [newAgentHosts, setNewAgentHosts] = useState<NewAgentHosts | null>(null)
  const [newAgentForMention, setNewAgentForMention] = useState(false)

  const scrollRef = useRef<ScrollView | null>(null)

  const loadCrossServerDirectory = useCallback(async () => {
    if (client.isValidated) {
      try {
        const snapshot = await client.crossServerChats()
        setServers(snapshot.servers.filter(server => !server.hidden))
        setCanCreateCrossServer(snapshot.create_chats !== false)
        return
      } catch {
        // Fall back to local server sessions when cross-server directory is unavailable.
      }
    }
    if (activeServerIdentity) {
      setServers([
        {
          server_identity: activeServerIdentity,
          name: '',
          group_chats_supported: health?.capabilities?.group_chats_v1?.available !== false,
          default_cwd: health?.default_cwd ?? undefined,
          chats: sessions
            .filter(session => !session.archived && !session.scheduled_job_run)
            .map(session => ({
              id: session.id,
              title: session.title,
              folder: session.folder ?? null,
              cwd: session.cwd ?? null,
              backend: session.backend,
              provider_session_id: providerSessionId(session) ?? null,
              cross_chat_handoff_supported: true,
              updated_at: session.updated_at ? String(session.updated_at) : null,
            })),
        },
      ])
    }
  }, [activeServerIdentity, health?.capabilities?.group_chats_v1?.available, health?.default_cwd, sessions])

  useEffect(() => {
    void loadCrossServerDirectory()
  }, [loadCrossServerDirectory, group.id])

  useEffect(() => {
    requestAnimationFrame(() => scrollRef.current?.scrollToEnd({ animated: false }))
  }, [events.length, group.id])

  const memberSet = useMemo(() => {
    const set = new Set<string>()
    for (const member of group.members) set.add(memberKey(member.server_identity, member.session_id))
    return set
  }, [group.members])

  const localProviderIds = useMemo(() => {
    const map = new Map<string, string>()
    for (const session of sessions) {
      const pid = providerSessionId(session)?.trim()
      if (pid) map.set(session.id, pid)
    }
    return map
  }, [sessions])

  const allOptions = useMemo<MentionOption[]>(() => {
    const list: MentionOption[] = []
    for (const server of servers) {
      const supported = server.group_chats_supported !== false
      const serverLabel = server.name?.trim() || (server.server_identity === activeServerIdentity ? '' : server.server_identity.slice(0, 8))
      const isLocalServer = server.server_identity === activeServerIdentity
      for (const chat of server.chats) {
        list.push({
          serverIdentity: server.server_identity,
          serverName: serverLabel,
          sessionId: chat.id,
          providerSessionId: chat.provider_session_id ?? (isLocalServer ? localProviderIds.get(chat.id) : null),
          title: chat.title || chat.id,
          folder: chat.folder?.trim() || 'General',
          backend: chat.backend,
          supported,
          alreadyMember: memberSet.has(memberKey(server.server_identity, chat.id)),
        })
      }
    }
    return list
  }, [servers, activeServerIdentity, localProviderIds, memberSet])

  const filteredAtOptions = useMemo(() => {
    if (!atTrigger) return []
    const q = atTrigger.query.trim()
    if (!q) return allOptions.slice(0, 20)
    return rankMentionRows(
      allOptions,
      q,
      option => [option.title, option.folder, option.serverName],
      option => [option.sessionId, option.providerSessionId],
      () => false,
    ).slice(0, 20)
  }, [allOptions, atTrigger])

  const openNewAgentSheet = useCallback((forMention: boolean) => {
    const supported = servers.filter(server => server.group_chats_supported !== false)
    const local = supported.find(server => server.server_identity === activeServerIdentity)
    const others = supported.filter(server => server.server_identity !== activeServerIdentity)
    setNewAgentForMention(forMention)
    setNewAgentHosts({ servers: others, localTag: local?.name?.trim() || '' })
  }, [activeServerIdentity, servers])

  const handleRename = () => {
    void promptText({
      title: 'Rename Group Chat',
      initialValue: group.title,
      confirmLabel: 'Rename',
      placeholder: 'Group chat title',
    }).then(value => {
      const next = value?.trim()
      if (next && next !== group.title) void useAppStore.getState().updateGroupChat(group.id, { title: next }, profileGeneration)
    })
  }

  const handleDelete = () => {
    Alert.alert(
      'Delete Group Chat',
      `Delete "${group.title}"? Its transcript will be removed. Member agents' own chats are not affected.`,
      [
        { text: 'Cancel', style: 'cancel' },
        {
          text: 'Delete',
          style: 'destructive',
          onPress: () => {
            void useAppStore.getState().deleteGroupChat(group.id, profileGeneration).then(ok => {
              if (ok && compact) onBack()
            })
          },
        },
      ],
    )
  }

  const selectMentionOption = (option: MentionOption) => {
    if (!option.supported) return
    const key = memberKey(option.serverIdentity, option.sessionId)
    setMentions(current =>
      current.some(item => memberKey(item.server_identity, item.session_id) === key)
        ? current
        : [
            ...current,
            {
              server_identity: option.serverIdentity,
              server_name: option.serverName,
              session_id: option.sessionId,
              title: option.title,
              backend: option.backend,
            },
          ],
    )
    if (atTrigger) setDraft(draft.slice(0, atTrigger.start).trimEnd())
    setAtTrigger(null)
  }

  const handleSend = async () => {
    const text = draft.trim()
    if (!text || sending) return
    if (group.members.length === 0 && mentions.length === 0) {
      useAppStore.setState({ error: 'Mention @ an agent or add an agent to start.' })
      return
    }
    setSending(true)
    const mentionedRefs: GroupChatMemberRef[] = mentions.map(item => ({
      server_identity: item.server_identity,
      session_id: item.session_id,
    }))
    const toAutoAdd = mentionedRefs.filter(ref => !memberSet.has(memberKey(ref.server_identity ?? '', ref.session_id)))
    const prefix = mentions
      .map(item => (item.server_name ? `@${item.title}(${item.server_name})` : `@${item.title}`))
      .join(' ')
    const composedText = prefix ? `${prefix} ${text}` : text
    const prevDraft = draft
    const prevMentions = mentions
    setDraft('')
    setMentions([])
    setAtTrigger(null)
    const ok = await useAppStore.getState().sendGroupChatMessage(
      group.id,
      { text: composedText, ...(toAutoAdd.length ? { add_members: toAutoAdd } : {}) },
      profileGeneration,
    )
    setSending(false)
    if (!ok) {
      setDraft(prevDraft)
      setMentions(prevMentions)
    }
  }

  const handleStop = async () => {
    if (stopping) return
    setStopping(true)
    try {
      await useAppStore.getState().stopGroupChat(group.id, profileGeneration)
    } finally {
      setStopping(false)
    }
  }

  const handleCreateAgentConfirm = async (settings: NewAgentSettings, serverName: string) => {
    setNewAgentHosts(null)
    const targetServerIdentity = settings.server_identity ?? activeServerIdentity
    if (!targetServerIdentity) return
    const targetServer = servers.find(server => server.server_identity === targetServerIdentity)
    try {
      const targetBackend = settings.backend ?? 'codex'
      const created = await client.createCrossServerChat({
        server_identity: targetServerIdentity,
        title: `${targetBackend} agent`,
        folder: settings.folder || group.folder || 'General',
        cwd: settings.cwd || targetServer?.default_cwd || health?.default_cwd || '',
        backend: targetBackend,
        model: settings.model ?? null,
        effort: settings.effort ?? null,
        client_request_id: newIdempotencyKey(),
      })
      const added = await useAppStore.getState().addGroupChatMembers(
        group.id,
        [{ server_identity: targetServerIdentity, session_id: created.id }],
        profileGeneration,
      )
      if (added && newAgentForMention) {
        const key = memberKey(targetServerIdentity, created.id)
        setMentions(current =>
          current.some(item => memberKey(item.server_identity, item.session_id) === key)
            ? current
            : [
                ...current,
                {
                  server_identity: targetServerIdentity,
                  server_name: serverName,
                  session_id: created.id,
                  title: created.title || created.id,
                  backend: created.backend,
                },
              ],
        )
      }
      setNewAgentForMention(false)
      void loadCrossServerDirectory()
    } catch (error) {
      useAppStore.setState({ error: error instanceof Error ? error.message : String(error) })
    }
  }

  const runningMembers = useMemo(
    () => group.members.filter(member => Boolean(group.active_members?.[member.membership_id])),
    [group.active_members, group.members],
  )
  const hostedRemotely = Boolean(
    group.home_server_identity && activeServerIdentity && group.home_server_identity !== activeServerIdentity,
  )
  const backends = readyChatBackends(health, runtime)
  const availableBackends: Backend[] = backends.length ? backends : ['codex', 'claude', 'cursor', 'gemini']

  return (
    <KeyboardAvoidingView
      style={[styles.root, { backgroundColor: colors.background, paddingTop: insets.top }]}
      behavior={Platform.OS === 'ios' ? 'padding' : undefined}
    >
      <View style={[styles.header, { borderColor: colors.border, backgroundColor: colors.surface }]}>
        {compact ? (
          <IconButton icon={ChevronLeft} size={18} label="Back to chat list" testID="group-chat-back" onPress={onBack} />
        ) : (
          <IconButton
            icon={sidebarCollapsed ? PanelLeftOpen : PanelLeftClose}
            onPress={onToggleSidebar}
            label={sidebarCollapsed ? 'Show chat list' : 'Hide chat list'}
            testID="group-chat-sidebar-toggle"
          />
        )}
        <Users size={16} color={colors.blue} />
        <Pressable accessibilityRole="button" accessibilityLabel={`Rename ${group.title}`} onPress={handleRename} style={styles.titleBlock}>
          <Text style={[styles.title, { color: colors.text }]} numberOfLines={1}>{group.title}</Text>
          <Text style={[styles.subline, { color: colors.muted }]} numberOfLines={1}>
            {hostedRemotely ? `Hosted on ${group.home_server_name || 'Hub'} · ` : ''}
            {group.members.length === 1 ? '1 agent' : `${group.members.length} agents`}
          </Text>
        </Pressable>
        <Pressable
          accessibilityRole="button"
          accessibilityLabel={`Auto-relay ${group.max_relay_rounds} rounds`}
          onPress={() => setRelaySheetOpen(true)}
          style={[styles.chipButton, { borderColor: colors.border, backgroundColor: colors.raised }]}
        >
          <Text style={[styles.chipButtonText, { color: colors.text }]}>
            {group.max_relay_rounds === 0 ? 'Relay off' : `Relay ${group.max_relay_rounds}`}
          </Text>
        </Pressable>
        <IconButton
          icon={UserPlus}
          size={16}
          label="Add agent"
          onPress={() => {
            void loadCrossServerDirectory()
            setAddSearch('')
            setAddSheetOpen(true)
          }}
        />
        {group.running ? (
          <IconButton icon={Square} size={15} label="Stop group chat" disabled={stopping} onPress={() => void handleStop()} />
        ) : null}
        <IconButton icon={Trash2} size={15} label="Delete group chat" onPress={handleDelete} />
      </View>

      <ScrollView
        horizontal
        showsHorizontalScrollIndicator={false}
        style={[styles.membersStrip, { borderColor: colors.border, backgroundColor: colors.surface }]}
        contentContainerStyle={styles.membersContent}
      >
        {group.members.length === 0 ? (
          <Text style={[styles.emptyMembersText, { color: colors.muted }]}>Type @ or tap + to add agents</Text>
        ) : (
          group.members.map(member => {
            const running = Boolean(group.active_members?.[member.membership_id])
            const isLocal = member.server_identity === activeServerIdentity
            return (
              <View
                key={member.membership_id}
                style={[
                  styles.memberPill,
                  {
                    borderColor: running ? colors.blue : colors.border,
                    backgroundColor: colors.raised,
                  },
                ]}
              >
                {running ? (
                  <ActivityIndicator size="small" color={colors.blue} />
                ) : (
                  <BackendMark backend={asBackend(member.backend)} size={14} />
                )}
                <Text style={[styles.memberPillName, { color: colors.text }]} numberOfLines={1}>{member.title}</Text>
                {!isLocal && member.server_name ? (
                  <Text style={[styles.serverTag, { color: colors.muted, backgroundColor: colors.surface }]}>{member.server_name}</Text>
                ) : null}
                <Pressable
                  accessibilityRole="button"
                  accessibilityLabel={`Remove ${member.title}`}
                  onPress={() => void useAppStore.getState().removeGroupChatMember(
                    group.id,
                    { server_identity: member.server_identity, session_id: member.session_id },
                    profileGeneration,
                  )}
                  hitSlop={6}
                >
                  <X size={12} color={colors.muted} />
                </Pressable>
              </View>
            )
          })
        )}
      </ScrollView>

      {group.pending_cancellations.length > 0 ? (
        <View style={[styles.warningBanner, { backgroundColor: colors.surface, borderColor: colors.orange }]}>
          <AlertTriangle size={14} color={colors.orange} />
          <Text style={[styles.warningText, { color: colors.text }]}>
            {group.pending_cancellations.length} cancellation(s) waiting for an offline server to reconnect.
          </Text>
        </View>
      ) : null}

      <ScrollView
        ref={scrollRef}
        style={styles.timeline}
        contentContainerStyle={styles.timelineContent}
        keyboardShouldPersistTaps="handled"
      >
        {hasMore ? (
          <Pressable
            accessibilityRole="button"
            disabled={loadingOlder}
            onPress={async () => {
              setLoadingOlder(true)
              try { await useAppStore.getState().loadOlderGroupChatEvents(group.id) } finally { setLoadingOlder(false) }
            }}
            style={[styles.loadOlderBtn, { borderColor: colors.border, backgroundColor: colors.surface }]}
          >
            <Text style={[styles.loadOlderText, { color: colors.blue }]}>
              {loadingOlder ? 'Loading…' : 'Load older messages'}
            </Text>
          </Pressable>
        ) : null}

        {loading && events.length === 0 ? (
          <View style={styles.emptyState}>
            <ActivityIndicator size="small" color={colors.blue} />
            <Text style={[styles.emptyBody, { color: colors.muted }]}>Loading group chat…</Text>
          </View>
        ) : events.length === 0 ? (
          <View style={styles.emptyState}>
            <Users size={28} color={colors.muted} />
            <Text style={[styles.emptyTitle, { color: colors.text }]}>Cross-Server Group Chat</Text>
            <Text style={[styles.emptyBody, { color: colors.muted }]}>
              Type @ to invite existing agents or create new ones on any connected server. Each agent works in an isolated group context.
            </Text>
          </View>
        ) : (
          events.map(event => (
            <MobileGroupEventRow
              key={event.id}
              event={event}
              activeServerIdentity={activeServerIdentity}
              fontScale={fontScale}
            />
          ))
        )}

        {runningMembers.length > 0 ? (
          <View style={[styles.runningBar, { borderColor: colors.border, backgroundColor: colors.surface }]}>
            <ActivityIndicator size="small" color={colors.blue} />
            <Text style={[styles.runningText, { color: colors.muted }]}>
              Working: {runningMembers.map(m => m.title).join(', ')}
            </Text>
          </View>
        ) : null}
      </ScrollView>

      {atTrigger ? (
        <View style={[styles.atPopover, { backgroundColor: colors.surface, borderColor: colors.border }]}>
          <ScrollView style={styles.atList} keyboardShouldPersistTaps="handled">
            {filteredAtOptions.length === 0 ? (
              <Text style={[styles.atEmpty, { color: colors.muted }]}>No matching agents found.</Text>
            ) : (
              filteredAtOptions.map(option => (
                <Pressable
                  key={`${option.serverIdentity}:${option.sessionId}`}
                  disabled={!option.supported}
                  onPress={() => selectMentionOption(option)}
                  style={[styles.atItem, !option.supported && styles.disabledRow]}
                >
                  <BackendMark backend={option.backend} size={15} />
                  <Text style={[styles.atTitle, { color: colors.text }]} numberOfLines={1}>{option.title}</Text>
                  {option.serverName ? (
                    <Text style={[styles.serverTag, { color: colors.muted, backgroundColor: colors.raised }]}>{option.serverName}</Text>
                  ) : null}
                  {!option.supported ? (
                    <Text style={[styles.legacyTag, { color: colors.red }]}>Update server</Text>
                  ) : option.alreadyMember ? (
                    <Text style={[styles.joinedTag, { color: colors.green }]}>In group</Text>
                  ) : null}
                </Pressable>
              ))
            )}
          </ScrollView>
          {canCreateCrossServer ? (
            <Pressable
              onPress={() => {
                setAtTrigger(null)
                openNewAgentSheet(true)
              }}
              style={[styles.atCreateRow, { borderColor: colors.border, backgroundColor: colors.raised }]}
            >
              <Plus size={14} color={colors.blue} />
              <Text style={[styles.atCreateText, { color: colors.blue }]}>Create new agent…</Text>
            </Pressable>
          ) : null}
        </View>
      ) : null}

      <View style={[styles.composer, { borderColor: colors.border, backgroundColor: colors.surface, paddingBottom: Math.max(10, insets.bottom) }]}>
        {mentions.length > 0 ? (
          <ScrollView horizontal showsHorizontalScrollIndicator={false} contentContainerStyle={styles.mentionChipsRow}>
            {mentions.map(item => (
              <View key={`${item.server_identity}:${item.session_id}`} style={[styles.mentionChip, { borderColor: colors.blue, backgroundColor: colors.raised }]}>
                <BackendMark backend={item.backend} size={12} />
                <Text style={[styles.mentionChipText, { color: colors.text }]}>
                  @{item.title}{item.server_name ? ` (${item.server_name})` : ''}
                </Text>
                <Pressable
                  onPress={() => setMentions(current => current.filter(c => memberKey(c.server_identity, c.session_id) !== memberKey(item.server_identity, item.session_id)))}
                  hitSlop={6}
                >
                  <X size={11} color={colors.muted} />
                </Pressable>
              </View>
            ))}
          </ScrollView>
        ) : null}
        <View style={styles.composerRow}>
          <TextInput
            value={draft}
            onChangeText={next => {
              setDraft(next)
              const trigger = findAtTrigger(next)
              if (trigger && !atTrigger) void loadCrossServerDirectory()
              setAtTrigger(trigger)
            }}
            placeholder="Message group… Type @ to invite agents"
            placeholderTextColor={colors.muted}
            multiline
            style={[styles.input, { color: colors.text, backgroundColor: colors.raised, borderColor: colors.border }]}
          />
          <Pressable
            accessibilityRole="button"
            accessibilityLabel="Send group message"
            disabled={sending || !draft.trim()}
            onPress={() => void handleSend()}
            style={[
              styles.sendBtn,
              { backgroundColor: sending || !draft.trim() ? colors.raised : colors.blue },
            ]}
          >
            {sending ? <ActivityIndicator size="small" color="#ffffff" /> : <Send size={16} color={draft.trim() ? '#ffffff' : colors.muted} />}
          </Pressable>
        </View>
      </View>

      <Modal visible={addSheetOpen} animationType="slide" onRequestClose={() => setAddSheetOpen(false)}>
        <ModalSafeArea edges={['top', 'bottom']} style={[styles.sheetRoot, { backgroundColor: colors.background }]}>
          <View style={[styles.sheetHeader, { borderColor: colors.border }]}>
            <Text style={[styles.sheetTitle, { color: colors.text }]}>Add agents</Text>
            <SheetCloseButton onPress={() => setAddSheetOpen(false)} />
          </View>
          <View style={styles.sheetControls}>
            <TextInput
              value={addSearch}
              onChangeText={setAddSearch}
              placeholder="Search agents across servers…"
              placeholderTextColor={colors.muted}
              style={[styles.searchInput, { color: colors.text, backgroundColor: colors.surface, borderColor: colors.border }]}
            />
            {canCreateCrossServer ? (
              <Pressable
                onPress={() => {
                  setAddSheetOpen(false)
                  openNewAgentSheet(false)
                }}
                style={[styles.createBtn, { borderColor: colors.border, backgroundColor: colors.surface }]}
              >
                <Plus size={14} color={colors.blue} />
                <Text style={[styles.createBtnText, { color: colors.blue }]}>Create new agent…</Text>
              </Pressable>
            ) : null}
          </View>
          <ScrollView contentContainerStyle={styles.directoryContent}>
            {servers.map(server => {
              const supported = server.group_chats_supported !== false
              const label = server.name?.trim() || (server.server_identity === activeServerIdentity ? 'This server' : server.server_identity.slice(0, 8))
              const q = addSearch.trim().toLowerCase()
              const isLocalServer = server.server_identity === activeServerIdentity
              const chats = server.chats.filter(chat => !q
                || chat.title.toLowerCase().includes(q)
                || (chat.folder ?? '').toLowerCase().includes(q)
                || label.toLowerCase().includes(q)
                || chat.id.toLowerCase().includes(q)
                || (chat.provider_session_id ?? (isLocalServer ? localProviderIds.get(chat.id) : '') ?? '').toLowerCase().includes(q))
              if (q && chats.length === 0) return null
              return (
                <View key={server.server_identity} style={styles.directoryGroup}>
                  <View style={styles.directoryServerHeader}>
                    <Server size={12} color={colors.muted} />
                    <Text style={[styles.directoryServerName, { color: colors.muted }]}>{label}</Text>
                    {!supported ? <Text style={[styles.legacyTag, { color: colors.red }]}>Requires AgentsServer update</Text> : null}
                  </View>
                  {chats.map(chat => {
                    const already = memberSet.has(memberKey(server.server_identity, chat.id))
                    return (
                      <Pressable
                        key={chat.id}
                        disabled={!supported || already}
                        onPress={async () => {
                          const ok = await useAppStore.getState().addGroupChatMembers(
                            group.id,
                            [{ server_identity: server.server_identity, session_id: chat.id }],
                            profileGeneration,
                          )
                          if (ok) setAddSheetOpen(false)
                        }}
                        style={[
                          styles.directoryRow,
                          { backgroundColor: colors.surface, borderColor: colors.border },
                          (!supported || already) && styles.disabledRow,
                        ]}
                      >
                        <BackendMark backend={chat.backend} size={16} />
                        <View style={styles.directoryRowCopy}>
                          <Text style={[styles.directoryRowTitle, { color: colors.text }]} numberOfLines={1}>{chat.title}</Text>
                          <Text style={[styles.directoryRowMeta, { color: colors.muted }]} numberOfLines={1}>{chat.folder || 'General'}</Text>
                        </View>
                        {already ? <Text style={[styles.joinedTag, { color: colors.green }]}>In group</Text> : null}
                      </Pressable>
                    )
                  })}
                </View>
              )
            })}
          </ScrollView>
        </ModalSafeArea>
      </Modal>

      <Modal visible={relaySheetOpen} transparent animationType="fade" onRequestClose={() => setRelaySheetOpen(false)}>
        <Pressable style={styles.modalBackdrop} onPress={() => setRelaySheetOpen(false)}>
          <View style={[styles.relayCard, { backgroundColor: colors.surface, borderColor: colors.border }]}>
            <Text style={[styles.sheetTitle, { color: colors.text }]}>Auto-relay rounds</Text>
            <Text style={[styles.emptyBody, { color: colors.muted }]}>
              Maximum peer-to-peer relay rounds after each message.
            </Text>
            <View style={styles.relayGrid}>
              {RELAY_OPTIONS.map(value => {
                const selected = group.max_relay_rounds === value
                return (
                  <Pressable
                    key={value}
                    onPress={() => {
                      setRelaySheetOpen(false)
                      void useAppStore.getState().updateGroupChat(group.id, { max_relay_rounds: value }, profileGeneration)
                    }}
                    style={[
                      styles.relayOption,
                      {
                        borderColor: selected ? colors.blue : colors.border,
                        backgroundColor: selected ? colors.selected : colors.raised,
                      },
                    ]}
                  >
                    <Text style={[styles.relayOptionText, { color: selected ? colors.blue : colors.text }]}>
                      {value === 0 ? 'Off (0)' : `${value}`}
                    </Text>
                  </Pressable>
                )
              })}
            </View>
          </View>
        </Pressable>
      </Modal>

      <NewAgentSheet
        hosts={newAgentHosts}
        backends={availableBackends}
        backend={availableBackends[0] ?? 'codex'}
        model={null}
        effort={null}
        folder={group.folder || 'General'}
        defaultCwd={health?.default_cwd ?? ''}
        runtime={runtime}
        onCancel={() => {
          setNewAgentHosts(null)
          setNewAgentForMention(false)
        }}
        onConfirm={(settings, serverName) => void handleCreateAgentConfirm(settings, serverName)}
        onDidDismiss={() => undefined}
      />

      {textPromptDialog}
    </KeyboardAvoidingView>
  )
}

function MobileGroupEventRow({
  event,
  activeServerIdentity,
  fontScale,
}: {
  event: GroupChatEvent
  activeServerIdentity: string | null
  fontScale: number
}) {
  const colors = usePalette()
  if (event.type === 'group_user_message') {
    return (
      <View style={styles.userRow}>
        <View style={[styles.userBubble, { backgroundColor: colors.selected, borderColor: colors.blue }]}>
          <Text style={[styles.userText, { color: colors.text }]}>{event.text}</Text>
          <Text style={[styles.timeText, { color: colors.muted }]}>{formatChatDateTime(event.ts)}</Text>
        </View>
      </View>
    )
  }

  if (event.type === 'group_agent_message') {
    const showServer = Boolean(event.sender_server_name && event.sender_server_identity !== activeServerIdentity)
    return (
      <View style={styles.agentRow}>
        <View style={styles.agentHeader}>
          {event.sender_backend ? <BackendMark backend={asBackend(event.sender_backend)} size={14} /> : null}
          <Text style={[styles.agentSender, { color: colors.text }]} numberOfLines={1}>
            {event.sender_title || event.sender_session_id || 'Agent'}
          </Text>
          {showServer ? (
            <Text style={[styles.serverTag, { color: colors.muted, backgroundColor: colors.raised }]}>{event.sender_server_name}</Text>
          ) : null}
          {event.relay_round > 0 ? (
            <Text style={[styles.roundBadge, { color: colors.blue, backgroundColor: colors.raised }]}>Round {event.relay_round}</Text>
          ) : null}
          <Text style={[styles.timeText, { color: colors.muted }]}>{formatChatDateTime(event.ts)}</Text>
        </View>
        <View style={[styles.agentBubble, { backgroundColor: colors.surface, borderColor: colors.border }]}>
          <MarkdownContent value={event.text} fontScale={fontScale} compact />
        </View>
      </View>
    )
  }

  const isError = event.type === 'group_delivery_error'
  return (
    <View style={styles.systemRow}>
      <View style={[styles.systemPill, { backgroundColor: colors.surface, borderColor: isError ? colors.red : colors.border }]}>
        {isError ? <AlertTriangle size={12} color={colors.red} /> : null}
        <Text style={[styles.systemText, { color: isError ? colors.red : colors.muted }]}>{event.text}</Text>
      </View>
    </View>
  )
}

const styles = StyleSheet.create({
  root: { flex: 1 },
  header: { flexDirection: 'row', alignItems: 'center', gap: 6, paddingHorizontal: 8, paddingVertical: 8, borderBottomWidth: StyleSheet.hairlineWidth },
  titleBlock: { flex: 1, minWidth: 0 },
  title: { fontSize: 15, fontWeight: '600' },
  subline: { fontSize: 11 },
  chipButton: { paddingHorizontal: 8, paddingVertical: 4, borderRadius: 999, borderWidth: StyleSheet.hairlineWidth },
  chipButtonText: { fontSize: 11, fontWeight: '600' },
  membersStrip: { maxHeight: 46, borderBottomWidth: StyleSheet.hairlineWidth },
  membersContent: { alignItems: 'center', paddingHorizontal: 12, paddingVertical: 6, gap: 6 },
  emptyMembersText: { fontSize: 12 },
  memberPill: { flexDirection: 'row', alignItems: 'center', gap: 5, paddingHorizontal: 9, paddingVertical: 4, borderRadius: 999, borderWidth: StyleSheet.hairlineWidth },
  memberPillName: { fontSize: 12, fontWeight: '500', maxWidth: 140 },
  serverTag: { fontSize: 10, fontWeight: '600', paddingHorizontal: 5, paddingVertical: 1, borderRadius: 4, overflow: 'hidden' },
  roundBadge: { fontSize: 10, fontWeight: '600', paddingHorizontal: 6, paddingVertical: 1, borderRadius: 999, overflow: 'hidden' },
  warningBanner: { flexDirection: 'row', alignItems: 'center', gap: 8, paddingHorizontal: 12, paddingVertical: 8, borderBottomWidth: StyleSheet.hairlineWidth },
  warningText: { fontSize: 12, flex: 1 },
  timeline: { flex: 1 },
  timelineContent: { padding: 14, gap: 12, flexGrow: 1 },
  loadOlderBtn: { alignSelf: 'center', paddingHorizontal: 12, paddingVertical: 6, borderRadius: 999, borderWidth: StyleSheet.hairlineWidth },
  loadOlderText: { fontSize: 12, fontWeight: '600' },
  emptyState: { flex: 1, alignItems: 'center', justifyContent: 'center', gap: 8, paddingHorizontal: 28, paddingVertical: 48 },
  emptyTitle: { fontSize: 16, fontWeight: '600', textAlign: 'center' },
  emptyBody: { fontSize: 13, textAlign: 'center', lineHeight: 19 },
  userRow: { alignItems: 'flex-end' },
  userBubble: { maxWidth: '88%', paddingHorizontal: 12, paddingVertical: 9, borderRadius: radius.dialog, borderWidth: StyleSheet.hairlineWidth, gap: 4 },
  userText: { fontSize: 14, lineHeight: 20 },
  agentRow: { gap: 4 },
  agentHeader: { flexDirection: 'row', alignItems: 'center', gap: 6, flexWrap: 'wrap' },
  agentSender: { fontSize: 12, fontWeight: '600' },
  agentBubble: { paddingHorizontal: 12, paddingVertical: 9, borderRadius: radius.dialog, borderWidth: StyleSheet.hairlineWidth },
  timeText: { fontSize: 10 },
  systemRow: { alignItems: 'center' },
  systemPill: { flexDirection: 'row', alignItems: 'center', gap: 5, paddingHorizontal: 10, paddingVertical: 4, borderRadius: 999, borderWidth: StyleSheet.hairlineWidth },
  systemText: { fontSize: 11 },
  runningBar: { flexDirection: 'row', alignItems: 'center', gap: 8, alignSelf: 'flex-start', paddingHorizontal: 10, paddingVertical: 6, borderRadius: 999, borderWidth: StyleSheet.hairlineWidth },
  runningText: { fontSize: 12 },
  atPopover: { maxHeight: 240, borderTopWidth: StyleSheet.hairlineWidth },
  atList: { maxHeight: 196 },
  atItem: { flexDirection: 'row', alignItems: 'center', gap: 8, paddingHorizontal: 14, paddingVertical: 9 },
  atTitle: { flex: 1, fontSize: 13 },
  atEmpty: { padding: 12, fontSize: 12, textAlign: 'center' },
  atCreateRow: { flexDirection: 'row', alignItems: 'center', gap: 6, paddingHorizontal: 14, paddingVertical: 10, borderTopWidth: StyleSheet.hairlineWidth },
  atCreateText: { fontSize: 13, fontWeight: '600' },
  disabledRow: { opacity: 0.5 },
  legacyTag: { fontSize: 10, fontWeight: '600' },
  joinedTag: { fontSize: 10, fontWeight: '600' },
  composer: { borderTopWidth: StyleSheet.hairlineWidth, paddingHorizontal: 12, paddingTop: 8, gap: 6 },
  mentionChipsRow: { gap: 6, paddingBottom: 2 },
  mentionChip: { flexDirection: 'row', alignItems: 'center', gap: 4, paddingHorizontal: 8, paddingVertical: 4, borderRadius: 999, borderWidth: StyleSheet.hairlineWidth },
  mentionChipText: { fontSize: 12 },
  composerRow: { flexDirection: 'row', alignItems: 'flex-end', gap: 8 },
  input: { flex: 1, minHeight: 40, maxHeight: 120, borderRadius: radius.popover, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 12, paddingVertical: 8, fontSize: 14 },
  sendBtn: { width: 40, height: 40, borderRadius: 20, alignItems: 'center', justifyContent: 'center' },
  sheetRoot: { flex: 1 },
  sheetHeader: { flexDirection: 'row', alignItems: 'center', justifyContent: 'space-between', paddingHorizontal: 16, paddingVertical: 12, borderBottomWidth: StyleSheet.hairlineWidth },
  sheetTitle: { fontSize: 17, fontWeight: '600' },
  sheetControls: { padding: 12, gap: 8 },
  searchInput: { height: 40, borderRadius: radius.popover, borderWidth: StyleSheet.hairlineWidth, paddingHorizontal: 12, fontSize: 14 },
  createBtn: { flexDirection: 'row', alignItems: 'center', justifyContent: 'center', gap: 6, paddingVertical: 9, borderRadius: radius.popover, borderWidth: StyleSheet.hairlineWidth },
  createBtnText: { fontSize: 13, fontWeight: '600' },
  directoryContent: { paddingHorizontal: 12, paddingBottom: 24, gap: 12 },
  directoryGroup: { gap: 6 },
  directoryServerHeader: { flexDirection: 'row', alignItems: 'center', gap: 6, paddingHorizontal: 4 },
  directoryServerName: { fontSize: 11, fontWeight: '700', textTransform: 'uppercase' },
  directoryRow: { flexDirection: 'row', alignItems: 'center', gap: 10, paddingHorizontal: 12, paddingVertical: 10, borderRadius: radius.popover, borderWidth: StyleSheet.hairlineWidth },
  directoryRowCopy: { flex: 1, minWidth: 0 },
  directoryRowTitle: { fontSize: 14, fontWeight: '500' },
  directoryRowMeta: { fontSize: 11 },
  modalBackdrop: { flex: 1, backgroundColor: 'rgba(0,0,0,0.45)', alignItems: 'center', justifyContent: 'center', padding: 24 },
  relayCard: { width: '100%', maxWidth: 340, borderRadius: radius.dialog, borderWidth: StyleSheet.hairlineWidth, padding: 16, gap: 10 },
  relayGrid: { flexDirection: 'row', flexWrap: 'wrap', gap: 8, marginTop: 4 },
  relayOption: { minWidth: 54, paddingHorizontal: 10, paddingVertical: 8, borderRadius: radius.control, borderWidth: StyleSheet.hairlineWidth, alignItems: 'center' },
  relayOptionText: { fontSize: 13, fontWeight: '600' },
})
