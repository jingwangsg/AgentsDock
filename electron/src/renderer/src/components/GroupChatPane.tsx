import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { isImeComposingKeyEvent } from '../lib/ime'
import {
  AlertTriangle,
  ExternalLink,
  LoaderCircle,
  PanelLeftOpen,
  Plus,
  Send,
  Server,
  Square,
  Trash2,
  UserPlus,
  Users,
  X
} from 'lucide-react'
import { t } from '@shared/i18n'
import { readyChatBackends } from '@shared/runtime-catalog'
import type {
  Backend,
  CrossServerChats,
  GroupChat,
  GroupChatEvent,
  GroupChatMember,
  GroupChatMemberRef
} from '@shared/types'
import { secureRandomUUID } from '../lib/browser-crypto'
import { backendLabel, shortRelativeTime } from '../lib/format'
import { useLocale } from '../lib/i18n'
import { providerSessionId, rankMentionRows } from '../lib/sessions'
import { captureWorkspaceScope } from '../lib/workspace-preferences'
import { collectWorkingDirectoryCandidates, filterWorkingDirectoryCandidates, workingDirectoryCandidateLabel } from '../lib/working-directory-path'
import { useAppStore } from '../store/app-store'
import { BackendMark } from './BackendMark'
import { MarkdownContent } from './MarkdownContent'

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

function memberKey(serverIdentity: string, sessionId: string): string {
  return `${serverIdentity}\0${sessionId}`
}

function asBackend(value: string | null | undefined): Backend {
  if (value === 'claude' || value === 'codex' || value === 'opencode' || value === 'gemini') return value
  return 'codex'
}

function findAtTrigger(value: string, cursor: number): { start: number; query: string } | null {
  const before = value.slice(0, cursor)
  const match = /(?:^|\s)@([^\s@]*)$/.exec(before)
  if (!match) return null
  const query = match[1] ?? ''
  const start = cursor - query.length - 1
  return { start, query }
}

const EMPTY_EVENTS: GroupChatEvent[] = []
const RELAY_OPTIONS = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10] as const

export function GroupChatPane({
  group,
  sidebarVisible,
  onSidebarToggle
}: {
  group: GroupChat
  sidebarVisible: boolean
  onSidebarToggle: () => void
}) {
  useLocale()
  const events = useAppStore(state => state.groupChatEvents[group.id] ?? EMPTY_EVENTS)
  const hasMore = useAppStore(state => Boolean(state.groupChatHasMore[group.id]))
  const loading = useAppStore(state => state.groupChatLoading)
  const sessions = useAppStore(state => state.sessions)
  const health = useAppStore(state => state.health)
  const runtimeCatalog = useAppStore(state => state.runtimeCatalog)
  const profiles = useAppStore(state => state.profiles)
  const activeProfileId = useAppStore(state => state.activeProfileId)
  const activeServerIdentity = useMemo(
    () => profiles.find(profile => profile.id === activeProfileId)?.serverIdentity?.trim() || health?.server_identity?.trim() || null,
    [profiles, activeProfileId, health?.server_identity]
  )

  const [editingTitle, setEditingTitle] = useState(false)
  const [titleDraft, setTitleDraft] = useState(group.title)
  const [draft, setDraft] = useState('')
  const [mentions, setMentions] = useState<SelectedMention[]>([])
  const [sending, setSending] = useState(false)
  const [stopping, setStopping] = useState(false)
  const [loadingOlder, setLoadingOlder] = useState(false)
  const [atTrigger, setAtTrigger] = useState<{ start: number; query: string } | null>(null)
  const [pickerIndex, setPickerIndex] = useState(0)
  const [servers, setServers] = useState<CrossServerChats[]>([])
  const [canCreateCrossServer, setCanCreateCrossServer] = useState(true)
  const [addModalOpen, setAddModalOpen] = useState(false)
  const [addSearch, setAddSearch] = useState('')
  const [createAgentOpen, setCreateAgentOpen] = useState(false)
  const [createAgentForMention, setCreateAgentForMention] = useState(false)

  const textareaRef = useRef<HTMLTextAreaElement | null>(null)
  const timelineRef = useRef<HTMLDivElement | null>(null)
  const stickToBottomRef = useRef(true)

  useEffect(() => {
    setTitleDraft(group.title)
  }, [group.id, group.title])

  useEffect(() => {
    const onRename = (event: Event) => {
      const detail = (event as CustomEvent<{ groupId?: string }>).detail
      if (detail?.groupId === group.id) {
        setTitleDraft(group.title)
        setEditingTitle(true)
      }
    }
    window.addEventListener('agentsdock:rename-group-chat', onRename)
    return () => window.removeEventListener('agentsdock:rename-group-chat', onRename)
  }, [group.id, group.title])

  const loadCrossServerDirectory = useCallback(async () => {
    const ws = captureWorkspaceScope(useAppStore.getState())
    if (ws && window.agentsDock?.crossServer?.chats) {
      try {
        const snapshot = await window.agentsDock.crossServer.chats(ws)
        setServers(snapshot.servers.filter(server => !server.hidden))
        setCanCreateCrossServer(snapshot.create_chats !== false)
        return
      } catch {
        // Fallback to local server sessions if cross-server directory is unavailable.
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
              updated_at: session.updated_at ? String(session.updated_at) : null
            }))
        }
      ])
    }
  }, [activeServerIdentity, health?.capabilities?.group_chats_v1?.available, health?.default_cwd, sessions])

  useEffect(() => {
    void loadCrossServerDirectory()
  }, [loadCrossServerDirectory, group.id])

  useEffect(() => {
    const el = timelineRef.current
    if (!el || !stickToBottomRef.current) return
    el.scrollTop = el.scrollHeight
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
          alreadyMember: memberSet.has(memberKey(server.server_identity, chat.id))
        })
      }
    }
    return list
  }, [servers, activeServerIdentity, localProviderIds, memberSet])

  const filteredAtOptions = useMemo(() => {
    if (!atTrigger) return []
    const q = atTrigger.query.trim()
    if (!q) return allOptions.slice(0, 24)
    return rankMentionRows(
      allOptions,
      q,
      option => [option.title, option.folder, option.serverName],
      option => [option.sessionId, option.providerSessionId],
      () => false
    ).slice(0, 24)
  }, [allOptions, atTrigger])

  const selectableAtOptions = useMemo(
    () => filteredAtOptions.filter(option => option.supported),
    [filteredAtOptions]
  )

  useEffect(() => {
    setPickerIndex(0)
  }, [atTrigger?.query])

  const commitTitle = useCallback(async () => {
    setEditingTitle(false)
    const trimmed = titleDraft.trim()
    if (!trimmed || trimmed === group.title) {
      setTitleDraft(group.title)
      return
    }
    await useAppStore.getState().updateGroupChat(group.id, { title: trimmed })
  }, [group.id, group.title, titleDraft])

  const selectMentionOption = useCallback((option: MentionOption) => {
    if (!option.supported) return
    const key = memberKey(option.serverIdentity, option.sessionId)
    setMentions(current => {
      if (current.some(item => memberKey(item.server_identity, item.session_id) === key)) return current
      return [
        ...current,
        {
          server_identity: option.serverIdentity,
          server_name: option.serverName,
          session_id: option.sessionId,
          title: option.title,
          backend: option.backend
        }
      ]
    })
    if (atTrigger && textareaRef.current) {
      const cursor = textareaRef.current.selectionStart ?? draft.length
      const nextDraft = `${draft.slice(0, atTrigger.start)}${draft.slice(cursor)}`.replace(/^\s+/, '')
      setDraft(nextDraft)
    }
    setAtTrigger(null)
    textareaRef.current?.focus()
  }, [atTrigger, draft])

  const handleSend = useCallback(async () => {
    const text = draft.trim()
    if (!text || sending) return
    if (group.members.length === 0 && mentions.length === 0) {
      useAppStore.getState().setError(t('groupChat.noMembersHint'))
      return
    }
    setSending(true)
    const mentionedRefs: GroupChatMemberRef[] = mentions.map(item => ({
      server_identity: item.server_identity,
      session_id: item.session_id
    }))
    const toAutoAdd = mentionedRefs.filter(ref => !memberSet.has(memberKey(ref.server_identity ?? '', ref.session_id)))
    const mentionPrefix = mentions
      .map(item => (item.server_name ? `@${item.title}(${item.server_name})` : `@${item.title}`))
      .join(' ')
    const composedText = mentionPrefix ? `${mentionPrefix} ${text}` : text
    const prevDraft = draft
    const prevMentions = mentions
    setDraft('')
    setMentions([])
    setAtTrigger(null)
    stickToBottomRef.current = true
    const ok = await useAppStore.getState().sendGroupChatMessage(group.id, {
      text: composedText,
      ...(toAutoAdd.length ? { add_members: toAutoAdd } : {})
    })
    setSending(false)
    if (!ok) {
      setDraft(prevDraft)
      setMentions(prevMentions)
    }
  }, [draft, group.id, group.members.length, memberSet, mentions, sending])

  const handleStop = useCallback(async () => {
    if (stopping) return
    setStopping(true)
    try {
      await useAppStore.getState().stopGroupChat(group.id)
    } finally {
      setStopping(false)
    }
  }, [group.id, stopping])

  const handleLoadOlder = useCallback(async () => {
    if (loadingOlder) return
    setLoadingOlder(true)
    try {
      await useAppStore.getState().loadOlderGroupChatEvents(group.id)
    } finally {
      setLoadingOlder(false)
    }
  }, [group.id, loadingOlder])

  const handleDelete = useCallback(async () => {
    if (!window.confirm(t('groupChat.deleteConfirm', { title: group.title }))) return
    await useAppStore.getState().deleteGroupChat(group.id)
  }, [group.id, group.title])

  const handleCreatedAgent = useCallback(async (created: { serverIdentity: string; serverName: string; sessionId: string; title: string; backend: Backend }) => {
    setCreateAgentOpen(false)
    const added = await useAppStore.getState().addGroupChatMembers(group.id, [
      { server_identity: created.serverIdentity, session_id: created.sessionId }
    ])
    if (added && createAgentForMention) {
      const key = memberKey(created.serverIdentity, created.sessionId)
      setMentions(current =>
        current.some(item => memberKey(item.server_identity, item.session_id) === key)
          ? current
          : [...current, {
            server_identity: created.serverIdentity,
            server_name: created.serverName,
            session_id: created.sessionId,
            title: created.title,
            backend: created.backend
          }]
      )
    }
    setCreateAgentForMention(false)
    void loadCrossServerDirectory()
  }, [createAgentForMention, group.id, loadCrossServerDirectory])

  const runningMembers = useMemo(
    () => group.members.filter(member => Boolean(group.active_members?.[member.membership_id])),
    [group.active_members, group.members]
  )
  const hostedRemotely = Boolean(
    group.home_server_identity && activeServerIdentity && group.home_server_identity !== activeServerIdentity
  )

  return (
    <div className="group-chat-pane" data-group-id={group.id}>
      <header className="group-chat-header">
        <div className="group-chat-header-left">
          {!sidebarVisible && (
            <button type="button" className="icon-button" aria-label={t('ui.sidebar.showChatList')} onClick={onSidebarToggle}>
              <PanelLeftOpen size={16} />
            </button>
          )}
          <Users size={16} className="group-chat-header-icon" aria-hidden="true" />
          {editingTitle ? (
            <input
              className="group-chat-title-input"
              value={titleDraft}
              autoFocus
              aria-label={t('groupChat.chatTitle')}
              onChange={event => setTitleDraft(event.target.value)}
              onBlur={() => void commitTitle()}
              onKeyDown={event => {
                if (isImeComposingKeyEvent(event)) return
                if (event.key === 'Enter') void commitTitle()
                else if (event.key === 'Escape') {
                  setTitleDraft(group.title)
                  setEditingTitle(false)
                }
              }}
            />
          ) : (
            <button
              type="button"
              className="group-chat-title-button"
              title={t('groupChat.renameMenu')}
              onClick={() => {
                setTitleDraft(group.title)
                setEditingTitle(true)
              }}
            >
              <strong>{group.title}</strong>
            </button>
          )}
          {hostedRemotely && (
            <span className="group-chat-host-badge">
              <Server size={11} aria-hidden="true" />
              {t('groupChat.hostedOn', { server: group.home_server_name || 'Hub' })}
            </span>
          )}
        </div>
        <div className="group-chat-header-actions">
          <label className="group-chat-relay-control" title={t('groupChat.relayHint')}>
            <span>{t('groupChat.relayLabel')}</span>
            <select
              aria-label={t('groupChat.relayLabel')}
              value={group.max_relay_rounds}
              onChange={event => void useAppStore.getState().updateGroupChat(group.id, { max_relay_rounds: Number(event.target.value) })}
            >
              {RELAY_OPTIONS.map(value => (
                <option key={value} value={value}>
                  {value === 0 ? t('groupChat.relayOff') : t('groupChat.relayRounds', { count: value })}
                </option>
              ))}
            </select>
          </label>
          <button
            type="button"
            className="quiet-button group-chat-add-btn"
            onClick={() => {
              void loadCrossServerDirectory()
              setAddSearch('')
              setAddModalOpen(true)
            }}
          >
            <UserPlus size={14} />
            <span>{t('groupChat.addMember')}</span>
          </button>
          {group.running && (
            <button type="button" className="danger-button group-chat-stop-btn" disabled={stopping} onClick={() => void handleStop()}>
              <Square size={12} />
              <span>{stopping ? t('groupChat.stopping') : t('groupChat.stop')}</span>
            </button>
          )}
          <button type="button" className="icon-button" aria-label={t('groupChat.deleteMenu')} title={t('groupChat.deleteMenu')} onClick={() => void handleDelete()}>
            <Trash2 size={15} />
          </button>
        </div>
      </header>

      <div className="group-chat-members-bar" role="region" aria-label={t('groupChat.membersCount.other', { count: group.members.length })}>
        {group.members.length === 0 ? (
          <span className="group-chat-members-empty">{t('groupChat.noMembersHint')}</span>
        ) : (
          group.members.map(member => (
            <MemberPill
              key={member.membership_id}
              member={member}
              running={Boolean(group.active_members?.[member.membership_id])}
              isLocal={member.server_identity === activeServerIdentity}
              onOpenLocal={() => void useAppStore.getState().selectSession(member.session_id)}
              onRemove={() => void useAppStore.getState().removeGroupChatMember(group.id, {
                server_identity: member.server_identity,
                session_id: member.session_id
              })}
            />
          ))
        )}
      </div>

      {group.pending_cancellations.length > 0 && (
        <div className="group-chat-warning-banner" role="status">
          <AlertTriangle size={14} />
          <span>{t('groupChat.pendingCancelBanner', { count: group.pending_cancellations.length })}</span>
        </div>
      )}

      <div
        ref={timelineRef}
        className="group-chat-timeline"
        onScroll={event => {
          const el = event.currentTarget
          stickToBottomRef.current = el.scrollHeight - el.scrollTop - el.clientHeight < 64
        }}
      >
        {hasMore && (
          <div className="group-chat-load-older">
            <button type="button" className="quiet-button" disabled={loadingOlder} onClick={() => void handleLoadOlder()}>
              {loadingOlder ? <LoaderCircle size={14} className="spin" /> : null}
              <span>{t('groupChat.loadOlder')}</span>
            </button>
          </div>
        )}
        {loading && events.length === 0 ? (
          <div className="group-chat-empty">
            <LoaderCircle size={18} className="spin" />
            <span>{t('groupChat.loading')}</span>
          </div>
        ) : events.length === 0 ? (
          <div className="group-chat-empty">
            <Users size={28} />
            <h3>{t('groupChat.emptyTitle')}</h3>
            <p>{t('groupChat.emptyBody')}</p>
          </div>
        ) : (
          events.map(event => <GroupEventRow key={event.id} event={event} activeServerIdentity={activeServerIdentity} />)
        )}
        {runningMembers.length > 0 && (
          <div className="group-chat-running-bar" role="status">
            <LoaderCircle size={13} className="spin" />
            <span>{t('groupChat.runningMembers', { names: runningMembers.map(member => member.title).join(', ') })}</span>
          </div>
        )}
      </div>

      <div className="group-chat-composer">
        {atTrigger && (
          <div className="group-chat-at-popover" role="listbox" aria-label={t('groupChat.searchAgents')}>
            <div className="group-chat-at-list">
              {filteredAtOptions.length === 0 ? (
                <div className="group-chat-at-empty">{t('groupChat.noMatchingAgents')}</div>
              ) : (
                filteredAtOptions.map(option => {
                  const selectableIdx = selectableAtOptions.findIndex(
                    item => item.serverIdentity === option.serverIdentity && item.sessionId === option.sessionId
                  )
                  const active = option.supported && selectableIdx === pickerIndex
                  return (
                    <button
                      key={`${option.serverIdentity}:${option.sessionId}`}
                      type="button"
                      role="option"
                      aria-selected={active}
                      disabled={!option.supported}
                      className={`group-chat-at-item ${active ? 'active' : ''} ${!option.supported ? 'disabled' : ''}`}
                      onMouseDown={event => {
                        event.preventDefault()
                        selectMentionOption(option)
                      }}
                    >
                      <BackendMark backend={option.backend} size={15} />
                      <span className="group-chat-at-title">{option.title}</span>
                      {option.serverName && <span className="group-chat-server-tag">{option.serverName}</span>}
                      {option.alreadyMember && <span className="group-chat-member-tag">{t('groupChat.alreadyMember')}</span>}
                      {!option.supported && <span className="group-chat-legacy-tag">{t('groupChat.serverRequiresUpdate')}</span>}
                    </button>
                  )
                })
              )}
            </div>
            {canCreateCrossServer && (
              <button
                type="button"
                className="group-chat-at-create"
                onMouseDown={event => {
                  event.preventDefault()
                  setAtTrigger(null)
                  setCreateAgentForMention(true)
                  setCreateAgentOpen(true)
                }}
              >
                <Plus size={14} />
                <span>{t('groupChat.createNewAgent')}</span>
              </button>
            )}
          </div>
        )}

        {mentions.length > 0 && (
          <div className="group-chat-mention-chips">
            {mentions.map(item => (
              <span key={`${item.server_identity}:${item.session_id}`} className="group-chat-mention-chip">
                <BackendMark backend={item.backend} size={13} />
                <span>@{item.title}</span>
                {item.server_name && <small>{item.server_name}</small>}
                <button
                  type="button"
                  aria-label={t('groupChat.close')}
                  onClick={() => setMentions(current => current.filter(
                    candidate => memberKey(candidate.server_identity, candidate.session_id) !== memberKey(item.server_identity, item.session_id)
                  ))}
                >
                  <X size={11} />
                </button>
              </span>
            ))}
          </div>
        )}

        <div className="group-chat-composer-row">
          <textarea
            ref={textareaRef}
            className="group-chat-textarea"
            rows={2}
            value={draft}
            placeholder={t('groupChat.placeholder')}
            onChange={event => {
              const nextValue = event.target.value
              setDraft(nextValue)
              const trigger = findAtTrigger(nextValue, event.target.selectionStart ?? nextValue.length)
              if (trigger && !atTrigger) void loadCrossServerDirectory()
              setAtTrigger(trigger)
            }}
            onKeyDown={event => {
              if (isImeComposingKeyEvent(event)) return
              if (atTrigger && selectableAtOptions.length > 0) {
                if (event.key === 'ArrowDown') {
                  event.preventDefault()
                  setPickerIndex(index => (index + 1) % selectableAtOptions.length)
                  return
                }
                if (event.key === 'ArrowUp') {
                  event.preventDefault()
                  setPickerIndex(index => (index - 1 + selectableAtOptions.length) % selectableAtOptions.length)
                  return
                }
                if (event.key === 'Enter' || event.key === 'Tab') {
                  event.preventDefault()
                  const picked = selectableAtOptions[pickerIndex]
                  if (picked) selectMentionOption(picked)
                  return
                }
              }
              if (atTrigger && event.key === 'Escape') {
                event.preventDefault()
                setAtTrigger(null)
                return
              }
              if (event.key === 'Enter' && !event.shiftKey) {
                event.preventDefault()
                void handleSend()
              }
            }}
          />
          <button
            type="button"
            className="primary-button group-chat-send-btn"
            disabled={sending || !draft.trim()}
            onClick={() => void handleSend()}
          >
            {sending ? <LoaderCircle size={15} className="spin" /> : <Send size={15} />}
            <span>{t('groupChat.send')}</span>
          </button>
        </div>
      </div>

      {addModalOpen && (
        <div className="modal-backdrop" role="dialog" aria-modal="true" aria-label={t('groupChat.addMemberTitle')} onClick={() => setAddModalOpen(false)}>
          <div className="modal-card group-chat-modal" onClick={event => event.stopPropagation()}>
            <div className="modal-header">
              <h3>{t('groupChat.addMemberTitle')}</h3>
              <button type="button" className="icon-button" aria-label={t('groupChat.close')} onClick={() => setAddModalOpen(false)}>
                <X size={16} />
              </button>
            </div>
            <div className="group-chat-modal-controls">
              <input
                className="text-input"
                type="search"
                autoFocus
                value={addSearch}
                placeholder={t('groupChat.searchAgents')}
                onChange={event => setAddSearch(event.target.value)}
              />
              {canCreateCrossServer && (
                <button
                  type="button"
                  className="quiet-button"
                  onClick={() => {
                    setAddModalOpen(false)
                    setCreateAgentForMention(false)
                    setCreateAgentOpen(true)
                  }}
                >
                  <Plus size={14} />
                  <span>{t('groupChat.createNewAgent')}</span>
                </button>
              )}
            </div>
            <div className="group-chat-directory-list">
              {servers.map(server => {
                const supported = server.group_chats_supported !== false
                const serverLabel = server.name?.trim() || (server.server_identity === activeServerIdentity ? t('groupChat.thisServer') : server.server_identity.slice(0, 8))
                const q = addSearch.trim().toLowerCase()
                const isLocalServer = server.server_identity === activeServerIdentity
                const chats = server.chats.filter(chat => !q
                  || chat.title.toLowerCase().includes(q)
                  || (chat.folder ?? '').toLowerCase().includes(q)
                  || serverLabel.toLowerCase().includes(q)
                  || chat.id.toLowerCase().includes(q)
                  || (chat.provider_session_id ?? (isLocalServer ? localProviderIds.get(chat.id) : '') ?? '').toLowerCase().includes(q))
                if (q && chats.length === 0) return null
                return (
                  <div key={server.server_identity} className="group-chat-directory-group">
                    <div className="group-chat-directory-server">
                      <Server size={12} />
                      <span>{serverLabel}</span>
                      {!supported && <span className="group-chat-legacy-tag">{t('groupChat.serverRequiresUpdate')}</span>}
                    </div>
                    {chats.map(chat => {
                      const already = memberSet.has(memberKey(server.server_identity, chat.id))
                      return (
                        <button
                          key={chat.id}
                          type="button"
                          className={`group-chat-directory-row ${already ? 'joined' : ''}`}
                          disabled={!supported || already}
                          onClick={async () => {
                            const ok = await useAppStore.getState().addGroupChatMembers(group.id, [
                              { server_identity: server.server_identity, session_id: chat.id }
                            ])
                            if (ok) setAddModalOpen(false)
                          }}
                        >
                          <BackendMark backend={chat.backend} size={15} />
                          <span className="group-chat-at-title">{chat.title}</span>
                          <small>{chat.folder || 'General'}</small>
                          {already && <span className="group-chat-member-tag">{t('groupChat.alreadyMember')}</span>}
                        </button>
                      )
                    })}
                  </div>
                )
              })}
            </div>
          </div>
        </div>
      )}

      {createAgentOpen && (
        <CreateGroupAgentModal
          servers={servers}
          defaultServerIdentity={activeServerIdentity ?? servers.find(s => s.group_chats_supported !== false)?.server_identity ?? ''}
          defaultFolder={group.folder || 'General'}
          backends={readyChatBackends(health, runtimeCatalog)}
          onClose={() => {
            setCreateAgentOpen(false)
            setCreateAgentForMention(false)
          }}
          onCreated={created => void handleCreatedAgent(created)}
        />
      )}
    </div>
  )
}

function MemberPill({
  member,
  running,
  isLocal,
  onOpenLocal,
  onRemove
}: {
  member: GroupChatMember
  running: boolean
  isLocal: boolean
  onOpenLocal: () => void
  onRemove: () => void
}) {
  return (
    <span className={`group-chat-member-pill ${running ? 'running' : ''}`}>
      {running ? <LoaderCircle size={12} className="spin" /> : <BackendMark backend={asBackend(member.backend)} size={13} />}
      <span className="group-chat-member-name">{member.title}</span>
      {!isLocal && member.server_name && <span className="group-chat-server-tag">{member.server_name}</span>}
      {isLocal && (
        <button type="button" className="group-chat-pill-action" title={t('groupChat.openLocalChat')} aria-label={t('groupChat.openLocalChat')} onClick={onOpenLocal}>
          <ExternalLink size={11} />
        </button>
      )}
      <button type="button" className="group-chat-pill-action" title={t('groupChat.removeMember', { title: member.title })} aria-label={t('groupChat.removeMember', { title: member.title })} onClick={onRemove}>
        <X size={11} />
      </button>
    </span>
  )
}

function GroupEventRow({ event, activeServerIdentity }: { event: GroupChatEvent; activeServerIdentity: string | null }) {
  if (event.type === 'group_user_message') {
    return (
      <article className="group-chat-message user">
        <div className="group-chat-bubble user">
          <div className="group-chat-user-text">{event.text}</div>
          <time className="group-chat-time">{shortRelativeTime(event.ts)}</time>
        </div>
      </article>
    )
  }

  if (event.type === 'group_agent_message') {
    const showServer = Boolean(event.sender_server_name && event.sender_server_identity !== activeServerIdentity)
    return (
      <article className="group-chat-message agent">
        <div className="group-chat-agent-header">
          {event.sender_backend && <BackendMark backend={asBackend(event.sender_backend)} size={15} />}
          <strong>{event.sender_title || event.sender_session_id || 'Agent'}</strong>
          {showServer && <span className="group-chat-server-tag">{event.sender_server_name}</span>}
          {event.relay_round > 0 && (
            <span className="group-chat-round-badge">{t('groupChat.roundBadge', { round: event.relay_round })}</span>
          )}
          <time className="group-chat-time">{shortRelativeTime(event.ts)}</time>
        </div>
        <div className="group-chat-bubble agent">
          <MarkdownContent text={event.text} compact />
        </div>
      </article>
    )
  }

  const isError = event.type === 'group_delivery_error'
  return (
    <div className={`group-chat-system-event ${isError ? 'error' : ''}`} role="status">
      {isError && <AlertTriangle size={12} />}
      <span>{event.text}</span>
      <time>{shortRelativeTime(event.ts)}</time>
    </div>
  )
}

function CreateGroupAgentModal({
  servers,
  defaultServerIdentity,
  defaultFolder,
  backends,
  onClose,
  onCreated
}: {
  servers: CrossServerChats[]
  defaultServerIdentity: string
  defaultFolder: string
  backends: Backend[]
  onClose: () => void
  onCreated: (created: { serverIdentity: string; serverName: string; sessionId: string; title: string; backend: Backend }) => void
}) {
  const supportedServers = servers.filter(server => server.group_chats_supported !== false)
  const initialServer = supportedServers.find(s => s.server_identity === defaultServerIdentity)?.server_identity
    ?? supportedServers[0]?.server_identity
    ?? ''
  const availableBackends: Backend[] = backends.length ? backends : ['codex', 'claude', 'opencode', 'gemini']
  const [serverIdentity, setServerIdentity] = useState(initialServer)
  const [backend, setBackend] = useState<Backend>(availableBackends[0] ?? 'codex')
  const [title, setTitle] = useState('')
  const [folder, setFolder] = useState(defaultFolder)
  const [cwd, setCwd] = useState(() => servers.find(s => s.server_identity === initialServer)?.default_cwd ?? '')
  const [submitting, setSubmitting] = useState(false)
  const [localError, setLocalError] = useState<string | null>(null)
  const requestIdRef = useRef<string>(secureRandomUUID())

  const selectedServer = servers.find(s => s.server_identity === serverIdentity)
  const localServerIdentity = useAppStore(state => state.health?.server_identity ?? '')
  const cwdCandidates = useMemo(() => {
    if (selectedServer && selectedServer.server_identity === localServerIdentity) {
      return collectWorkingDirectoryCandidates([], useAppStore.getState().sessions, selectedServer.default_cwd)
    }
    return collectWorkingDirectoryCandidates([], selectedServer?.chats ?? [], selectedServer?.default_cwd)
  }, [selectedServer, localServerIdentity])
  const visibleCwdCandidates = useMemo(() => filterWorkingDirectoryCandidates(cwdCandidates, cwd), [cwdCandidates, cwd])

  const submit = async () => {
    if (!serverIdentity || submitting) return
    const ws = captureWorkspaceScope(useAppStore.getState())
    if (!ws || !window.agentsDock?.crossServer?.createChat) return
    setSubmitting(true)
    setLocalError(null)
    try {
      const created = await window.agentsDock.crossServer.createChat(ws, {
        server_identity: serverIdentity,
        title: title.trim() || `${backendLabel(backend)} agent`,
        folder: folder.trim() || 'General',
        cwd: cwd.trim() || selectedServer?.default_cwd || '',
        backend,
        model: null,
        effort: null,
        client_request_id: requestIdRef.current
      })
      onCreated({
        serverIdentity,
        serverName: selectedServer?.name?.trim() || '',
        sessionId: created.id,
        title: created.title || title.trim() || created.id,
        backend: created.backend
      })
    } catch (error) {
      setLocalError(error instanceof Error ? error.message : String(error))
      setSubmitting(false)
    }
  }

  return (
    <div className="modal-backdrop" role="dialog" aria-modal="true" aria-label={t('groupChat.createAgentTitle')} onClick={onClose}>
      <div className="modal-card group-chat-modal" onClick={event => event.stopPropagation()}>
        <div className="modal-header">
          <h3>{t('groupChat.createAgentTitle')}</h3>
          <button type="button" className="icon-button" aria-label={t('groupChat.close')} onClick={onClose}>
            <X size={16} />
          </button>
        </div>
        <div className="group-chat-form">
          <label>
            <span>{t('groupChat.server')}</span>
            <select
              value={serverIdentity}
              onChange={event => {
                const nextId = event.target.value
                setServerIdentity(nextId)
                const nextServer = servers.find(s => s.server_identity === nextId)
                if (nextServer?.default_cwd) setCwd(nextServer.default_cwd)
              }}
            >
              {servers.map(server => {
                const supported = server.group_chats_supported !== false
                const label = server.name?.trim() || t('groupChat.thisServer')
                return (
                  <option key={server.server_identity} value={server.server_identity} disabled={!supported}>
                    {supported ? label : `${label} (${t('groupChat.serverRequiresUpdate')})`}
                  </option>
                )
              })}
            </select>
          </label>
          <label>
            <span>{t('groupChat.backend')}</span>
            <select value={backend} onChange={event => setBackend(event.target.value as Backend)}>
              {availableBackends.map(item => (
                <option key={item} value={item}>{backendLabel(item)}</option>
              ))}
            </select>
          </label>
          <label>
            <span>{t('groupChat.chatTitle')}</span>
            <input className="text-input" value={title} placeholder={t('groupChat.chatTitlePlaceholder')} onChange={event => setTitle(event.target.value)} />
          </label>
          <label>
            <span>{t('groupChat.folder')}</span>
            <input className="text-input" value={folder} onChange={event => setFolder(event.target.value)} />
          </label>
          <label>
            <span>{t('groupChat.cwd')}</span>
            <input className="text-input" value={cwd} placeholder={t('groupChat.cwdPlaceholder')} onChange={event => setCwd(event.target.value)} />
          </label>
          {visibleCwdCandidates.length > 0 && (
            <div className="new-agent-cwd-candidates" role="group" aria-label={t('groupChat.cwd')}>
              {visibleCwdCandidates.map(candidate => (
                <button
                  key={candidate}
                  type="button"
                  className={`new-agent-cwd-candidate${cwd.trim() === candidate ? ' active' : ''}`}
                  aria-pressed={cwd.trim() === candidate}
                  title={candidate}
                  onClick={() => setCwd(candidate)}
                >
                  <strong>{workingDirectoryCandidateLabel(candidate)}</strong>
                  <small>{candidate}</small>
                </button>
              ))}
            </div>
          )}
          {localError && <div className="group-chat-form-error">{localError}</div>}
          <div className="modal-actions">
            <button type="button" className="quiet-button" onClick={onClose}>{t('groupChat.cancel')}</button>
            <button type="button" className="primary-button" disabled={submitting || !serverIdentity} onClick={() => void submit()}>
              {submitting ? t('groupChat.creatingAgent') : t('groupChat.createAgentSubmit')}
            </button>
          </div>
        </div>
      </div>
    </div>
  )
}
